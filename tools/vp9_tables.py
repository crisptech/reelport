"""Writes reelport/src/soft/vp9/tables.rs from the tables printed in the VP9 specification (work/specs/webm-vp9/vp9.c.txt,
the text of the v0.6 PDF). The numbers are copied as printed; only the page headers and comments between them are
dropped. Each table's count is checked against the shape the specification gives it.

    python tools/vp9_tables.py
"""

import re
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parents[1]
SPEC = HERE / "work" / "specs" / "webm-vp9" / "vp9.c.txt"
OUT = HERE / "reelport" / "src" / "soft" / "vp9" / "tables.rs"

# name in the specification: (Rust name, element type, shape)
TABLES = [
    ("inv_map_table", "INV_MAP_TABLE", "u8", [255]),
    ("default_scan_4x4", "DEFAULT_SCAN_4X4", "u16", [16]),
    ("col_scan_4x4", "COL_SCAN_4X4", "u16", [16]),
    ("row_scan_4x4", "ROW_SCAN_4X4", "u16", [16]),
    ("default_scan_8x8", "DEFAULT_SCAN_8X8", "u16", [64]),
    ("col_scan_8x8", "COL_SCAN_8X8", "u16", [64]),
    ("row_scan_8x8", "ROW_SCAN_8X8", "u16", [64]),
    ("default_scan_16x16", "DEFAULT_SCAN_16X16", "u16", [256]),
    ("col_scan_16x16", "COL_SCAN_16X16", "u16", [256]),
    ("row_scan_16x16", "ROW_SCAN_16X16", "u16", [256]),
    ("default_scan_32x32", "DEFAULT_SCAN_32X32", "u16", [1024]),
    ("coefband_8x8plus", "COEFBAND_8X8PLUS", "u8", [1024]),
    ("pareto_table", "PARETO_TABLE", "u8", [128, 8]),
    ("dc_qlookup", "DC_QLOOKUP", "i32", [3, 256]),
    ("ac_qlookup", "AC_QLOOKUP", "i32", [3, 256]),
    ("kf_partition_probs", "KF_PARTITION_PROBS", "u8", [16, 3]),
    ("kf_y_mode_probs", "KF_Y_MODE_PROBS", "u8", [10, 10, 9]),
    ("kf_uv_mode_probs", "KF_UV_MODE_PROBS", "u8", [10, 9]),
    ("default_partition_probs", "DEFAULT_PARTITION_PROBS", "u8", [16, 3]),
    ("default_y_mode_probs", "DEFAULT_Y_MODE_PROBS", "u8", [4, 9]),
    ("default_uv_mode_probs", "DEFAULT_UV_MODE_PROBS", "u8", [10, 9]),
    ("default_skip_prob", "DEFAULT_SKIP_PROB", "u8", [3]),
    ("default_is_inter_prob", "DEFAULT_IS_INTER_PROB", "u8", [4]),
    ("default_comp_mode_prob", "DEFAULT_COMP_MODE_PROB", "u8", [5]),
    ("default_comp_ref_prob", "DEFAULT_COMP_REF_PROB", "u8", [5]),
    ("default_single_ref_prob", "DEFAULT_SINGLE_REF_PROB", "u8", [5, 2]),
    ("default_mv_sign_prob", "DEFAULT_MV_SIGN_PROB", "u8", [2]),
    ("default_mv_bits_prob", "DEFAULT_MV_BITS_PROB", "u8", [2, 10]),
    ("default_mv_class0_bit_prob", "DEFAULT_MV_CLASS0_BIT_PROB", "u8", [2]),
    ("default_tx_probs", "DEFAULT_TX_PROBS", "u8", [4, 2, 3]),
    ("default_inter_mode_probs", "DEFAULT_INTER_MODE_PROBS", "u8", [7, 3]),
    ("default_interp_filter_probs", "DEFAULT_INTERP_FILTER_PROBS", "u8", [4, 2]),
    ("default_mv_joint_probs", "DEFAULT_MV_JOINT_PROBS", "u8", [3]),
    ("default_mv_class_probs", "DEFAULT_MV_CLASS_PROBS", "u8", [2, 10]),
    ("default_mv_class0_fr_probs", "DEFAULT_MV_CLASS0_FR_PROBS", "u8", [2, 2, 3]),
    ("default_mv_class0_hp_prob", "DEFAULT_MV_CLASS0_HP_PROB", "u8", [2]),
    ("default_mv_fr_probs", "DEFAULT_MV_FR_PROBS", "u8", [2, 3]),
    ("default_mv_hp_prob", "DEFAULT_MV_HP_PROB", "u8", [2]),
    ("default_coef_probs", "DEFAULT_COEF_PROBS", "u8", [4, 2, 2, 6, 6, 3]),
    ("subpel_filters", "SUBPEL_FILTERS", "i32", [4, 16, 8]),
    ("cos64_lookup", "COS64_LOOKUP", "i32", [33]),
]


def clean_lines(text: str) -> list[str]:
    """The specification's lines without page breaks (the marker line and the three header lines after it)."""
    out = []
    lines = text.splitlines()
    i = 0
    while i < len(lines):
        if lines[i].startswith("=== page"):
            i += 4
            continue
        out.append(lines[i])
        i += 1
    return out


def numbers(lines: list[str], name: str) -> list[int]:
    head = re.compile(r"^\s*" + re.escape(name) + r"\s*\[")
    for i, line in enumerate(lines):
        if not head.match(line):
            continue
        # the opening brace may be on a later line (a long declaration)
        j = i
        body = ""
        while "{" not in body:
            body += lines[j] + "\n"
            j += 1
        start = body.index("{")
        body = body[start:]
        depth = 0
        text = ""
        k = j - 1
        rest = body
        while True:
            for ch in rest:
                if ch == "{":
                    depth += 1
                elif ch == "}":
                    depth -= 1
                text += ch
                if depth == 0:
                    break
            if depth == 0:
                break
            k += 1
            rest = lines[k] + "\n"
        text = re.sub(r"/\*.*?\*/", " ", text, flags=re.DOTALL)
        text = re.sub(r"//[^\n]*", " ", text)
        return [int(v) for v in re.findall(r"-?\d+", text)]
    sys.exit(f"table {name} not found")


def nest(values: list[int], shape: list[int]) -> str:
    if len(shape) == 1:
        return "[" + ", ".join(str(v) for v in values) + "]"
    step = len(values) // shape[0]
    return "[" + ", ".join(nest(values[i * step:(i + 1) * step], shape[1:]) for i in range(shape[0])) + "]"


def main() -> None:
    lines = clean_lines(SPEC.read_text(encoding="utf-8"))
    parts = [
        "//! VP9 tables, generated by tools/vp9_tables.py from the tables printed in the VP9 Bitstream & Decoding Process",
        "//! Specification v0.6 (work/specs/webm-vp9/vp9.c.txt). Do not edit by hand.",
        "",
        "#![allow(clippy::unreadable_literal)]",
        "",
    ]
    for spec_name, rust_name, ty, shape in TABLES:
        vals = numbers(lines, spec_name)
        want = 1
        for s in shape:
            want *= s
        if len(vals) != want:
            sys.exit(f"{spec_name}: {len(vals)} numbers, the shape {shape} needs {want}")
        t = ty
        for s in reversed(shape):
            t = f"[{t}; {s}]"
        parts.append(f"pub static {rust_name}: {t} = {nest(vals, shape)};")
        parts.append("")
        print(f"{spec_name}: {len(vals)}")
    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text("\n".join(parts), encoding="utf-8", newline="\n")
    print("wrote", OUT)


if __name__ == "__main__":
    main()
