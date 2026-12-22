// SPDX-FileCopyrightText: 2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! The program compared with the C one. It gets the bytes of a control node
//! through a pseudo terminal, as on a gateway, and must give what the C
//! program gave for them (tests/captures/README.md): the measure files, the
//! stream, the messages, the commands sent to the control node. The measures
//! collector must get the same measures as the files.

use std::ffi::CStr;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use control_node_serial::outputs::collector_protocol::{
    CURRENT, POWER, Record, VOLTAGE, read_record, write_record,
};
use control_node_serial::outputs::json;

const STREAMS: [&str; 4] = ["consumption", "radio", "sniffer", "event"];
/// Longest wait for the program: it is stuck past it
const TIMEOUT: Duration = Duration::from_secs(30);

#[test]
fn m3_node() {
    compare_with_c("m3-105");
}

#[test]
fn a8_node() {
    compare_with_c("a8-2");
}

#[test]
fn events_and_invalid_frames() {
    compare_with_c("made-up");
}

fn compare_with_c(name: &str) {
    let capture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/captures")
        .join(name);
    let out = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&out);
    fs::create_dir_all(&out).unwrap();
    let collected = run(&capture, &out);

    let expected = |file: &str| fs::read_to_string(capture.join("expected").join(file)).unwrap();
    // no file for a stream without measures, an empty one from liboml2
    let written = |file: &str| fs::read_to_string(out.join(file)).unwrap_or_default();
    for stream in STREAMS {
        for file in [format!("{stream}.oml"), format!("{stream}.jsonl")] {
            assert_same_lines(&file, &written(&file), &expected(&file));
        }
        assert_same_lines(
            &format!("{stream} measures of the collector"),
            &json_lines(&collected, stream),
            &expected(&format!("{stream}.jsonl")),
        );
    }
    for file in ["stream.jsonl", "stderr.txt"] {
        assert_same_lines(file, &written(file), &expected(file));
    }
    let commands = |dir: &Path| without_time(fs::read(dir.join("serial.bin")).unwrap());
    assert_eq!(
        commands(&out),
        commands(&capture.join("expected")),
        "commands sent"
    );
}

/// Run the program on a capture, all that it gives written in `out`; the
/// records its measures collector got
fn run(capture: &Path, out: &Path) -> Vec<Record> {
    let read = |file: &str| fs::read(capture.join(file)).unwrap();
    let options = String::from_utf8(read("options.txt")).unwrap();
    let (mut terminal, tty_path) = open_terminal();
    let streaming = TcpListener::bind("127.0.0.1:0").unwrap();
    let collector = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = |listener: &TcpListener| listener.local_addr().unwrap().to_string();
    // a socket instead of a pipe, for its timeout
    let (stderr, program_stderr) = UnixStream::pair().unwrap();
    stderr.set_read_timeout(Some(TIMEOUT)).unwrap();
    let oml_config = out.join("oml.xml");
    fs::write(&oml_config, oml_xml(out)).unwrap();

    let mut program = Command::new(env!("CARGO_BIN_EXE_control_node_serial_interface"))
        .args(["-t", &tty_path, "-s", &address(&streaming)])
        .args(["-m", &address(&collector), "-n", "node"])
        .arg("-c")
        .arg(oml_config)
        .args(STREAMS.map(|s| format!("-j{s}={}/{s}.jsonl", out.display())))
        .args(options.split_whitespace())
        .stdin(Stdio::piped())
        .stderr(OwnedFd::from(program_stderr))
        .spawn()
        .unwrap();
    let (tx, records) = mpsc::channel();
    thread::spawn(move || tx.send(collect(&collector)));

    let mut stdin = program.stdin.take().unwrap();
    let mut stderr = BufReader::new(stderr);
    let mut messages = String::new();
    read_until(&mut stderr, &mut messages, "cn_serial_ready");
    stdin.write_all(&read("commands.txt")).unwrap();
    let last_command = "cn_serial_error: Invalid command: 'last command'";
    read_until(&mut stderr, &mut messages, last_command);
    let mut serial = terminal.try_clone().unwrap();
    let bytes = read("control_node.bin");
    let sender = thread::spawn(move || serial.write_all(&bytes));
    read_until(&mut stderr, &mut messages, "stop ACK");
    sender.join().unwrap().unwrap();

    // the program ends with its stdin
    drop(stdin);
    stderr.read_to_string(&mut messages).unwrap();
    assert!(program.wait().unwrap().success(), "{messages}");
    fs::write(out.join("stderr.txt"), messages).unwrap();

    // what it wrote is still in the terminal, then a read fails: closed
    let mut sent = Vec::new();
    let _ = terminal.read_to_end(&mut sent);
    fs::write(out.join("serial.bin"), sent).unwrap();

    // it connected at its start or never
    streaming.set_nonblocking(true).unwrap();
    let (mut stream, _) = streaming.accept().expect("no connection to the stream");
    let mut lines = String::new();
    stream.read_to_string(&mut lines).unwrap();
    fs::write(out.join("stream.jsonl"), lines).unwrap();

    records
        .recv_timeout(TIMEOUT)
        .expect("no session at the collector")
}

/// A pseudo terminal: our side, and the path of the serial port of the program
fn open_terminal() -> (File, String) {
    let ours = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/ptmx")
        .unwrap();
    let fd = ours.as_raw_fd();
    let mut path = [0; 64];
    // SAFETY: open terminal, buffer and its length
    let ready = unsafe {
        libc::grantpt(fd) == 0
            && libc::unlockpt(fd) == 0
            && libc::ptsname_r(fd, path.as_mut_ptr(), path.len()) == 0
    };
    assert!(ready, "pseudo terminal");
    // SAFETY: ptsname_r ended the path with a NUL
    let path = unsafe { CStr::from_ptr(path.as_ptr()) };
    (ours, path.to_str().unwrap().to_string())
}

fn oml_xml(out: &Path) -> String {
    let collects = STREAMS.map(|s| {
        format!(
            "<collect url='file:{}/{s}.oml' encoding='text'>\
             <stream name='{s}' mp='{s}' samples='1' /></collect>",
            out.display()
        )
    });
    format!("<omlc id='node' exp_id='1'>{}</omlc>", collects.concat())
}

/// Read the messages up to `last`, a whole line
fn read_until(stderr: &mut impl BufRead, messages: &mut String, last: &str) {
    loop {
        let start = messages.len();
        match stderr.read_line(messages) {
            Ok(n) if n > 0 => {
                if messages[start..].trim_end() == last {
                    return;
                }
            }
            other => panic!("no '{last}' ({other:?}) after:\n{messages}"),
        }
    }
}

/// A measures collector: the records of one session, all of them accepted
fn collect(listener: &TcpListener) -> Vec<Record> {
    let (mut gateway, _) = listener.accept().unwrap();
    let mut buf = Vec::new();
    let hello = read_record(&mut gateway, &mut buf).unwrap();
    assert!(matches!(hello, Some(Record::Hello { .. })), "{hello:?}");
    write_record(&mut gateway, &Record::Welcome(0)).unwrap();
    let mut records = Vec::new();
    loop {
        match read_record(&mut gateway, &mut buf).unwrap() {
            Some(Record::End) => break,
            Some(record) => records.push(record),
            None => panic!("closed without an end record"),
        }
    }
    write_record(&mut gateway, &Record::End).unwrap();
    records
}

/// The measures of a stream in the records, as in its JSON lines file
fn json_lines(records: &[Record], stream: &str) -> String {
    let time = |sec: u32, usec: u32, dt: u32| {
        let usec = u64::from(usec) + u64::from(dt);
        (sec + (usec / 1_000_000) as u32, (usec % 1_000_000) as u32)
    };
    let mut lines = String::new();
    for record in records {
        match record {
            Record::Consumption(b) if stream == "consumption" => {
                for (dt, values) in &b.measures {
                    let (sec, usec) = time(b.sec, b.usec, *dt);
                    let mut values = values.iter().map(|v| f64::from(*v));
                    let [p, v, c] = [POWER, VOLTAGE, CURRENT].map(|field| {
                        if b.fields & field == 0 {
                            f64::NAN
                        } else {
                            values.next().unwrap()
                        }
                    });
                    lines += &json::format_consumption(false, sec, usec, p, v, c);
                }
            }
            Record::Radio {
                sec,
                usec,
                measures,
            } if stream == "radio" => {
                for (dt, channel, rssi) in measures {
                    let (sec, usec) = time(*sec, *usec, *dt);
                    lines +=
                        &json::format_radio(false, sec, usec, (*channel).into(), (*rssi).into());
                }
            }
            Record::Sniffer {
                sec,
                usec,
                channel,
                rssi,
                lqi,
                crc_ok,
                length,
            } if stream == "sniffer" => {
                lines += &json::format_sniffer(
                    false,
                    *sec,
                    *usec,
                    (*channel).into(),
                    (*rssi).into(),
                    (*lqi).into(),
                    *crc_ok,
                    (*length).into(),
                );
            }
            Record::Event {
                sec,
                usec,
                value,
                name,
            } if stream == "event" => {
                lines += &json::format_event(false, *sec, *usec, *value, name);
            }
            Record::Loss { .. } => panic!("measures lost: {record:?}"),
            _ => {}
        }
    }
    lines
}

/// The commands with the time of set_time (80 09 20, seconds, microseconds)
/// left out
fn without_time(mut commands: Vec<u8>) -> Vec<u8> {
    if let Some(at) = commands.windows(3).position(|w| w == [0x80, 9, 0x20]) {
        commands[at + 3..at + 11].fill(0);
    }
    commands
}

/// What a line says in any run, None for a line of some runs only
fn in_any_run(line: &str) -> Option<&str> {
    if line.starts_with("start-time: ") {
        return None;
    }
    // the port of the sniffer server, taken by the program of another test
    if line == "cn_serial_error: error bind failed" {
        return None;
    }
    // the delay of the control node, from the time of the command
    if let Some(delay) = line.strip_prefix("config_ack set_time ") {
        let delay: f64 = delay.parse().unwrap();
        assert!((0.0..60.0).contains(&delay), "{line}");
        return Some("config_ack set_time");
    }
    // the first column of the OML files: time since the program started
    Some(line.split_once('\t').map_or(line, |(_, measure)| measure))
}

/// `?` in the expected lines: a character lost by liboml2
fn assert_same_lines(name: &str, got: &str, expected: &str) {
    let got: Vec<&str> = got.lines().filter_map(in_any_run).collect();
    let expected: Vec<&str> = expected.lines().filter_map(in_any_run).collect();
    for (n, (g, e)) in got.iter().zip(&expected).enumerate() {
        let same = g.len() == e.len() && g.bytes().zip(e.bytes()).all(|(g, e)| g == e || e == b'?');
        assert!(same, "{name}, line {}:\n{g}\ninstead of\n{e}", n + 1);
    }
    assert_eq!(got.len(), expected.len(), "{name}: number of lines");
}
