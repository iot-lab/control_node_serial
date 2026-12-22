// SPDX-FileCopyrightText: 2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! Dating of the samples against the clock of the gateway.
//!
//! The PPK2 sends no time: sample n is dated with a line t = a + b n fitted
//! over anchors (sample index, gateway time). The anchors are the rising
//! edges of D7 when the gateway sends a pulse each second: samples dated
//! within a few us of the gateway clock (Raspberry Pi 2, 2026-12-20: 10.5 us
//! deviation of one pulse from the line of the others, averaged by the
//! fit). Without the pulse line, the anchors are the arrival times of the
//! reads, late by the time the samples spend in the PPK2 and the USB stack:
//! the samples are dated about 4.7 ms late (same test, almost constant,
//! 4.5 us deviation). This delay is documented, not corrected: it depends
//! on the gateway, its kernel and its USB load.
//!
//! The anchors are in monotonic time (CLOCK_MONOTONIC): a step of the wall
//! clock of the gateway (NTP or PTP) does not touch the fits, the dates of
//! the samples follow it at once (`WallClock`). The adjustments of the rate
//! of the clock apply to both.

use std::collections::VecDeque;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Nominal sample period of the PPK2, in seconds
pub const SAMPLE_PERIOD_S: f64 = 10e-6;

/// Pulse anchors fitted: one per second
const MAX_PULSES: usize = 120;
/// Arrival anchors fitted: about 25 reads per second
const MAX_ARRIVALS: usize = 3000;
/// The pulse fit is used while its last anchor is younger than this, in
/// samples (5 s)
const PULSE_VALID_SAMPLES: f64 = 500_000.0;
/// Fitted periods further from the nominal one than this are not used: the
/// PPK2 clock is right within a few ppm
const MAX_PERIOD_ERROR: f64 = 200e-6;
/// Pulses further apart than this are not compared, in seconds
const MAX_PULSE_GAP_S: f64 = 10.0;

/// Changes of the offset between the wall clock and the monotonic one below
/// this are the reading error, not steps, in seconds
const MIN_STEP_S: f64 = 200e-6;

/// Wall clock of the gateway from the monotonic one
pub struct WallClock {
    start: Instant,
    /// Wall time at monotonic time 0
    offset: f64,
}

impl WallClock {
    pub fn new() -> Self {
        let start = Instant::now();
        WallClock {
            start,
            offset: Self::measure(start),
        }
    }

    /// Offset read between two readings of the monotonic clock, the
    /// closest ones of a few tries
    fn measure(start: Instant) -> f64 {
        let mut best = (f64::INFINITY, 0.0);
        for _ in 0..5 {
            let before = start.elapsed().as_secs_f64();
            let wall = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs_f64();
            let after = start.elapsed().as_secs_f64();
            if after - before < best.0 {
                best = (after - before, wall - (before + after) / 2.0);
            }
        }
        best.1
    }

    /// Seconds of the monotonic clock
    pub fn now(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }

    /// `t` in seconds of the monotonic clock
    pub fn at(&self, t: Instant) -> f64 {
        t.saturating_duration_since(self.start).as_secs_f64()
    }

    pub fn wall(&self, time: f64) -> f64 {
        time + self.offset
    }

    /// The step of the wall clock since the last call, if any
    pub fn step(&mut self) -> Option<f64> {
        self.moved(Self::measure(self.start))
    }

    fn moved(&mut self, offset: f64) -> Option<f64> {
        let step = offset - self.offset;
        if step.abs() < MIN_STEP_S {
            return None;
        }
        self.offset = offset;
        Some(step)
    }

    #[cfg(test)]
    pub fn shift(&mut self, step: f64) {
        self.offset += step;
    }

    /// Monotonic time of the whole second the closest to `time`
    pub fn nearest_second(&self, time: f64) -> f64 {
        self.wall(time).round() - self.offset
    }
}

impl Default for WallClock {
    fn default() -> Self {
        Self::new()
    }
}

/// Least squares line y = a + b x
pub fn fit(points: &VecDeque<(f64, f64)>) -> Option<(f64, f64)> {
    if points.len() < 2 {
        return None;
    }
    let n = points.len() as f64;
    // centered on the first point: indexes and times are large numbers
    let (x0, y0) = points[0];
    let mx = points.iter().map(|p| p.0 - x0).sum::<f64>() / n;
    let my = points.iter().map(|p| p.1 - y0).sum::<f64>() / n;
    let sxx = points.iter().map(|p| (p.0 - x0 - mx).powi(2)).sum::<f64>();
    let sxy = points
        .iter()
        .map(|p| (p.0 - x0 - mx) * (p.1 - y0 - my))
        .sum::<f64>();
    if sxx == 0.0 {
        return None;
    }
    let b = sxy / sxx;
    Some((y0 + my - b * (x0 + mx), b))
}

#[derive(Default)]
pub struct SampleClock {
    arrivals: VecDeque<(f64, f64)>,
    pulses: VecDeque<(f64, f64)>,
    arrival_fit: Option<(f64, f64)>,
    pulse_fit: Option<(f64, f64)>,
    last_arrival: Option<(f64, f64)>,
}

impl SampleClock {
    pub fn new() -> Self {
        Self::default()
    }

    /// A read ending with sample `index` (excluded) arrived at `time`
    pub fn add_arrival(&mut self, index: u64, time: f64) {
        let point = (index as f64, time);
        self.last_arrival = Some(point);
        self.arrivals.push_back(point);
        if self.arrivals.len() > MAX_ARRIVALS {
            self.arrivals.pop_front();
        }
        self.arrival_fit = fit(&self.arrivals);
    }

    /// Sample `index` is the first one with D7 high, set at `time`: the edge
    /// is between it and the sample before, half a period earlier on
    /// average
    pub fn add_pulse(&mut self, index: u64, time: f64) {
        self.pulses.push_back((index as f64 - 0.5, time));
        if self.pulses.len() > MAX_PULSES {
            self.pulses.pop_front();
        }
        self.pulse_fit = fit(&self.pulses);
    }

    /// Samples missing at the pulse dated `time` on sample `index`: the
    /// nominal count since the previous pulse minus the samples received;
    /// negative when samples were received twice. None without a previous
    /// pulse in the last MAX_PULSE_GAP_S seconds. The nominal period is
    /// right within a few ppm: a few samples over 10 s.
    pub fn missing_at_pulse(&self, index: u64, time: f64) -> Option<i64> {
        let &(i0, t0) = self.pulses.back()?;
        let dt = time - t0;
        if !(0.0..MAX_PULSE_GAP_S).contains(&dt) {
            return None;
        }
        Some((dt / SAMPLE_PERIOD_S).round() as i64 - (index as f64 - 0.5 - i0) as i64)
    }

    /// Forget the pulse anchors: the samples before them are not counted
    /// right
    pub fn reset_pulses(&mut self) {
        self.pulses.clear();
        self.pulse_fit = None;
    }

    /// Pulse anchors are used
    pub fn pulse_locked(&self, index: u64) -> bool {
        self.pulse_fit.is_some()
            && self
                .pulses
                .back()
                .is_some_and(|p| index as f64 - p.0 < PULSE_VALID_SAMPLES)
    }

    /// Time of sample `index`, None before the first read
    pub fn time(&self, index: u64) -> Option<f64> {
        let x = index as f64;
        if self.pulse_locked(index) {
            let (a, b) = self.pulse_fit?;
            return Some(a + b * x);
        }
        if let Some((a, b)) = self.arrival_fit
            && self.arrivals.len() >= 10
        {
            return Some(a + b * x);
        }
        let (n, t) = self.last_arrival?;
        Some(t - (n - x) * SAMPLE_PERIOD_S)
    }

    /// Time of sample `index` from the last read only: right within the
    /// USB latency even after samples were lost, unlike the fits (which
    /// date the samples after a loss too early until the next pulse)
    pub fn arrival_time(&self, index: u64) -> Option<f64> {
        let (n, t) = self.last_arrival?;
        Some(t - (n - index as f64) * SAMPLE_PERIOD_S)
    }

    /// Fitted sample period in seconds, from the pulses or the arrivals
    pub fn period(&self, index: u64) -> Option<f64> {
        if self.pulse_locked(index) {
            return self.pulse_fit.map(|f| f.1);
        }
        self.arrival_fit.map(|f| f.1)
    }

    /// Time between two measures of `samples` samples, in ns: from the
    /// slope of the fit, as the difference of two epoch times in f64 is
    /// only known within 240 ns. The nominal period while the fit is not
    /// settled (first reads).
    pub fn measure_period_ns(&self, index: u64, samples: u32) -> u64 {
        let period = self
            .period(index)
            .filter(|p| (p / SAMPLE_PERIOD_S - 1.0).abs() < MAX_PERIOD_ERROR)
            .unwrap_or(SAMPLE_PERIOD_S);
        (period * f64::from(samples) * 1e9).round() as u64
    }
}

/// Split a time in seconds into (s, us)
pub fn split_time(time: f64) -> (u64, u32) {
    let mut s = time.floor();
    let mut us = ((time - s) * 1e6).round();
    if us >= 1e6 {
        s += 1.0;
        us -= 1e6;
    }
    (s as u64, us as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_line() {
        let points: VecDeque<(f64, f64)> = (0..10)
            .map(|i| (1e6 + i as f64, 1.7e9 + 2.0 * i as f64))
            .collect();
        let (a, b) = fit(&points).unwrap();
        assert!((b - 2.0).abs() < 1e-9);
        assert!((a + b * 1e6 - 1.7e9).abs() < 1e-3);
    }

    #[test]
    fn measure_period_from_the_slope() {
        let mut clock = SampleClock::new();
        assert_eq!(clock.measure_period_ns(0, 10), 100_000);
        // 20 ppm slow: 2 ns on 100 us, not visible in epoch times
        let t0 = 1_797_929_943.0;
        for k in 0..=20u64 {
            clock.add_pulse(k * 100_000, t0 + (k * 100_000) as f64 * 10.0002e-6);
        }
        assert_eq!(clock.measure_period_ns(2_000_000, 10), 100_002);
        assert_eq!(clock.measure_period_ns(2_000_000, 1), 10_000);
        // a wild fit is not used
        let mut clock = SampleClock::new();
        clock.add_pulse(0, t0);
        clock.add_pulse(100_000, t0 + 1.1);
        assert_eq!(clock.measure_period_ns(100_000, 10), 100_000);
    }

    #[test]
    fn arrivals_then_pulses() {
        let mut clock = SampleClock::new();
        assert_eq!(clock.time(0), None);
        let t0 = 1_766_000_000.0;
        let period = 10.00001e-6;
        // reads of 4096 samples, 0.5 ms late each
        for i in 1..=100u64 {
            clock.add_arrival(i * 4096, t0 + (i * 4096) as f64 * period + 0.0005);
        }
        let t = clock.time(200_000).unwrap();
        assert!((t - (t0 + 200_000.0 * period + 0.0005)).abs() < 1e-5);
        assert!(!clock.pulse_locked(400_000));
        // pulses each second, exact
        for k in 1..=3u64 {
            let index = (k as f64 / period).round() as u64;
            clock.add_pulse(index, t0 + k as f64);
        }
        assert!(clock.pulse_locked(400_000));
        let t = clock.time(250_000).unwrap();
        assert!((t - (t0 + 250_000.0 * period)).abs() < 2e-5);
        assert!((clock.period(250_000).unwrap() - period).abs() < 1e-10);
        // pulses lost for more than 5 s: back to the arrivals
        assert!(!clock.pulse_locked(900_000));
    }

    #[test]
    fn missing_samples_at_pulses() {
        let mut clock = SampleClock::new();
        let t0 = 1_766_000_000.0;
        assert_eq!(clock.missing_at_pulse(100_000, t0), None);
        clock.add_pulse(100_000, t0);
        // one second later: 100000 samples expected
        assert_eq!(clock.missing_at_pulse(200_000, t0 + 1.0), Some(0));
        // 1100 samples lost, and pulse dating within 20 us
        assert_eq!(clock.missing_at_pulse(198_900, t0 + 1.000_02), Some(1102));
        // a segment received twice
        assert_eq!(clock.missing_at_pulse(200_512, t0 + 1.0), Some(-512));
        // pulses too far apart, or out of order
        assert_eq!(clock.missing_at_pulse(1_200_000, t0 + 11.0), None);
        assert_eq!(clock.missing_at_pulse(50_000, t0 - 0.5), None);
        clock.reset_pulses();
        assert_eq!(clock.missing_at_pulse(200_000, t0 + 1.0), None);
        assert!(!clock.pulse_locked(200_000));
        // 41000 samples lost before a read ending with sample 300000: the
        // pulse fit is 0.41 s early, the last read is not
        clock.add_pulse(100_000, t0);
        clock.add_pulse(200_000, t0 + 1.0);
        clock.add_arrival(300_000, t0 + 2.41 + 0.002);
        // half a sample: the edge is before the first sample that sees it
        assert!((clock.time(299_000).unwrap() - (t0 + 1.990_005)).abs() < 1e-6);
        assert!((clock.arrival_time(299_000).unwrap() - (t0 + 2.402)).abs() < 1e-6);
    }

    #[test]
    fn steps_of_the_wall_clock() {
        let mut wall = WallClock::new();
        assert_eq!(wall.step(), None);
        let offset = wall.offset;
        // 8 months, or a second back: the monotonic time has not moved
        assert_eq!(wall.moved(offset - 2.0), Some(-2.0));
        assert_eq!(wall.moved(offset - 2.0 + 20e-6), None);
        assert_eq!(wall.wall(10.0), offset - 2.0 + 10.0);
        wall.moved(1_800_000_000.25);
        assert!((wall.nearest_second(9.755) - 9.75).abs() < 1e-6);
        assert!((wall.nearest_second(9.745) - 9.75).abs() < 1e-6);
    }

    #[test]
    fn split() {
        assert_eq!(split_time(12.5), (12, 500_000));
        assert_eq!(split_time(12.9999999), (13, 0));
    }
}
