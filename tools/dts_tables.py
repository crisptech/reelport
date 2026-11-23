"""Generates reelport/src/sound/dts/tables.rs from the text of ETSI TS 102 114 V1.6.1 (DTS Coherent Acoustics).

The text comes from work/specs/etsi-dts/ts_102114v010601p.pdf (work/pdftext.py, then work/specs/clean.py, which
drops the page headers): work/specs/etsi-dts/dts.k.txt. Every table is read from that text and checked before it
is written: sizes; Huffman code books must be prefix free and complete (the Kraft sum is exactly 1) with one code
per level; the block code books must equal the arithmetic rule of clause C.3.2; FIR tables must be symmetric
where the standard's own copies show they are.

    python tools/dts_tables.py [SPEC_TEXT] [OUT]
"""
import re
import sys
from fractions import Fraction
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SRC = Path(sys.argv[1]) if len(sys.argv) > 1 else ROOT / "work/specs/etsi-dts/dts.k.txt"
OUT = Path(sys.argv[2]) if len(sys.argv) > 2 else ROOT / "reelport/src/sound/dts/tables.rs"

lines = SRC.read_text(encoding="utf-8", errors="replace").replace("−", "-").splitlines()
# the annexes start after the table of contents and the main text: search from Annex D on
ANNEX_D = next(k for k, line in enumerate(lines) if line.startswith("Annex D (normative)") and k > 1000)


def section(start, stop_patterns, after=ANNEX_D):
    """The lines after the first line (past `after`) starting with `start`, up to one matching a stop pattern."""
    i = next(k for k in range(after, len(lines)) if lines[k].startswith(start))
    out = []
    for line in lines[i + 1:]:
        if any(re.match(p, line) for p in stop_patterns):
            break
        if not line.startswith("=== page"):
            out.append(line)
    return out


def tokens(sec):
    for line in sec:
        for tok in line.split():
            yield tok


def num(tok):
    tok = tok.replace(",", ".")
    try:
        return float(tok)
    except ValueError:
        return None


def integer(tok):
    return int(tok) if re.fullmatch(r"-?\d+", tok) else None


# D.1 scale factors: (index, level, dB) rows
def scale_table(start, n):
    vals = {}
    toks = [t for t in tokens(section(start, [r"^D\.\d"])) if integer(t) is not None or t == "invalid" or num(t) is not None]
    i = 0
    while i + 2 < len(toks):
        idx = integer(toks[i])
        lvl = toks[i + 1]
        if idx is None or idx in vals:
            i += 1
            continue
        vals[idx] = 0 if lvl == "invalid" else int(lvl)
        i += 3
    assert sorted(vals) == list(range(n)), (start, sorted(vals)[:5], len(vals))
    return [vals[k] for k in range(n)]


rms6 = scale_table("D.1.1", 64)
rms7 = scale_table("D.1.2", 128)
# levels rise by about 2.2 dB (6-bit) and 1.1 dB (7-bit) a step; both end at 8317638 (138.4 dB) before "invalid"
assert all(rms6[k] <= rms6[k + 1] for k in range(62)) and rms6[62] == 8317638 and rms6[63] == 0
assert all(rms7[k] <= rms7[k + 1] for k in range(124)) and rms7[124] == 8317638 and rms7[125:] == [0, 0, 0]
assert all(rms6[k] == rms7[2 * k] for k in range(63)), "the 6-bit table is every other 7-bit level"


# D.2 step sizes (x 2^22)
def step_table(start):
    toks = [t for t in tokens(section(start, [r"^D\.\d"])) if t != ""]
    vals = {}
    i = 0
    while i + 1 < len(toks):
        a, b = integer(toks[i]), toks[i + 1]
        if a is not None and a not in vals and (b == "invalid" or integer(b) is not None):
            vals[a] = 0 if b == "invalid" else int(b)
            i += 3
        else:
            i += 1
    assert sorted(vals) == list(range(32)), (start, sorted(vals))
    return [vals[k] for k in range(32)]


step_lossy = step_table("D.2.1")
step_lossless = step_table("D.2.2")
assert step_lossy[2] == 1 << 22 and step_lossless[1] == 1 << 22

# D.3 joint intensity scale factors: (index, value) pairs, 0..128
toks = [t for t in tokens(section("D.3", [r"^D\.4"])) if num(t) is not None]
joint = {}
for i in range(0, len(toks) - 1, 2):
    joint[int(toks[i])] = num(toks[i + 1])
assert sorted(joint) == list(range(129)) and joint[64] == 1.0, len(joint)
joint = [joint[k] for k in range(129)]
assert all(joint[k] < joint[k + 1] for k in range(128))


def cells(line):
    """The integers on a table line; ETSI prints thousands with a space ("10 325")."""
    t = line.strip()
    if re.fullmatch(r"-?\d{1,3}( \d{3})+", t):
        return [int(t.replace(" ", ""))]
    return [integer(x) for x in t.split() if integer(x) is not None]


# D.5 Huffman code books: (level, length, code) triples. Tables printed side by side ("Table A7", "Table B7",
# "Table C7" on consecutive lines) share rows: each row holds one triple per table, in that order.
def huffman_groups():
    groups = {}
    k = next(i for i in range(ANNEX_D, len(lines)) if lines[i].startswith("D.5"))
    stop = next(i for i in range(k, len(lines)) if lines[i].startswith("D.6"))
    while k < stop:
        m = re.match(r"^Table ([A-Z]+\d+)$", lines[k].strip())
        if not m:
            k += 1
            continue
        names = []
        while k < stop and (m := re.match(r"^Table ([A-Z]+\d+)$", lines[k].strip())):
            names.append(m.group(1))
            k += 1
        toks = []
        while k < stop and not lines[k].startswith(("Table ", "D.5")):
            if not lines[k].startswith("=== page"):
                toks += cells(lines[k])
            k += 1
        assert len(toks) % (3 * len(names)) == 0, (names, len(toks))
        for j, name in enumerate(names):
            rows = [tuple(toks[i:i + 3]) for i in range(3 * j, len(toks), 3 * len(names))]
            assert name not in groups, name
            groups[name] = rows
    return groups


GROUPS = huffman_groups()
# Table D129 prints level 37 twice (codes 1582 and 1581) and -37 not at all; every other row pair of the table is
# +n then -n, so the second row is -37.
assert [r for r in GROUPS["D129"] if r[0] == 37] == [(37, 11, 1582), (37, 11, 1581)]
GROUPS["D129"] = [(-37, 11, 1581) if r == (37, 11, 1581) else r for r in GROUPS["D129"]]


# Table D65 as printed in V1.6.1 stops at level -30: levels +-31 and +-32 are missing, and the code space they
# would fill is 1/8192 (one free 13-bit prefix). The decoder treats that prefix as an error (the frame is damaged).
MISSING = {"D65": ({31, -31, 32, -32}, Fraction(1, 8192))}


def huffman(name, levels):
    rows = GROUPS[name]
    gone, space = MISSING.get(name, (set(), Fraction(0)))
    want = sorted(set(levels) - gone)
    assert len(rows) == len(want) and sorted(r[0] for r in rows) == want, (name, len(rows))
    kraft = sum(Fraction(1, 2 ** r[1]) for r in rows)
    assert kraft == 1 - space, (name, kraft)
    codes = sorted((r[1], r[2]) for r in rows)
    for ln, c in codes:
        assert c < 1 << ln, (name, ln, c)
    words = [format(c, f"0{ln}b") for ln, c in codes]
    for a in words:
        for b in words:
            assert a == b or not b.startswith(a), (name, a, b)
    return rows


books = {}
for name, levels in [("A3", range(-1, 2)), ("A4", range(4)), ("B4", range(4)), ("C4", range(4)), ("D4", range(4))]:
    books[name] = huffman(name, levels)
for n, names in [(5, "ABC"), (7, "ABC"), (9, "ABC"), (13, "ABC"), (17, "ABCDEFG"), (25, "ABCDEFG"), (33, "ABCDEFG"), (65, "ABCDEFG"), (129, "ABCDEFG")]:
    h = (n - 1) // 2
    for c in names:
        books[f"{c}{n}"] = huffman(f"{c}{n}", range(-h, h + 1))
assert len(books) + 10 == len(GROUPS), sorted(set(GROUPS) - set(books))
for c in "ABCDE":
    books[f"{c}12"] = huffman(f"{c}12", range(1, 13))
    books[f"S{c}129"] = huffman(f"S{c}129", range(-64, 65))

# D.6 block code books: each element's (level, code) pairs equal (level + offset) * L^k (clause C.3.2)
for n, bits in [(3, 7), (5, 10), (7, 12), (9, 13), (13, 15), (17, 17), (25, 19)]:
    sec = section(f"Table V.{n}:", [r"^D\.6\.\d", r"^D\.7"])
    head = next(k for k, line in enumerate(lines) if line.startswith(f"Table V.{n}:") and k > ANNEX_D)
    assert f"{bits}-bit" in lines[head], lines[head]
    toks = [v for line in sec for v in cells(line)]
    h = (n - 1) // 2
    assert len(toks) == 8 * n, (n, len(toks))
    # the books are printed two elements side by side: check every (level, code) pair against the rule instead
    found = set()
    for j in range(0, len(toks), 2):
        lvl, code = toks[j], toks[j + 1]
        # V.7 prints 47 for the 3rd element's level 0, between 98 and 196: a typo for 147
        if (n, lvl, code) == (7, 0, 47):
            code = 147
        ks = [k for k in range(4) if code == (lvl + h) * n ** k and (k, lvl) not in found]
        assert ks, (n, lvl, code)
        found.add((ks[0], lvl))
    assert len(found) == 4 * n
    assert n ** 4 <= 1 << bits < n ** 4 * 2

# D.7: 2x and 4x interpolation FIR (sub-sampled cores); D.8: 32-band QMF and LFE interpolation FIR


def columns(start, stop, ncols, rows):
    sec = section(start, [stop])
    toks = [t for t in tokens(sec) if num(t) is not None and ("e" in t or re.fullmatch(r"\d+", t))]
    out = {}
    i = 0
    while i < len(toks):
        vals = toks[i + 1:i + 1 + ncols]
        if re.fullmatch(r"\d+", toks[i]) and int(toks[i]) == len(out) and len(vals) == ncols and all("e" in v for v in vals):
            out[len(out)] = [num(v) for v in vals]
            i += 1 + ncols
        else:
            # column headings ("64 x Interpolation") hold numbers too; anything else is an error
            assert "e" not in toks[i], (start, i, toks[i:i + 6])
            i += 1
    assert len(out) == rows, (start, len(out))
    return [out[k] for k in range(rows)]


qmf = columns("D.8", r"^D\.9", 4, 512)
perfect = [r[0] for r in qmf]
lossy = [r[1] for r in qmf]
lfe64 = [r[2] for r in qmf]
lfe128 = [r[3] for r in qmf]
# the 32-band prototypes are printed antisymmetric (h[511 - k] = -h[k]); the LFE interpolators are symmetric
# (linear phase) with a DC gain equal to the interpolation factor
for t in (perfect, lossy):
    assert all(t[k] == -t[511 - k] for k in range(256)) and 0.01 < max(map(abs, t)) < 0.02
for t, gain in ((lfe64, 64), (lfe128, 128)):
    assert all(t[k] == t[511 - k] for k in range(256)) and abs(sum(t) - gain) < 1e-3, "LFE FIR"


def drc():
    # D.4: index i is (i - 127) / 4 dB: checked against the printed first, middle and last rows
    sec = section("D.4", [r"^D\.5"])
    text = " ".join(sec)
    for idx, db in [(0, "-31,7500"), (127, "0,0000"), (255, "32,0000")]:
        assert db in text
    return [(i - 127) / 4 for i in range(256)]


drc_db = drc()


def code_arr(name, rows, signed=True):
    # (code, length, level) sorted by length then code, for a canonical table-driven decoder
    rows = sorted(rows, key=lambda r: (r[1], r[2]))
    ty = "i16" if signed else "u8"
    body = ", ".join(f"({r[2]}, {r[1]}, {r[0]})" for r in rows)
    return f"pub const {name}: [(u32, u8, {ty}); {len(rows)}] = [{body}];"


def arr(name, ty, vals, per=8, fmt=str):
    out = [f"pub const {name}: [{ty}; {len(vals)}] = ["]
    for i in range(0, len(vals), per):
        out.append("    " + ", ".join(fmt(v) for v in vals[i:i + per]) + ",")
    out.append("];")
    return "\n".join(out)


def flt(v):
    s = repr(float(v))
    return s if ("e" in s or "." in s) else s + ".0"


out = [
    "//! Tables of ETSI TS 102 114 V1.6.1 (DTS Coherent Acoustics), generated by tools/dts_tables.py from the",
    "//! standard's text: do not edit. Huffman books are (code, length, level), shortest codes first.",
    "#![allow(clippy::excessive_precision, clippy::unreadable_literal, clippy::approx_constant)]",
    "",
    arr("RMS6", "u32", rms6, 16),
    arr("RMS7", "u32", rms7, 16),
    arr("STEP_LOSSY", "u32", step_lossy, 16),
    arr("STEP_LOSSLESS", "u32", step_lossless, 16),
    arr("JOINT_SCALE", "f32", joint, 8, flt),
    arr("DRC_DB", "f32", drc_db, 16, flt),
    arr("QMF_PERFECT", "f32", perfect, 6, flt),
    arr("QMF_LOSSY", "f32", lossy, 6, flt),
    arr("LFE_FIR64", "f32", lfe64, 6, flt),
    arr("LFE_FIR128", "f32", lfe128, 6, flt),
]
for name, rows in books.items():
    signed = not (name.endswith("4") and len(name) == 2) and not (name.endswith("12") and len(name) == 3)
    out.append(code_arr(f"H_{name}", rows, True))
OUT.parent.mkdir(parents=True, exist_ok=True)
OUT.write_text("\n".join(out) + "\n", encoding="utf-8", newline="\n")
print("wrote", OUT, "books", len(books), "rms", len(rms6), len(rms7), "qmf", len(perfect))
