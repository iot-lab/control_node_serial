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
//! The anchors are in the time of the crystal of the gateway
//! (CLOCK_MONOTONIC_RAW): NTP and PTP neither step nor slew it, unlike the
//! wall clock and CLOCK_MONOTONIC, which chrony may run 10 % off to catch up
//! some seconds. The fits and the count of the samples only depend on the
//! two crystals; the dates are then converted to the wall clock, as it is
//! at that time (`WallClock`).

use std::collections::VecDeque;
use std::time::{SystemTime, UNIX_EPOCH};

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
/// Reads over this time at least give a period good enough to count the
/// samples between two pulses, in seconds: their delays vary by up to some ms
const MIN_ARRIVALS_S: f64 = 10.0;

/// Readings of the wall clock its line is fitted over: about 0.5 s
const WALL_READINGS: usize = 16;
/// A reading further than this from the line starts an other one: the wall
/// clock runs at an other rate, in seconds
const WALL_DEVIATION_S: f64 = 20e-6;
/// The wall clock is slewed by 10 % at most: what moves it more is a step
const MAX_SLEW: f64 = 0.11;
/// Steps told to the user, in seconds
const REPORTED_STEP_S: f64 = 1e-3;
/// A reading that took long (the process was preempted) is not used, for
/// this time at most, in seconds
const MAX_READING_AGE_S: f64 = 1.0;

/// Time of the crystal of the gateway, in seconds
pub fn raw_s() -> f64 {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: valid pointer to a timespec on the stack
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC_RAW, &mut t) };
    t.tv_sec as f64 + t.tv_nsec as f64 * 1e-9
}

/// Wall clock of the gateway as a function of the raw one: a line fitted over
/// the last readings of both, an other one from the last reading when the rate
/// changes or the clock steps. The samples taken before that reading, read
/// from the PPK2 some ms later, are dated with the line of their time.
pub struct WallClock {
    /// Whole seconds of the wall clock at the start: the dates in seconds
    /// since the epoch are known within 240 ns only in f64
    base: i64,
    /// (raw time, wall time - base - raw time)
    readings: VecDeque<(f64, f64)>,
    /// wall time - base - raw time = a + b * raw time
    line: (f64, f64),
    /// Raw time the line starts from, the one before it
    from: f64,
    previous: (f64, f64),
}

impl WallClock {
    pub fn new() -> Self {
        let base = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let (_, reading) = Self::read(base);
        WallClock {
            base,
            readings: VecDeque::from([reading]),
            line: (reading.1, 0.0),
            from: f64::NEG_INFINITY,
            previous: (reading.1, 0.0),
        }
    }

    /// Wall clock read between two readings of the raw one, the closest ones
    /// of a few tries: time between them, reading
    fn read(base: i64) -> (f64, (f64, f64)) {
        let mut best = (f64::INFINITY, (0.0, 0.0));
        for _ in 0..5 {
            let before = raw_s();
            let wall = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default();
            let after = raw_s();
            if after - before < best.0 {
                let raw = (before + after) / 2.0;
                let wall =
                    (wall.as_secs() as i64 - base) as f64 + f64::from(wall.subsec_nanos()) * 1e-9;
                best = (after - before, (raw, wall - raw));
            }
        }
        best
    }

    /// Read the clocks again, at each read of the PPK2; the step of the wall
    /// clock since the last time, if any
    pub fn update(&mut self) -> Option<f64> {
        let (took, reading) = Self::read(self.base);
        self.take(took, reading)
    }

    /// A reading of both clocks, `took` seconds between the ones of the raw
    /// clock
    fn take(&mut self, took: f64, reading: (f64, f64)) -> Option<f64> {
        let age = reading.0 - self.readings.back().map_or(0.0, |last| last.0);
        if took > WALL_DEVIATION_S && age < MAX_READING_AGE_S {
            return None;
        }
        self.add(reading)
    }

    fn add(&mut self, reading: (f64, f64)) -> Option<f64> {
        let mut step = None;
        if let Some(&last) = self.readings.back() {
            let moved = reading.1 - last.1;
            let stepped = moved.abs() > WALL_DEVIATION_S + MAX_SLEW * (reading.0 - last.0);
            let deviation = reading.1 - self.offset(reading.0);
            if stepped || deviation.abs() > WALL_DEVIATION_S {
                self.previous = self.line;
                self.from = last.0;
                self.readings.clear();
                if stepped {
                    step = Some(moved).filter(|m| m.abs() > REPORTED_STEP_S);
                } else {
                    self.readings.push_back(last);
                }
            }
        }
        self.readings.push_back(reading);
        if self.readings.len() > WALL_READINGS {
            self.readings.pop_front();
        }
        // one reading after a step: the rate has not changed
        let rate = self.line.1;
        self.line = fit(&self.readings).unwrap_or((reading.1 - rate * reading.0, rate));
        step
    }

    /// wall time - base - raw time at raw time `time`
    fn offset(&self, time: f64) -> f64 {
        let (a, b) = if time < self.from {
            self.previous
        } else {
            self.line
        };
        a + b * time
    }

    /// Seconds since `base` at raw time `time`
    fn wall(&self, time: f64) -> f64 {
        time + self.offset(time)
    }

    /// Seconds of the wall clock in a second of the raw one
    pub fn rate(&self) -> f64 {
        1.0 + self.line.1
    }

    /// Date (s, us) of raw time `time`
    pub fn date(&self, time: f64) -> (u32, u32) {
        let wall = self.wall(time);
        let mut s = wall.floor();
        let mut us = ((wall - s) * 1e6).round();
        if us >= 1e6 {
            s += 1.0;
            us -= 1e6;
        }
        ((self.base + s as i64) as u32, us as u32)
    }

    /// Raw time of the whole second of the wall clock the closest to `time`
    pub fn nearest_second(&self, time: f64) -> f64 {
        let wall = self.wall(time);
        time + (wall.round() - wall) / self.rate()
    }

    /// The wall clock moved by `step` seconds, running at `rate`
    #[cfg(test)]
    pub fn set(&mut self, step: f64, rate: f64, time: f64) {
        let offset = self.wall(time) - time + step;
        let at = |t: f64| (t, offset + (rate - 1.0) * (t - time));
        self.previous = self.line;
        self.from = time;
        self.readings = VecDeque::from([at(time), at(time + 1.0)]);
        self.line = fit(&self.readings).unwrap();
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

/// Sample period of a fit, None while it is not settled (the first reads)
fn settled(fit: Option<(f64, f64)>) -> Option<f64> {
    fit.map(|f| f.1)
        .filter(|p| (p / SAMPLE_PERIOD_S - 1.0).abs() < MAX_PERIOD_ERROR)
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
    /// count expected since the previous pulse minus the samples received;
    /// negative when samples were received twice. None without a previous
    /// pulse in the last MAX_PULSE_GAP_S seconds. The period of the samples
    /// is the fitted one: the crystals of the gateway and of the PPK2 may
    /// differ by some tens of ppm, tens of samples over 10 s. The nominal one
    /// at the first pulses: the first reads give one up to 200 ppm off.
    pub fn missing_at_pulse(&self, index: u64, time: f64) -> Option<i64> {
        let &(i0, t0) = self.pulses.back()?;
        let dt = time - t0;
        if !(0.0..MAX_PULSE_GAP_S).contains(&dt) {
            return None;
        }
        let arrivals_s = match (self.arrivals.front(), self.arrivals.back()) {
            (Some(first), Some(last)) => last.1 - first.1,
            _ => 0.0,
        };
        let period = settled(self.pulse_fit)
            .or(settled(self.arrival_fit).filter(|_| arrivals_s >= MIN_ARRIVALS_S))
            .unwrap_or(SAMPLE_PERIOD_S);
        let expected = (dt / period).round() as i64;
        Some(expected - (index as f64 - 0.5 - i0) as i64)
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

    /// Fitted sample period in seconds, from the pulses or the arrivals, the
    /// nominal one while the fits are not settled
    fn sample_period(&self, index: u64) -> f64 {
        self.pulse_fit
            .filter(|_| self.pulse_locked(index))
            .and_then(|f| settled(Some(f)))
            .or(settled(self.arrival_fit))
            .unwrap_or(SAMPLE_PERIOD_S)
    }

    /// Time between two measures of `samples` samples, in ns of a clock
    /// running at `rate`
    pub fn measure_period_ns(&self, index: u64, samples: u32, rate: f64) -> u64 {
        (self.sample_period(index) * f64::from(samples) * rate * 1e9).round() as u64
    }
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
        assert_eq!(clock.measure_period_ns(0, 10, 1.0), 100_000);
        // 20 ppm slow: 2 ns on 100 us, not visible in epoch times
        let t0 = 1_797_929_943.0;
        for k in 0..=20u64 {
            clock.add_pulse(k * 100_000, t0 + (k * 100_000) as f64 * 10.0002e-6);
        }
        assert_eq!(clock.measure_period_ns(2_000_000, 10, 1.0), 100_002);
        // the wall clock slewed
        assert_eq!(clock.measure_period_ns(2_000_000, 10, 0.95), 95_002);
        assert_eq!(clock.measure_period_ns(2_000_000, 1, 1.0), 10_000);
        // a wild fit is not used
        let mut clock = SampleClock::new();
        clock.add_pulse(0, t0);
        clock.add_pulse(100_000, t0 + 1.1);
        assert_eq!(clock.measure_period_ns(100_000, 10, 1.0), 100_000);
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
        assert!((clock.sample_period(250_000) - period).abs() < 1e-10);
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

    /// A wall clock from readings at 25 Hz, `offset` its difference with
    /// the raw one, with 1 us of reading noise
    fn follow(wall: &mut WallClock, from: f64, to: f64, offset: impl Fn(f64) -> f64) -> Vec<f64> {
        let mut steps = Vec::new();
        let n = ((to - from) / 0.04) as usize;
        for k in 0..n {
            let t = from + k as f64 * 0.04;
            let noise = [0.6e-6, -1e-6, 0.3e-6, 0.9e-6, -0.8e-6][k % 5];
            steps.extend(wall.add((t, offset(t) + noise)));
        }
        steps
    }

    #[test]
    fn wall_clock_followed() {
        let raw = 1_000_000.0;
        let mut wall = WallClock {
            base: 1_797_000_000,
            readings: VecDeque::from([(raw, 0.25)]),
            line: (0.25, 0.0),
            from: f64::NEG_INFINITY,
            previous: (0.25, 0.0),
        };
        let error = |wall: &WallClock, t: f64, offset: f64| (wall.wall(t) - t - offset).abs();
        // 20 ppm, the correction of the crystal by NTP
        let ntp = |t: f64| 0.25 + 20e-6 * (t - raw);
        assert!(follow(&mut wall, raw, raw + 10.0, ntp).is_empty());
        assert!(error(&wall, raw + 9.95, ntp(raw + 9.95)) < 1e-6);
        assert!((wall.rate() - 1.000_02).abs() < 5e-6);
        // slewed by 8 %: followed from the second reading, not a step
        let t1 = raw + 10.0;
        let slew = |t: f64| ntp(t1) - 0.08 * (t - t1);
        assert!(follow(&mut wall, t1, t1 + 5.0, slew).is_empty());
        assert!(error(&wall, t1 + 4.95, slew(t1 + 4.95)) < 2e-6);
        assert!((wall.rate() - 0.92).abs() < 1e-4);
        // stepped
        let t2 = t1 + 5.0;
        let back = |t: f64| slew(t2) + 3.0 + 20e-6 * (t - t2);
        let steps = follow(&mut wall, t2, t2 + 1.0, back);
        assert_eq!(steps.len(), 1);
        assert!((steps[0] - 3.0).abs() < 0.01);
        assert!(error(&wall, t2 + 0.95, back(t2 + 0.95)) < 2e-6);
    }

    #[test]
    fn samples_before_a_change_of_the_wall_clock() {
        let t = 1000.0;
        let clock = || WallClock {
            base: 0,
            readings: VecDeque::from([(t - 0.04, 5.0), (t, 5.0)]),
            line: (5.0, 0.0),
            from: f64::NEG_INFINITY,
            previous: (5.0, 0.0),
        };
        // 0.2 ms, seen by a reading 1 ms after the last one: a step, not a
        // rate of 20 %; the samples are read 5 ms late, some are older
        let mut wall = clock();
        assert_eq!(wall.add((t + 0.001, 5.0002)), None);
        assert!((wall.offset(t - 0.004) - 5.0).abs() < 1e-9);
        assert!((wall.offset(t + 0.001) - 5.0002).abs() < 1e-9);
        wall.add((t + 0.041, 5.0002));
        assert!((wall.offset(t + 0.03) - 5.0002).abs() < 1e-9);
        // slewed by 5 % from the last reading: no jump there
        let mut wall = clock();
        assert_eq!(wall.add((t + 0.04, 5.002)), None);
        assert!((wall.offset(t - 0.004) - 5.0).abs() < 1e-9);
        assert!((wall.offset(t) - 5.0).abs() < 1e-9);
        assert!((wall.offset(t + 0.02) - 5.001).abs() < 1e-9);
        // three seconds: told, the older samples keep their dates
        let mut wall = clock();
        assert!((wall.add((t + 0.04, 2.0)).unwrap() + 3.0).abs() < 1e-9);
        assert!((wall.offset(t - 0.004) - 5.0).abs() < 1e-9);
        assert!((wall.offset(t + 0.036) - 2.0).abs() < 1e-9);
    }

    #[test]
    fn dates() {
        let wall = WallClock {
            base: 1_797_633_824,
            readings: VecDeque::new(),
            line: (-99.75, 0.0),
            from: f64::NEG_INFINITY,
            previous: (-99.75, 0.0),
        };
        assert_eq!(wall.date(100.0), (1_797_633_824, 250_000));
        assert_eq!(wall.date(100.749_999_6), (1_797_633_825, 0));
        assert_eq!(wall.date(99.0), (1_797_633_823, 250_000));
        assert!((wall.nearest_second(100.745) - 100.75).abs() < 1e-9);
        assert!((wall.nearest_second(100.755) - 100.75).abs() < 1e-9);
        // the clocks of this machine
        let mut wall = WallClock::new();
        assert_eq!(wall.update(), None);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let (s, us) = wall.date(raw_s());
        let date = f64::from(s) + f64::from(us) * 1e-6;
        assert!((date - now.as_secs_f64()).abs() < 0.01);
    }

    #[test]
    fn first_pulses_counted_without_the_arrivals() {
        // reads of the first 1.6 s, their delay longer by 150 us a second:
        // the period they give is 15 samples a second off, none is missing
        let mut clock = SampleClock::new();
        for k in 1..=40u64 {
            let read = k as f64 * 0.04;
            clock.add_arrival(k * 4_000, read * 1.000_15 + 0.0047);
        }
        clock.add_pulse(50_000, 0.5);
        assert_eq!(clock.missing_at_pulse(150_000, 1.5), Some(0));
    }

    #[test]
    fn count_with_the_fitted_period() {
        // crystals 60 ppm apart: 60 samples over 10 s, none missing
        let mut clock = SampleClock::new();
        for k in 0..=5u64 {
            clock.add_pulse(k * 100_006, k as f64);
        }
        assert_eq!(clock.missing_at_pulse(5 * 100_006 + 900_054, 14.0), Some(0));
        // the pulses restarted: from the reads of the last 12 s
        clock.reset_pulses();
        for k in 1..=300u64 {
            clock.add_arrival(k * 4_000, k as f64 * 0.04 / 1.000_06 + 0.0047);
        }
        clock.add_pulse(1_000_000, 10.0);
        assert_eq!(clock.missing_at_pulse(1_900_054, 19.0), Some(0));
    }

    #[test]
    fn slow_readings_of_the_wall_clock_left_out() {
        let t = 1000.0;
        let mut wall = WallClock {
            base: 0,
            readings: VecDeque::from([(t - 0.04, 5.0), (t, 5.0)]),
            line: (5.0, 0.0),
            from: f64::NEG_INFINITY,
            previous: (5.0, 0.0),
        };
        // preempted between the clocks: not a step of 5 ms
        assert_eq!(wall.take(0.01, (t + 0.04, 5.005)), None);
        assert!((wall.offset(t + 0.04) - 5.0).abs() < 1e-9);
        // but better than none for more than a second
        assert!(wall.take(0.01, (t + 1.04, 5.2)).is_some());
        assert!((wall.offset(t + 1.04) - 5.2).abs() < 1e-9);
    }

    #[test]
    fn old_anchors_forgotten() {
        // the crystal of the PPK2 warms up: 20 ppm slower after 20 s
        let (cold, warm) = (10e-6, 10.0002e-6);
        let time = |n: u64| {
            let after = n.saturating_sub(2_000_000);
            (n - after) as f64 * cold + after as f64 * warm
        };
        let last = 15_000_000;
        let mut clock = SampleClock::new();
        for n in (100_000..=last).step_by(100_000) {
            clock.add_pulse(n, time(n));
        }
        assert!((clock.sample_period(last) - warm).abs() < 1e-12);
        clock.reset_pulses();
        for n in (4_000..=last).step_by(4_000) {
            clock.add_arrival(n, time(n) + 0.0047);
        }
        assert!((clock.sample_period(last) - warm).abs() < 1e-12);
    }
}
