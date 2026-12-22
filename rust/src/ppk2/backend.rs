// SPDX-FileCopyrightText: 2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! PPK2 backend: the gateway protocol of control_node_serial (stdin
//! commands, answers and messages on stderr) on a PPK2. Consumption is
//! averaged on the gateway from the 100 kS/s current samples, events come
//! from the logic inputs D0 to D6, D7 receives the pulse of the gateway
//! that dates the samples. The measures go to the outputs of the IoT-LAB
//! backend (OML, JSONL, streaming), same formats.

use std::collections::VecDeque;
use std::io::{self, BufRead};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gpiocdev::line::Value;

use super::clock::{SampleClock, split_time};
use super::command::{self, Command, ConsumptionConfig, EVENT_LINES, SAMPLE_PERIOD_US};
use super::{Calibration, Mode, Ppk2, Sample};
use crate::outputs::collector_protocol::{CURRENT, MINMAX, POWER, VOLTAGE};
use crate::outputs::json::stream_from_name;
use crate::outputs::{Outputs, SampledMeasure};
use crate::print_error;

const D7: u8 = 1 << 7;
/// Pulses kept to date the D7 edges, in s
const PULSE_KEEP_S: f64 = 5.0;
/// Largest distance between a D7 edge and its pulse, in s
const PULSE_MATCH_S: f64 = 0.3;
/// Differences between the samples counted and the pulse times below this
/// are the dating error, not losses
const LOSS_THRESHOLD: i64 = 10;
/// The pulses are 1 s apart and 100 ms high: a D7 rise closer than this
/// to the last pulse rise is noise on the line (seen at the falling edge
/// on custom-2), not a pulse, in samples (0.5 s)
const PULSE_HOLDOFF_SAMPLES: u64 = 50_000;
/// The pulses are 100 ms high: D7 high for less than this is noise, not
/// a pulse (seen on custom-2 at about 5 rises a second), in samples (20 ms)
const PULSE_MIN_HIGH_SAMPLES: u64 = 2_000;
/// The PPK2 counter wraps at 64: it misses losses of whole multiples of
/// 64 samples only, the others are counted already
const COUNTER_WRAP: i64 = 64;

/// What a pulse says about the samples counted since the previous one
#[derive(Debug, PartialEq)]
enum PulseCheck {
    /// Agrees with the count, within the dating error
    Ok,
    /// Samples lost in whole multiples of 64, missed by the counter
    Missing(u64),
    /// Samples received twice
    Repeated(u64),
    /// A difference the counter would have seen: the pulse is not the one
    /// expected (a glitch, a pulse late on the gateway), the dating
    /// restarts from it without moving the samples
    Mismatch,
}

fn check_pulse(missing: i64) -> PulseCheck {
    if missing.abs() <= LOSS_THRESHOLD {
        return PulseCheck::Ok;
    }
    if missing < 0 {
        return PulseCheck::Repeated(missing.unsigned_abs());
    }
    let rest = missing % COUNTER_WRAP;
    if rest.min(COUNTER_WRAP - rest) > LOSS_THRESHOLD {
        return PulseCheck::Mismatch;
    }
    PulseCheck::Missing(missing as u64)
}

/// Rising edges of D7 taken as pulses: those followed by
/// PULSE_MIN_HIGH_SAMPLES high at least, the first one, then those at
/// least PULSE_HOLDOFF_SAMPLES after the last one taken
#[derive(Default)]
struct RiseFilter {
    last: Option<u64>,
    /// Last rise, while D7 is high
    high_since: Option<u64>,
    ignored: u64,
}

impl RiseFilter {
    /// D7 changed to `high` at sample `index`: the rise of a pulse once
    /// D7 has been high long enough (dated by its rising edge)
    fn edge(&mut self, index: u64, high: bool) -> Option<u64> {
        if high {
            if self.high_since.replace(index).is_some() {
                self.ignored += 1;
            }
            return None;
        }
        let start = self.high_since.take()?;
        if index - start < PULSE_MIN_HIGH_SAMPLES {
            self.ignored += 1;
            return None;
        }
        self.accept(start).then_some(start)
    }

    fn accept(&mut self, index: u64) -> bool {
        if self
            .last
            .is_some_and(|last| index.saturating_sub(last) < PULSE_HOLDOFF_SAMPLES)
        {
            self.ignored += 1;
            return false;
        }
        self.last = Some(index);
        true
    }
}
const LOSS_REPORT_PERIOD: Duration = Duration::from_secs(10);
/// Measuring, the PPK2 sends all the time: no data this long means the
/// device is gone (a USB disconnect only shows as empty reads)
const NO_DATA_TIMEOUT: Duration = Duration::from_secs(2);

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

pub const USAGE: &str = "usage: ppk2_control_node_serial -t <tty> [-c <oml config>] \
[-j <stream>=<path>]... [-s <host:port> [-p <stream period ms>]] [-d] [--mv <source mV>] \
[--pulse-line <line> [--chip <gpiochip>]] [-m <host:port> [-n <name>]]";

#[derive(Debug, PartialEq)]
pub struct Args {
    pub tty: String,
    pub oml_config: Option<String>,
    pub json_paths: [Option<String>; 4],
    pub socket: Option<String>,
    pub stream_period_ms: u32,
    pub debug: bool,
    pub mv: u16,
    pub pulse_line: Option<u32>,
    pub chip: String,
    pub collector: Option<String>,
    pub node: Option<String>,
}

pub fn parse_args(argv: Vec<String>) -> Result<Args, String> {
    let mut args = Args {
        tty: String::new(),
        oml_config: None,
        json_paths: Default::default(),
        socket: None,
        stream_period_ms: 0,
        debug: false,
        mv: 3000,
        pulse_line: None,
        chip: "/dev/gpiochip0".into(),
        collector: None,
        node: None,
    };
    let mut it = argv.into_iter();
    while let Some(arg) = it.next() {
        let mut value = || it.next().ok_or_else(|| format!("{arg}: value missing"));
        match arg.as_str() {
            "-t" => args.tty = value()?,
            "-c" => args.oml_config = Some(value()?),
            "-j" => {
                let v = value()?;
                let (stream, path) = v
                    .split_once('=')
                    .filter(|(_, p)| !p.is_empty())
                    .ok_or_else(|| format!("-j {v}: expected stream=path"))?;
                let i =
                    stream_from_name(stream).ok_or_else(|| format!("-j {v}: unknown stream"))?;
                args.json_paths[i] = Some(path.into());
            }
            "-s" => args.socket = Some(value()?),
            "-p" => {
                let v = value()?;
                args.stream_period_ms = v
                    .parse()
                    .ok()
                    .filter(|p| (1..=3_600_000).contains(p))
                    .ok_or_else(|| format!("-p: invalid period '{v}'"))?
            }
            "-d" => args.debug = true,
            "--mv" => args.mv = value()?.parse().map_err(|e| format!("--mv: {e}"))?,
            "--pulse-line" => {
                args.pulse_line = Some(value()?.parse().map_err(|e| format!("--pulse-line: {e}"))?)
            }
            "--chip" => args.chip = value()?,
            "-m" | "--collector" => args.collector = Some(value()?),
            "-n" | "--node" => args.node = Some(value()?),
            _ => return Err(format!("unknown argument {arg}\n{USAGE}")),
        }
    }
    if args.tty.is_empty() {
        return Err(USAGE.into());
    }
    Ok(args)
}

fn now_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

fn error(msg: &str) {
    print_error(&format!("{msg}\n"));
}

/// Set the pulse line at each second of the gateway clock, 100 ms high;
/// the wall time of each rising edge goes to `pulses`
fn pulse_thread(chip: String, line: u32, pulses: Arc<Mutex<VecDeque<f64>>>) {
    let req = match gpiocdev::Request::builder()
        .on_chip(&chip)
        .with_consumer("control_node_serial")
        .with_line(line)
        .as_output(Value::Inactive)
        .request()
    {
        Ok(req) => req,
        Err(e) => {
            error(&format!("pulse line {chip} {line}: {e}"));
            return;
        }
    };
    while !STOP.load(Ordering::Relaxed) {
        let now = now_s();
        thread::sleep(Duration::from_secs_f64(now.floor() + 1.0 - now));
        let before = now_s();
        let _ = req.set_lone_value(Value::Active);
        let after = now_s();
        {
            let mut queue = pulses.lock().unwrap();
            queue.push_back((before + after) / 2.0);
            while queue.front().is_some_and(|t| *t < after - PULSE_KEEP_S) {
                queue.pop_front();
            }
        }
        thread::sleep(Duration::from_millis(100));
        let _ = req.set_lone_value(Value::Inactive);
    }
}

/// Commands read on stdin, parsed; the end of stdin stops the process
fn stdin_thread() -> Receiver<(String, Result<Command, String>)> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if line.trim().is_empty() {
                continue;
            }
            let name = line.split_whitespace().next().unwrap_or("").to_string();
            if tx.send((name, command::parse(&line))).is_err() {
                break;
            }
        }
        STOP.store(true, Ordering::Relaxed);
    });
    rx
}

/// Averaging of the current into measures
struct Averager {
    config: ConsumptionConfig,
    first: u64,
    count: u32,
    sum: f64,
    min: f64,
    max: f64,
}

struct Measuring {
    ppk: Ppk2,
    cal: Calibration,
    mv: u16,
    outputs: Outputs,
    clock: SampleClock,
    pulses: Option<Arc<Mutex<VecDeque<f64>>>>,
    averager: Option<Averager>,
    gpio_mask: u8,
    index: u64,
    prev_counter: Option<u8>,
    prev_logic: Option<u8>,
    lost: u64,
    /// Samples missing and repeated seen at the pulses, not reported yet
    unreported_missing: u64,
    unreported_repeated: u64,
    /// Pulses that disagreed with the count, not reported yet
    unreported_mismatches: u64,
    rises: RiseFilter,
}

fn sec_usec(time: f64) -> (u32, u32) {
    let (s, us) = split_time(time);
    (s as u32, us)
}

impl Measuring {
    fn apply(&mut self, cmd: Command) -> io::Result<()> {
        match cmd {
            Command::Power(on) => self.ppk.set_dut_power(on)?,
            Command::Consumption(config) => {
                self.averager = config.map(|config| Averager {
                    config,
                    first: 0,
                    count: 0,
                    sum: 0.0,
                    min: f64::INFINITY,
                    max: f64::NEG_INFINITY,
                });
            }
            Command::Gpio(mask) => self.gpio_mask = mask,
            Command::Nop => {}
        }
        Ok(())
    }

    /// Apply the commands received, answer each one
    fn apply_commands(&mut self, commands: &Receiver<(String, Result<Command, String>)>) {
        while let Ok((name, cmd)) = commands.try_recv() {
            match cmd.map(|cmd| self.apply(cmd)) {
                Ok(Ok(())) => answer(&name, true),
                Ok(Err(e)) => {
                    error(&format!("{name}: {e}"));
                    answer(&name, false);
                }
                Err(_) => answer(&name, false),
            }
        }
    }

    fn time(&self, index: u64) -> f64 {
        self.clock.time(index).unwrap_or_else(now_s)
    }

    fn sample(&mut self, sample: Sample) {
        if let Some(prev) = self.prev_counter {
            let delta = u64::from(sample.counter.wrapping_sub(prev) & 0x3f);
            if delta != 1 {
                // samples lost: keep the index of the next ones right
                let missing = (delta + 63) % 64;
                self.lost += missing;
                self.index += missing;
            }
        }
        self.prev_counter = Some(sample.counter);
        let index = self.index;
        self.index += 1;

        if let Some(prev) = self.prev_logic {
            let changed = prev ^ sample.logic;
            if changed & D7 != 0
                && let Some(rise) = self.rises.edge(index, sample.logic & D7 != 0)
            {
                self.d7_rise(rise);
            }
            let events = changed & self.gpio_mask;
            if events != 0 {
                let (sec, usec) = sec_usec(self.time(index));
                for line in 0..EVENT_LINES {
                    if events & (1 << line) != 0 {
                        let value = u32::from(sample.logic >> line & 1);
                        self.outputs.event(sec, usec, value, &format!("gpio{line}"));
                    }
                }
            }
        }
        self.prev_logic = Some(sample.logic);

        let Some(avg) = &mut self.averager else {
            return;
        };
        if avg.count == 0 {
            avg.first = index;
        }
        let current = self.cal.current(&sample, self.mv);
        avg.sum += current;
        avg.min = avg.min.min(current);
        avg.max = avg.max.max(current);
        avg.count += 1;
        if avg.count < avg.config.samples {
            return;
        }
        let mean = avg.sum / f64::from(avg.count);
        let (min, max) = (avg.min, avg.max);
        let (first, config) = (avg.first, avg.config.clone());
        avg.count = 0;
        avg.sum = 0.0;
        avg.min = f64::INFINITY;
        avg.max = f64::NEG_INFINITY;
        let samples = u64::from(config.samples);
        // period of the measures on the clock of the PPK2 as dated; the
        // nominal one before the first anchor
        let period_s = match (self.clock.time(first), self.clock.time(first + samples)) {
            (Some(a), Some(b)) => b - a,
            _ => samples as f64 * f64::from(SAMPLE_PERIOD_US) * 1e-6,
        };
        let fields = [
            (config.power, POWER),
            (config.voltage, VOLTAGE),
            (config.current, CURRENT),
            (config.minmax && config.samples > 1, MINMAX),
        ]
        .into_iter()
        .filter(|(on, _)| *on)
        .fold(0, |m, (_, bit)| m | bit);
        let (sec, usec) = sec_usec(self.time(first));
        self.outputs.sampled(&SampledMeasure {
            sec,
            usec,
            period_ns: (period_s * 1e9).round().max(0.0) as u64,
            fields,
            voltage: (f64::from(self.mv) / 1000.0) as f32,
            current: mean as f32,
            min: min as f32,
            max: max as f32,
        });
    }

    /// Losses of the USB stream seen since the last report
    fn report_losses(&mut self) {
        if self.unreported_missing != 0 || self.unreported_repeated != 0 {
            error(&format!(
                "USB stream: {} samples missing, {} samples repeated (seen on the D7 pulses)",
                self.unreported_missing, self.unreported_repeated
            ));
            self.unreported_missing = 0;
            self.unreported_repeated = 0;
        }
        if self.unreported_mismatches != 0 || self.rises.ignored != 0 {
            // dating only, no sample lost; the gateway knows the error
            // lines only (any other line is a command answer for it)
            error(&format!(
                "D7 pulse line: {} extra rising edges ignored, {} pulses not \
                 matching the sample count (no sample lost)",
                self.rises.ignored, self.unreported_mismatches
            ));
            self.rises.ignored = 0;
            self.unreported_mismatches = 0;
        }
    }

    /// Date sample `index` with the pulse closest to its time estimated
    /// from the last read: the fitted time is early by the samples lost
    /// since the last pulse, and could pick no pulse or the previous one
    fn d7_rise(&mut self, index: u64) {
        let Some(pulses) = &self.pulses else { return };
        let estimate = self
            .clock
            .arrival_time(index)
            .unwrap_or_else(|| self.time(index));
        let found = pulses
            .lock()
            .unwrap()
            .iter()
            .copied()
            .min_by(|a, b| (a - estimate).abs().total_cmp(&(b - estimate).abs()));
        let Some(time) = found.filter(|t| (t - estimate).abs() < PULSE_MATCH_S) else {
            return;
        };
        // The PPK2 counter misses losses of whole multiples of 64 samples:
        // the count between pulses gives them. Missing samples move the
        // next ones forward; repeated ones can't be told from the others,
        // the dating restarts from this pulse.
        let Some(missing) = self.clock.missing_at_pulse(index, time) else {
            self.clock.add_pulse(index, time);
            return;
        };
        match check_pulse(missing) {
            PulseCheck::Ok => self.clock.add_pulse(index, time),
            PulseCheck::Missing(missing) => {
                self.lost += missing;
                self.unreported_missing += missing;
                self.index += missing;
                self.clock.add_pulse(index + missing, time);
            }
            PulseCheck::Repeated(repeated) => {
                self.unreported_repeated += repeated;
                self.clock.reset_pulses();
                self.clock.add_pulse(index, time);
            }
            PulseCheck::Mismatch => {
                self.unreported_mismatches += 1;
                self.clock.reset_pulses();
                self.clock.add_pulse(index, time);
            }
        }
    }
}

fn answer(name: &str, ok: bool) {
    crate::print_msg(&format!("{name} {}\n", if ok { "ACK" } else { "NACK" }));
}

pub fn run(args: Args) -> Result<(), String> {
    let mut ppk = Ppk2::open(&args.tty).map_err(|e| format!("{}: {e}", args.tty))?;
    ppk.stop_and_drain().map_err(|e| e.to_string())?;
    let text = ppk.metadata_text().map_err(|e| e.to_string())?;
    let cal = Calibration::parse(&text)?;
    ppk.set_mode(Mode::Source).map_err(|e| e.to_string())?;
    ppk.set_source_mv(args.mv).map_err(|e| e.to_string())?;
    ppk.set_dut_power(false).map_err(|e| e.to_string())?;

    let outputs = Outputs::start(
        args.debug,
        args.oml_config.as_deref(),
        &args.json_paths,
        args.socket.as_deref(),
        args.stream_period_ms,
    )
    .map_err(|()| "Could not start the measures outputs".to_string())?;
    let mut outputs = outputs;
    if let Some(addr) = &args.collector {
        let node = args.node.clone().unwrap_or_else(crate::hostname);
        outputs.add_collector(addr, &node, args.stream_period_ms);
    }
    let pulses = args.pulse_line.map(|line| {
        let pulses = Arc::new(Mutex::new(VecDeque::new()));
        let (chip, queue) = (args.chip.clone(), pulses.clone());
        thread::spawn(move || pulse_thread(chip, line, queue));
        pulses
    });
    let commands = stdin_thread();

    let mut m = Measuring {
        ppk,
        cal,
        mv: args.mv,
        outputs,
        clock: SampleClock::new(),
        pulses,
        averager: None,
        gpio_mask: 0,
        index: 0,
        prev_counter: None,
        prev_logic: None,
        lost: 0,
        unreported_missing: 0,
        unreported_repeated: 0,
        unreported_mismatches: 0,
        rises: RiseFilter::default(),
    };
    m.ppk.start_measuring().map_err(|e| e.to_string())?;
    crate::print_msg("cn_serial_ready\n");

    let mut buf = vec![0u8; 65536];
    let mut pending: Vec<u8> = Vec::new();
    let mut last_data = Instant::now();
    let mut last_loss_report = Instant::now();
    let mut result = Ok(());
    while !STOP.load(Ordering::Relaxed) {
        m.apply_commands(&commands);
        let n = match m.ppk.read(&mut buf) {
            Ok(n) => n,
            Err(e) => {
                result = Err(format!("Error serial read: {e}"));
                break;
            }
        };
        if n == 0 {
            if last_data.elapsed() >= NO_DATA_TIMEOUT {
                result = Err(format!(
                    "PPK2 sent nothing for {} s, device disconnected?",
                    NO_DATA_TIMEOUT.as_secs()
                ));
                break;
            }
            continue;
        }
        last_data = Instant::now();
        let arrival = now_s();
        pending.extend_from_slice(&buf[..n]);
        let whole = pending.len() / 4 * 4;
        m.clock.add_arrival(m.index + (whole / 4) as u64, arrival);
        for chunk in pending[..whole].as_chunks::<4>().0 {
            m.sample(Sample::decode(u32::from_le_bytes(*chunk)));
        }
        pending.drain(..whole);
        m.outputs.tick();
        if last_loss_report.elapsed() >= LOSS_REPORT_PERIOD {
            m.report_losses();
            last_loss_report = Instant::now();
        }
    }
    // the commands sent just before the end of stdin
    m.apply_commands(&commands);
    m.report_losses();
    m.outputs.stop();
    let _ = m.ppk.stop_and_drain();
    if m.lost > 0 {
        error(&format!("samples lost {}", m.lost));
    }
    result
}

/// Main of the PPK2 binary: exit code 2 on wrong arguments, 1 on errors
pub fn main(argv: Vec<String>) -> i32 {
    // SAFETY: the handler only stores to an atomic
    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
    }
    let args = match parse_args(argv) {
        Ok(args) => args,
        Err(e) => {
            error(&e);
            return 2;
        }
    };
    match run(args) {
        Ok(()) => 0,
        Err(e) => {
            error(&e);
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(args: &[&str]) -> Result<Args, String> {
        parse_args(args.iter().map(|s| s.to_string()).collect())
    }

    #[test]
    fn arguments() {
        let a = p(&[
            "-t",
            "/dev/x",
            "--mv",
            "1800",
            "--pulse-line",
            "17",
            "-j",
            "event=e.jsonl",
            "-j",
            "consumption=c.jsonl",
            "-s",
            "127.0.0.1:24224",
            "-p",
            "1000",
            "-d",
            "-c",
            "oml.xml",
        ])
        .unwrap();
        assert_eq!(a.tty, "/dev/x");
        assert_eq!(a.mv, 1800);
        assert_eq!(a.pulse_line, Some(17));
        assert_eq!(a.json_paths[0].as_deref(), Some("c.jsonl"));
        assert_eq!(a.json_paths[2].as_deref(), Some("e.jsonl"));
        assert_eq!(a.socket.as_deref(), Some("127.0.0.1:24224"));
        assert_eq!(a.stream_period_ms, 1000);
        assert!(a.debug);
        assert_eq!(a.oml_config.as_deref(), Some("oml.xml"));
        // the options of control_node_serial_interface, the long ones kept
        let a = p(&["-t", "/dev/x", "-m", "site:30150", "-n", "custom_2"]).unwrap();
        assert_eq!(a.collector.as_deref(), Some("site:30150"));
        assert_eq!(a.node.as_deref(), Some("custom_2"));
        let a = p(&["-t", "/dev/x", "--collector", "site:30150", "--node", "c"]).unwrap();
        assert_eq!(a.collector.as_deref(), Some("site:30150"));
        for bad in [
            &["-j", "x.jsonl"][..],
            &["-t", "/dev/x", "-j", "other=x"],
            &["-t", "/dev/x", "-p", "0"],
            &["-t", "/dev/x", "--mv"],
            &["-t", "/dev/x", "-x"],
            &[],
        ] {
            assert!(p(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn pulse_checks() {
        assert_eq!(check_pulse(0), PulseCheck::Ok);
        assert_eq!(check_pulse(-10), PulseCheck::Ok);
        assert_eq!(check_pulse(64 * 3 + 2), PulseCheck::Missing(194));
        assert_eq!(check_pulse(64 * 3 - 4), PulseCheck::Missing(188));
        assert_eq!(check_pulse(-200), PulseCheck::Repeated(200));
        // the 100 ms of a pulse seen at its falling edge (custom-2,
        // 2026-12-19): no multiple of 64, not a loss the counter missed
        assert_eq!(check_pulse(10_000), PulseCheck::Mismatch);
        assert_eq!(check_pulse(64 * 3 + 32), PulseCheck::Mismatch);
    }

    #[test]
    fn rise_filter() {
        let mut f = RiseFilter::default();
        assert!(f.accept(1_000));
        // the falling edge glitch, 100 ms after the rise
        assert!(!f.accept(11_000));
        assert!(f.accept(101_000));
        assert!(!f.accept(101_001));
        assert!(f.accept(201_000));
        assert_eq!(f.ignored, 2);
    }

    #[test]
    fn short_highs_ignored() {
        let mut f = RiseFilter::default();
        // a glitch of 3 samples, then the pulse: 100 ms high
        assert_eq!(f.edge(500, true), None);
        assert_eq!(f.edge(503, false), None);
        assert_eq!(f.edge(1_000, true), None);
        assert_eq!(f.edge(11_000, false), Some(1_000));
        // ringing at the falling edge, then the next pulse
        assert_eq!(f.edge(11_004, true), None);
        assert_eq!(f.edge(11_006, false), None);
        assert_eq!(f.edge(101_000, true), None);
        assert_eq!(f.edge(111_000, false), Some(101_000));
        assert_eq!(f.ignored, 2);
    }

    #[test]
    fn time_split() {
        assert_eq!(sec_usec(1797633824.9999996), (1797633825, 0));
        assert_eq!(sec_usec(1797633824.25), (1797633824, 250000));
    }
}
