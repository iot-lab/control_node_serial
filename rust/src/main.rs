// SPDX-FileCopyrightText: 2015-2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! control_node_serial_interface: commands on stdin, answers and messages
//! on stderr, the control node of `--backend`: the IoT-LAB one on its serial
//! port (here, the default) or a PPK2 (`ppk2::backend`)

use std::io::{BufRead, Read, Write};
use std::process::ExitCode;
use std::sync::{Arc, Mutex, OnceLock, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use control_node_serial::args::Backend;
use control_node_serial::commands::{SetTimeRef, parse_cmd};
use control_node_serial::frame::FrameParser;
use control_node_serial::measures::Decoder;
use control_node_serial::outputs::{Outputs, strerror};
use control_node_serial::sniffer::{SNIFFER_PORT, SnifferServer};
use control_node_serial::{args, ppk2, print_error, print_msg, serial};

/// Wait for the outputs at exit, below the 5 s after which the gateway kills
const EXIT_LOCK_TIMEOUT: Duration = Duration::from_secs(2);

static OUTPUTS: OnceLock<Arc<Mutex<Outputs>>> = OnceLock::new();

/// Exit with the outputs flushed and closed, from any thread (the atexit
/// handler of the C code)
fn exit(code: i32) -> ! {
    if let Some(outputs) = OUTPUTS.get() {
        // The reader thread holds the lock while it writes a measure, and
        // that write blocks when nobody reads stderr: wait for the lock a
        // limited time, then exit without the flush rather than hang
        let deadline = Instant::now() + EXIT_LOCK_TIMEOUT;
        loop {
            match outputs.try_lock() {
                Ok(mut o) => {
                    o.stop();
                    break;
                }
                // a panicked holder leaves the lock poisoned: close anyway
                Err(TryLockError::Poisoned(e)) => {
                    e.into_inner().stop();
                    break;
                }
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(TryLockError::WouldBlock) => break,
            }
        }
    }
    // no stderr flush: unbuffered, and its lock may be held by a blocked write
    std::process::exit(code);
}

/// SIGTERM and SIGINT are blocked in every thread and waited by one: the
/// outputs are closed there, not in a signal handler
fn block_exit_signals() -> Result<libc::sigset_t, ()> {
    // SAFETY: sigset operations on a local set
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        if libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) != 0 {
            return Err(());
        }
        Ok(set)
    }
}

fn wait_exit_signals(set: libc::sigset_t) {
    thread::spawn(move || {
        let mut sig = 0;
        // SAFETY: valid set and output pointer
        unsafe { libc::sigwait(&set, &mut sig) };
        exit(0);
    });
}

fn read_commands(mut serial: std::fs::File, set_time: SetTimeRef) {
    print_msg("cn_serial_ready\n");
    let stdin = std::io::stdin();
    let mut lock = stdin.lock();
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match lock.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        // last character removed, the new line if there is one
        buf.pop();
        let line = String::from_utf8_lossy(&buf);
        match parse_cmd(&line, &set_time) {
            Some(frame) => {
                let _ = serial.write(&frame);
            }
            None => print_error(&format!("Invalid command: '{line}'\n")),
        }
    }
    exit(0);
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().collect();
    let program = argv
        .first()
        .cloned()
        .unwrap_or_else(|| "control_node_serial_interface".into());
    match args::split_backend(&program, argv.get(1..).unwrap_or_default()) {
        Ok((Backend::Iotlab, options)) => iotlab(&program, options),
        Ok((Backend::Ppk2, options)) => ExitCode::from(ppk2::backend::main(options.to_vec()) as u8),
        Err(code) => ExitCode::from(code as u8),
    }
}

/// The IoT-LAB control node, until its serial port or stdin closes
fn iotlab(program: &str, options: &[String]) -> ExitCode {
    let a = match args::parse(program, options) {
        Ok(a) => a,
        Err(code) => return ExitCode::from(code as u8),
    };
    let mut serial = match serial::configure_tty(&a.tty_path) {
        Ok(f) => f,
        Err(_) => {
            print_error(&format!(
                "Could not open and configure TTY {}\n",
                a.tty_path
            ));
            return ExitCode::from(255);
        }
    };
    let Ok(signals) = block_exit_signals() else {
        print_error("Could not handle exit signals\n");
        return ExitCode::from(255);
    };
    let outputs = match Outputs::start(
        a.print_measures,
        a.oml_config.as_deref(),
        &a.json_paths,
        a.socket_addr.as_deref(),
        a.stream_period_ms,
    ) {
        Ok(mut o) => {
            if let Some(addr) = &a.collector {
                let node = a.node.clone().unwrap_or_else(control_node_serial::hostname);
                o.add_collector(addr, &node, a.stream_period_ms, a.source);
            }
            Arc::new(Mutex::new(o))
        }
        Err(()) => {
            print_error("Could not start the measures outputs\n");
            return ExitCode::from(255);
        }
    };
    let _ = OUTPUTS.set(outputs.clone());
    if a.collector.is_some() {
        // the last block goes out even when the measures stop
        let o = outputs.clone();
        thread::spawn(move || {
            loop {
                thread::sleep(Duration::from_millis(100));
                if let Ok(mut o) = o.lock() {
                    o.tick();
                }
            }
        });
    }
    wait_exit_signals(signals);

    let set_time: SetTimeRef = Arc::new(Mutex::new(None));
    let writer = match serial.try_clone() {
        Ok(w) => w,
        Err(e) => {
            print_error(&format!(
                "Could not open and configure TTY {}: {}\n",
                a.tty_path,
                strerror(&e)
            ));
            exit(255);
        }
    };
    let st = set_time.clone();
    thread::spawn(move || read_commands(writer, st));
    let sniffer = SnifferServer::start(SNIFFER_PORT);

    let mut decoder = Decoder::new(outputs, sniffer, set_time);
    let mut parser = FrameParser::new();
    let mut rx = [0u8; 2048];
    loop {
        match serial.read(&mut rx) {
            Ok(n) if n > 0 => parser.parse(&rx[..n], &mut |data, len| decoder.decode(data, len)),
            Ok(n) => {
                print_error(&format!("Exit {program}: Serial read returned {n}\n"));
                exit(1);
            }
            Err(e) => {
                print_error(&format!("Error serial read: {}\n", strerror(&e)));
                print_error(&format!("Exit {program}: Serial read returned -1\n"));
                exit(1);
            }
        }
    }
}
