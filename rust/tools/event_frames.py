"""Append synthetic event frames to captured control node bytes: several
sources, several events a frame, one frame of a wrong length.
Usage: event_frames.py in_bytes out_bytes"""
import struct
import sys


def frame(payload):
    return bytes([0x80, len(payload)]) + payload


def events(t_ref, evs):
    p = bytes([0xFE, len(evs)]) + struct.pack("<I", t_ref)
    for t_us, value, source in evs:
        p += struct.pack("<III", t_us, value, source)
    return frame(p)


data = bytearray(open(sys.argv[1], "rb").read())
t = 0x4000
for k in range(200):
    evs = [(k * 37 % 1000000, k & 1, 1 + k % 4)]
    if k % 5 == 0:
        evs += [((k * 37 + 500) % 1000000, 1 - (k & 1), 2), ((k * 37 + 900) % 1000000, 7, 13)]
    data += events(t + k // 3, evs)
data += frame(bytes([0xFE, 2]) + struct.pack("<I", t) + struct.pack("<III", 1, 1, 2))
open(sys.argv[2], "wb").write(data)
