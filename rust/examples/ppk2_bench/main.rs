// SPDX-FileCopyrightText: 2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! Bench tool of the PPK2 control node: metadata, source power, a stream
//! with its statistics, and the pulse of the gateway on the logic input D7.
//!
//!     ppk2_bench info <tty>
//!     ppk2_bench power <tty> on|off [--mv N]
//!     ppk2_bench stream <tty> [--mv N] [--secs S] [--pulse-line L] [--chip PATH]
//!                       [--off-at S] [--on-at S] [--spike-ua U]

mod usbfs;

use std::collections::{BTreeMap, VecDeque};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use control_node_serial::ppk2::{Calibration, Mode, Ppk2, Sample};
use gpiocdev::line::Value;

const SAMPLE_PERIOD_US: f64 = 10.0;
const D7: u8 = 1 << 7;
const SPIKE_CONTEXT: usize = 10;
const MAX_SPIKES: usize = 8;

#[derive(Clone, Copy)]
struct SpikeSample {
    index: u64,
    range: u8,
    adc: u16,
    ua: f64,
    logic: u8,
}

struct Args {
    tty: String,
    mv: u16,
    secs: u64,
    pulse_line: Option<u32>,
    chip: String,
    off_at: Option<u64>,
    on_at: Option<u64>,
    spike_ua: f64,
    urbs: usize,
    urb_size: usize,
    rest: Vec<String>,
}

fn parse_args(mut argv: Vec<String>) -> Result<Args, String> {
    if argv.is_empty() {
        return Err("missing tty".into());
    }
    let tty = argv.remove(0);
    let mut args = Args {
        tty,
        mv: 3300,
        secs: 60,
        pulse_line: None,
        chip: "/dev/gpiochip0".into(),
        off_at: None,
        on_at: None,
        spike_ua: 20_000.0,
        urbs: 8,
        urb_size: 16384,
        rest: Vec::new(),
    };
    let mut it = argv.into_iter();
    while let Some(arg) = it.next() {
        let mut value = |name: &str| it.next().ok_or(format!("{name} needs a value"));
        match arg.as_str() {
            "--mv" => args.mv = value("--mv")?.parse().map_err(|e| format!("--mv: {e}"))?,
            "--secs" => {
                args.secs = value("--secs")?
                    .parse()
                    .map_err(|e| format!("--secs: {e}"))?
            }
            "--pulse-line" => {
                args.pulse_line = Some(
                    value("--pulse-line")?
                        .parse()
                        .map_err(|e| format!("--pulse-line: {e}"))?,
                )
            }
            "--chip" => args.chip = value("--chip")?,
            "--urbs" => {
                args.urbs = value("--urbs")?
                    .parse()
                    .map_err(|e| format!("--urbs: {e}"))?
            }
            "--urb-size" => {
                args.urb_size = value("--urb-size")?
                    .parse()
                    .map_err(|e| format!("--urb-size: {e}"))?
            }
            "--off-at" => {
                args.off_at = Some(
                    value("--off-at")?
                        .parse()
                        .map_err(|e| format!("--off-at: {e}"))?,
                )
            }
            "--on-at" => {
                args.on_at = Some(
                    value("--on-at")?
                        .parse()
                        .map_err(|e| format!("--on-at: {e}"))?,
                )
            }
            "--spike-ua" => {
                args.spike_ua = value("--spike-ua")?
                    .parse()
                    .map_err(|e| format!("--spike-ua: {e}"))?
            }
            _ => args.rest.push(arg),
        }
    }
    Ok(args)
}

fn now_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

/// A tty, or a sysfs USB device directory for usbfs
fn open(args: &Args) -> Result<Ppk2, String> {
    if args.tty.starts_with("/sys/") {
        usbfs::UsbBulk::open(&args.tty, args.urbs, args.urb_size).map(Ppk2::new)
    } else {
        Ppk2::open(&args.tty)
    }
    .map_err(|e| format!("{}: {e}", args.tty))
}

fn open_with_calibration(args: &Args) -> Result<(Ppk2, Calibration), String> {
    let mut ppk = open(args)?;
    ppk.stop_and_drain().map_err(|e| e.to_string())?;
    let text = ppk.metadata_text().map_err(|e| e.to_string())?;
    let cal = Calibration::parse(&text)?;
    Ok((ppk, cal))
}

fn source_on(ppk: &mut Ppk2, mv: u16) -> Result<(), String> {
    if mv > 3600 {
        return Err(format!("{mv} mV above the 3600 mV of the nRF52840 DK P21"));
    }
    ppk.set_mode(Mode::Source).map_err(|e| e.to_string())?;
    ppk.set_source_mv(mv).map_err(|e| e.to_string())?;
    ppk.set_dut_power(true).map_err(|e| e.to_string())
}

fn info(args: &Args) -> Result<(), String> {
    let mut ppk = open(args)?;
    ppk.stop_and_drain().map_err(|e| e.to_string())?;
    let text = ppk.metadata_text().map_err(|e| e.to_string())?;
    println!("{}", text.trim_end());
    match Calibration::parse(&text) {
        Ok(cal) => println!("parsed: {cal:?}"),
        Err(e) => println!("parse error: {e}"),
    }
    Ok(())
}

fn power(args: &Args) -> Result<(), String> {
    let on = match args.rest.first().map(String::as_str) {
        Some("on") => true,
        Some("off") => false,
        _ => return Err("power on|off".into()),
    };
    let (mut ppk, _) = open_with_calibration(args)?;
    if on {
        source_on(&mut ppk, args.mv)?;
    } else {
        ppk.set_dut_power(false).map_err(|e| e.to_string())?;
    }
    println!("DUT power {}", if on { "on" } else { "off" });
    Ok(())
}

/// A pulse of the gateway: clock read just before and just after the
/// rising edge of the line
#[derive(Clone, Copy)]
struct Pulse {
    before: f64,
    after: f64,
}

fn pulse_thread(chip: String, line: u32, run: Arc<AtomicBool>, pulses: Arc<Mutex<Vec<Pulse>>>) {
    let name = gpiocdev::Chip::from_path(&chip)
        .and_then(|c| c.line_info(line))
        .map(|i| i.name)
        .unwrap_or_default();
    eprintln!("pulse on {chip} line {line} ({name})");
    let req = match gpiocdev::Request::builder()
        .on_chip(&chip)
        .with_consumer("ppk2-bench")
        .with_line(line)
        .as_output(Value::Inactive)
        .request()
    {
        Ok(req) => req,
        Err(e) => {
            eprintln!("pulse line: {e}");
            return;
        }
    };
    while run.load(Ordering::Relaxed) {
        let now = now_s();
        let next = now.floor() + 1.0;
        thread::sleep(Duration::from_secs_f64(next - now));
        if !run.load(Ordering::Relaxed) {
            break;
        }
        let before = now_s();
        let _ = req.set_lone_value(Value::Active);
        let after = now_s();
        pulses.lock().unwrap().push(Pulse { before, after });
        thread::sleep(Duration::from_millis(100));
        let _ = req.set_lone_value(Value::Inactive);
    }
}

/// Least squares line y = a + b x
fn fit(points: &[(f64, f64)]) -> Option<(f64, f64)> {
    let n = points.len() as f64;
    if points.len() < 2 {
        return None;
    }
    let mx = points.iter().map(|p| p.0).sum::<f64>() / n;
    let my = points.iter().map(|p| p.1).sum::<f64>() / n;
    let sxx = points.iter().map(|p| (p.0 - mx).powi(2)).sum::<f64>();
    let sxy = points.iter().map(|p| (p.0 - mx) * (p.1 - my)).sum::<f64>();
    if sxx == 0.0 {
        return None;
    }
    let b = sxy / sxx;
    Some((my - b * mx, b))
}

fn stats(values: &[f64]) -> (f64, f64, f64) {
    let min = values.iter().cloned().fold(f64::INFINITY, f64::min);
    let max = values.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    let mean = values.iter().sum::<f64>() / values.len().max(1) as f64;
    (min, mean, max)
}

fn stream(args: &Args) -> Result<(), String> {
    let (mut ppk, cal) = open_with_calibration(args)?;
    source_on(&mut ppk, args.mv)?;
    thread::sleep(Duration::from_millis(500));

    let run = Arc::new(AtomicBool::new(true));
    let pulses = Arc::new(Mutex::new(Vec::new()));
    let pulser = args.pulse_line.map(|line| {
        let (chip, run, pulses) = (args.chip.clone(), run.clone(), pulses.clone());
        thread::spawn(move || pulse_thread(chip, line, run, pulses))
    });

    ppk.start_measuring().map_err(|e| e.to_string())?;
    let start = Instant::now();
    let start_wall = now_s();
    let mut buf = vec![0u8; 65536];
    let mut pending: Vec<u8> = Vec::new();
    let mut index: u64 = 0;
    let mut prev_counter: Option<u8> = None;
    let mut deltas: BTreeMap<u8, u64> = BTreeMap::new();
    let mut ranges = [0u64; 8];
    let mut prev_logic: Option<u8> = None;
    let mut edges = [0u64; 8];
    let mut d7_rises: Vec<u64> = Vec::new();
    // (sample index at the end of a read, arrival time)
    let mut arrivals: Vec<(f64, f64)> = Vec::new();
    // per second of stream: samples, sum of current, min, max
    let mut seconds: Vec<(u64, f64, f64, f64)> = Vec::new();
    let mut powered = true;
    // --off-at switches the power off once, --on-at back on once
    let mut switched_off = false;
    let mut reads = 0u64;
    let mut max_read = 0usize;
    // runs of the D7 level: (level, samples), the first ones
    let mut d7_runs: Vec<(u8, u64)> = Vec::new();
    let mut raw_logic: BTreeMap<u8, u64> = BTreeMap::new();
    let mut d7_high: Vec<u64> = Vec::new();
    // current by level of D0, while powered: samples, sum, min, max, and
    // the same without the samples above --spike-ua
    let mut d0_levels = [(0u64, 0.0f64, f64::INFINITY, f64::NEG_INFINITY); 2];
    let mut d0_levels_clean = [(0u64, 0.0f64); 2];
    // samples around the spikes above --spike-ua: the 10 before, the 10 after
    let mut recent: VecDeque<SpikeSample> = VecDeque::with_capacity(SPIKE_CONTEXT);
    let mut spikes: Vec<Vec<SpikeSample>> = Vec::new();
    let mut spike_count = 0u64;
    let mut capture_left = 0usize;
    let mut prev_range: Option<u8> = None;
    let mut range_changes = 0u64;

    while start.elapsed() < Duration::from_secs(args.secs) {
        if let Some(off_at) = args.off_at
            && powered
            && !switched_off
            && start.elapsed() >= Duration::from_secs(off_at)
        {
            ppk.set_dut_power(false).map_err(|e| e.to_string())?;
            powered = false;
            switched_off = true;
            eprintln!("DUT power off at {} s, sample {index}", off_at);
        }
        if let (Some(off_at), Some(on_at)) = (args.off_at, args.on_at)
            && !powered
            && on_at > off_at
            && start.elapsed() >= Duration::from_secs(on_at)
        {
            ppk.set_dut_power(true).map_err(|e| e.to_string())?;
            powered = true;
            eprintln!("DUT power on at {} s, sample {index}", on_at);
        }
        let n = ppk.read(&mut buf).map_err(|e| e.to_string())?;
        let arrival = now_s();
        if n == 0 {
            continue;
        }
        reads += 1;
        max_read = max_read.max(n);
        pending.extend_from_slice(&buf[..n]);
        let whole = pending.len() / 4 * 4;
        for chunk in pending[..whole].as_chunks::<4>().0 {
            let sample = Sample::decode(u32::from_le_bytes(*chunk));
            if let Some(prev) = prev_counter {
                *deltas
                    .entry(sample.counter.wrapping_sub(prev) & 0x3f)
                    .or_default() += 1;
            }
            prev_counter = Some(sample.counter);
            ranges[usize::from(sample.range)] += 1;
            if let Some(prev) = prev_logic {
                let changed = prev ^ sample.logic;
                for (bit, count) in edges.iter_mut().enumerate() {
                    if changed & (1 << bit) != 0 {
                        *count += 1;
                    }
                }
                if changed & D7 != 0 && sample.logic & D7 != 0 {
                    d7_rises.push(index);
                }
            }
            prev_logic = Some(sample.logic);
            *raw_logic.entry(sample.logic).or_default() += 1;
            if sample.logic & D7 != 0 {
                d7_high.push(index);
            }
            let level = sample.logic >> 7;
            if matches!(d7_runs.last(), Some((l, _)) if *l == level) {
                if let Some(run) = d7_runs.last_mut() {
                    run.1 += 1;
                }
            } else if d7_runs.len() < 400 {
                d7_runs.push((level, 1));
            }
            let current = cal.current(&sample, args.mv);
            if prev_range.is_some_and(|r| r != sample.range) {
                range_changes += 1;
            }
            prev_range = Some(sample.range);
            let ua = current * 1e6;
            let spike = ua > args.spike_ua;
            if powered {
                let level = usize::from(sample.logic & 1);
                let l = &mut d0_levels[level];
                l.0 += 1;
                l.1 += current;
                l.2 = l.2.min(current);
                l.3 = l.3.max(current);
                if !spike {
                    d0_levels_clean[level].0 += 1;
                    d0_levels_clean[level].1 += current;
                }
            }
            let here = SpikeSample {
                index,
                range: sample.range,
                adc: sample.adc,
                ua,
                logic: sample.logic,
            };
            if capture_left > 0 {
                if let Some(window) = spikes.last_mut() {
                    window.push(here);
                }
                capture_left -= 1;
            } else if spike && spikes.len() < MAX_SPIKES {
                let mut window: Vec<SpikeSample> = recent.iter().copied().collect();
                window.push(here);
                spikes.push(window);
                capture_left = SPIKE_CONTEXT;
            }
            if spike {
                spike_count += 1;
            }
            if recent.len() == SPIKE_CONTEXT {
                recent.pop_front();
            }
            recent.push_back(here);
            let second = (index / 100_000) as usize;
            if seconds.len() <= second {
                seconds.resize(second + 1, (0, 0.0, f64::INFINITY, f64::NEG_INFINITY));
            }
            let s = &mut seconds[second];
            s.0 += 1;
            s.1 += current;
            s.2 = s.2.min(current);
            s.3 = s.3.max(current);
            index += 1;
        }
        pending.drain(..whole);
        arrivals.push((index as f64, arrival));
    }
    let elapsed = start.elapsed().as_secs_f64();
    ppk.send(&[control_node_serial::ppk2::cmd::AVERAGE_STOP])
        .map_err(|e| e.to_string())?;
    run.store(false, Ordering::Relaxed);
    if let Some(p) = pulser {
        let _ = p.join();
    }
    if !powered {
        source_on(&mut ppk, args.mv)?;
        eprintln!("DUT power back on");
    }

    println!(
        "source {} mV, {:.1} s, start {:.3}",
        args.mv, elapsed, start_wall
    );
    println!(
        "samples {index}, {:.0} per s, expected {:.0}; reads {reads}, largest {max_read} bytes",
        index as f64 / elapsed,
        elapsed * 1e6 / SAMPLE_PERIOD_US
    );
    println!("counter deltas (delta: count): {deltas:?}");
    println!("ranges: {:?}, range changes {range_changes}", &ranges[..]);
    println!(
        "current by D0 level while powered: level samples mean_uA min_uA max_uA, mean_uA without spikes"
    );
    for (level, l) in d0_levels.iter().enumerate() {
        if l.0 == 0 {
            continue;
        }
        let clean = d0_levels_clean[level];
        println!(
            "  D0={level} {:9} {:12.3} {:12.3} {:12.3} {:12.3}",
            l.0,
            l.1 / l.0 as f64 * 1e6,
            l.2 * 1e6,
            l.3 * 1e6,
            clean.1 / clean.0.max(1) as f64 * 1e6
        );
    }
    println!(
        "samples above {:.0} uA: {spike_count}; first {} with {SPIKE_CONTEXT} samples around (index range adc uA logic, * the spike):",
        args.spike_ua,
        spikes.len()
    );
    for window in &spikes {
        let line: Vec<String> = window
            .iter()
            .map(|s| {
                let mark = if s.ua > args.spike_ua { "*" } else { "" };
                format!(
                    "{mark}{} r{} a{} {:.0} {:02x}",
                    s.index, s.range, s.adc, s.ua, s.logic
                )
            })
            .collect();
        println!("  {}", line.join(" | "));
    }
    println!("logic edges D0..D7: {edges:?}");
    println!("logic byte values (value: count): {raw_logic:?}");
    println!(
        "D7 runs (level x samples), first {}: {:?}",
        d7_runs.len(),
        d7_runs.iter().take(60).collect::<Vec<_>>()
    );
    // clusters of D7 high samples, separated by more than 20000 samples
    let mut clusters: Vec<(u64, u64, u64, f64)> = Vec::new(); // first, last, count, centroid
    for &i in &d7_high {
        match clusters.last_mut() {
            Some(c) if i - c.1 <= 20_000 => {
                c.1 = i;
                c.2 += 1;
                c.3 += i as f64;
            }
            _ => clusters.push((i, i, 1, i as f64)),
        }
    }
    println!("D7 pulses: first last span high centroid delta_centroid");
    let mut prev_centroid: Option<f64> = None;
    for c in &clusters {
        let centroid = c.3 / c.2 as f64;
        let delta = prev_centroid.map(|p| centroid - p).unwrap_or(0.0);
        println!(
            "  {:9} {:9} {:6} {:6} {:12.1} {:10.1}",
            c.0,
            c.1,
            c.1 - c.0 + 1,
            c.2,
            centroid,
            delta
        );
        prev_centroid = Some(centroid);
    }
    // SAFETY: getrusage fills a plain struct
    let usage = unsafe {
        let mut u: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut u);
        u
    };
    println!(
        "cpu user {}.{:06} s, system {}.{:06} s",
        usage.ru_utime.tv_sec,
        usage.ru_utime.tv_usec,
        usage.ru_stime.tv_sec,
        usage.ru_stime.tv_usec
    );
    println!("per second: index samples mean_uA min_uA max_uA");
    for (i, s) in seconds.iter().enumerate() {
        let n = s.0.max(1) as f64;
        println!(
            "  {i:4} {:7} {:12.3} {:12.3} {:12.3}",
            s.0,
            s.1 / n * 1e6,
            s.2 * 1e6,
            s.3 * 1e6
        );
    }

    // arrival fit: time = a + b * index
    if let Some((a, b)) = fit(&arrivals) {
        let residuals: Vec<f64> = arrivals
            .iter()
            .map(|(x, y)| (y - (a + b * x)) * 1e6)
            .collect();
        let (min, _, max) = stats(&residuals);
        println!(
            "arrival fit: period {:.6} us ({:+.1} ppm), residuals {min:.0} to {max:.0} us",
            b * 1e6,
            (b * 1e6 / SAMPLE_PERIOD_US - 1.0) * 1e6
        );
    }

    let pulses = pulses.lock().unwrap().clone();
    if args.pulse_line.is_some() {
        let late: Vec<f64> = pulses
            .iter()
            .map(|p| (p.before - p.before.floor()) * 1e6)
            .collect();
        let width: Vec<f64> = pulses.iter().map(|p| (p.after - p.before) * 1e6).collect();
        let (lmin, lmean, lmax) = stats(&late);
        let (wmin, wmean, wmax) = stats(&width);
        println!(
            "pulses {}: late after the second {lmin:.0}/{lmean:.0}/{lmax:.0} us, set_value {wmin:.0}/{wmean:.0}/{wmax:.0} us (min/mean/max)",
            pulses.len()
        );
        println!(
            "D7 rises {}: first indexes {:?}",
            d7_rises.len(),
            &d7_rises[..d7_rises.len().min(5)]
        );
        let gaps: Vec<f64> = d7_rises.windows(2).map(|w| (w[1] - w[0]) as f64).collect();
        if !gaps.is_empty() {
            let (gmin, gmean, gmax) = stats(&gaps);
            println!(
                "samples between D7 rises: {gmin:.0}/{gmean:.1}/{gmax:.0} -> period {:.6} us ({:+.1} ppm)",
                1e6 / gmean,
                (1e5 / gmean - 1.0) * 1e6
            );
        }
        // pair each rise with the pulse of its second: the arrival fit
        // gives the rough time of the rise, the pulse is the closest one
        if let Some((a, b)) = fit(&arrivals) {
            let mut points = Vec::new();
            for &rise in &d7_rises {
                let rough = a + b * rise as f64;
                if let Some(p) = pulses.iter().min_by(|p, q| {
                    (p.before - rough)
                        .abs()
                        .total_cmp(&(q.before - rough).abs())
                }) && (p.before - rough).abs() < 0.5
                {
                    points.push((rise as f64, (p.before + p.after) / 2.0));
                }
            }
            if let Some((pa, pb)) = fit(&points) {
                let residuals: Vec<f64> = points
                    .iter()
                    .map(|(x, y)| (y - (pa + pb * x)) * 1e6)
                    .collect();
                let (rmin, _, rmax) = stats(&residuals);
                println!(
                    "pulse fit over {} rises: period {:.6} us, residuals {rmin:.1} to {rmax:.1} us, offset to the arrival fit {:.0} us",
                    points.len(),
                    pb * 1e6,
                    (a - pa) * 1e6
                );
            }
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    let mut argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.is_empty() {
        eprintln!("usage: ppk2_bench info|power|stream <tty> [options]");
        return ExitCode::from(2);
    }
    let command = argv.remove(0);
    let result = parse_args(argv).and_then(|args| match command.as_str() {
        "info" => info(&args),
        "power" => power(&args),
        "stream" => stream(&args),
        _ => Err(format!("unknown command {command}")),
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
