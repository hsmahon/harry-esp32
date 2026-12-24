use std::collections::VecDeque;

use crate::protocol::{active_subcarriers, Csi, Live};

const HISTORY: usize = 12;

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

pub fn csi_change(frames: &[&Csi]) -> u8 {
    if frames.len() < 4 {
        return 0;
    }
    let shapes: Vec<Vec<f32>> = frames
        .iter()
        .map(|frame| {
            let active: Vec<f32> = active_subcarriers().map(|k| frame.amplitudes[k]).collect();
            let average = mean(&active).max(1.0);
            active.iter().map(|v| v / average).collect()
        })
        .collect();
    let steps: Vec<f32> = shapes
        .windows(2)
        .map(|pair| {
            let squares: Vec<f32> = pair[0]
                .iter()
                .zip(&pair[1])
                .map(|(a, b)| (a - b).powi(2))
                .collect();
            mean(&squares).sqrt()
        })
        .collect();
    let variances: Vec<f32> = (0..shapes[0].len())
        .map(|k| deviation(&shapes.iter().map(|shape| shape[k]).collect::<Vec<_>>()).powi(2))
        .collect();
    score(240.0 * mean(&steps) + 50.0 * mean(&variances).sqrt())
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
    use crate::protocol::SUBCARRIERS;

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

    #[test]
    fn csi_change_ignores_overall_gain_but_sees_shape() {
        let frame = |gain: f32, tilt: f32| Csi {
            channel: 1,
            rssi: -60,
            noise_floor: -95,
            amplitudes: std::array::from_fn(|k| {
                gain * (20.0 + tilt * k as f32 / SUBCARRIERS as f32)
            }),
            phases: [0.0; SUBCARRIERS],
        };
        let steady: Vec<Csi> = (0..10).map(|i| frame(1.0 + i as f32 * 0.1, 5.0)).collect();
        let moving: Vec<Csi> = (0..10)
            .map(|i| frame(1.0, if i % 2 == 0 { 0.0 } else { 20.0 }))
            .collect();
        assert_eq!(csi_change(&steady.iter().collect::<Vec<_>>()), 0);
        assert!(csi_change(&moving.iter().collect::<Vec<_>>()) > 25);
    }
}
