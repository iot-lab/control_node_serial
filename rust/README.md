control_node_serial in Rust
===========================

Port of the C `control_node_serial_interface` (`../src`): same command
line, stdin commands, stderr messages, OML files (text encoding of liboml2,
without the library), JSON lines files, streaming socket and sniffer server
on port 30000. The C code stays the reference until the parity checks are
done on the M3 and A8 nodes.

    cargo build --release
    cargo test

Differences with the C code:

- the sniffer server sends the ZEP packet only; the C code sent one more
  byte after it (the frame length counted its type byte)
- the OML configuration accepts `file:` URLs and the text encoding only,
  the ones the gateway writes

Parity check with a capture of the bytes read from the control node
(strace of the C tool on a gateway):

    cargo run --release --example replay -- <tty bytes> -c <oml.xml> [-j stream=path]...
