// SPDX-FileCopyrightText: 2015-2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! Gateway side of the IoT-LAB control node, port of the C
//! control_node_serial_interface: commands read on stdin and sent to the
//! control node, answers and measures read on its serial port, measures
//! written as OML and JSON lines files, streamed, and sniffed packets served
//! on TCP port 30000.

pub mod args;
pub mod commands;
pub mod constants;
pub mod frame;
pub mod measures;
pub mod numfmt;
pub mod outputs;
pub mod ppk2;
pub mod scanf;
pub mod serial;
pub mod sniffer;
pub mod time;

/// Messages for the gateway, on stderr, in one write: lines of several
/// threads don't mix (eprint! may write a message in pieces)
pub fn print_msg(msg: &str) {
    use std::io::Write;
    let _ = std::io::stderr().write_all(msg.as_bytes());
}

/// Error messages for the gateway, on stderr
pub fn print_error(msg: &str) {
    print_msg(&format!("cn_serial_error: {msg}"));
}

/// Host name, "unknown" if it can't be read
pub fn hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: buffer and its length
    let ret = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
    if ret != 0 {
        return "unknown".into();
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..n]).into_owned()
}
