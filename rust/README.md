control_node_serial in Rust
===========================

The gateway side of the control node, two backends with the same gateway
protocol (stdin commands, answers and messages on stderr) and the same
outputs (OML files, JSON lines files, streaming socket):

- `control_node_serial_interface`: the IoT-LAB control node (M3 and A8
  nodes) on its serial port, with the sniffer server on port 30000. Port
  of the C tool of `../src`: same command line, commands and messages; OML
  written in the text encoding of liboml2, without the library.
- `ppk2_control_node_serial`: a Nordic Power Profiler Kit II as control
  node. Consumption averaged on the gateway from the 100 kS/s samples,
  events of the logic inputs D0 to D6, samples dated by a pulse of the
  gateway on D7 (`--pulse-line`), losses of the USB stream reported.
  Without the pulse line, the samples are dated by the arrival times of
  the USB reads: about 4.7 ms late on a Raspberry Pi 2 (not corrected, the
  delay depends on the gateway). With it, within a few us of the gateway
  clock.
  A measure averaging several samples also carries their min and max
  (`power_min`, `power_max`, `current_min`, `current_max` in the JSON
  lines, not in OML), unless `-m 0` ends the `config_consumption_measure
  start` command. The measures go to the measures collector as sampled
  consumption blocks (record type 8): the current only, the voltage once
  a block, times implicit from the period.

    cargo build --release
    cargo test

Static binaries for the gateways (`.cargo/config.toml`, rust-lld):

    cargo build --release --target armv7-unknown-linux-musleabihf

Differences with the C code:

- the sniffer server sends the ZEP packet only; the C code sent one more
  byte after it (the frame length counted its type byte)
- the OML configuration accepts `file:` URLs and the text encoding only,
  the ones the gateway writes

Parity check with a capture of the bytes read from the control node
(strace of the C tool on a gateway):

    cargo run --release --example replay -- <tty bytes> -c <oml.xml> [-j stream=path]...

Parity of the JSON lines files, the streaming socket and OML with the C
tool: `tools/parity_harness.py` feeds the same bytes to a binary through a
pty (all streams, a TCP listener, OML with `OML=1`); run it for the C and
the Rust binary in the image of `../Dockerfile` (liboml2) and compare the
outputs. `tools/event_frames.py` appends event frames to a capture.

    python3 tools/parity_harness.py <binary> <tty bytes> <out dir> [period_ms]

PPK2 bench (sample rate, losses, dating), on a gateway with a PPK2:

    ppk2_bench info <tty>
    ppk2_bench power <tty> on|off [--mv N]
    ppk2_bench stream <tty> [--mv N] [--secs S] [--pulse-line L] [--chip PATH]

built with `cargo build --release --example ppk2_bench`.
