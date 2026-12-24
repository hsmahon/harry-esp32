use std::collections::VecDeque;

use crate::protocol::{active_subcarriers, Csi, Live, SUBCARRIERS};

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

#[derive(Default)]
pub struct Smoother {
    pub level: f32,
    variance: f32,
    time: f64,
    surprises: i32,
}

impl Smoother {
    fn push(&mut self, now: f64, reading: f32) {
        if self.variance == 0.0 {
            (self.level, self.variance, self.time) = (reading, READING_VARIANCE, now);
            return;
        }
        self.variance += DRIFT_PER_SECOND * (now - self.time) as f32;
        self.time = now;
        let difference = reading - self.level;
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
            4.0 * READING_VARIANCE
        } else {
            READING_VARIANCE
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

pub fn estimate(level: f32, level_at_1m: f32, path_loss: f32, error: f32) -> Estimate {
    let at = |level: f32| distance(level, level_at_1m, path_loss);
    Estimate {
        distance: at(level),
        nearest: at(level + error),
        farthest: at(level - error),
    }
}

#[derive(Default)]
pub struct Rssi {
    pub steady: Smoother,
    history: VecDeque<(f64, f32)>,
    pub level: f32,
    pub jitter: f32,
    pub samples: usize,
    pub last_seen: f64,
}

impl Rssi {
    pub fn push(&mut self, now: f64, rssi: i32) {
        if self.history.len() == HISTORY {
            self.history.pop_front();
        }
        self.history.push_back((now, rssi as f32));
        self.samples += 1;
        self.last_seen = now;
        self.steady.push(now, rssi as f32);
        (self.level, self.jitter) = without_fades(&self.values());
    }

    pub fn unobstructed(&self) -> f32 {
        let mut recent: Vec<f32> = self
            .history
            .iter()
            .filter(|(time, _)| self.last_seen - time <= 30.0)
            .map(|(_, rssi)| *rssi)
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
            .filter(|(time, _)| now - time <= 1.5)
            .map(|(_, rssi)| *rssi)
            .collect();
        if recent.len() >= 3 {
            deviation(&recent)
        } else {
            0.0
        }
    }

    fn values(&self) -> Vec<f32> {
        self.history.iter().map(|(_, rssi)| *rssi).collect()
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

pub fn distance(level: f32, level_at_1m: f32, path_loss: f32) -> f32 {
    10f32.powf((level_at_1m - level) / (10.0 * path_loss))
}

type Shape = [f32; SUBCARRIERS];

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
        let average = mean(
            &measured_subcarriers()
                .map(|k| csi.amplitudes[k])
                .collect::<Vec<_>>(),
        );
        let shape = csi.amplitudes.map(|amplitude| amplitude / average.max(1.0));
        self.frames.push_back((csi.ms, shape));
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
            smoother.push(i as f64 * 0.5, -80.0);
        }
        smoother.push(20.0, -100.0);
        assert!(smoother.level > -82.0, "{}", smoother.level);
        for i in 0..5 {
            smoother.push(20.5 + i as f64 * 0.5, -60.0);
        }
        assert!(smoother.level > -65.0, "{}", smoother.level);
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
    fn distance_matches_python_dashboard() {
        close(distance(-72.0, -59.0, 2.6), 3.162_278);
        close(distance(-72.0, -38.0, 3.0), 13.593_564);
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
