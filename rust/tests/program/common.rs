// SPDX-FileCopyrightText: 2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! The program run as the gateway does: the control node on a pseudo
//! terminal, the commands on its stdin, its messages read on its stderr

use std::ffi::{CStr, OsStr};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use control_node_serial::outputs::collector_protocol::{Record, read_record, write_record};

pub const STREAMS: [&str; 4] = ["consumption", "radio", "sniffer", "event"];
/// Longest wait for the program: it is stuck past it
pub const TIMEOUT: Duration = Duration::from_secs(30);

/// The running program, killed if the test fails before its end
pub struct Program {
    child: Child,
    stdin: Option<ChildStdin>,
    stderr: BufReader<UnixStream>,
    /// All the messages read
    pub messages: String,
}

impl Program {
    pub fn start(args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Program {
        // a socket instead of a pipe, for its timeout
        let (stderr, theirs) = UnixStream::pair().unwrap();
        stderr.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_control_node_serial_interface"))
            .args(args)
            .stdin(Stdio::piped())
            .stderr(OwnedFd::from(theirs))
            .spawn()
            .unwrap();
        Program {
            stdin: child.stdin.take(),
            child,
            stderr: BufReader::new(stderr),
            messages: String::new(),
        }
    }

    pub fn send(&mut self, commands: impl AsRef<[u8]>) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(commands.as_ref()).unwrap();
    }

    /// The next message, None once the program ended
    pub fn message(&mut self) -> Option<String> {
        let start = self.messages.len();
        match self.stderr.read_line(&mut self.messages) {
            Ok(0) => None,
            Ok(_) => Some(self.messages[start..].trim_end().to_string()),
            Err(e) => panic!("no message ({e}) after:\n{}", self.messages),
        }
    }

    /// Read the messages up to `last`, a whole line
    pub fn wait_for(&mut self, last: &str) {
        let start = Instant::now();
        while let Some(message) = self.message() {
            if message == last {
                return;
            }
            assert!(start.elapsed() < TIMEOUT, "still no '{last}'");
        }
        panic!("ended without '{last}':\n{}", self.messages);
    }

    pub fn signal(&self, signal: libc::c_int) {
        // SAFETY: plain call, the child is not waited yet
        assert_eq!(unsafe { libc::kill(self.child.id() as i32, signal) }, 0);
    }

    /// Stop the program where it is, up to a SIGCONT
    pub fn pause(&self) {
        self.signal(libc::SIGSTOP);
        let mut status = 0;
        // SAFETY: plain call, the child is not waited yet
        let pid = unsafe { libc::waitpid(self.child.id() as i32, &mut status, libc::WUNTRACED) };
        assert!(pid > 0 && libc::WIFSTOPPED(status), "{status:#x}");
    }

    /// The end of the session for the program
    pub fn close_stdin(&mut self) {
        self.stdin = None;
    }

    /// Exit code of the program, once it ended, all its messages read
    pub fn exit_code(&mut self) -> Option<i32> {
        let start = Instant::now();
        while self.message().is_some() {
            assert!(start.elapsed() < TIMEOUT, "still running");
        }
        self.child.wait().unwrap().code()
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// An empty directory for the files of a test
pub fn output_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A pseudo terminal: our side, and the path of the serial port of the program
pub fn open_terminal() -> (File, String) {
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

/// Options for all the measure files of a session in `dir`
pub fn file_options(dir: &Path) -> Vec<String> {
    let collects = STREAMS.map(|s| {
        format!(
            "<collect url='file:{}/{s}.oml' encoding='text'>\
             <stream name='{s}' mp='{s}' samples='1' /></collect>",
            dir.display()
        )
    });
    let oml = dir.join("oml.xml");
    let xml = format!("<omlc id='node' exp_id='1'>{}</omlc>", collects.concat());
    fs::write(&oml, xml).unwrap();
    let mut options = vec!["-c".to_string(), oml.display().to_string()];
    for s in STREAMS {
        options.extend(["-j".to_string(), format!("{s}={}/{s}.jsonl", dir.display())]);
    }
    options
}

/// A measures collector: its address, then the records of one session as they
/// come, all of them accepted
pub fn collector() -> (String, Receiver<Record>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap().to_string();
    let (tx, records) = mpsc::channel();
    thread::spawn(move || {
        let (mut gateway, _) = listener.accept().unwrap();
        let mut buf = Vec::new();
        while let Some(record) = read_record(&mut gateway, &mut buf).unwrap() {
            let answer = match record {
                Record::Hello { .. } => Some(Record::Welcome(0)),
                Record::End => Some(Record::End),
                _ => None,
            };
            if let Some(answer) = answer {
                write_record(&mut gateway, &answer).unwrap();
            }
            tx.send(record).unwrap();
        }
    });
    (address, records)
}

/// The records of a whole session, up to its end
pub fn session(records: &Receiver<Record>) -> Vec<Record> {
    let mut session = Vec::new();
    loop {
        match records.recv_timeout(TIMEOUT) {
            Ok(Record::End) => return session,
            Ok(record) => session.push(record),
            Err(e) => panic!("no end record ({e}) after {} others", session.len()),
        }
    }
}
