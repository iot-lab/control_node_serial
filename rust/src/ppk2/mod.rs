// SPDX-FileCopyrightText: 2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! Nordic Power Profiler Kit II (PPK2) over its USB serial port.
//!
//! Command bytes, one 32 bit word per sample, calibration from the
//! metadata text of the device.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::time::{Duration, Instant};

pub mod backend;
pub mod clock;
pub mod command;

/// Command bytes of the PPK2
pub mod cmd {
    pub const AVERAGE_START: u8 = 0x06;
    pub const AVERAGE_STOP: u8 = 0x07;
    pub const DEVICE_RUNNING_SET: u8 = 0x0c;
    pub const REGULATOR_SET: u8 = 0x0d;
    pub const SET_POWER_MODE: u8 = 0x11;
    pub const GET_META_DATA: u8 = 0x19;
}

/// Power modes of SET_POWER_MODE
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Ampere = 1,
    Source = 2,
}

/// Source voltage range of the PPK2, in mV
pub const SOURCE_MV_MIN: u16 = 800;
pub const SOURCE_MV_MAX: u16 = 5000;

/// One sample word, decoded
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    /// ADC value, bits 0-13
    pub adc: u16,
    /// Measurement range, bits 14-16 (0 to 4)
    pub range: u8,
    /// Sample counter, bits 18-23
    pub counter: u8,
    /// Logic inputs D0 (bit 0) to D7 (bit 7), bits 24-31
    pub logic: u8,
}

impl Sample {
    pub fn decode(word: u32) -> Self {
        Self {
            adc: (word & 0x3fff) as u16,
            range: ((word >> 14) & 0x7) as u8,
            counter: ((word >> 18) & 0x3f) as u8,
            logic: (word >> 24) as u8,
        }
    }
}

/// Number of ranges of the current measurement
pub const RANGES: usize = 5;

/// Calibration values of each range, from the metadata of the device
#[derive(Clone, Debug, PartialEq)]
pub struct Calibration {
    pub r: [f64; RANGES],
    pub gs: [f64; RANGES],
    pub gi: [f64; RANGES],
    pub o: [f64; RANGES],
    pub s: [f64; RANGES],
    pub i: [f64; RANGES],
    pub ug: [f64; RANGES],
}

impl Calibration {
    /// Parse the metadata text: one `key: value` per line, keys such as
    /// `R0`, `GS2`, `UG4`, case ignored, ending with `END`
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut cal = Calibration {
            r: [f64::NAN; RANGES],
            gs: [f64::NAN; RANGES],
            gi: [f64::NAN; RANGES],
            o: [f64::NAN; RANGES],
            s: [f64::NAN; RANGES],
            i: [f64::NAN; RANGES],
            ug: [1.0; RANGES],
        };
        for line in text.lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            let key = key.trim().to_ascii_lowercase();
            let Ok(value) = value.trim().parse::<f64>() else {
                continue;
            };
            let split = key.find(|c: char| c.is_ascii_digit());
            let Some(split) = split else { continue };
            let (name, index) = key.split_at(split);
            let Ok(index) = index.parse::<usize>() else {
                continue;
            };
            if index >= RANGES {
                continue;
            }
            let table = match name {
                "r" => &mut cal.r,
                "gs" => &mut cal.gs,
                "gi" => &mut cal.gi,
                "o" => &mut cal.o,
                "s" => &mut cal.s,
                "i" => &mut cal.i,
                "ug" => &mut cal.ug,
                _ => continue,
            };
            table[index] = value;
        }
        for (name, table) in [
            ("r", &cal.r),
            ("gs", &cal.gs),
            ("gi", &cal.gi),
            ("o", &cal.o),
            ("s", &cal.s),
            ("i", &cal.i),
        ] {
            if let Some(index) = table.iter().position(|v| v.is_nan()) {
                return Err(format!("metadata: no value for {name}{index}"));
            }
        }
        Ok(cal)
    }

    /// Current in amperes of a sample, the device powered at `vdd_mv`
    pub fn current(&self, sample: &Sample, vdd_mv: u16) -> f64 {
        let r = usize::from(sample.range).min(RANGES - 1);
        let adc = f64::from(sample.adc) * 4.0;
        let x = (adc - self.o[r]) * (1.8 / 163_840.0) / self.r[r];
        self.ug[r]
            * (x * (self.gs[r] * x + self.gi[r])
                + self.s[r] * f64::from(vdd_mv) / 1000.0
                + self.i[r])
    }
}

/// Samples replaced after a change of range
const SMOOTHED_SAMPLES: u8 = 3;
/// Weights of a new sample in the moving averages: the one used after a
/// change to the ranges 0 to 3, the slower one after a change to the range 4
const FAST_WEIGHT: f64 = 0.18;
const SLOW_WEIGHT: f64 = 0.06;
/// First samples of the range 4, left out of the averages
const SKIPPED_SAMPLES: u8 = 2;
const HIGHEST_RANGE: u8 = 4;

/// Replaces the first samples after a change of the measuring range by a
/// moving average, as the Power Profiler application of Nordic does (same
/// number of samples and weights), for the same values.
///
/// These samples read too high, because of an induced inductance according
/// to the documentation of that application (cause not checked here). Going
/// up at 5 mA they read about 43, 20 and 11 mA for 5.7 mA; the PPK2 goes
/// down again under 6 mA, so between 5 and 6 mA it keeps changing. Measured
/// with the radio of a nRF52840 receiving all the time, 5.7 mA (2026-12-22):
/// 7.2 mA on average without the smoothing, 6.2 mA with it.
#[derive(Default)]
pub struct RangeSmoother {
    range: Option<u8>,
    /// Samples since the last change of range
    since: u8,
    fast: f64,
    slow: f64,
}

impl RangeSmoother {
    /// The current to use for a sample measured in `range`
    pub fn apply(&mut self, current: f64, range: u8) -> f64 {
        let Some(last) = self.range.replace(range) else {
            (self.fast, self.slow) = (current, current);
            self.since = SMOOTHED_SAMPLES;
            return current;
        };
        self.since = if range == last {
            self.since.saturating_add(1)
        } else {
            0
        };
        let highest = range == HIGHEST_RANGE;
        if !(highest && self.since < SKIPPED_SAMPLES) {
            self.fast += FAST_WEIGHT * (current - self.fast);
            self.slow += SLOW_WEIGHT * (current - self.slow);
        }
        match (self.since < SMOOTHED_SAMPLES, highest) {
            (false, _) => current,
            (true, false) => self.fast,
            (true, true) => self.slow,
        }
    }
}

/// The way to a PPK2: its serial port, or an other one in the bench tool
pub trait Port {
    fn send(&mut self, bytes: &[u8]) -> io::Result<()>;
    /// Read what arrived, 0 after 100 ms without data
    fn receive(&mut self, buf: &mut [u8]) -> io::Result<usize>;
}

impl Port for File {
    fn send(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.write_all(bytes)
    }

    fn receive(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read(buf)
    }
}

pub struct Ppk2 {
    port: Box<dyn Port>,
}

impl Ppk2 {
    pub fn new(port: impl Port + 'static) -> Self {
        Self {
            port: Box::new(port),
        }
    }

    /// Open the serial port in raw mode, reads returning after 100 ms
    /// without data
    pub fn open<P: AsRef<Path>>(path: P) -> io::Result<Self> {
        let port = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(path)?;
        let fd = port.as_raw_fd();
        // SAFETY: fd is an open descriptor owned by `port`, tio is plain data
        unsafe {
            let mut tio: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(fd, &mut tio) != 0 {
                return Err(io::Error::last_os_error());
            }
            libc::cfmakeraw(&mut tio);
            tio.c_cc[libc::VMIN] = 0;
            tio.c_cc[libc::VTIME] = 1;
            if libc::tcsetattr(fd, libc::TCSANOW, &tio) != 0 {
                return Err(io::Error::last_os_error());
            }
            libc::tcflush(fd, libc::TCIOFLUSH);
        }
        Ok(Self::new(port))
    }

    pub fn send(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.port.send(bytes)
    }

    /// Read what arrived, 0 after 100 ms without data
    pub fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.port.receive(buf)
    }

    /// Stop measuring and drop what is still on its way
    pub fn stop_and_drain(&mut self) -> io::Result<()> {
        self.send(&[cmd::AVERAGE_STOP])?;
        let mut buf = [0u8; 4096];
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.read(&mut buf)? > 0 && Instant::now() < deadline {}
        Ok(())
    }

    /// The metadata text, up to and including `END`
    pub fn metadata_text(&mut self) -> io::Result<String> {
        self.send(&[cmd::GET_META_DATA])?;
        let mut text = Vec::new();
        let mut buf = [0u8; 1024];
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let n = self.read(&mut buf)?;
            text.extend_from_slice(&buf[..n]);
            if text.windows(3).any(|w| w == b"END") {
                return Ok(String::from_utf8_lossy(&text).into_owned());
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "no END in the metadata: {:?}",
                String::from_utf8_lossy(&text)
            ),
        ))
    }

    pub fn set_mode(&mut self, mode: Mode) -> io::Result<()> {
        self.send(&[cmd::SET_POWER_MODE, mode as u8])
    }

    /// Source voltage, in mV, sent big endian
    pub fn set_source_mv(&mut self, mv: u16) -> io::Result<()> {
        if !(SOURCE_MV_MIN..=SOURCE_MV_MAX).contains(&mv) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("source {mv} mV out of {SOURCE_MV_MIN}..={SOURCE_MV_MAX}"),
            ));
        }
        let [high, low] = mv.to_be_bytes();
        self.send(&[cmd::REGULATOR_SET, high, low])
    }

    /// Power of the device under test, on the source output
    pub fn set_dut_power(&mut self, on: bool) -> io::Result<()> {
        self.send(&[cmd::DEVICE_RUNNING_SET, u8::from(on)])
    }

    pub fn start_measuring(&mut self) -> io::Result<()> {
        self.send(&[cmd::AVERAGE_START])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_fields() {
        let word = 0xa5u32 << 24 | 0x2a << 18 | 3 << 14 | 0x1234;
        assert_eq!(
            Sample::decode(word),
            Sample {
                adc: 0x1234,
                range: 3,
                counter: 0x2a,
                logic: 0xa5
            }
        );
        assert_eq!(Sample::decode(u32::MAX).range, 7);
    }

    fn metadata() -> String {
        let mut text = String::from("Calibrated: 0\n");
        for r in 0..RANGES {
            text += &format!("R{r}: 1000.0\nGS{r}: 0.0\nGI{r}: 1.0\nO{r}: 100.0\n");
            text += &format!("S{r}: 0.0\nI{r}: 0.0\nUG{r}: 1.0\n");
        }
        text + "END\n"
    }

    #[test]
    fn parse_metadata() {
        let cal = Calibration::parse(&metadata()).unwrap();
        assert_eq!(cal.r, [1000.0; RANGES]);
        assert_eq!(cal.o, [100.0; RANGES]);
        assert!(Calibration::parse("R0: 1\nEND").is_err());
        // other lines, unknown keys and ranges, values that are not numbers
        let others = "PPK2\nVDD: 3300\nIA: 56\nR5: 5\nZ1: 5\nR1a: 5\nGS3: none\n";
        assert_eq!(Calibration::parse(&(metadata() + others)).unwrap(), cal);
    }

    #[test]
    fn not_a_serial_port() {
        let error = |path: &str| Ppk2::open(path).err().unwrap().raw_os_error();
        assert_eq!(error("/dev/null"), Some(libc::ENOTTY));
        assert_eq!(error("/nonexistent/tty"), Some(libc::ENOENT));
    }

    /// Sends all the time, whatever it is told
    struct Endless;

    impl Port for Endless {
        fn send(&mut self, _: &[u8]) -> io::Result<()> {
            Ok(())
        }

        fn receive(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            Ok(buf.len())
        }
    }

    /// The gateway kills the program 5 s after it told it to end
    #[test]
    fn device_that_does_not_stop() {
        let start = Instant::now();
        Ppk2::new(Endless).stop_and_drain().unwrap();
        let took = start.elapsed().as_secs_f64();
        assert!((2.0..3.5).contains(&took), "{took} s");
    }

    #[test]
    fn current_linear_without_correction() {
        let cal = Calibration::parse(&metadata()).unwrap();
        let sample = Sample {
            adc: 1025,
            range: 0,
            counter: 0,
            logic: 0,
        };
        // (1025 * 4 - 100) * 1.8 / 163840 / 1000
        let expected = 4000.0 * 1.8 / 163_840.0 / 1000.0;
        assert!((cal.current(&sample, 3300) - expected).abs() < 1e-12);
    }

    #[test]
    fn range_changes_smoothed() {
        let mut f = RangeSmoother::default();
        // steady in a range: as they are
        assert_eq!(f.apply(4.0, 2), 4.0);
        assert_eq!(f.apply(5.0, 2), 5.0);
        // up: three samples replaced by the average
        let fast = |last: f64, x: f64| last + 0.18 * (x - last);
        let a = fast(4.0, 5.0);
        let b = fast(a, 42.7);
        assert_eq!(f.apply(42.7, 3), b);
        let c = fast(b, 20.3);
        assert_eq!(f.apply(20.3, 3), c);
        let d = fast(c, 11.3);
        assert_eq!(f.apply(11.3, 3), d);
        assert!(b < 12.0 && c < 14.0 && d < 14.0, "{b} {c} {d}");
        assert_eq!(f.apply(7.5, 3), 7.5);
        // down, the same
        assert_eq!(f.apply(0.7, 2), fast(fast(d, 7.5), 0.7));
    }

    #[test]
    fn highest_range_smoothed() {
        let mut f = RangeSmoother::default();
        for _ in 0..3 {
            f.apply(50.0, 3);
        }
        // the two first samples left out, the slower average then
        assert_eq!(f.apply(455.0, 4), 50.0);
        assert_eq!(f.apply(133.0, 4), 50.0);
        assert_eq!(f.apply(93.0, 4), 50.0 + 0.06 * 43.0);
        assert_eq!(f.apply(85.0, 4), 85.0);
    }
}
