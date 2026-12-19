// SPDX-FileCopyrightText: 2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! ppk2_control_node_serial: control_node_serial with the PPK2 backend

use std::process::ExitCode;

fn main() -> ExitCode {
    let code = control_node_serial::ppk2::backend::main(std::env::args().skip(1).collect());
    ExitCode::from(code as u8)
}
