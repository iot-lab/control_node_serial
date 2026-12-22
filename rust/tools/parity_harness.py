"""Run a control_node_serial_interface on the bytes of a control node, given
through a pseudo terminal, with all its outputs. The C program wrote the
expected files of tests/captures this way; also to compare the two programs
on a longer capture.
Usage: parity_harness.py binary capture_dir out_dir
capture_dir: control_node.bin, commands.txt and options.txt, described in
tests/captures/README.md"""
import os
import pty
import select
import socket
import subprocess
import sys
import threading
import time

STREAMS = ("consumption", "radio", "sniffer", "event")
# Wait for the program to be at its next step
STEP_S = 1


def oml_config(out):
    collects = "".join(
        f"<collect url='file:{out}/{s}.oml' encoding='text'>"
        f"<stream name='{s}' mp='{s}' samples='1' /></collect>"
        for s in STREAMS
    )
    return f"<omlc id='node' exp_id='1'>{collects}</omlc>"


def read_file(path):
    with open(path, "rb") as f:
        return f.read()


def write_file(path, data):
    with open(path, "wb") as f:
        f.write(data)


def receive(server, received):
    stream, _ = server.accept()
    while data := stream.recv(65536):
        received.extend(data)


def leave_out_liboml2(out):
    """What only liboml2 writes: its banner in the messages, and a NUL over
    the last character of a value that ends with its buffer (mbuf_print), a
    ? here"""
    messages = read_file(f"{out}/stderr.txt").splitlines(keepends=True)
    write_file(f"{out}/stderr.txt", b"".join(m for m in messages if b"OML Client" not in m))
    for s in STREAMS:
        path = f"{out}/{s}.oml"
        if os.path.exists(path):
            write_file(path, read_file(path).replace(b"\0", b"?"))


def missing_rows(out):
    """Measures of the JSON lines files that are not in the OML files"""
    missing = 0
    for s in STREAMS:
        missing += len(read_file(f"{out}/{s}.jsonl").splitlines())
        path = f"{out}/{s}.oml"
        if os.path.exists(path):
            missing -= sum(b"\t" in line for line in read_file(path).splitlines())
    return missing


def main(binary, capture, out):
    os.makedirs(out, exist_ok=True)
    for s in STREAMS:
        # liboml2 appends to a file that exists
        if os.path.exists(f"{out}/{s}.oml"):
            os.remove(f"{out}/{s}.oml")
    config = f"{out}/oml.xml"
    write_file(config, oml_config(out).encode())
    server = socket.create_server(("127.0.0.1", 0))
    streamed = bytearray()
    receiver = threading.Thread(target=receive, args=(server, streamed), daemon=True)
    receiver.start()
    master, slave = pty.openpty()

    args = [binary, "-t", os.ttyname(slave), "-c", config]
    args += ["-s", f"127.0.0.1:{server.getsockname()[1]}"]
    for s in STREAMS:
        args += ["-j", f"{s}={out}/{s}.jsonl"]
    args += read_file(f"{capture}/options.txt").decode().split()
    with open(f"{out}/stderr.txt", "wb") as stderr:
        program = subprocess.Popen(args, stdin=subprocess.PIPE, stderr=stderr)
    time.sleep(STEP_S)
    program.stdin.write(read_file(f"{capture}/commands.txt"))
    program.stdin.flush()
    time.sleep(STEP_S)
    data = read_file(f"{capture}/control_node.bin")
    for i in range(0, len(data), 2048):
        os.write(master, data[i:i + 2048])
        time.sleep(0.002)
    time.sleep(STEP_S)
    program.stdin.close()
    status = program.wait(timeout=10)

    receiver.join(timeout=10)
    write_file(f"{out}/stream.jsonl", streamed)
    sent = b""
    while select.select([master], [], [], 0)[0]:
        sent += os.read(master, 4096)
    write_file(f"{out}/serial.bin", sent)
    os.remove(config)
    leave_out_liboml2(out)
    print(out, "exit status", status)
    if missing := missing_rows(out):
        sys.exit(f"{missing} measures missing in the OML files: liboml2 loses "
                 "some in some runs, run it again")


if __name__ == "__main__":
    main(*sys.argv[1:])
