"""A Blu-ray .sup (PGS) built from the format's segments: one red 16 x 8 box at (8, 30) on a 64 x 48 picture,
shown from 0.5 to 1.0 s. The fixture t64-pgs.mkv carries the same stream as a track:

    python tests/pgs_box.py box.sup
    ffmpeg -copyts -i reelport/fixtures/t64.mkv -i box.sup -map 0:v -map 1 -c copy -metadata:s:s:0 language=eng reelport/fixtures/t64-pgs.mkv
"""

from __future__ import annotations

import struct
import sys

BOX = (8, 30, 16, 8)  # x, y, w, h
SHOW = (0.5, 1.0)  # s
RED = (81, 240, 90)  # BT.601 limited range: Y, Cr, Cb


def segment(t: float, kind: int, data: bytes) -> bytes:
    pts = round(t * 90000)
    return b"PG" + struct.pack(">IIBH", pts, 0, kind, len(data)) + data


def sup() -> bytes:
    x, y, w, h = BOX
    # composition 64 x 48, 0x10 (frame rate code), number 0, epoch start, no palette update, palette 0, one object
    pcs = struct.pack(">HHBHBBBB", 64, 48, 0x10, 0, 0x80, 0, 0, 1) + struct.pack(">HBBHH", 0, 0, 0, x, y)
    wds = struct.pack(">BBHHHH", 1, 0, x, y, w, h)
    pds = struct.pack(">BB", 0, 0) + bytes([1, *RED, 255])
    # every line: a run of 16 of colour 1 (00 10LLLLLL C), then the end of the line (00 00)
    rle = bytes([0x00, 0x80 | w, 0x01, 0x00, 0x00]) * h
    ods = struct.pack(">HBB", 0, 0, 0xC0) + (len(rle) + 4).to_bytes(3, "big") + struct.pack(">HH", w, h) + rle
    clear = struct.pack(">HHBHBBBB", 64, 48, 0x10, 1, 0x00, 0, 0, 0)
    t0, t1 = SHOW
    return (segment(t0, 0x16, pcs) + segment(t0, 0x17, wds) + segment(t0, 0x14, pds) + segment(t0, 0x15, ods)
            + segment(t0, 0x80, b"") + segment(t1, 0x16, clear) + segment(t1, 0x17, wds) + segment(t1, 0x80, b""))


if __name__ == "__main__":
    with open(sys.argv[1], "wb") as f:
        f.write(sup())
