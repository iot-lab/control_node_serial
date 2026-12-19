"""Feed captured control node bytes to a control_node_serial_interface
through a pty, with every JSONL stream and the streaming socket.
Usage: harness.py binary tty_bytes out_dir [period_ms]
EXTRA_ARGS: more options of the binary"""
import os, pty, socket, subprocess, sys, threading, time

binary, tty_bytes, out, period = sys.argv[1], sys.argv[2], sys.argv[3], (sys.argv[4:] or [None])[0]
os.makedirs(out, exist_ok=True)
srv = socket.socket(); srv.bind(("127.0.0.1", 0)); srv.listen(1)
port = srv.getsockname()[1]
received = bytearray()
def accept():
    c, _ = srv.accept()
    while True:
        d = c.recv(65536)
        if not d:
            break
        received.extend(d)
threading.Thread(target=accept, daemon=True).start()

master, slave = pty.openpty()
args = [binary, "-t", os.ttyname(slave), "-s", f"127.0.0.1:{port}"]
for s in ("consumption", "radio", "event", "sniffer"):
    args += ["-j", f"{s}={out}/{s}.jsonl"]
if period:
    args += ["-p", period]
if os.environ.get("OML"):
    xml = f"{out}/oml.xml"
    open(xml, "w").write(f"<omlc id='m3_105' exp_id='1'>" + "".join(
        f"<collect url='file:{out}/{s}.oml' encoding='text'><stream name='{s}' mp='{s}' samples='1' /></collect>"
        for s in ("consumption", "radio", "event", "sniffer")) + "</omlc>")
    args += ["-c", xml]
args += os.environ.get("EXTRA_ARGS", "").split()  # e.g. "-m host:port -n node"
p = subprocess.Popen(args, stdin=subprocess.PIPE, stderr=open(f"{out}/stderr", "wb"))
time.sleep(1.5)  # connected to the socket (reconnect period 1 s)
data = open(tty_bytes, "rb").read()
for i in range(0, len(data), 2048):
    os.write(master, data[i:i + 2048])
    time.sleep(0.002)
time.sleep(1)
p.stdin.close()
p.wait(timeout=10)
time.sleep(0.5)
open(f"{out}/stream", "wb").write(received)
print(out, "exit", p.returncode, "stream bytes", len(received))
