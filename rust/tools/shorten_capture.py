"""Shorten a capture of control node bytes for tests/captures. The answers,
the ACKs and the frames broken by the serial link are all kept; between two
of them, only the first frame of each type of measure. The bytes out of a
frame stay with the frame before them.
Usage: shorten_capture.py in_bytes out_bytes"""
import sys

SYNC = b"\x80"
CONSUMPTION, RADIO, SNIFFER = 0xFC, 0xF1, 0xF3


def frames(data):
    """(payload, bytes up to the next frame) of each frame, found as the
    program does"""
    start = data.find(SYNC)
    while 0 <= start < len(data) - 1:
        end = start + 2 + data[start + 1]
        following = data.find(SYNC, end)
        if following < 0:
            following = len(data)
        yield data[start + 2:end], data[start:following]
        start = following


def whole_measures(payload):
    """A frame of measures, of the length its content tells"""
    if len(payload) < 6:
        return False
    kind, count, size = payload[0], payload[1], len(payload)
    if kind == CONSUMPTION:
        return size in [6 + count * (4 + 4 * values) for values in (1, 2, 3)]
    if kind == RADIO:
        return size == 6 + count * 6
    return kind == SNIFFER and size > 32 and size == 33 + payload[32]


def shorten(data):
    out = bytearray()
    seen = set()
    for payload, raw in frames(data):
        if not whole_measures(payload):
            seen.clear()
        elif payload[0] in seen:
            continue
        else:
            seen.add(payload[0])
        out += raw
    return out


if __name__ == "__main__":
    source, target = sys.argv[1:]
    with open(source, "rb") as f:
        capture = f.read()
    with open(target, "wb") as f:
        f.write(shorten(capture))
