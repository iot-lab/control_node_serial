// SPDX-FileCopyrightText: 2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! How the program of the M3 and A8 control nodes ends, or doesn't start:
//! what the gateway sees, and the measures already received in the files

use std::fs::{self, File};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::common::{self, Program, TIMEOUT};

/// Exit code and messages of a program that can't start
fn refused(args: &[&str]) -> (Option<i32>, String) {
    let mut program = Program::start(args);
    let code = program.exit_code();
    (code, std::mem::take(&mut program.messages))
}

#[test]
fn wrong_arguments() {
    for args in [&["-x"][..], &["-t"], &["--backend", "ppk3"], &["-p", "0"]] {
        let (code, messages) = refused(args);
        assert_eq!(code, Some(22), "{args:?}: {messages}");
        assert!(messages.contains("Usage: "), "{args:?}: {messages}");
    }
}

#[test]
fn no_serial_port() {
    let (code, messages) = refused(&["-t", "/nonexistent/tty"]);
    assert_eq!(code, Some(255));
    assert_eq!(
        messages,
        "cn_serial_error: Could not open /nonexistent/tty\n\
         cn_serial_error: Could not open and configure TTY /nonexistent/tty\n"
    );
    // a file that is not a serial port
    let (code, messages) = refused(&["-t", "/dev/null"]);
    assert_eq!(code, Some(255));
    assert_eq!(
        messages,
        "cn_serial_error: Error in tcflush: Inappropriate ioctl for device\n\
         cn_serial_error: Could not open and configure TTY /dev/null\n"
    );
}

#[test]
fn file_that_cannot_be_written() {
    let (_terminal, tty) = common::open_terminal();
    let (code, messages) = refused(&["-t", &tty, "-j", "radio=/nonexistent/r.jsonl"]);
    assert_eq!(code, Some(255));
    assert_eq!(
        messages,
        "cn_serial_error: Could not open radio file /nonexistent/r.jsonl: No such file or \
         directory\ncn_serial_error: Could not start the measures outputs\n"
    );
}

/// The OML files are left out, the gateway gets the others
#[test]
fn oml_configuration_that_cannot_be_read() {
    let dir = common::output_dir("no-oml");
    let (mut terminal, tty) = common::open_terminal();
    let mut args = common::file_options(&dir);
    fs::remove_file(dir.join("oml.xml")).unwrap();
    args.extend(["-t".into(), tty]);
    let mut program = Program::start(args);
    program.wait_for("cn_serial_error: omlc_init failed: -1: No such file or directory");
    program.wait_for("cn_serial_ready");
    terminal.write_all(&capture("control_node.bin")).unwrap();
    program.wait_for("stop ACK");
    program.close_stdin();
    assert_eq!(program.exit_code(), Some(0), "{}", program.messages);
    assert_files_complete(&dir);
    assert!(!dir.join("consumption.oml").exists());
}

fn capture_path(file: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/captures/m3-105")
        .join(file)
}

fn capture(file: &str) -> Vec<u8> {
    fs::read(capture_path(file)).unwrap()
}

/// The JSON lines files are the ones of the C program for the whole capture
fn assert_files_complete(dir: &Path) {
    for file in ["consumption.jsonl", "radio.jsonl", "sniffer.jsonl"] {
        let got = fs::read_to_string(dir.join(file)).unwrap();
        let expected = capture(&format!("expected/{file}"));
        assert_eq!(got.into_bytes(), expected, "{file}");
    }
}

/// A session that got the whole capture and is still running
fn session(name: &str) -> (PathBuf, Program, File) {
    let dir = common::output_dir(name);
    let (mut terminal, tty) = common::open_terminal();
    let mut args = common::file_options(&dir);
    args.extend(["-t".into(), tty]);
    let mut program = Program::start(args);
    program.wait_for("cn_serial_ready");
    terminal.write_all(&capture("control_node.bin")).unwrap();
    program.wait_for("stop ACK");
    (dir, program, terminal)
}

#[test]
fn stopped_by_a_signal() {
    for (name, signal) in [("sigterm", libc::SIGTERM), ("sigint", libc::SIGINT)] {
        let (dir, mut program, _terminal) = session(name);
        program.signal(signal);
        assert_eq!(program.exit_code(), Some(0), "{}", program.messages);
        assert_files_complete(&dir);
    }
}

#[test]
fn serial_port_gone() {
    let (dir, mut program, terminal) = session("unplugged");
    drop(terminal);
    assert_eq!(program.exit_code(), Some(1));
    assert!(
        program.messages.contains(": Serial read returned "),
        "{}",
        program.messages
    );
    assert_files_complete(&dir);
}

/// The gateway kills the program 5 s after a SIGTERM: it must end before,
/// even blocked in the write of a message that nobody reads
#[test]
fn ends_with_messages_not_read() {
    let (mut terminal, tty) = common::open_terminal();
    let mut program = Command::new(env!("CARGO_BIN_EXE_control_node_serial_interface"))
        .args(["-d", "-t", &tty])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let messages = program.stderr.as_ref().unwrap().as_raw_fd();
    let unread = || {
        let mut n: libc::c_int = 0;
        // SAFETY: open pipe, valid pointer to an int
        assert_eq!(unsafe { libc::ioctl(messages, libc::FIONREAD, &mut n) }, 0);
        n
    };
    // SAFETY: plain call on an open pipe
    assert_eq!(
        unsafe { libc::fcntl(messages, libc::F_SETPIPE_SZ, 4096) },
        4096
    );
    let wait_for = |size: i32| {
        let start = Instant::now();
        while unread() < size {
            assert!(start.elapsed() < TIMEOUT, "{} bytes of messages", unread());
            thread::sleep(Duration::from_millis(5));
        }
    };
    wait_for("cn_serial_ready\n".len() as i32);
    // the measures printed take 33 kB: no room for the next one
    terminal.write_all(&capture("control_node.bin")).unwrap();
    wait_for(4000);
    // SAFETY: plain call, the child is not waited yet
    assert_eq!(unsafe { libc::kill(program.id() as i32, libc::SIGTERM) }, 0);
    let sent = Instant::now();
    let mut status = None;
    while status.is_none() && sent.elapsed() < Duration::from_secs(4) {
        thread::sleep(Duration::from_millis(10));
        status = program.try_wait().unwrap();
    }
    let _ = program.kill();
    let _ = program.wait();
    let status = status.expect("still running 4 s after the signal");
    assert_eq!(status.code(), Some(0));
}
