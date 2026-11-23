"""Generates reelport/src/sound/ac3/tables.rs from the text of ETSI TS 102 366 V1.4.1 (AC-3 and E-AC-3).

The text comes from work/specs/etsi-ac3/ts_102366v010401p.pdf (work/pdftext.py, then work/specs/clean.py, which
drops the page headers): work/specs/etsi-ac3/ac3.k.txt. Every table is read from that text and checked for its
size (and, where the standard gives the same thing twice, against the other copy) before it is written.

    python tools/ac3_tables.py [SPEC_TEXT] [OUT]
"""
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SRC = Path(sys.argv[1]) if len(sys.argv) > 1 else ROOT / "work/specs/etsi-ac3/ac3.k.txt"
OUT = Path(sys.argv[2]) if len(sys.argv) > 2 else ROOT / "reelport/src/sound/ac3/tables.rs"

lines = SRC.read_text(encoding="utf-8").splitlines()


def section(start, stop_patterns):
    """The lines after the first line starting with `start`, up to one matching any of `stop_patterns`."""
    i = next(k for k, line in enumerate(lines) if line.startswith(start))
    out = []
    for line in lines[i + 1:]:
        if any(re.match(p, line) for p in stop_patterns):
            break
        if not line.startswith("=== page"):
            out.append(line)
    return out


def grid(start, stop, conv):
    """A table laid out as 'A = n' rows of 'B = 0..9' columns: the values in order."""
    vals = []
    for line in section(start, [stop]):
        line = line.strip()
        if line.startswith("=== page") or re.match(r"^[AB] = \d+$", line) or not line:
            continue
        if line.startswith(("bin =", "val =", "with addr", "B =", "Table")):
            continue
        for tok in line.split():
            v = conv(tok)
            if v is not None:
                vals.append(v)
    return vals


def hexval(tok):
    tok = tok.replace("×", "x")
    return int(tok, 16) if re.fullmatch(r"0x[0-9a-fA-F]+", tok) else None


def intval(tok):
    return int(tok) if re.fullmatch(r"\d+", tok) else None


def decval(tok):
    return float(tok.replace(",", ".")) if re.fullmatch(r"\d,\d+", tok) else None


# --- clause 6.2.3 ---------------------------------------------------------------------------------------
latab = grid("Table 6.14: Log-addition table", r"^Table 6\.15", hexval)
assert len(latab) == 260 and latab[256:] == [0] * 4 or len(latab) == 256, len(latab)
latab = latab[:256]

# Table 6.15: hth[fscod][band], printed as rows "band v48 v44 v32" in two column groups
toks = []
for line in section("Table 6.15: Hearing threshold table", [r"^Table 6\.16"]):
    toks += line.replace("×", "x").split()
nums = [t for t in toks if re.fullmatch(r"\d+|0x[0-9a-f]+", t)]
# drop the header digits ("hth[0][band]" etc. are not plain tokens); then groups of 4: band, 48, 44.1, 32
rows = {}
k = 0
while k + 3 < len(nums):
    if re.fullmatch(r"\d+", nums[k]) and all(nums[k + j].startswith("0x") for j in (1, 2, 3)):
        rows[int(nums[k])] = [int(nums[k + j], 16) for j in (1, 2, 3)]
        k += 4
    else:
        k += 1
assert sorted(rows) == list(range(50)), sorted(rows)
hth = [[rows[b][f] for b in range(50)] for f in range(3)]

# Table 6.16: baptab, rows "address value" in two column groups
toks = []
for line in section("Table 6.16: Bit allocation pointer table", [r"^Table 6\.17"]):
    toks += line.split()
nums = [int(t) for t in toks if re.fullmatch(r"\d+", t)]
pairs = {}
for k in range(0, len(nums) - 1, 2):
    pairs[nums[k]] = nums[k + 1]
assert sorted(pairs) == list(range(64)), sorted(pairs)
baptab = [pairs[a] for a in range(64)]

# Table 6.12: bndtab / bndsz, rows "band start size" in two column groups
toks = []
for line in section("Table 6.12: Banding structure tables", [r"^Table 6\.13"]):
    toks += line.split()
nums = [int(t) for t in toks if re.fullmatch(r"\d+", t)]
bands = {}
for k in range(0, len(nums) - 2, 3):
    bands[nums[k]] = (nums[k + 1], nums[k + 2])
assert sorted(bands) == list(range(50)), sorted(bands)
bndtab = [bands[b][0] for b in range(50)]
bndsz = [bands[b][1] for b in range(50)]
for b in range(49):
    assert bndtab[b] + bndsz[b] == bndtab[b + 1], b
assert bndtab[49] + bndsz[49] == 253

masktab = grid("Table 6.13: Bin number to band number table", r"^Table 6\.14", intval)
# the grid's own row labels (A = n) were dropped; 256 values remain
assert len(masktab) == 256, len(masktab)
for b in range(253):
    k = max(i for i in range(50) if bndtab[i] <= b)
    assert masktab[b] == k, (b, masktab[b], k)

small = {}
for name, start, n in [("SLOWDEC", "Table 6.6:", 4), ("FASTDEC", "Table 6.7:", 4), ("SLOWGAIN", "Table 6.8:", 4),
                       ("DBPBTAB", "Table 6.9:", 4), ("FLOORTAB", "Table 6.10:", 8), ("FASTGAIN", "Table 6.11:", 8)]:
    toks = []
    for line in section(start, [r"^Table 6\.", r"^6\.\d"]):
        toks += line.replace("×", "x").split()
    vals = [int(t, 16) for t in toks if re.fullmatch(r"0x[0-9a-f]+", t)]
    assert len(vals) == n, (name, vals)
    # floortab[7] is 0xf800: a 16-bit two's complement -2048
    small[name] = [v - 0x10000 if v >= 0x8000 else v for v in vals]

# Table 6.33: the window (five decimals), 256 values
window = grid("Table 6.33: Transform window sequence", r"^6\.9\.5", decval)
assert len(window) == 256, len(window)

# Table 4.13: words per syncframe for 32, 44.1 and 48 kHz
toks = []
for line in section("Table 4.13: Frame size code table", [r"^NOTE:"]):
    toks.append(line.strip())
frames = []
k = 0
while k < len(toks):
    m = re.fullmatch(r"([01]{6}) \((\d+)\)", toks[k])
    if m:
        vals = [int(toks[k + j].replace(" ", "")) for j in range(1, 5)]
        frames.append((int(m.group(1), 2), vals[0], vals[1], vals[2], vals[3]))
        k += 5
    else:
        k += 1
assert [f[0] for f in frames] == list(range(38)), frames
for code, kbps, w32, w44, w48 in frames:
    assert w48 == kbps * 2 and w32 == kbps * 3, code
    assert w44 in (kbps * 2 * 48000 // 44100, kbps * 2 * 48000 // 44100 + 1), code

# --- Annex E ----------------------------------------------------------------------------------------------
toks = []
for line in section("Table E.2.1: High efficiency bit allocation pointers", [r"^Table E\.2\.2"]):
    toks += line.split()
nums = [int(t) for t in toks if re.fullmatch(r"\d+", t)]
pairs = {}
k = 0
while k < len(nums) - 1:
    pairs.setdefault(nums[k], nums[k + 1])
    k += 2
assert sorted(pairs) == list(range(64)), sorted(pairs)
hebaptab = [pairs[a] for a in range(64)]

vq = []
for n, bits in zip(range(1, 8), (2, 3, 4, 5, 7, 8, 9)):
    stop = r"^Table E\.3\.%d" % (n + 1) if n < 7 else r"^=== page 192"
    vals = []
    for line in section("Table E.3.%d: VQ table for hebap %d" % (n, n), [stop]):
        vals += [int(t, 16) for t in line.split() if re.fullmatch(r"0x[0-9a-f]{4}", t)]
    assert len(vals) == 6 << bits, (n, len(vals))
    vq.append([v - 0x10000 if v >= 0x8000 else v for v in vals])

# Table E.2.6: remapping constants a, b for hebap 8..19, x >= 0 and x < 0, gains 1, 2, 4 (N/A as 0)
toks = []
for line in section("Table E.2.6: Large mantissa inverse quantization", [r"^E\.2\.4\.5"]):
    toks += line.split()
remap = {}
k = 0
while k < len(toks):
    if re.fullmatch(r"\d+", toks[k]) and 8 <= int(toks[k]) <= 19 and k + 1 < len(toks) and toks[k + 1] == "x":
        hb = int(toks[k])
        rows = []
        j = k + 1
        for _ in range(2):
            # "x ≥ 0" or "x < 0", then six values
            j += 3
            row = []
            while len(row) < 6:
                t = toks[j]
                if t == "N/A":
                    row.append(0)
                elif re.fullmatch(r"0x[0-9a-f]{4}", t):
                    v = int(t, 16)
                    row.append(v - 0x10000 if v >= 0x8000 else v)
                j += 1
            rows.append(row)
        remap[hb] = rows
        k = j
    else:
        k += 1
assert sorted(remap) == list(range(8, 20)), sorted(remap)

toks = []
for line in section("Table E.2.12: Spectral extension attenuation table", [r"^E\.2\.6\.4\.2\.4"]):
    toks += line.split()
att = [float(t.replace(",", ".")) for t in toks if re.fullmatch(r"\d,\d{9}", t)]
assert len(att) == 96, len(att)

toks = []
for line in section("Table E.2.10: Amplitudes", [r"^E\.2\.5\.4"]):
    toks += line.split()
amp = []
k = 0
while k < len(toks):
    if re.fullmatch(r"\d+", toks[k]) and k + 2 < len(toks) and re.fullmatch(r"\d+|-", toks[k + 1]) and re.fullmatch(r"0x[0-9a-f]{2}", toks[k + 2]):
        amp.append((int(toks[k]), 0 if toks[k + 1] == "-" else int(toks[k + 1]), int(toks[k + 2], 16)))
        k += 3
    else:
        k += 1
assert [a[0] for a in amp] == list(range(32)), amp


def arr(name, ty, vals, per=16):
    body = ",\n".join("    " + ", ".join(str(v) for v in vals[i:i + per]) for i in range(0, len(vals), per))
    return f"pub const {name}: [{ty}; {len(vals)}] = [\n{body},\n];\n"


out = ["//! AC-3 and E-AC-3 tables, generated by tools/ac3_tables.py from the text of ETSI TS 102 366 V1.4.1",
       "//! (clause 6.2.3, Tables 4.13, 6.33, E.2.1, E.2.6, E.2.10, E.2.12 and E.3.1 to E.3.7). Do not edit.", "",
       "// values as the standard prints them", "#![allow(clippy::unreadable_literal, clippy::excessive_precision, clippy::approx_constant)]", ""]
out.append(arr("LATAB", "i16", latab))
out.append("pub const HTH: [[i16; 50]; 3] = [\n" + "".join("    [" + ", ".join(str(v) for v in row) + "],\n" for row in hth) + "];\n")
out.append(arr("BAPTAB", "u8", baptab))
out.append(arr("BNDTAB", "u8", bndtab))
out.append(arr("BNDSZ", "u8", bndsz))
out.append(arr("MASKTAB", "u8", masktab))
for name, ty in [("SLOWDEC", "i16"), ("FASTDEC", "i16"), ("SLOWGAIN", "i16"), ("DBPBTAB", "i16"), ("FLOORTAB", "i16"), ("FASTGAIN", "i16")]:
    out.append(arr(name, ty, small[name]))
out.append("/// Table 4.13: words per syncframe, [frmsizecod][fscod] (fscod 0: 48 kHz, 1: 44.1 kHz, 2: 32 kHz).")
out.append("pub const FRAME_WORDS: [[u16; 3]; 38] = [\n" + "".join(f"    [{w48}, {w44}, {w32}],\n" for _, _, w32, w44, w48 in frames) + "];\n")
out.append("/// Table 6.33 as printed (five decimals): the window is computed; this checks it.\n#[cfg(test)]")
out.append(arr("WINDOW_5DP", "f32", [f"{v:.5f}" for v in window], 10))
out.append(arr("HEBAPTAB", "u8", hebaptab))
for n in range(7):
    out.append(f"pub const VQ{n + 1}: [[i16; 6]; {len(vq[n]) // 6}] = [\n" + "".join("    [" + ", ".join(str(v) for v in vq[n][i:i + 6]) + "],\n" for i in range(0, len(vq[n]), 6)) + "];\n")
out.append("/// Table E.2.6, per hebap 8..=19: [x >= 0, x < 0] x [a1, b1, a2, b2, a4, b4] (16-bit fractions; N/A as 0).")
out.append("pub const GAQ_REMAP: [[[i16; 6]; 2]; 12] = [\n" + "".join(f"    [{remap[h][0]}, {remap[h][1]}],\n" for h in range(8, 20)) + "];\n")
out.append("pub const SPXATTENTAB: [[f32; 3]; 32] = [\n" + "".join(f"    [{att[3 * i]:.9f}, {att[3 * i + 1]:.9f}, {att[3 * i + 2]:.9f}],\n" for i in range(32)) + "];\n")
out.append("/// Table E.2.10: (exponent, mantissa) per ecplamp (31 is minus infinity).")
out.append("pub const ECPLAMP: [(u8, u8); 32] = [\n" + "".join(f"    ({e}, 0x{m:02x}),\n" for _, e, m in amp) + "];\n")
OUT.parent.mkdir(parents=True, exist_ok=True)
OUT.write_text("\n".join(out), encoding="utf-8", newline="\n")
print("wrote", OUT, "latab", len(latab), "vq", [len(v) // 6 for v in vq], "frames", len(frames))
