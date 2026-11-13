"""Prints a per-macroblock map of the largest luma difference between two planar 4:2:0 files (a debugging
aid for tools/matrix.py): '.' identical, digits 1-9 for small differences, '#' for larger ones.

    python tools/diffmap.py A.yuv B.yuv WIDTH HEIGHT [FRAME]
"""

import sys
from pathlib import Path


def main() -> int:
    a, b, w, h = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4])
    frame = int(sys.argv[5]) if len(sys.argv) > 5 else 0
    size = w * h * 3 // 2
    da = Path(a).read_bytes()[frame * size:(frame + 1) * size]
    db = Path(b).read_bytes()[frame * size:(frame + 1) * size]
    mbw, mbh = (w + 15) // 16, (h + 15) // 16
    for my in range(mbh):
        row = []
        for mx in range(mbw):
            m = 0
            for y in range(my * 16, min(h, my * 16 + 16)):
                o = y * w
                for x in range(mx * 16, min(w, mx * 16 + 16)):
                    m = max(m, abs(da[o + x] - db[o + x]))
            row.append("." if m == 0 else (str(m) if m < 10 else "#"))
        print("".join(row))
    return 0


if __name__ == "__main__":
    sys.exit(main())
