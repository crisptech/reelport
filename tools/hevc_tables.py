"""Writes reelport/src/soft/hevc/ctxinit.rs: the CABAC context initValues of Rec. ITU-T H.265 (Tables 9-5 to 9-31),
read from the specification's text (work/specs/itu-h265/h265.txt), laid out for the decoder's flat context table
(one row per initType, Table 9-4 telling which ctxIdx each initType takes).

Each table is printed in the text as rows of ctxIdx numbers followed by "initValue" and as many values; the reader
checks that the indexes count up from 0 without a gap and that every row has as many values as indexes.

    python tools/hevc_tables.py
"""

import re
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parents[1]
SPEC = HERE / "work" / "specs" / "itu-h265" / "h265.txt"
OUT = HERE / "reelport" / "src" / "soft" / "hevc" / "ctxinit.rs"


def drop_page_heads(text: str) -> str:
    """Takes out each page break: the "=== page N ===" line, the running head and the page number (printed on its own
    line before the head on even pages, after it on odd ones)."""
    lines = text.split("\n")
    out = []
    i = 0
    while i < len(lines):
        if lines[i].startswith("=== page "):
            j = i + 1
            while j < len(lines) and not lines[j].startswith("Rec. ITU-T H.265"):
                if lines[j].strip() and not lines[j].strip().isdigit():
                    break
                j += 1
            if j < len(lines) and lines[j].startswith("Rec. ITU-T H.265"):
                j += 1
                if j < len(lines) and lines[j].strip().isdigit():
                    j += 1
                i = j
                continue
        out.append(lines[i])
        i += 1
    return "\n".join(out)


def read_tables(text: str) -> dict[int, list[int]]:
    """Table number -> initValue by ctxIdx, for Tables 9-5 to 9-31 (the second printing: the first is the contents)."""
    text = drop_page_heads(text)
    out = {}
    for t in range(5, 32):
        heads = [m.start() for m in re.finditer(rf"^Table 9-{t} – Values of initValue", text, re.MULTILINE)]
        if len(heads) < 2:
            sys.exit(f"Table 9-{t} not found twice")
        start = heads[1]
        end = text.find("Table 9-", start + 10)
        body = text[start:end]
        body = re.sub(r"=== page \d+ ===", " ", body)
        body = re.sub(r"Rec\. ITU-T H\.265 \(V11\) \(01/2026\)", " ", body)
        # past the heading: "... ctxIdx of <name>" then rows of indexes and values
        body = body.split("ctxIdx of", 1)[1]
        chunks = body.split("initValue")
        values: list[int] = []
        expect = 0
        pending: list[int] = []
        for k, chunk in enumerate(chunks):
            nums = [int(x) for x in re.findall(r"(?<![\w-])\d+(?![\w-])", chunk)]
            if k == 0:
                pending = nums
                continue
            # this chunk starts with the values of the row before, then the next row's indexes
            n = len(pending)
            if pending != list(range(expect, expect + n)):
                sys.exit(f"Table 9-{t}: indexes {pending} do not follow {expect}")
            row, pending = nums[:n], nums[n:]
            if len(row) != n:
                sys.exit(f"Table 9-{t}: {n} indexes but {len(row)} values")
            values += row
            expect += n
        if pending:
            sys.exit(f"Table 9-{t}: indexes left without values: {pending}")
        out[t] = values
    return out


# The decoder's flat layout: (name, table, contexts, [ctxIdx list for initType 0, 1, 2]) per Table 9-4. initType 0
# (I slices) has no context for the inter syntax elements; its row repeats initType 1's there (never read).
def r(a: int, b: int) -> list[int]:
    return list(range(a, b + 1))


LAYOUT = [
    ("SAO_MERGE", 5, [[0], [1], [2]]),
    ("SAO_TYPE", 6, [[0], [1], [2]]),
    ("SPLIT_CU", 7, [r(0, 2), r(3, 5), r(6, 8)]),
    ("TRANSQUANT_BYPASS", 8, [[0], [1], [2]]),
    ("CU_SKIP", 9, [r(0, 2), r(0, 2), r(3, 5)]),
    ("PRED_MODE", 10, [[0], [0], [1]]),
    ("PART_MODE", 11, [[0, 0, 0, 0], r(1, 4), r(5, 8)]),
    ("PREV_INTRA_LUMA", 12, [[0], [1], [2]]),
    ("CHROMA_PRED", 13, [[0], [1], [2]]),
    ("RQT_ROOT_CBF", 14, [[0], [0], [1]]),
    ("MERGE_FLAG", 15, [[0], [0], [1]]),
    ("MERGE_IDX", 16, [[0], [0], [1]]),
    ("INTER_PRED", 17, [r(0, 4), r(0, 4), r(5, 9)]),
    ("REF_IDX", 18, [r(0, 1), r(0, 1), r(2, 3)]),
    ("MVP_FLAG", 19, [[0], [0], [1]]),
    ("SPLIT_TRANSFORM", 20, [r(0, 2), r(3, 5), r(6, 8)]),
    ("CBF_LUMA", 21, [r(0, 1), r(2, 3), r(4, 5)]),
    ("CBF_CHROMA", 22, [r(0, 3) + [12], r(4, 7) + [13], r(8, 11) + [14]]),
    ("MVD_GT0", 23, [[0], [0], [2]]),
    ("MVD_GT1", 23, [[1], [1], [3]]),
    ("CU_QP_DELTA", 24, [r(0, 1), r(2, 3), r(4, 5)]),
    ("TRANSFORM_SKIP", 25, [[0, 3], [1, 4], [2, 5]]),
    ("LAST_X", 26, [r(0, 17), r(18, 35), r(36, 53)]),
    ("LAST_Y", 27, [r(0, 17), r(18, 35), r(36, 53)]),
    ("CSBF", 28, [r(0, 3), r(4, 7), r(8, 11)]),
    ("SIG", 29, [r(0, 41) + [126, 127], r(42, 83) + [128, 129], r(84, 125) + [130, 131]]),
    ("GT1", 30, [r(0, 23), r(24, 47), r(48, 71)]),
    ("GT2", 31, [r(0, 5), r(6, 11), r(12, 17)]),
]


def main() -> None:
    text = SPEC.read_text(encoding="utf-8")
    tables = read_tables(text)
    rows: list[list[int]] = [[], [], []]
    consts = []
    at = 0
    for name, t, per_type in LAYOUT:
        n = len(per_type[0])
        if any(len(p) != n for p in per_type):
            sys.exit(f"{name}: initTypes take different counts")
        consts.append(f"    pub const {name}: usize = {at};")
        for it in range(3):
            for idx in per_type[it]:
                if idx >= len(tables[t]):
                    sys.exit(f"{name}: ctxIdx {idx} past Table 9-{t} ({len(tables[t])} values)")
                rows[it].append(tables[t][idx])
        at += n
    lines = [
        "//! CABAC context initialization values (Rec. ITU-T H.265 Tables 9-5 to 9-31), by initType, in the decoder's",
        "//! flat context layout. Written by tools/hevc_tables.py from the specification's text: do not edit.",
        "",
        "/// Where each syntax element's contexts start in the flat table.",
        "pub mod ctx {",
        *consts,
        f"    pub const COUNT: usize = {at};",
        "}",
        "",
        "/// initValue for every context, for initType 0 (I slices), 1 and 2 (Table 9-4).",
        "pub const INIT_VALUES: [[u8; ctx::COUNT]; 3] = [",
    ]
    for it in range(3):
        vals = rows[it]
        lines.append("    [")
        for k in range(0, len(vals), 24):
            lines.append("        " + ", ".join(str(v) for v in vals[k:k + 24]) + ",")
        lines.append("    ],")
    lines.append("];")
    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text("\n".join(lines) + "\n", encoding="utf-8", newline="\n")
    counts = {t: len(v) for t, v in tables.items()}
    print(f"wrote {OUT.relative_to(HERE)}: {at} contexts a row; table sizes {counts}")


if __name__ == "__main__":
    main()
