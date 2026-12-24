// SPDX-FileCopyrightText: 2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! The PPK2 backend with a simulated PPK2 on a pseudo terminal: it answers
//! the commands of the program and sends its samples in real time

use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use control_node_serial::outputs::collector_protocol::Record;
use control_node_serial::outputs::json::format_consumption_min_max;

use crate::common::{self, Program, TIMEOUT};

const D7: u8 = 1 << 7;
/// From a sample to its read, as on a Raspberry Pi 2
const USB_DELAY: Duration = Duration::from_micros(4700);

/// Inputs of the PPK2 at a sample
struct Inputs {
    /// In the range 2, 10 uA a unit with the calibration below
    adc: u16,
    logic: u8,
}

/// A calibration of the ranges, each its own but the range 2
fn metadata() -> String {
    let mut text = String::from("Calibrated: 0\n");
    for range in 0..5 {
        // 4 x 1.8 / 163840 / 10 uA
        let r = if range == 2 { 4.394_531_25 } else { 1000.0 };
        text += &format!("R{range}: {r}\nGS{range}: 0\nGI{range}: 1\nO{range}: 0\n");
        text += &format!("S{range}: 0\nI{range}: 0\nUG{range}: 1\n");
    }
    text + "END\n"
}

struct FakePpk2 {
    tty: String,
    /// Samples to lose at the next ones
    lose: Arc<AtomicU64>,
    /// Nothing sent any more
    silent: Arc<AtomicBool>,
    unplugged: Arc<AtomicBool>,
    /// Wall clock at the first sample, in seconds
    start: Receiver<f64>,
    /// Commands received, once the port is closed
    commands: JoinHandle<Vec<Vec<u8>>>,
}

impl FakePpk2 {
    /// `inputs` of a sample from its index and its time in the second of the
    /// wall clock
    fn new(metadata: String, inputs: impl Fn(u64, f64) -> Inputs + Send + 'static) -> FakePpk2 {
        let (port, tty) = common::open_terminal();
        // SAFETY: plain call on an open file
        assert_eq!(
            unsafe { libc::fcntl(port.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) },
            0
        );
        let lose = Arc::new(AtomicU64::new(0));
        let [silent, unplugged] = [(); 2].map(|()| Arc::new(AtomicBool::new(false)));
        let (tx, start) = mpsc::channel();
        let mut device = Device {
            port,
            metadata,
            inputs,
            lose: lose.clone(),
            silent: silent.clone(),
            unplugged: unplugged.clone(),
            started: tx,
            measuring: None,
            next: 0,
            to_send: Vec::new(),
        };
        FakePpk2 {
            tty,
            lose,
            silent,
            unplugged,
            start,
            commands: thread::spawn(move || device.run()),
        }
    }
}

struct Device<F> {
    port: File,
    metadata: String,
    inputs: F,
    lose: Arc<AtomicU64>,
    silent: Arc<AtomicBool>,
    unplugged: Arc<AtomicBool>,
    started: mpsc::Sender<f64>,
    /// Time of the sample 0, by the monotonic and the wall clocks
    measuring: Option<(Instant, f64)>,
    next: u64,
    to_send: Vec<u8>,
}

impl<F: Fn(u64, f64) -> Inputs> Device<F> {
    fn run(&mut self) -> Vec<Vec<u8>> {
        let mut commands = Vec::new();
        let mut received = Vec::new();
        while !self.unplugged.load(Ordering::Relaxed) {
            let mut buf = [0; 64];
            match self.port.read(&mut buf) {
                Ok(n) => received.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                // closed by the program
                Err(_) => return commands,
            }
            while let Some(command) = next_command(&mut received) {
                self.apply(command[0]);
                commands.push(command);
            }
            self.measure();
            match self.port.write(&self.to_send) {
                Ok(n) => drop(self.to_send.drain(..n)),
                Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                Err(_) => return commands,
            }
            thread::sleep(Duration::from_millis(2));
        }
        commands
    }

    fn apply(&mut self, command: u8) {
        match command {
            0x06 => {
                let wall = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
                self.measuring = Some((Instant::now(), wall.as_secs_f64()));
                self.next = 0;
                let _ = self.started.send(wall.as_secs_f64());
            }
            0x07 => {
                self.measuring = None;
                self.to_send.clear();
            }
            0x19 => self.to_send.extend_from_slice(self.metadata.as_bytes()),
            _ => {}
        }
    }

    /// The samples up to now: 14 bits of ADC, 3 of range, 1 unused, 6 of
    /// counter, 8 of logic
    fn measure(&mut self) {
        let Some((start, wall)) = self.measuring else {
            return;
        };
        self.next += self.lose.swap(0, Ordering::Relaxed);
        let sampled = start.elapsed().saturating_sub(USB_DELAY);
        let due = (sampled.as_secs_f64() * 1e5) as u64;
        while self.next < due {
            let time = (wall.fract() + self.next as f64 * 1e-5).fract();
            let Inputs { adc, logic } = (self.inputs)(self.next, time);
            let counter = (self.next & 0x3f) as u32;
            let word = u32::from(adc) | 2 << 14 | counter << 18 | u32::from(logic) << 24;
            if !self.silent.load(Ordering::Relaxed) {
                self.to_send.extend_from_slice(&word.to_le_bytes());
            }
            self.next += 1;
        }
    }
}

/// A whole command of the bytes received, by its length
fn next_command(received: &mut Vec<u8>) -> Option<Vec<u8>> {
    let len = match received.first()? {
        0x0d => 3,
        0x0c | 0x11 => 2,
        _ => 1,
    };
    (received.len() >= len).then(|| received.drain(..len).collect())
}

fn start(ppk2: &FakePpk2, options: &[&str]) -> Program {
    Program::start([&["--backend", "ppk2", "-t", &ppk2.tty], options].concat())
}

/// The number after `"key":` in a JSON line
fn value(line: &str, key: &str) -> f64 {
    let (_, value) = line.split_once(&format!("\"{key}\":")).unwrap();
    let end = value.find([',', '}']).unwrap();
    value[..end].parse().unwrap()
}

#[test]
fn measures_and_events() {
    let dir = common::output_dir("ppk2");
    // 10.00 to 10.99 mA in a row, over and over: the same mean, min and max
    // for any 100 samples. D0 moves every 20 ms, D1 and D2 every 50 ms
    let ppk2 = FakePpk2::new(metadata(), |n, _| Inputs {
        adc: 1000 + (n % 100) as u16,
        logic: (n / 2000 % 2) as u8 | ((n / 5000 % 2) as u8 * 0b110),
    });
    let (collector, records) = common::collector();
    let files = common::file_options(&dir);
    let files: Vec<&str> = files.iter().map(String::as_str).collect();
    let options = [&files[..], &["-d", "--mv", "3000", "-m", &collector]].concat();
    let mut program = start(&ppk2, &options);
    program.wait_for("cn_serial_ready");
    let consumption = "config_consumption_measure start 3.3V p 1 v 1 c 1 -p 1000 -a 1";
    for (command, answer) in [
        ("config_radio_measure 11 100 0", "config_radio_measure NACK"),
        ("start battery", "start NACK"),
        ("\nset_time", "set_time ACK"),
        ("start dc", "start ACK"),
        ("config_gpio start gpio0,gpio2", "config_gpio ACK"),
        (consumption, "config_consumption_measure ACK"),
    ] {
        program.send(format!("{command}\n"));
        program.wait_for(answer);
    }

    // the measures between two moves of D0
    let mut between = Vec::new();
    let mut measures = 0;
    while between.len() < 25 {
        let message = program.message().unwrap();
        if message.starts_with("measures_debug: consumption_measure ") {
            assert!(
                message.ends_with(" 0.031485 3.000000 0.010495"),
                "{message}"
            );
            measures += 1;
        } else if message.ends_with(" gpio0") {
            between.push(measures);
            measures = 0;
        }
    }
    assert_eq!(between[1..], [20; 24], "none missing");

    program.send("config_consumption_measure stop\nstop dc\n");
    program.wait_for("config_consumption_measure ACK");
    program.wait_for("stop ACK");
    program.close_stdin();
    assert_eq!(program.exit_code(), Some(0), "{}", program.messages);
    assert!(!program.messages.contains("cn_serial_error"));
    assert_eq!(
        ppk2.commands.join().unwrap(),
        [
            &[0x07][..],
            &[0x19],
            &[0x11, 2],
            // 3000 mV
            &[0x0d, 0x0b, 0xb8],
            &[0x0c, 0],
            &[0x06],
            &[0x0c, 1],
            &[0x0c, 0],
            &[0x07],
        ]
    );

    let read = |file: &str| fs::read_to_string(dir.join(file)).unwrap();
    let consumption = read("consumption.jsonl");
    assert!(consumption.lines().count() >= 24 * 20);
    for line in consumption.lines() {
        for (key, expected) in [
            ("power", 0.031_485),
            ("voltage", 3.0),
            ("current", 0.010_495),
            ("power_min", 0.03),
            ("power_max", 0.032_97),
            ("current_min", 0.01),
            ("current_max", 0.010_99),
        ] {
            assert!((value(line, key) - expected).abs() < 1e-8, "{line}");
        }
    }
    let rows = read("consumption.oml");
    let rows = rows
        .lines()
        .filter(|l| l.contains('\t'))
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), consumption.lines().count());
    assert!(
        rows.iter()
            .all(|row| row.ends_with("\t0.031485\t3.000000\t0.010495"))
    );
    // each line in its turn, up then down; D1 was not asked
    let events = read("event.jsonl");
    for name in ["gpio0", "gpio2"] {
        let values = events
            .lines()
            .filter(|l| l.contains(&format!("\"name\":\"{name}\"")))
            .map(|l| value(l, "value") as u32)
            .collect::<Vec<_>>();
        assert!(values.len() >= 9, "{name}: {values:?}");
        assert!(
            values.windows(2).all(|v| v[0] != v[1]),
            "{name}: {values:?}"
        );
    }
    assert!(!events.contains("gpio1"));

    let records = common::session(&records);
    let Record::Hello { node, .. } = &records[0] else {
        panic!("{:?}", records[0]);
    };
    // no -n option: the name of the host
    let hostname = fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
    assert_eq!(node, hostname.trim());
    assert_same_measures(&records, &consumption);
}

/// The measures of the collector are the ones of the file, dated within the
/// 2 us allowed in a block
fn assert_same_measures(records: &[Record], file: &str) {
    let mut lines = file.lines();
    for record in records {
        let Record::Sampled(block) = record else {
            continue;
        };
        for i in 0..block.current.len() {
            let line = lines.next().unwrap();
            let (sec, usec) = block.time(i);
            let time = |line: &str| value(line, "timestamp_s") * 1e6 + value(line, "timestamp_us");
            let got =
                format_consumption_min_max(false, sec, usec, block.values(i), block.min_max(i));
            assert!((time(&got) - time(line)).abs() <= 2.0, "{got}{line}");
            let values = |line: &str| {
                line[line.find("\"power\"").unwrap()..]
                    .trim_end()
                    .to_string()
            };
            assert_eq!(values(&got), values(line));
        }
    }
    assert_eq!(lines.next(), None);
}

/// The next event compared with the closest true one, D0 moving every 20 ms
/// from the start: distance in seconds, same value (up, then down)
fn next_event(program: &mut Program, start: f64) -> (f64, bool) {
    loop {
        let message = program.message().unwrap();
        if let Some(event) = message.strip_prefix("measures_debug: event ") {
            let (time, value) = event.split_once(' ').unwrap();
            let moves = (time.parse::<f64>().unwrap() - start) / 0.02;
            let up = moves.round() as u64 % 2 == 1;
            let same = value == if up { "1 gpio0" } else { "0 gpio0" };
            return ((moves - moves.round()) * 0.02, same);
        }
    }
}

/// D7 driven by a pulse per second: the samples are dated within some us, no
/// longer by the time of their read. The losses that the counter of the
/// samples can't tell (multiples of 64) are seen at the next pulse
#[test]
fn dated_and_counted_by_the_pps() {
    let ppk2 = FakePpk2::new(metadata(), |n, second| {
        // 100 ms high, and noise of three samples in the middle
        let high = second < 0.1 || (0.5..0.50003).contains(&second);
        Inputs {
            adc: 1000,
            logic: (n / 2000 % 2) as u8 | if high { D7 } else { 0 },
        }
    });
    let mut program = start(&ppk2, &["-d", "--pps"]);
    program.wait_for("cn_serial_ready");
    let start = ppk2.start.recv_timeout(TIMEOUT).unwrap();
    program.send("start dc\nconfig_gpio start gpio0\n");
    // events in a row off by `late` seconds, within 50 us
    let mut wait = |late: f64, events: usize| {
        let since = Instant::now();
        let mut row = 0;
        while row < events {
            let (error, same_value) = next_event(&mut program, start);
            let error = error - late;
            row = if error.abs() < 50e-6 { row + 1 } else { 0 };
            assert!(same_value || row < 3, "wrong value of an event");
            assert!(since.elapsed() < TIMEOUT, "{} us", error * 1e6);
        }
    };
    wait(0.0, 10);
    // seen by the counter: the next samples keep their dates
    ppk2.lose.store(10, Ordering::Relaxed);
    wait(0.0, 10);
    // not seen: dated 1.28 ms early up to the next pulse
    ppk2.lose.store(128, Ordering::Relaxed);
    wait(-1.28e-3, 3);
    wait(0.0, 10);
    program.close_stdin();
    assert_eq!(program.exit_code(), Some(0));
    let errors = program.messages.lines().filter(|l| l.contains("error"));
    let errors: Vec<&str> = errors.collect();
    let [missing, noise, lost] = errors[..] else {
        panic!("{errors:?}");
    };
    assert_eq!(
        missing,
        "cn_serial_error: USB stream: 128 samples missing, 0 samples repeated (seen on the D7 \
         pulses)"
    );
    assert!(!noise.contains(" 0 extra rising edges"), "{noise}");
    assert!(noise.contains(" 0 pulses not matching"), "{noise}");
    assert_eq!(lost, "cn_serial_error: samples lost 138");
}

#[test]
fn nothing_sent_any_more() {
    let dir = common::output_dir("ppk2-silent");
    let ppk2 = FakePpk2::new(metadata(), |_, _| Inputs {
        adc: 1000,
        logic: 0,
    });
    let file = format!("consumption={}/consumption.jsonl", dir.display());
    let mut program = start(&ppk2, &["-d", "-j", &file]);
    program.wait_for("cn_serial_ready");
    program.send("config_consumption_measure start 3.3V p 0 v 0 c 1 -p 1000 -a 1\n");
    program.wait_for("config_consumption_measure ACK");
    for _ in 0..50 {
        program.message().unwrap();
    }
    ppk2.silent.store(true, Ordering::Relaxed);
    assert_eq!(program.exit_code(), Some(1));
    let last = program.messages.lines().last().unwrap();
    assert_eq!(
        last,
        "cn_serial_error: PPK2 sent nothing for 2 s, device disconnected?"
    );
    assert_last_measure(&dir, &program.messages);
}

#[test]
fn unplugged() {
    let ppk2 = FakePpk2::new(metadata(), |_, _| Inputs {
        adc: 1000,
        logic: 0,
    });
    let mut program = start(&ppk2, &[]);
    program.wait_for("cn_serial_ready");
    ppk2.unplugged.store(true, Ordering::Relaxed);
    assert_eq!(program.exit_code(), Some(1));
    // the read is stopped by an error, or the next ones are empty
    let last = program.messages.lines().last().unwrap();
    assert!(
        [
            "cn_serial_error: Error serial read: Input/output error (os error 5)",
            "cn_serial_error: PPK2 sent nothing for 2 s, device disconnected?",
        ]
        .contains(&last),
        "{last}"
    );
}

/// The gateway is told that its commands are not done
#[test]
fn commands_refused_once_unplugged() {
    let ppk2 = FakePpk2::new(metadata(), |_, _| Inputs {
        adc: 1000,
        logic: 0,
    });
    let mut program = start(&ppk2, &[]);
    program.wait_for("cn_serial_ready");
    // not during a read: the next ones are empty for sure
    program.pause();
    ppk2.unplugged.store(true, Ordering::Relaxed);
    ppk2.commands.join().unwrap();
    program.send("start dc\n");
    program.signal(libc::SIGCONT);
    program.wait_for("cn_serial_error: start: Input/output error (os error 5)");
    program.wait_for("start NACK");
    program.wait_for("cn_serial_error: PPK2 sent nothing for 2 s, device disconnected?");
    assert_eq!(program.exit_code(), Some(1));
}

/// D7 not wired, only noise on it: told once, the samples are dated by their
/// reads
#[test]
fn no_pulse_on_d7() {
    let ppk2 = FakePpk2::new(metadata(), |n, _| Inputs {
        adc: 1000,
        logic: if n % 50_000 < 3 { D7 } else { 0 },
    });
    let mut program = start(&ppk2, &["--pps"]);
    program.wait_for("cn_serial_ready");
    let start = Instant::now();
    program.send("start dc\n");
    program.wait_for("start ACK");
    let mut messages = [(); 2].map(|()| program.message().unwrap());
    let took = start.elapsed().as_secs_f64();
    assert!((10.0..20.0).contains(&took), "{took} s: {messages:?}");
    messages.sort();
    let [noise, no_pulse] = messages;
    assert!(
        noise.ends_with(
            " extra rising edges ignored, 0 pulses not matching the sample count (no sample lost)"
        ),
        "{noise}"
    );
    assert_eq!(
        no_pulse,
        "cn_serial_error: D7: no pulse for 10 s, samples dated by the USB reads, some ms late"
    );
    program.close_stdin();
    assert_eq!(program.exit_code(), Some(0));
}

/// The last measure printed is the last one of the file, whole
fn assert_last_measure(dir: &Path, messages: &str) {
    let file = fs::read_to_string(dir.join("consumption.jsonl")).unwrap();
    let last = file.strip_suffix("}\n").unwrap().lines().last().unwrap();
    let time = |key| value(&format!("{last}}}"), key);
    let printed = format!(
        "consumption_measure {}.{:06} ",
        time("timestamp_s"),
        time("timestamp_us")
    );
    let mut measures = messages.lines().filter(|l| l.contains("consumption_"));
    assert!(measures.next_back().unwrap().contains(&printed), "{last}");
}

/// Stopped by the gateway, its pulse line missing: only the dates need it
#[test]
fn stopped_by_a_signal() {
    let dir = common::output_dir("ppk2-sigterm");
    let ppk2 = FakePpk2::new(metadata(), |_, _| Inputs {
        adc: 1000,
        logic: 0,
    });
    let file = format!("consumption={}/consumption.jsonl", dir.display());
    let pulses = ["--pulse-line", "17", "--chip", "/dev/null"];
    let mut program = start(&ppk2, &[&["-d", "-j", &file][..], &pulses].concat());
    program.wait_for("cn_serial_ready");
    program.send("config_consumption_measure start 3.3V p 0 v 0 c 1 -p 1000 -a 1\n");
    program.wait_for("config_consumption_measure ACK");
    for _ in 0..50 {
        program.message().unwrap();
    }
    program.signal(libc::SIGTERM);
    assert_eq!(program.exit_code(), Some(0));
    assert!(
        program
            .messages
            .contains("cn_serial_error: pulse line /dev/null 17: "),
        "{}",
        program.messages
    );
    assert_last_measure(&dir, &program.messages);
    assert_eq!(ppk2.commands.join().unwrap().last().unwrap(), &[0x07]);
}

#[test]
fn refused_at_start() {
    let no_gain = metadata().replace("GI3", "XX3");
    for (options, metadata, code, message) in [
        (&["--mv", "100"][..], metadata(), 1, "source 100 mV out of "),
        (&[], no_gain, 1, "metadata: no value for gi3"),
        (&[], String::new(), 1, "no END in the metadata"),
        (
            &["-j", "event=/nonexistent/e.jsonl"],
            metadata(),
            1,
            "Could not start the measures outputs",
        ),
        (&["--pps", "--pulse-line", "17"], metadata(), 2, "--pps: "),
    ] {
        let ppk2 = FakePpk2::new(metadata, |_, _| Inputs { adc: 0, logic: 0 });
        let mut program = start(&ppk2, options);
        assert_eq!(program.exit_code(), Some(code), "{}", program.messages);
        let message = format!("cn_serial_error: {message}");
        assert!(program.messages.contains(&message), "{}", program.messages);
    }
    let mut program = Program::start(["--backend", "ppk2", "-t", "/nonexistent/tty"]);
    assert_eq!(program.exit_code(), Some(1));
    assert_eq!(
        program.messages,
        "cn_serial_error: /nonexistent/tty: No such file or directory (os error 2)\n"
    );
}
