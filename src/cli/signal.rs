use std::collections::VecDeque;

use crate::protocol::{active_subcarriers, Csi, Live, Reading, SUBCARRIERS};

const HISTORY: usize = 12;
const MOTION_WINDOW_MS: u32 = 2000;
const MOTION_BIN_MS: u32 = 200;
const SPARSE_BIN_MS: u32 = 400;
const SPARSE_FRAMES: usize = 40;
const USUAL_SECONDS: usize = 300;

pub fn mean(values: &[f32]) -> f32 {
    if values.is_empty() {
        0.0
    } else {
        values.iter().sum::<f32>() / values.len() as f32
    }
}

pub fn deviation(values: &[f32]) -> f32 {
    let average = mean(values);
    mean(
        &values
            .iter()
            .map(|v| (v - average).powi(2))
            .collect::<Vec<_>>(),
    )
    .sqrt()
}

pub fn median(values: &[f32]) -> f32 {
    let mut sorted = values.to_vec();
    sorted.sort_by(f32::total_cmp);
    match sorted.len() {
        0 => 0.0,
        n if n % 2 == 1 => sorted[n / 2],
        n => (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0,
    }
}

pub fn score(value: f32) -> u8 {
    value.round().clamp(0.0, 100.0) as u8
}

const DRIFT_PER_SECOND: f32 = 0.5;
const READING_VARIANCE: f32 = 25.0;
const SURPRISE_DB: f32 = 8.0;
const SHARED_FADING: f32 = 0.3;

#[derive(Default)]
pub struct Smoother {
    pub level: f32,
    variance: f32,
    time: f64,
    surprises: i32,
}

impl Smoother {
    pub fn error(&self) -> f32 {
        self.variance.sqrt()
    }

    fn push(&mut self, now: f64, reading: impl Into<Reading>) {
        let reading = reading.into();
        let level = reading.rssi as f32;
        let reading_variance =
            READING_VARIANCE * (SHARED_FADING + (1.0 - SHARED_FADING) / reading.count as f32);
        if self.variance == 0.0 {
            (self.level, self.variance, self.time) = (level, reading_variance, now);
            return;
        }
        self.variance += DRIFT_PER_SECOND * (now - self.time) as f32;
        self.time = now;
        let difference = level - self.level;
        self.surprises = match difference {
            d if d >= SURPRISE_DB => self.surprises.max(0) + 1,
            d if d <= -SURPRISE_DB => self.surprises.min(0) - 1,
            _ => 0,
        };
        let moved = self.surprises.abs() >= 3;
        if moved {
            self.variance = self.variance.max(2.0 * READING_VARIANCE);
        }
        let fading = difference <= -SURPRISE_DB && !moved;
        let noise = if fading {
            4.0 * reading_variance
        } else {
            reading_variance
        };
        let gain = self.variance / (self.variance + noise);
        self.level += gain * difference;
        self.variance *= 1.0 - gain;
    }
}

pub struct Estimate {
    pub distance: f32,
    pub nearest: f32,
    pub farthest: f32,
}

const PATH_LOSS_ERROR: f32 = 0.4;
const TYPICAL_METERS: f32 = 4.0;
const TYPICAL_SPREAD: f32 = 1.5;
const MEASURED_SPREAD: f32 = 0.05;
const NEAREST_METERS: f32 = 0.1;
const FARTHEST_METERS: f32 = 100.0;
const DISTANCE_STEPS: usize = 160;

pub struct RangeModel {
    pub level_at_1m: f32,
    pub reference_error: f32,
    pub path_loss: f32,
    pub measured_distance: Option<f32>,
}

impl RangeModel {
    pub fn estimate(&self, level: f32, level_error: f32) -> Estimate {
        let (usual_meters, spread) = match self.measured_distance {
            Some(meters) => (meters, MEASURED_SPREAD),
            None => (TYPICAL_METERS, TYPICAL_SPREAD),
        };
        let step = (FARTHEST_METERS / NEAREST_METERS).ln() / (DISTANCE_STEPS - 1) as f32;
        let log_meters = |i: f32| NEAREST_METERS.ln() + i * step;
        let scores: Vec<f32> = (0..DISTANCE_STEPS)
            .map(|i| {
                let log_distance = log_meters(i as f32);
                let decades = log_distance / std::f32::consts::LN_10;
                let expected = self.level_at_1m - 10.0 * self.path_loss * decades;
                let shadowing = 3.0 + 3.0 * decades.clamp(0.0, 1.0);
                let variance = self.reference_error.powi(2)
                    + level_error.powi(2)
                    + shadowing.powi(2)
                    + (10.0 * decades * PATH_LOSS_ERROR).powi(2);
                let prior = (log_distance - usual_meters.ln()) / spread;
                -0.5 * ((level - expected).powi(2) / variance + variance.ln() + prior.powi(2))
            })
            .collect();
        let best = scores.iter().copied().fold(f32::MIN, f32::max);
        let weights: Vec<f32> = scores.iter().map(|score| (score - best).exp()).collect();
        let total: f32 = weights.iter().sum();
        let quantile = |fraction: f32| {
            let target = fraction * total;
            let mut below = 0.0;
            for (i, weight) in weights.iter().enumerate() {
                if below + weight >= target {
                    let part = (target - below) / weight;
                    return log_meters(i as f32 + part - 0.5).exp();
                }
                below += weight;
            }
            FARTHEST_METERS
        };
        Estimate {
            distance: quantile(0.5),
            nearest: quantile(0.1),
            farthest: quantile(0.9),
        }
    }
}

#[derive(Default)]
pub struct Rssi {
    pub steady: Smoother,
    history: VecDeque<(f64, f32, f32)>,
    pub level: f32,
    pub jitter: f32,
    pub samples: usize,
    pub last_seen: f64,
}

impl Rssi {
    pub fn push(&mut self, now: f64, reading: impl Into<Reading>) {
        let reading = reading.into();
        if self.history.len() == HISTORY {
            self.history.pop_front();
        }
        self.history
            .push_back((now, reading.rssi as f32, reading.spread));
        self.samples += 1;
        self.last_seen = now;
        self.steady.push(now, reading);
        (self.level, self.jitter) = without_fades(&self.values());
    }

    pub fn unobstructed(&self) -> f32 {
        let mut recent: Vec<f32> = self
            .history
            .iter()
            .filter(|(time, ..)| self.last_seen - time <= 30.0)
            .flat_map(|(_, rssi, spread)| [rssi - spread, rssi + spread])
            .collect();
        recent.sort_by(f32::total_cmp);
        recent.get(recent.len() * 4 / 5).copied().unwrap_or(-127.0)
    }

    pub fn trend(&self) -> f32 {
        let values = self.values();
        if values.len() < 3 {
            return 0.0;
        }
        let half = values.len() / 2;
        mean(&values[values.len() - half..]) - mean(&values[..half])
    }

    pub fn is_moving(&self) -> bool {
        self.history.len() >= 3 && (deviation(&self.values()) >= 2.0 || self.trend().abs() >= 2.5)
    }

    pub fn recent_deviation(&self, now: f64) -> f32 {
        let recent: Vec<f32> = self
            .history
            .iter()
            .filter(|(time, ..)| now - time <= 1.5)
            .map(|(_, rssi, _)| *rssi)
            .collect();
        if recent.len() >= 3 {
            deviation(&recent)
        } else {
            0.0
        }
    }

    fn values(&self) -> Vec<f32> {
        self.history.iter().map(|(_, rssi, _)| *rssi).collect()
    }
}

fn without_fades(values: &[f32]) -> (f32, f32) {
    if values.len() <= 2 {
        return (mean(values), 0.0);
    }
    let recent = &values[values.len().saturating_sub(9)..];
    let middle = median(recent);
    let spread = median(
        &recent
            .iter()
            .map(|v| (v - middle).abs())
            .collect::<Vec<_>>(),
    );
    let cutoff = middle - (2.5 * spread).max(6.0);
    let kept: Vec<(f32, f32)> = recent
        .iter()
        .enumerate()
        .filter(|(_, v)| **v >= cutoff)
        .map(|(i, v)| (1.0 + i as f32 / recent.len() as f32, *v))
        .collect();
    let weight: f32 = kept.iter().map(|(w, _)| w).sum();
    let level = kept.iter().map(|(w, v)| w * v).sum::<f32>() / weight;
    (
        level,
        deviation(&kept.iter().map(|(_, v)| *v).collect::<Vec<_>>()),
    )
}

pub type Shape = [f32; SUBCARRIERS];

fn shape(csi: &Csi) -> Shape {
    let average = mean(
        &measured_subcarriers()
            .map(|k| csi.amplitudes[k])
            .collect::<Vec<_>>(),
    );
    csi.amplitudes.map(|amplitude| amplitude / average.max(1.0))
}

pub const WATERFALL_STEP: f64 = 0.25;
const WATERFALL_ROWS: usize = 240;

#[derive(Default)]
pub struct Waterfall {
    rows: VecDeque<Option<Shape>>,
    step: u64,
    sum: Option<Shape>,
    count: f32,
}

impl Waterfall {
    pub fn advance(&mut self, now: f64) {
        let step = (now / WATERFALL_STEP) as u64;
        let passed = step.saturating_sub(self.step) as usize;
        self.step = step;
        for _ in 0..passed.min(WATERFALL_ROWS) {
            let count = std::mem::take(&mut self.count);
            let row = self.sum.take().map(|sum| sum.map(|value| value / count));
            self.rows.push_front(row);
        }
        self.rows.truncate(WATERFALL_ROWS);
    }

    pub fn push(&mut self, csi: &Csi) {
        let sum = self.sum.get_or_insert([0.0; SUBCARRIERS]);
        for (total, value) in sum.iter_mut().zip(shape(csi)) {
            *total += value;
        }
        self.count += 1.0;
    }

    pub fn clear(&mut self) {
        *self = Self {
            step: self.step,
            ..Self::default()
        };
    }

    pub fn has_data(&self) -> bool {
        self.rows.iter().any(Option::is_some)
    }

    pub fn changes(&self, visible: usize) -> Vec<Option<Shape>> {
        let usual: Shape = std::array::from_fn(|k| {
            median(
                &self
                    .rows
                    .iter()
                    .flatten()
                    .map(|row| row[k])
                    .collect::<Vec<_>>(),
            )
        });
        let change = |row: &Shape| {
            std::array::from_fn(|k| {
                if usual[k] > 0.0 && row[k] > 0.0 {
                    row[k] / usual[k] - 1.0
                } else {
                    f32::NAN
                }
            })
        };
        self.rows
            .iter()
            .take(visible)
            .map(|row| row.as_ref().map(change))
            .collect()
    }
}

#[derive(Default)]
pub struct MotionSensor {
    frames: VecDeque<(u32, Shape)>,
    usual: VecDeque<f32>,
    sampled_at: f64,
    pub times_usual: f32,
}

impl MotionSensor {
    pub fn push(&mut self, csi: &Csi) {
        let is_out_of_order =
            |(ms, _): &(u32, Shape)| csi.ms < *ms || csi.ms - ms > MOTION_WINDOW_MS;
        while self.frames.front().is_some_and(is_out_of_order) {
            self.frames.pop_front();
        }
        self.frames.push_back((csi.ms, shape(csi)));
    }

    pub fn score(&mut self, now: f64, sensitivity: u8) -> Option<u8> {
        let Some(change) = self.change_over_noise() else {
            self.times_usual = 0.0;
            return None;
        };
        let level = change.max(1.0).log2();
        if now - self.sampled_at >= 1.0 {
            self.sampled_at = now;
            if self.usual.len() == USUAL_SECONDS {
                self.usual.pop_front();
            }
            self.usual.push_back(level);
        }
        let above_usual = level - self.usual_level();
        self.times_usual = above_usual.exp2();
        Some(score(2.0 * sensitivity as f32 * above_usual))
    }

    fn usual_level(&self) -> f32 {
        if self.usual.len() < 15 {
            return 2.6;
        }
        let mut sorted: Vec<f32> = self.usual.iter().copied().collect();
        sorted.sort_by(f32::total_cmp);
        sorted[sorted.len() / 4].clamp(1.0, 3.5)
    }

    fn change_over_noise(&self) -> Option<f32> {
        let newest = self.frames.back()?.0;
        let is_sparse = self.frames.len() < SPARSE_FRAMES;
        let bin_ms = if is_sparse {
            SPARSE_BIN_MS
        } else {
            MOTION_BIN_MS
        };
        let mut bins: Vec<Vec<&Shape>> = vec![Vec::new(); (MOTION_WINDOW_MS / bin_ms) as usize];
        for (ms, shape) in &self.frames {
            if let Some(bin) = bins.get_mut(((newest - ms) / bin_ms) as usize) {
                bin.push(shape);
            }
        }
        bins.retain(|bin| bin.len() >= 2);
        if bins.len() < 4 {
            return None;
        }
        let (mut change, mut noise) = (0.0, 0.0);
        for k in measured_subcarriers() {
            let averages: Vec<f32> = bins
                .iter()
                .map(|bin| mean(&bin.iter().map(|shape| shape[k]).collect::<Vec<_>>()))
                .collect();
            change += deviation(&averages).powi(2);
            let jitter: Vec<f32> = bins
                .iter()
                .map(|bin| {
                    let steps: Vec<f32> = bin
                        .windows(2)
                        .map(|pair| (pair[1][k] - pair[0][k]).powi(2))
                        .collect();
                    mean(&steps) / 2.0 / bin.len() as f32
                })
                .collect();
            noise += mean(&jitter);
        }
        Some(change / noise.max(1e-6))
    }
}

fn measured_subcarriers() -> impl Iterator<Item = usize> {
    active_subcarriers().filter(|&k| k > 1)
}

pub fn traffic_change(recent: &[&Live], baseline: &[&Live]) -> u8 {
    let levels = |samples: &[&Live]| -> Vec<f32> {
        samples
            .iter()
            .filter(|s| s.packets > 0)
            .map(|s| s.average_rssi as f32)
            .collect()
    };
    let packets =
        |samples: &[&Live]| mean(&samples.iter().map(|s| s.packets as f32).collect::<Vec<_>>());
    let (recent_levels, baseline_levels) = (levels(recent), levels(baseline));
    if recent.len() < 4
        || baseline.len() < 8
        || recent_levels.is_empty()
        || baseline_levels.len() < 4
    {
        return 0;
    }
    let shift = (mean(&recent_levels) - mean(&baseline_levels)).abs();
    let ratio = (packets(recent) + 1.0) / (packets(baseline) + 1.0);
    score(14.0 * shift + 10.0 * deviation(&recent_levels) + 16.0 * ratio.ln().abs())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(actual: f32, expected: f32) {
        assert!((actual - expected).abs() < 0.001, "{actual} vs {expected}");
    }

    #[test]
    fn waterfall_shows_changes_and_gaps_but_not_gain() {
        let frame = |gain: f32, bump: f32| {
            let mut amplitudes = [20.0 * gain; SUBCARRIERS];
            amplitudes[10] *= bump;
            amplitudes[1] = 0.0;
            Csi {
                ms: 0,
                channel: 11,
                rssi: -60,
                noise_floor: -95,
                amplitudes,
                phases: [0.0; SUBCARRIERS],
            }
        };
        let mut waterfall = Waterfall::default();
        for step in 0..12 {
            waterfall.advance(step as f64 * WATERFALL_STEP);
            match step {
                9 => {}
                10 => waterfall.push(&frame(1.0, 1.5)),
                _ => waterfall.push(&frame(1.0 + step as f32 / 10.0, 1.0)),
            }
        }
        let rows = waterfall.changes(3);
        assert!(rows[0].unwrap()[10] > 0.4);
        assert!(rows[1].is_none());
        let steady = rows[2].unwrap();
        assert!(steady[1].is_nan());
        assert!(steady[2..].iter().all(|change| change.abs() < 0.001));
        waterfall.clear();
        assert!(!waterfall.has_data());
    }

    #[test]
    fn rssi_filter_matches_python_dashboard() {
        let mut rssi = Rssi::default();
        for (i, value) in [-60, -61, -59, -80, -60, -58, -62, -60, -61, -59]
            .into_iter()
            .enumerate()
        {
            rssi.push(i as f64, value);
        }
        close(rssi.level, -60.0);
        close(rssi.jitter, 1.224_745);
    }

    #[test]
    fn smoother_ignores_single_fades_but_follows_real_movement() {
        let mut smoother = Smoother::default();
        for i in 0..40 {
            smoother.push(i as f64 * 0.5, -80);
        }
        smoother.push(20.0, -100);
        assert!(smoother.level > -82.0, "{}", smoother.level);
        for i in 0..5 {
            smoother.push(20.5 + i as f64 * 0.5, -60);
        }
        assert!(smoother.level > -65.0, "{}", smoother.level);
    }

    #[test]
    fn summaries_of_more_readings_are_trusted_more() {
        let error = |count| {
            let mut smoother = Smoother::default();
            for i in 0..10 {
                let reading = Reading {
                    rssi: -70,
                    count,
                    spread: 3.0,
                };
                smoother.push(i as f64 * 0.25, reading);
            }
            smoother.error()
        };
        assert!(error(4) < 0.9 * error(1), "{} {}", error(4), error(1));
        assert!(error(400) > 0.5 * error(1));
    }

    #[test]
    fn unobstructed_level_survives_averaging() {
        let (mut single, mut summarized) = (Rssi::default(), Rssi::default());
        for i in 0..12 {
            single.push(i as f64 * 0.125, if i % 2 == 0 { -76 } else { -70 });
            let summary = Reading {
                rssi: -73,
                count: 2,
                spread: 3.0,
            };
            summarized.push(i as f64 * 0.25, summary);
        }
        assert_eq!(single.unobstructed(), summarized.unobstructed());
    }

    #[test]
    fn unobstructed_level_ignores_frequent_dips() {
        let mut rssi = Rssi::default();
        for i in 0..12 {
            rssi.push(i as f64, if i % 2 == 0 { -95 } else { -71 });
        }
        close(rssi.unobstructed(), -71.0);
    }

    #[test]
    fn distance_ranges_widen_with_uncertainty() {
        let model = |reference_error| RangeModel {
            level_at_1m: -59.0,
            reference_error,
            path_loss: 2.6,
            measured_distance: None,
        };
        let spread = |e: &Estimate| e.farthest / e.nearest;
        let steady = model(5.0).estimate(-75.0, 1.0);
        assert!(steady.nearest < steady.distance && steady.distance < steady.farthest);
        assert!((3.5..4.8).contains(&steady.distance), "{}", steady.distance);
        assert!(spread(&model(5.0).estimate(-75.0, 6.0)) > spread(&steady));
        assert!(spread(&model(2.0).estimate(-75.0, 1.0)) < spread(&steady));
        assert!(spread(&model(5.0).estimate(-59.0, 1.0)) < spread(&steady));
        let mut previous = 0.0;
        for level in (-110..-30).rev() {
            let distance = model(5.0).estimate(level as f32, 2.0).distance;
            assert!(distance > previous && distance < FARTHEST_METERS);
            previous = distance;
        }
    }

    #[test]
    fn distance_range_holds_the_truth_about_80_percent_of_the_time() {
        use rand::{rngs::StdRng, Rng, SeedableRng};
        let mut rng = StdRng::seed_from_u64(7);
        let mut normal = |error: f32| {
            let (a, b): (f32, f32) = (rng.gen_range(1e-6..1.0), rng.gen());
            error * (-2.0 * a.ln()).sqrt() * (std::f32::consts::TAU * b).cos()
        };
        let model = RangeModel {
            level_at_1m: -59.0,
            reference_error: 5.0,
            path_loss: 2.6,
            measured_distance: None,
        };
        let (mut inside, mut trials) = (0, 0);
        while trials < 4000 {
            let log_distance = TYPICAL_METERS.ln() + normal(TYPICAL_SPREAD);
            let truth = log_distance.exp();
            if !(NEAREST_METERS..FARTHEST_METERS).contains(&truth) {
                continue;
            }
            let decades = truth.log10();
            let path_loss = 2.6 + normal(PATH_LOSS_ERROR);
            let shadowing = 3.0 + 3.0 * decades.clamp(0.0, 1.0);
            let level =
                -59.0 - 10.0 * path_loss * decades + normal(5.0) + normal(shadowing) + normal(2.0);
            let estimate = model.estimate(level, 2.0);
            inside += (estimate.nearest..=estimate.farthest).contains(&truth) as u32;
            trials += 1;
        }
        let share = inside as f32 / trials as f32;
        assert!((0.77..0.83).contains(&share), "{share}");
    }

    fn frame(ms: u32, gain: f32, tilt: f32) -> Csi {
        let noise = |k: usize| ((ms as usize * 7919 + k * 104_729) % 100) as f32 / 50.0 - 1.0;
        Csi {
            ms,
            channel: 1,
            rssi: -60,
            noise_floor: -95,
            amplitudes: std::array::from_fn(|k| gain * (20.0 + tilt * k as f32 / 64.0) + noise(k)),
            phases: [0.0; SUBCARRIERS],
        }
    }

    fn run(sensor: &mut MotionSensor, from: u32, to: u32, tilt: impl Fn(f32) -> f32) -> u8 {
        let mut latest = 0;
        for ms in (from * 1000..to * 1000).step_by(20) {
            let seconds = ms as f32 / 1000.0;
            sensor.push(&frame(ms, 1.0 + (seconds / 9.0).sin() * 0.2, tilt(seconds)));
            latest = sensor.score(seconds as f64, 5).unwrap_or(0);
        }
        latest
    }

    #[test]
    fn motion_sensor_ignores_noise_and_gain_but_sees_small_slow_changes() {
        let mut sensor = MotionSensor::default();
        assert_eq!(run(&mut sensor, 0, 30, |_| 0.0), 0);
        let small = run(&mut sensor, 30, 35, |s| 3.0 * (s * 4.0).sin());
        assert!(small >= 15, "{small}");
        let large = run(&mut sensor, 35, 40, |s| 15.0 * (s * 4.0).sin());
        assert!(large > small, "{large} vs {small}");
        assert_eq!(run(&mut sensor, 40, 45, |_| 0.0), 0);
    }

    #[test]
    fn motion_sensor_works_at_low_rates_and_admits_missing_data() {
        let mut sensor = MotionSensor::default();
        let mut feed = |from: u32, to: u32, step: usize, swing: f32| {
            let mut latest = None;
            for ms in (from..to).step_by(step) {
                let seconds = ms as f32 / 1000.0;
                sensor.push(&frame(ms, 1.0, swing * (seconds * 3.0).sin()));
                latest = sensor.score(seconds as f64, 5);
            }
            latest
        };
        assert!(feed(0, 20_000, 100, 0.0).is_some_and(|score| score < 15));
        assert!(feed(20_000, 25_000, 100, 15.0).is_some_and(|score| score >= 15));
        assert_eq!(feed(30_000, 40_000, 900, 15.0), None);
    }

    #[test]
    fn motion_sensor_recovers_after_the_board_restarts() {
        let mut sensor = MotionSensor::default();
        run(&mut sensor, 100, 110, |_| 0.0);
        run(&mut sensor, 0, 3, |_| 0.0);
        assert!(sensor.frames.iter().all(|(ms, _)| *ms < 3000));
    }
}
