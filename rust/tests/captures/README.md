Captures of control nodes
=========================

What a `control_node_serial_interface` read in a session, and what the C
program gave for it. `tests/program/parity.rs` gives the same to the Rust
program and compares.

- `m3-105`, `a8-2`: sessions recorded on the gateways of these two nodes on
  2026-12-18, with the C program: consumption with several values and
  periods, radio measures, sniffer. The serial links lost bytes: the frames
  they broke are here too. The sniffed packets are the ones of the test
  firmware of the open nodes. Shortened by `tools/shorten_capture.py`.
- `made-up`: frames the control nodes did not send in these sessions (GPIO
  events, refused commands, invalid frames), by `tools/made_up_frames.py`.

| File | Content |
|------|---------|
| `control_node.bin` | bytes read from the control node, up to its answer to `stop` |
| `commands.txt` | lines read from the gateway, and `last command`: not a command, its error message tells that the ones before were read |
| `options.txt` | options of the program, besides its outputs |
| `expected/*.oml`, `expected/*.jsonl` | measure files, `stream.jsonl`: the streaming socket |
| `expected/stderr.txt` | messages for the gateway |
| `expected/serial.bin` | bytes sent to the control node |

Write the expected files
------------------------

With the C program, from the root of the repository:

    docker build -t control-node-serial .
    docker run --rm -u $(id -u):$(id -g) -v $(pwd):/shared control-node-serial make
    docker run --rm -u $(id -u):$(id -g) -v $(pwd):/shared -w /shared/rust \
        control-node-serial python3 tools/parity_harness.py \
        ../control_node_serial_interface \
        tests/captures/m3-105 tests/captures/m3-105/expected

liboml2 has two defects, seen in these files:

- a NUL instead of the last character of a value that ends with its buffer
  (`mbuf_print`). The harness writes a `?`, which the test takes for any
  character. The OML files of the gateways have up to two such values each.
- rows missing in some runs, by blocks of about 25. The harness tells it:
  run it again. Not seen in the files of the gateways.
