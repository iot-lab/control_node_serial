"""Write the bytes of tests/captures/made-up: frames that the control nodes
did not send while they were recorded (GPIO events, refused commands,
invalid frames).
Usage: made_up_frames.py out_bytes"""
import struct
import sys

T_REF = 1_800_000_000


def frame(*payload):
    return bytes([0x80, len(payload), *payload])


def measures(kind, *values):
    """Frame of a measure type: (us after T_REF, struct format, fields...)"""
    body = b"".join(struct.pack("<I" + fmt, us, *v) for us, fmt, *v in values)
    return frame(kind, len(values), *struct.pack("<I", T_REF), *body)


def consumption(*values):
    return measures(0xFC, *((us, "f" * len(v), *v) for us, *v in values))


def radio(*values):
    return measures(0xF1, *((us, "Bb", channel, rssi) for us, channel, rssi in values))


def events(*values):
    """Source 0 is the PPS, source n the line n of the control node"""
    return measures(0xFE, *((us, "II", value, source) for us, value, source in values))


def sniffer(psdu, length=None):
    zep = bytearray(32)
    zep[:4] = b"EX\x02\x01"
    zep[4], zep[8], zep[23] = 15, 200, 0x100 - 71  # channel, LQI, RSSI
    zep[9:17] = struct.pack(">II", T_REF + 2_208_988_800, 1 << 31)
    zep[31] = len(psdu) if length is None else length
    return frame(0xF3, *zep, *psdu)


FRAMES = [
    # answers: accepted, refused, error of the control node, not an answer
    # (value, type and length)
    frame(0xCD, 0x0A),
    frame(0x11, 0x02),
    frame(0xEE, 0xFB),
    frame(0x11, 0x33),
    frame(0x99, 0x0A),
    frame(0x11, 0x0A, 0x00),
    # ACKs of the configurations: the control nodes only send the ones of
    # the time and of the consumption
    frame(0xFA, 0xC0),
    frame(0xFA, 0xC1),
    frame(0xFA, 0x55),
    # consumption without its configuration, then with the voltage alone
    consumption((10, 0.5)),
    frame(0xFA, 0xCC, 0x12),
    consumption((999_999, 3.25), (1_000_000, 3.3), (2_500_001, 1e-7)),
    consumption((10, 3.3, 0.5)),
    # power and current, a value that is not a number
    frame(0xFA, 0xCC, 0x15),
    consumption((0, 1.5, 0.45), (1, float("nan"), 12345.678)),
    # radio, then a frame shorter than its count
    radio((1_999_999, 11, -91), (2_000_000, 26, 5)),
    frame(0xF1, 2, *struct.pack("<IIBb", T_REF, 1, 11, -91)),
    # events of several lines, a frame without any, one shorter than its
    # count
    events((500, 1, 0)),
    events((37, 1, 1), (1_000_037, 0, 1), (1_000_900, 7, 13)),
    events(),
    frame(0xFE, 2, *struct.pack("<IIII", T_REF, 1, 1, 2)),
    # sniffed packets: whole, cut before and in the packet
    sniffer(b"\x41\x98\x01\x00\x00"),
    sniffer(b"\x41\x98", length=3),
    frame(0xF3, *b"EX\x02\x01"),
    # unknown measures, then frames too short to have a type: the program
    # sees the bytes of the frame before
    frame(0xF5, 0x01),
    frame(),
    frame(0x20),
    # the end of the session, as in the recordings
    frame(0x10, 0x0A),
]

if __name__ == "__main__":
    with open(sys.argv[1], "wb") as f:
        f.write(b"".join(FRAMES))
