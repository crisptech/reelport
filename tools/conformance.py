"""Runs the software H.264 decoder over the JVT conformance bitstreams (ITU-T H.264.1).

The suite is not part of this repository: put its zip files under work/conformance/h264/<set>/ (git-ignored).
Each zip is unpacked into its own new folder under work/conformance/h264/unpacked/<set>/<name>/ (names are
checked so nothing lands outside it), the bitstream is decoded with examples/h264soft and every frame is
compared with the reference decoder's YUV from the zip (with FFmpeg's frames when the zip has none).

    python -I tools/conformance.py                 # everything
    python -I tools/conformance.py --only CABA     # zips whose name contains "CABA"
    python -I tools/conformance.py --json work/conformance/results.json

Each stream ends up as one of: identical; differs; refused (the decoder said the stream uses something it
does not support: interlace, slice groups, 4:2:2 and so on); not tested (no usable bitstream or reference).
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SUITE = ROOT / "work" / "conformance" / "h264"
UNPACKED = SUITE / "unpacked"
TOOL = ROOT / "target" / "release" / "examples" / "h264soft.exe"
STREAM_EXT = {".264", ".jsv", ".avc", ".26l", ".jvt", ".h264", ".bit", ".bits", ".bs"}
MAX_UNPACKED = 3 << 30


def unpack(zip_path: Path, dest: Path) -> list[Path]:
    """Extracts the zip into `dest` (created new) and returns the files written."""
    marker = dest / ".unpacked"
    if marker.exists():
        return [p for p in dest.rglob("*") if p.is_file() and p.name != ".unpacked"]
    dest.mkdir(parents=True, exist_ok=True)
    root = dest.resolve()
    written = []
    with zipfile.ZipFile(zip_path) as z:
        if sum(i.file_size for i in z.infolist()) > MAX_UNPACKED:
            raise RuntimeError("the zip unpacks to more than 3 GB")
        for info in z.infolist():
            if info.is_dir():
                continue
            # flatten: only the file name is used, so a path inside the zip cannot leave the folder
            name = Path(info.filename.replace("\\", "/")).name
            if not name or name.startswith("."):
                continue
            target = (root / name).resolve()
            if root not in target.parents:
                continue
            n = 1
            while target.exists():
                target = root / f"{Path(name).stem}.{n}{Path(name).suffix}"
                n += 1
            with z.open(info) as src, open(target, "wb") as out:
                while chunk := src.read(1 << 20):
                    out.write(chunk)
            written.append(target)
    marker.write_text("ok")
    return written


def is_stream(f: Path) -> bool:
    ext = f.suffix.lower()
    return ext in STREAM_EXT or ext.startswith(".264")


def pairs(files: list[Path]) -> list[tuple[Path, list[Path]]]:
    """Each bitstream of a zip with the reference YUV files that may belong to it (best guess first)."""
    streams = sorted(f for f in files if is_stream(f))
    yuvs = [f for f in files if f.suffix.lower() == ".yuv" and ".ffmpeg." not in f.name and ".none." not in f.name]
    out = []
    for st in streams:
        stem = st.stem.lower()
        mine = [y for y in yuvs if y.stem.lower() == stem]
        mine += [y for y in yuvs if y not in mine and (y.stem.lower().startswith(stem) or stem.startswith(y.stem.lower().replace("_dec", "").replace("_rec", "")))]
        if not mine and len(streams) == 1:
            mine = sorted(yuvs, key=lambda f: -f.stat().st_size)
        out.append((st, mine))
    if len(out) > 1 and any(y for _, y in out):
        # several bitstreams: the ones with their own reference are the tests (others are layers or extracts)
        out = [p for p in out if p[1]] + [p for p in out if not p[1]]
    return out


def ffmpeg_reference(stream: Path) -> Path | None:
    out = stream.with_suffix(".ffmpeg.yuv")
    if out.exists() and out.stat().st_size > 0:
        return out
    r = subprocess.run(
        ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-hwaccel", "none", "-threads", "1", "-i", str(stream), "-fps_mode", "passthrough", "-f", "rawvideo", "-pix_fmt", "yuv420p", str(out)],
        capture_output=True,
        text=True,
        timeout=600,
        check=False,
    )
    return out if r.returncode == 0 and out.exists() and out.stat().st_size > 0 else None


def compare(stream: Path, yuv: Path) -> dict | None:
    try:
        r = subprocess.run([str(TOOL), "compare", str(stream), str(yuv)], capture_output=True, text=True, timeout=900, check=False)
    except subprocess.TimeoutExpired:
        return {"error": "timed out", "frames": 0, "differ": -1}
    try:
        return json.loads(r.stdout.strip().splitlines()[-1])
    except (IndexError, json.JSONDecodeError):
        return {"error": f"no result (exit code {r.returncode}): {(r.stderr or r.stdout).strip()[-200:]}", "frames": 0, "differ": -1}


def identical(j: dict) -> bool:
    return not j.get("error") and not j.get("refused") and j.get("differ") == 0 and j.get("frames", 0) > 0 and j.get("reference_left", 1) == 0 and j.get("damaged", 1) == 0 and j.get("decoder_failures", 1) == 0


def run_stream(name: str, group: str, stream: Path, yuvs: list[Path]) -> dict:
    row = {"name": name, "set": group, "stream": stream.name, "result": "not tested", "detail": "", "frames": 0, "reference": "suite"}
    if not yuvs:
        y = ffmpeg_reference(stream)
        row["reference"] = "ffmpeg" if y else "none"
        if y is None:
            # still ask the decoder: a clean refusal is a result
            y = stream.with_suffix(".none.yuv")
            y.write_bytes(b"")
        yuvs = [y]
    j = None
    for y in yuvs:
        j = compare(stream, y)
        if identical(j) or j.get("refused"):
            break
    row["frames"] = j.get("frames", 0)
    row["size"] = j.get("size", "")
    if j.get("refused"):
        # frames compared before the refusal must still be right
        bad = max(j.get("differ", 0), 0)
        row.update(result="differs" if bad else "refused", detail=j["refused"] + (f" ({bad} of {row['frames']} frames before it differ)" if bad else ""))
    elif row["reference"] == "none":
        row.update(result="not tested", detail="no reference frames (and FFmpeg could not decode it)")
    elif identical(j):
        row["result"] = "identical"
    else:
        row["result"] = "differs"
        row["detail"] = (
            f"{j.get('differ')} of {j.get('frames')} frames differ, first {j.get('first_diff')} (macroblock {j.get('first_mb')}), max {j.get('max_diff')}; "
            f"reference bytes left {j.get('reference_left')}; damaged {j.get('damaged')}; {j.get('error') or j.get('last_error') or ''}"
        )
    return row


def run_zip(zip_path: Path, group: str) -> list[dict]:
    name = zip_path.stem
    try:
        files = unpack(zip_path, UNPACKED / group / name)
    except (zipfile.BadZipFile, OSError, RuntimeError) as e:
        return [{"name": name, "set": group, "result": "not tested", "detail": f"cannot unpack: {e}", "frames": 0, "reference": ""}]
    found = pairs(files)
    if not found:
        return [{"name": name, "set": group, "result": "not tested", "detail": "no bitstream in the zip", "frames": 0, "reference": ""}]
    if len(found) == 1:
        return [run_stream(name, group, *found[0])]
    return [run_stream(f"{name}/{st.name}", group, st, yuvs) for st, yuvs in found]


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--only", default="")
    ap.add_argument("--json", default="")
    a = ap.parse_args()
    rows = []
    for group in sorted(p.name for p in SUITE.iterdir() if p.is_dir() and p.name != "unpacked"):
        for z in sorted((SUITE / group).glob("*.zip")):
            if a.only and a.only.lower() not in z.stem.lower():
                continue
            for row in run_zip(z, group):
                rows.append(row)
                print(f"{row['result']:10} {group:6} {row['name']:44} frames {row['frames']:4} {row['reference']:6} {row['detail'][:150]}", flush=True)
    count = {k: sum(r["result"] == k for r in rows) for k in ("identical", "differs", "refused", "not tested")}
    print(f"{len(rows)} streams: {count['identical']} identical, {count['differs']} differ, {count['refused']} refused, {count['not tested']} not tested")
    if a.json:
        Path(a.json).write_text(json.dumps(rows, indent=1))
    return 1 if count["differs"] else 0


if __name__ == "__main__":
    sys.exit(main())
