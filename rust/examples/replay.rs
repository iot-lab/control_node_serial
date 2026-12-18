// SPDX-FileCopyrightText: 2026 Inria
// SPDX-License-Identifier: CECILL-2.1

//! Replay bytes read from a control node (a capture) through the decoder,
//! for the parity checks with the C tool:
//!
//!     replay <tty bytes> [-c oml.xml] [-j stream=path]...

use std::sync::{Arc, Mutex};

use control_node_serial::args;
use control_node_serial::frame::FrameParser;
use control_node_serial::measures::Decoder;
use control_node_serial::outputs::Outputs;

fn main() {
    let argv: Vec<String> = std::env::args().collect();
    let bytes = std::fs::read(&argv[1]).expect("tty bytes");
    let a = args::parse("replay", &argv[2..]).expect("arguments");
    let outputs =
        Outputs::start(false, a.oml_config.as_deref(), &a.json_paths, None, 0).expect("outputs");
    let outputs = Arc::new(Mutex::new(outputs));
    let mut decoder = Decoder::new(outputs.clone(), None, Arc::new(Mutex::new(None)));
    let mut parser = FrameParser::new();
    // reads of at most 2048 bytes, as the serial reader
    for chunk in bytes.chunks(2048) {
        parser.parse(chunk, &mut |data, len| decoder.decode(data, len));
    }
    outputs.lock().unwrap().stop();
}
