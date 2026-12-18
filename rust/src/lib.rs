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
pub mod scanf;
pub mod serial;
pub mod sniffer;
pub mod time;

/// Messages for the gateway, on stderr
pub fn print_msg(msg: &str) {
    eprint!("{msg}");
}

/// Error messages for the gateway, on stderr
pub fn print_error(msg: &str) {
    eprint!("cn_serial_error: {msg}");
}
