control_node_serial in Rust
===========================

The gateway side of the control node: one program,
`control_node_serial_interface`, two backends with the same gateway
protocol (stdin commands, answers and messages on stderr) and the same
outputs (OML files, JSON lines files, streaming socket). `--backend`, the
first argument, chooses the control node; the options of the backend follow:

- `--backend iotlab`, the default: the IoT-LAB control node (M3 and A8
  nodes) on its serial port, with the sniffer server on port 30000. Port
  of the C tool of `../src`: same command line, commands and messages; OML
  written in the text encoding of liboml2, without the library.
- `--backend ppk2`: a Nordic Power Profiler Kit II as control
  node. Consumption averaged on the gateway from the 100 kS/s samples,
  events of the logic inputs D0 to D6, samples dated by a pulse of the
  gateway on D7 (`--pulse-line`), losses of the USB stream reported.
  Without the pulse line, the samples are dated by the arrival times of
  the USB reads: about 4.7 ms late on a Raspberry Pi 2 (not corrected, the
  delay depends on the gateway). With it, within a few us of the gateway
  clock.
  D7 may be driven by a pulse per second instead (`--pps`), aligned with
  the clock of the gateway (PTP): each edge is dated at the nearest whole
  second, if it is on it: the pulses of a PTP clock not locked yet are not
  used, an error line tells it. They must be high for 20 ms at least. The edges seen in
  the 0.3 s after a power on of the DUT are not taken: D7 may go through a
  level shifter it supplies. Without pulses for 10 s, an error line tells
  that the samples are dated by the USB reads.
  The samples are counted and fitted against the crystal of the gateway
  (`CLOCK_MONOTONIC_RAW`), then dated with its wall clock: NTP or PTP may
  step it, or run it up to 10 % off to catch up, without a sample taken
  for lost or repeated.
  The three samples after a change of the measuring range of the PPK2 are
  replaced by a moving average, as in the Power Profiler application of
  Nordic: they read far too high (43 mA for 5.7 mA at the change at 5 mA).
  Between 5 and 6 mA the PPK2 keeps changing its range and the averages
  stay some percents too high. `-s 0` at the end of the
  `config_consumption_measure start` command gives the raw values.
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
- liboml2 replaces the last character of a few values by a NUL byte, and may
  lose rows (`tests/captures/README.md`): not the Rust code
- a stream without measures leaves no OML file, liboml2 leaves an empty one
  (the gateway removes it)
- a sniffed packet shorter than its checksum is refused with an error
  message, the C code gave it a length of 4294967294

Besides the unit tests, `cargo test` runs the whole program as the gateway
does, the control node replaced by a pseudo terminal (`tests/program/`):

- `parity.rs`: compared with the C program on the bytes read from an M3 and
  an A8 control node. Its files, stream, messages and commands must be the
  ones of the C program (`tests/captures/README.md`)
- `ppk2.rs`: a simulated PPK2, that answers the commands and sends its samples
  in real time: values, events, dates, losses. Only the pulse line of the
  gateway (`--pulse-line`) needs a real one
- `exits.rs`: signals, serial port missing or gone, messages not read,
  measures collector that refuses the session or can't be reached

To compare the C and Rust programs on a longer capture (strace of the C tool
on a gateway), run the harness with each of them, in the image of
`../Dockerfile` for the C one (liboml2):

    python3 tools/parity_harness.py <binary> <capture dir> <out dir>

A capture through the decoder alone:

    cargo run --release --example replay -- <tty bytes> -c <oml.xml> [-j stream=path]...

PPK2 bench (sample rate, losses, dating), on a gateway with a PPK2:

    ppk2_bench info <tty>
    ppk2_bench power <tty> on|off [--mv N]
    ppk2_bench stream <tty> [--mv N] [--secs S] [--pulse-line L] [--chip PATH]

built with `cargo build --release --example ppk2_bench`.

## Measures collector

`-m <host:port> -n <node> [-b <address>]`: the measures go to the measures
collector of the site (protocol 2, `src/outputs/collector_protocol.rs`). The records it
did not report as written to the files are kept (8 MB, then the queue of
about a minute) and sent again after a broken connection or a restart of
the collector; the gateway tries again each second, until the collector
refuses the session. What had to be dropped is told by loss records, by
stream. The collector checks the address of the connection: `-b` gives the
one of the node, on a gateway with several open nodes.
