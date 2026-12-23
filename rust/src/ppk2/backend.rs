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
use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use gpiocdev::line::Value;

use super::clock::{SampleClock, WallClock, raw_s};
use super::command::{self, Command, ConsumptionConfig, EVENT_LINES};
use super::{Calibration, Mode, Ppk2, RangeSmoother, Sample};
use crate::outputs::collector_protocol::{CURRENT, MINMAX, POWER, VOLTAGE};
use crate::outputs::json::stream_from_name;
use crate::outputs::{Outputs, SampledMeasure};
use crate::print_error;

const D7: u8 = 1 << 7;
/// Pulses kept to date the D7 edges, in s
const PULSE_KEEP_S: f64 = 5.0;
/// Largest distance between a D7 edge and its pulse, in s
const PULSE_MATCH_S: f64 = 0.3;
/// Time of a PPS edge from the last read, after its whole second, in s: the
/// reads are some ms late, never early. Out of it, the pulses are not aligned
/// with the clock of the gateway (PTP not locked): dates up to half a second
/// wrong if they were used
const PPS_LATE_S: std::ops::Range<f64> = -0.002..0.05;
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
/// D7 may go through a level shifter supplied by the DUT (open MCU
/// gateway): powered on during a pulse, its rise is seen late. The rises
/// this long after a power on are not taken, in samples (0.3 s, the pulses
/// last up to 143 ms there)
const POWER_ON_SAMPLES: u64 = 30_000;
/// Samples in a row out of their order: the words are read shifted
const MISALIGNED_SAMPLES: u32 = 32;
/// D7 without pulses this long is reported, the samples being dated by the
/// USB reads
const NO_PULSE_TIMEOUT: Duration = Duration::from_secs(10);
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

pub const USAGE: &str = "usage: control_node_serial_interface --backend ppk2 -t <tty> \
[-c <oml config>] [-j <stream>=<path>]... [-s <host:port> [-p <stream period ms>]] [-d] [--mv <source mV>] \
[--pulse-line <line> [--chip <gpiochip>] | --pps] [-m <host:port> [-n <name>] [-b <address>]]";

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
    /// D7 driven by a pulse per second aligned with the clock of the
    /// gateway (PTP), not by this program
    pub pps: bool,
    pub chip: String,
    pub collector: Option<String>,
    pub node: Option<String>,
    /// Address the collector connections come from
    pub source: Option<Ipv4Addr>,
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
        pps: false,
        chip: "/dev/gpiochip0".into(),
        collector: None,
        node: None,
        source: None,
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
            "--pps" => args.pps = true,
            "--chip" => args.chip = value()?,
            "-m" | "--collector" => args.collector = Some(value()?),
            "-n" | "--node" => args.node = Some(value()?),
            "-b" => args.source = Some(value()?.parse().map_err(|e| format!("-b: {e}"))?),
            _ => return Err(format!("unknown argument {arg}\n{USAGE}")),
        }
    }
    if args.tty.is_empty() {
        return Err(USAGE.into());
    }
    if args.pps && args.pulse_line.is_some() {
        return Err(format!("--pps: not with --pulse-line\n{USAGE}"));
    }
    Ok(args)
}

fn error(msg: &str) {
    print_error(&format!("{msg}\n"));
}

/// Drive the pulse line, until the end of the process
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
        pulse(&pulses, |value| {
            let _ = req.set_lone_value(value);
        });
    }
}

/// `set` the line at the next second of the gateway clock, 100 ms high; the
/// raw time of the rising edge goes to `pulses`
fn pulse(pulses: &Mutex<VecDeque<f64>>, mut set: impl FnMut(Value)) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    thread::sleep(Duration::from_secs(1) - Duration::from_nanos(now.subsec_nanos().into()));
    let before = raw_s();
    set(Value::Active);
    let after = raw_s();
    {
        let mut queue = pulses.lock().unwrap();
        queue.push_back((before + after) / 2.0);
        while queue.front().is_some_and(|t| *t < after - PULSE_KEEP_S) {
            queue.pop_front();
        }
    }
    thread::sleep(Duration::from_millis(100));
    set(Value::Inactive);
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

/// What drives D7, once a second
enum Pulses {
    /// This program: times of the edges
    Line(Arc<Mutex<VecDeque<f64>>>),
    /// A PPS aligned with the clock of the gateway: the whole seconds
    Pps,
}

struct Measuring {
    ppk: Ppk2,
    cal: Calibration,
    smoother: RangeSmoother,
    mv: u16,
    outputs: Outputs,
    clock: SampleClock,
    wall: WallClock,
    pulses: Option<Pulses>,
    /// Rises of D7 before this sample are not taken (DUT powered on)
    pulses_from: u64,
    /// The DUT is powered
    powered: bool,
    /// Last pulse taken, or last time none was expected
    last_pulse: Instant,
    pulses_missing: bool,
    /// Offset of the last PPS edge, when it was too large to use it
    pps_offset: Option<f64>,
    /// Samples in a row out of their order, index of the first one
    out_of_order: u32,
    in_order: u64,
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

impl Measuring {
    fn apply(&mut self, cmd: Command) -> io::Result<()> {
        match cmd {
            Command::Power(on) => {
                self.ppk.set_dut_power(on)?;
                if on && !self.powered {
                    self.powered_on();
                }
                self.powered = on;
            }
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

    /// The first pulse may be cut: seen late, when the level shifter of D7
    /// is supplied by the DUT
    fn powered_on(&mut self) {
        // the samples before it, still to be read, count too
        self.pulses_from = self.index + POWER_ON_SAMPLES;
        self.powered = true;
        self.last_pulse = Instant::now();
    }

    /// Raw time of a sample
    fn time(&self, index: u64) -> f64 {
        self.clock.time(index).unwrap_or_else(raw_s)
    }

    /// Follow the wall clock: the next samples are dated with it. What to
    /// tell of a step
    fn check_wall_clock(&mut self) -> Option<String> {
        self.wall.update().map(|step| {
            format!("clock of the gateway stepped by {step:.6} s, dates of the measures too")
        })
    }

    /// What to tell of the pulses expected on D7 and not seen, or seen again
    fn check_pulses(&mut self) -> Option<String> {
        if self.pulses.is_none() || !self.powered {
            return None;
        }
        let missing = self.last_pulse.elapsed() >= NO_PULSE_TIMEOUT;
        if missing == self.pulses_missing {
            return None;
        }
        self.pulses_missing = missing;
        Some(match (missing, self.pps_offset) {
            (false, _) => "D7: pulses again".into(),
            (true, None) => {
                "D7: no pulse for 10 s, samples dated by the USB reads, some ms late".into()
            }
            (true, Some(offset)) => format!(
                "D7: pulses {:.0} ms off the seconds of the clock of the gateway (PTP not \
                 locked?), not used, samples dated by the USB reads, some ms late",
                offset * 1e3
            ),
        })
    }

    /// The samples of `data`, the bytes used returned: the last one may be
    /// cut. Bytes lost by the USB stack shift the words read: seen by the
    /// counter, a byte is skipped until the samples are in order again.
    fn samples(&mut self, data: &[u8]) -> usize {
        let mut pos = 0;
        while let Some(word) = data[pos..].first_chunk::<4>() {
            if self.out_of_order == 0 {
                self.in_order = self.index;
            }
            self.sample(Sample::decode(u32::from_le_bytes(*word)));
            pos += 4;
            if self.out_of_order >= MISALIGNED_SAMPLES {
                error("PPK2 samples out of order, looking for their start again");
                // the losses counted meanwhile are not ones
                self.lost -= (self.index - self.in_order).saturating_sub(MISALIGNED_SAMPLES.into());
                self.index = self.in_order + u64::from(MISALIGNED_SAMPLES);
                self.out_of_order = 0;
                self.prev_counter = None;
                pos = (pos + 1).min(data.len());
            }
        }
        pos
    }

    fn sample(&mut self, sample: Sample) {
        if let Some(prev) = self.prev_counter {
            let delta = u64::from(sample.counter.wrapping_sub(prev) & 0x3f);
            if delta != 1 {
                // samples lost: keep the index of the next ones right
                let missing = (delta + 63) % 64;
                self.lost += missing;
                self.index += missing;
                self.out_of_order += 1;
            } else {
                self.out_of_order = 0;
            }
        }
        self.prev_counter = Some(sample.counter);
        let index = self.index;
        self.index += 1;

        if let Some(prev) = self.prev_logic {
            let changed = prev ^ sample.logic;
            if changed & D7 != 0
                && let Some(rise) = self.rises.edge(index, sample.logic & D7 != 0)
                && rise >= self.pulses_from
            {
                self.d7_rise(rise);
            }
            let events = changed & self.gpio_mask;
            if events != 0 {
                let (sec, usec) = self.wall.date(self.time(index));
                for line in 0..EVENT_LINES {
                    if events & (1 << line) != 0 {
                        let value = u32::from(sample.logic >> line & 1);
                        self.outputs.event(sec, usec, value, &format!("gpio{line}"));
                    }
                }
            }
        }
        self.prev_logic = Some(sample.logic);

        let raw = self.cal.current(&sample, self.mv);
        // fed without measures too: its averages are right when they start
        let smooth = self.smoother.apply(raw, sample.range);
        let Some(avg) = &mut self.averager else {
            return;
        };
        let current = if avg.config.smooth { smooth } else { raw };
        if avg.count == 0 {
            avg.first = index;
        }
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
        let fields = [
            (config.power, POWER),
            (config.voltage, VOLTAGE),
            (config.current, CURRENT),
            (config.minmax && config.samples > 1, MINMAX),
        ]
        .into_iter()
        .filter(|(on, _)| *on)
        .fold(0, |m, (_, bit)| m | bit);
        let (sec, usec) = self.wall.date(self.time(first));
        self.outputs.sampled(&SampledMeasure {
            sec,
            usec,
            period_ns: self
                .clock
                .measure_period_ns(first, config.samples, self.wall.rate()),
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
        let estimate = match (self.clock.arrival_time(index), self.clock.time(index)) {
            (Some(t), _) | (None, Some(t)) => t,
            (None, None) => return,
        };
        let mut pps_offset = None;
        let found = match pulses {
            Pulses::Line(times) => times
                .lock()
                .unwrap()
                .iter()
                .copied()
                .min_by(|a, b| (a - estimate).abs().total_cmp(&(b - estimate).abs()))
                .filter(|t| (t - estimate).abs() < PULSE_MATCH_S),
            Pulses::Pps => {
                let second = self.wall.nearest_second(estimate);
                let late = estimate - second;
                pps_offset = Some(late).filter(|late| !PPS_LATE_S.contains(late));
                pps_offset.is_none().then_some(second)
            }
        };
        self.pps_offset = pps_offset;
        let Some(time) = found else { return };
        self.last_pulse = Instant::now();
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
        outputs.add_collector(addr, &node, args.stream_period_ms, args.source);
    }
    let line = args.pulse_line.map(|line| {
        let pulses = Arc::new(Mutex::new(VecDeque::new()));
        let (chip, queue) = (args.chip.clone(), pulses.clone());
        thread::spawn(move || pulse_thread(chip, line, queue));
        Pulses::Line(pulses)
    });
    let pulses = if args.pps { Some(Pulses::Pps) } else { line };
    let commands = stdin_thread();

    let mut m = Measuring {
        ppk,
        cal,
        smoother: RangeSmoother::default(),
        mv: args.mv,
        outputs,
        clock: SampleClock::new(),
        wall: WallClock::new(),
        pulses,
        pulses_from: 0,
        powered: false,
        last_pulse: Instant::now(),
        pulses_missing: false,
        pps_offset: None,
        out_of_order: 0,
        in_order: 0,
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
        let arrival = raw_s();
        if let Some(message) = m.check_wall_clock() {
            error(&message);
        }
        pending.extend_from_slice(&buf[..n]);
        m.clock
            .add_arrival(m.index + (pending.len() / 4) as u64, arrival);
        let used = m.samples(&pending);
        pending.drain(..used);
        if let Some(message) = m.check_pulses() {
            error(&message);
        }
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
        assert_eq!(a.source, None);
        let a = p(&["-t", "/dev/x", "-b", "172.16.6.3"]).unwrap();
        assert_eq!(a.source, Some(Ipv4Addr::new(172, 16, 6, 3)));
        let a = p(&["-t", "/dev/x", "--collector", "site:30150", "--node", "c"]).unwrap();
        assert_eq!(a.collector.as_deref(), Some("site:30150"));
        for bad in [
            &["-t", "/dev/x", "--pps", "--pulse-line", "17"][..],
            &["-j", "x.jsonl"],
            &["-t", "/dev/x", "-j", "other=x"],
            &["-t", "/dev/x", "-p", "0"],
            &["-t", "/dev/x", "--mv"],
            &["-t", "/dev/x", "-b", "custom-2"],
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
        // the low samples before a rise lost: the last rise counts
        assert_eq!(f.edge(150_000, true), None);
        assert_eq!(f.edge(201_000, true), None);
        assert_eq!(f.edge(211_000, false), Some(201_000));
        assert_eq!(f.ignored, 3);
    }

    /// A PPK2 that sends 1 mA a unit of ADC, its outputs in `path`
    fn measuring(pulses: Option<Pulses>, path: &std::path::Path) -> Measuring {
        let file = std::fs::File::open("/dev/null").unwrap();
        let json = [Some(path.to_str().unwrap().to_string()), None, None, None];
        let mut m = Measuring {
            ppk: Ppk2 {
                port: crate::ppk2::Transport::Serial(file),
            },
            cal: Calibration {
                r: [1.8 / 163_840.0 * 4000.0; 5],
                gs: [0.0; 5],
                gi: [1.0; 5],
                o: [0.0; 5],
                s: [0.0; 5],
                i: [0.0; 5],
                ug: [1.0; 5],
            },
            smoother: RangeSmoother::default(),
            mv: 3000,
            outputs: Outputs::start(false, None, &json, None, 0).unwrap(),
            clock: SampleClock::new(),
            wall: WallClock::new(),
            pulses,
            pulses_from: 0,
            powered: true,
            last_pulse: Instant::now(),
            pulses_missing: false,
            pps_offset: None,
            out_of_order: 0,
            in_order: 0,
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
        let start = command::parse("config_consumption_measure start 3.3V p 0 v 0 c 1 -p 10 -a 1");
        let Ok(Command::Consumption(Some(config))) = start else {
            panic!()
        };
        m.apply(Command::Consumption(Some(config))).unwrap();
        m
    }

    /// Word of sample `n`: its counter, an ADC value, D7
    fn word(n: u64, adc: u32, d7: bool) -> [u8; 4] {
        let logic = if d7 { 0x80 } else { 0 };
        (adc | ((n as u32 & 0x3f) << 18) | (logic << 24)).to_le_bytes()
    }

    fn temp(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("ppk2-{name}-{}.jsonl", std::process::id()))
    }

    #[test]
    fn raw_values_without_the_smoothing() {
        let path = temp("raw");
        // 5 mA in the range 2, then the range 3: 43 mA, 5 mA again
        let peak = |options: &str| {
            let mut m = measuring(None, &path);
            let start = "config_consumption_measure start 3.3V p 0 v 0 c 1 -p 10 -a 1";
            m.apply(command::parse(&format!("{start}{options}")).unwrap())
                .unwrap();
            for n in 0..20u64 {
                let (adc, range) = match n {
                    0..10 => (5, 2),
                    10 => (43, 3),
                    _ => (5, 3),
                };
                let word = u32::from_le_bytes(word(n, adc, false)) | range << 14;
                assert_eq!(m.samples(&word.to_le_bytes()), 4);
            }
            m.outputs.stop();
            let text = std::fs::read_to_string(&path).unwrap();
            std::fs::remove_file(&path).unwrap();
            let currents = text.lines().map(|l| {
                let value = l.split("\"current\":").nth(1).unwrap();
                value.trim_end_matches('}').parse::<f64>().unwrap()
            });
            currents.fold(0.0, f64::max) * 1e3
        };
        assert!((peak(" -s 0") - 43.0).abs() < 0.01);
        assert!((peak("") - (5.0 + 0.18 * 38.0)).abs() < 0.01);
    }

    #[test]
    fn realigned_after_lost_bytes() {
        let path = temp("align");
        let mut m = measuring(None, &path);
        let mut data = Vec::new();
        for n in 0..4000u64 {
            data.extend_from_slice(&word(n, 5, false));
            if n == 1000 {
                // three bytes of the next word lost
                data.extend_from_slice(&word(n + 1, 5, false)[3..]);
            }
        }
        // in reads of any size
        let mut pending = Vec::new();
        for chunk in data.chunks(97) {
            pending.extend_from_slice(chunk);
            let used = m.samples(&pending);
            pending.drain(..used);
        }
        m.outputs.stop();
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let good = |l: &&str| l.contains("\"current\":0.00499") || l.contains("\"current\":0.005");
        let tail = text.lines().rev().take_while(good).count();
        assert!(tail > 2700, "in order again: {tail}");
        // the samples read shifted don't move the next ones
        assert!(m.index.abs_diff(4000) < 200, "{}", m.index);
        assert!(m.lost < 64, "{}", m.lost);
    }

    /// Samples from `from` to `to`, the clock advanced as if they came in
    /// time, D7 high in the ranges given
    fn feed(m: &mut Measuring, t0: f64, from: u64, to: u64, high: &[(u64, u64)]) {
        let mut n = from;
        while n < to {
            let end = (n + 4096).min(to);
            let mut data = Vec::new();
            for k in n..end {
                let d7 = high.iter().any(|(a, b)| (*a..*b).contains(&k));
                data.extend_from_slice(&word(k, 5, d7));
            }
            // read 4.7 ms late
            m.clock.add_arrival(end, t0 + end as f64 * 10e-6 + 0.0047);
            assert_eq!(m.samples(&data), data.len());
            n = end;
        }
    }

    #[test]
    fn pps_dated_at_the_whole_second() {
        let path = temp("pps");
        let mut m = measuring(Some(Pulses::Pps), &path);
        // sample 0 at 0.7 s of a second
        let t0 = m.wall.nearest_second(100.0) - 0.3;
        // edges 3 us after the sample before, 54 to 143 ms high
        let edge = |k: u64| 30_000 + k * 100_000 + 1;
        let high: Vec<_> = (0..5)
            .map(|k| (edge(k), edge(k) + 5_400 + k * 2_000))
            .collect();
        feed(&mut m, t0, 0, 480_000, &high);
        assert!(m.clock.pulse_locked(480_000));
        let t = m.time(480_000);
        let want = t0 + 4.8;
        assert!((t - want).abs() < 6e-6, "{} us", (t - want) * 1e6);
        assert_eq!(m.unreported_mismatches + m.unreported_repeated, 0);
        // the wall clock steps back, then runs 8 % slow: the next pulses are
        // 1.087 s apart, no sample is missing nor repeated
        let at = t0 + 4.8;
        let (sec, usec) = m.wall.date(at);
        m.wall.set(-2.0, 1.0, at);
        assert_eq!(m.wall.date(at), (sec - 2, usec));
        m.wall.set(0.0, 0.92, at);
        let edges: Vec<_> = (0..4)
            .map(|k| {
                let next = m.wall.nearest_second(at + 0.6 + f64::from(k) / 0.92);
                ((next - t0) / 10e-6).ceil() as u64
            })
            .collect();
        let high: Vec<_> = edges.iter().map(|e| (*e, e + 9_000)).collect();
        feed(&mut m, t0, 480_000, 900_000, &high);
        assert_eq!(m.unreported_mismatches + m.unreported_repeated + m.lost, 0);
        assert!((m.time(900_000) - (t0 + 9.0)).abs() < 1e-5);
        // dated by the slowed clock, in blocks that go on
        assert_eq!(
            m.clock.measure_period_ns(900_000, 10, m.wall.rate()),
            92_000
        );
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn pps_not_aligned_not_used() {
        let path = temp("unlocked");
        // before and after the whole seconds; the reads are 4.7 ms late
        for (phase, seen) in [(0.2, 0.2047), (-0.1, -0.0953)] {
            let mut m = measuring(Some(Pulses::Pps), &path);
            let t0 = m.wall.nearest_second(100.0) + phase;
            let high: Vec<_> = (1..4).map(|k| (k * 100_000, k * 100_000 + 9_000)).collect();
            feed(&mut m, t0, 0, 350_000, &high);
            assert!(!m.clock.pulse_locked(350_000));
            assert!((m.pps_offset.unwrap() - seen).abs() < 1e-4);
            // dated by the reads
            assert!((m.time(350_000) - (t0 + 3.5047)).abs() < 1e-4);
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn powered_on_during_a_pulse() {
        let path = temp("power");
        let mut m = measuring(Some(Pulses::Pps), &path);
        let t0 = m.wall.nearest_second(100.0);
        // pulses at 1 and 2 s, off at 2.5 s, on at 4.05 s in the pulse of
        // 4 s, seen 50 ms late; then 5 s
        feed(
            &mut m,
            t0,
            0,
            250_000,
            &[(100_000, 110_000), (200_000, 210_000)],
        );
        m.powered = false;
        feed(&mut m, t0, 250_000, 404_000, &[]);
        m.powered_on();
        feed(
            &mut m,
            t0,
            404_000,
            560_000,
            &[(405_000, 410_000), (500_000, 510_000)],
        );
        assert_eq!(m.unreported_mismatches + m.unreported_repeated, 0);
        assert_eq!(m.lost, 0);
        assert!((m.time(560_000) - (t0 + 5.6)).abs() < 1e-5);
        std::fs::remove_file(&path).unwrap();
    }

    /// Edges of D7 at `t0` + 1 s, then each second, 100 ms high, and the queue
    /// of the thread that drives them
    fn pulse_line(t0: f64, count: u64) -> (Vec<(u64, u64)>, Pulses) {
        let edges = (1..=count).map(|k| (k * 100_000, k * 100_000 + 10_000));
        let times = (1..=count).map(|k| t0 + k as f64).collect();
        (edges.collect(), Pulses::Line(Arc::new(Mutex::new(times))))
    }

    #[test]
    fn dated_by_its_own_pulses() {
        let path = temp("line");
        let t0 = 100.0;
        let (high, pulses) = pulse_line(t0, 8);
        let mut m = measuring(Some(pulses), &path);
        feed(&mut m, t0, 0, 250_000, &high);
        assert!((m.time(250_000) - (t0 + 2.5)).abs() < 6e-6);
        // a transfer of 512 samples received twice, not seen by their
        // counter: told, the dates restart from the next pulse
        let twice: Vec<u8> = (249_488..250_000).flat_map(|n| word(n, 5, false)).collect();
        assert_eq!(m.samples(&twice), twice.len());
        feed(&mut m, t0, 250_000, 450_000, &high);
        assert_eq!((m.unreported_repeated, m.unreported_missing), (512, 0));
        assert_eq!(m.index, 450_512);
        assert!((m.time(450_512) - (t0 + 4.5)).abs() < 6e-6);
        assert_eq!(m.lost, 0);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn misplaced_pulse_moves_no_sample() {
        let path = temp("misplaced");
        let t0 = 100.0;
        let (mut high, pulses) = pulse_line(t0, 6);
        // the third rise 1 ms early: 100 samples, no multiple of the 64 that
        // their counter misses
        high[2].0 -= 100;
        let mut m = measuring(Some(pulses), &path);
        feed(&mut m, t0, 0, 350_000, &high);
        assert_eq!((m.unreported_mismatches, m.unreported_missing), (1, 0));
        // the dates are right again after the next ones
        feed(&mut m, t0, 350_000, 650_000, &high);
        assert!((m.time(650_000) - (t0 + 6.5)).abs() < 6e-6);
        assert_eq!((m.index, m.lost), (650_000, 0));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn missing_pulses_told_once() {
        let path = temp("missing");
        let mut m = measuring(Some(Pulses::Pps), &path);
        assert_eq!(m.check_pulses(), None);
        let before = Instant::now() - NO_PULSE_TIMEOUT;
        m.last_pulse = before;
        // off: D7 may be supplied by the node
        m.powered = false;
        assert_eq!(m.check_pulses(), None);
        m.powered = true;
        let message = m.check_pulses().unwrap();
        assert!(message.contains("no pulse for 10 s"), "{message}");
        assert_eq!(m.check_pulses(), None);
        m.last_pulse = Instant::now();
        assert_eq!(m.check_pulses().unwrap(), "D7: pulses again");
        assert_eq!(m.check_pulses(), None);
        // seen, but not at the seconds of the clock
        m.last_pulse = before;
        m.pps_offset = Some(0.2);
        let message = m.check_pulses().unwrap();
        assert!(message.contains("200 ms off the seconds"), "{message}");
        // no pulses expected
        let mut m = measuring(None, &path);
        m.last_pulse = before;
        assert_eq!(m.check_pulses(), None);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn step_of_the_wall_clock_told() {
        let path = temp("step");
        let mut m = measuring(None, &path);
        // 2 s late on the wall clock, as after a step
        m.wall.set(-2.0, 1.0, raw_s());
        // a reading that took too long is not used: read again
        let message = (0..1000).find_map(|_| m.check_wall_clock()).unwrap();
        assert!(message.contains("stepped by 2.0"), "{message}");
        assert_eq!(m.check_wall_clock(), None);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let (s, us) = m.wall.date(raw_s());
        let date = f64::from(s) + f64::from(us) * 1e-6;
        assert!((date - now.as_secs_f64()).abs() < 0.01);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn node_not_powered_by_a_lost_ppk2() {
        let path = temp("lost");
        let mut m = measuring(None, &path);
        m.powered = false;
        // its port is open for reading only: the write fails
        assert!(m.apply(Command::Power(true)).is_err());
        assert!(!m.powered);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn pulse_at_the_next_second() {
        let start = raw_s();
        let pulses = Mutex::new(VecDeque::from([start - 10.0, start - 2.0]));
        let mut set = Vec::new();
        pulse(&pulses, |value| {
            set.push((value, raw_s(), SystemTime::now()))
        });
        let [(Value::Active, rise, date), (Value::Inactive, fall, _)] = set[..] else {
            panic!("{set:?}");
        };
        let late = date.duration_since(UNIX_EPOCH).unwrap().subsec_millis();
        assert!(late < 500, "{late} ms after the second");
        assert!((0.1..0.6).contains(&(fall - rise)), "{} s", fall - rise);
        // the old one forgotten, this one dated
        let pulses = pulses.into_inner().unwrap();
        assert_eq!(pulses.len(), 2);
        assert_eq!(pulses[0], start - 2.0);
        assert!((pulses[1] - rise).abs() < 0.05);
    }
}
