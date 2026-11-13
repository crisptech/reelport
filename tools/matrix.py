"""Bit-exactness matrix for the software H.264 decoder.

Encodes small test streams with FFmpeg's libx264 (one per feature), decodes each with FFmpeg (the
reference) and with reelport's decoder (examples/h264soft), and compares every frame: the target is a
maximum difference of 0. Streams and frames go to work/matrix (git-ignored).

    python tools/matrix.py                 # the whole matrix
    python tools/matrix.py --only cavlc    # streams whose name contains "cavlc"
    python tools/matrix.py --list          # the streams and their x264 options

Needs ffmpeg (with libx264) on PATH and `cargo build --release --examples` first.
"""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
WORK = ROOT / "work" / "matrix"
TOOL = ROOT / "target" / "release" / "examples" / "h264soft.exe"

# name, source (320 = 320x240, 322 = 322x242 for cropping), frames, x264 options (FFmpeg -x264-params),
# extra FFmpeg options
BASE = "threads=1:scenecut=0"
STREAMS: list[tuple[str, int, int, str, list[str]]] = [
    ("intra-cavlc-nodeblock", 320, 30, f"{BASE}:keyint=1:cabac=0:no-deblock=1:8x8dct=0", ["-profile:v", "baseline"]),
    ("intra-cavlc", 320, 30, f"{BASE}:keyint=1:cabac=0:8x8dct=0", ["-profile:v", "baseline"]),
    ("intra-cabac", 320, 30, f"{BASE}:keyint=1:8x8dct=0", ["-profile:v", "main"]),
    ("intra-cabac-8x8", 320, 30, f"{BASE}:keyint=1", ["-profile:v", "high"]),
    ("intra-cavlc-8x8", 320, 30, f"{BASE}:keyint=1:cabac=0", ["-profile:v", "high"]),
    ("baseline-cavlc", 320, 90, f"{BASE}:keyint=30:bframes=0:cabac=0:ref=1:8x8dct=0", ["-profile:v", "baseline"]),
    ("baseline-cavlc-odd", 322, 90, f"{BASE}:keyint=30:bframes=0:cabac=0:ref=1:8x8dct=0", ["-profile:v", "baseline"]),
    ("main-cabac-p", 320, 90, f"{BASE}:keyint=30:bframes=0:ref=1:8x8dct=0", ["-profile:v", "main"]),
    ("main-cabac", 320, 90, f"{BASE}:keyint=30:bframes=2:ref=2:8x8dct=0:b-pyramid=none", ["-profile:v", "main"]),
    ("high-no8x8", 320, 90, f"{BASE}:keyint=30:bframes=2:ref=3:8x8dct=0", ["-profile:v", "high"]),
    ("high-8x8", 320, 90, f"{BASE}:keyint=30:bframes=2:ref=3:8x8dct=1", ["-profile:v", "high"]),
    ("high-8x8-cavlc", 320, 90, f"{BASE}:keyint=30:bframes=2:ref=3:8x8dct=1:cabac=0", ["-profile:v", "high"]),
    ("bframes-0", 320, 90, f"{BASE}:keyint=60:bframes=0:ref=3", ["-profile:v", "high"]),
    ("bframes-2", 320, 90, f"{BASE}:keyint=60:bframes=2:b-pyramid=none:ref=3", ["-profile:v", "high"]),
    ("bframes-3-pyramid", 320, 90, f"{BASE}:keyint=60:bframes=3:b-pyramid=normal:ref=3", ["-profile:v", "high"]),
    ("bframes-5-pyramid", 320, 90, f"{BASE}:keyint=60:bframes=5:b-pyramid=normal:b-adapt=0:ref=4", ["-profile:v", "high"]),
    ("bframes-3-nopyramid", 320, 90, f"{BASE}:keyint=60:bframes=3:b-pyramid=none:b-adapt=0:ref=3", ["-profile:v", "high"]),
    ("ref-1", 320, 90, f"{BASE}:keyint=60:bframes=2:ref=1", ["-profile:v", "high"]),
    ("ref-4", 320, 90, f"{BASE}:keyint=60:bframes=2:ref=4", ["-profile:v", "high"]),
    ("ref-16", 320, 120, f"{BASE}:keyint=120:bframes=2:ref=16", ["-profile:v", "high"]),
    ("weightp-1", 320, 90, f"{BASE}:keyint=60:bframes=0:weightp=1:ref=3", ["-profile:v", "high"]),
    ("weightp-2", 320, 90, f"{BASE}:keyint=60:bframes=2:weightp=2:ref=3", ["-profile:v", "high"]),
    ("weightb", 320, 90, f"{BASE}:keyint=60:bframes=3:weightb=1:ref=3", ["-profile:v", "high"]),
    ("no-weightb", 320, 90, f"{BASE}:keyint=60:bframes=3:weightb=0:ref=3", ["-profile:v", "high"]),
    ("direct-spatial", 320, 90, f"{BASE}:keyint=60:bframes=3:direct=spatial:ref=3", ["-profile:v", "high"]),
    ("direct-temporal", 320, 90, f"{BASE}:keyint=60:bframes=3:direct=temporal:ref=3", ["-profile:v", "high"]),
    ("direct-temporal-no8x8inf", 320, 90, f"{BASE}:keyint=60:bframes=3:direct=temporal:ref=3:8x8dct=0", ["-profile:v", "main"]),
    ("slices-4", 320, 90, f"{BASE}:keyint=60:bframes=2:slices=4:ref=3", ["-profile:v", "high"]),
    ("slices-4-cavlc", 320, 90, f"{BASE}:keyint=60:bframes=0:slices=4:ref=3:cabac=0:8x8dct=0", ["-profile:v", "baseline"]),
    ("slices-max-mbs", 320, 60, f"{BASE}:keyint=60:bframes=2:slice-max-mbs=37:ref=2", ["-profile:v", "high"]),
    ("qp-10", 320, 60, f"{BASE}:keyint=30:bframes=2:qp=10", ["-profile:v", "high"]),
    ("qp-26", 320, 60, f"{BASE}:keyint=30:bframes=2:qp=26", ["-profile:v", "high"]),
    ("qp-45", 320, 60, f"{BASE}:keyint=30:bframes=2:qp=45", ["-profile:v", "high"]),
    ("qp-51", 320, 60, f"{BASE}:keyint=30:bframes=2:qp=51", ["-profile:v", "high"]),
    ("deblock-off", 320, 60, f"{BASE}:keyint=30:bframes=2:no-deblock=1", ["-profile:v", "high"]),
    ("deblock-plus", 320, 60, f"{BASE}:keyint=30:bframes=2:deblock=3,3", ["-profile:v", "high"]),
    ("deblock-minus", 320, 60, f"{BASE}:keyint=30:bframes=2:deblock=-3,-2", ["-profile:v", "high"]),
    ("cqm-jvt", 320, 60, f"{BASE}:keyint=30:bframes=2:cqm=jvt", ["-profile:v", "high"]),
    ("cqm-jvt-cavlc", 320, 60, f"{BASE}:keyint=30:bframes=0:cqm=jvt:cabac=0", ["-profile:v", "high"]),
    ("constrained-intra", 320, 90, f"{BASE}:keyint=60:bframes=2:constrained-intra=1", ["-profile:v", "high"]),
    ("constrained-intra-cavlc", 320, 90, f"{BASE}:keyint=60:bframes=0:constrained-intra=1:cabac=0:8x8dct=0", ["-profile:v", "baseline"]),
    ("odd-size", 322, 90, f"{BASE}:keyint=60:bframes=3:ref=3", ["-profile:v", "high"]),
    ("odd-size-cavlc", 322, 90, f"{BASE}:keyint=60:bframes=0:cabac=0:8x8dct=0", ["-profile:v", "baseline"]),
    ("chroma-qp-offset", 320, 60, f"{BASE}:keyint=30:bframes=2:chroma-qp-offset=-6", ["-profile:v", "high"]),
    ("me-umh-subme-10", 320, 60, f"{BASE}:keyint=30:bframes=3:me=umh:subme=10:trellis=2:partitions=all", ["-profile:v", "high"]),
    ("partitions-all-cavlc", 320, 60, f"{BASE}:keyint=30:bframes=0:partitions=all:cabac=0:8x8dct=0:subme=9", ["-profile:v", "baseline"]),
    ("lossy-intra-refresh", 320, 90, f"{BASE}:keyint=60:bframes=0:intra-refresh=1", ["-profile:v", "high"]),
    ("open-gop", 320, 90, f"{BASE}:keyint=30:bframes=3:open-gop=1", ["-profile:v", "high"]),
    ("cabac-idc-1", 320, 60, f"{BASE}:keyint=30:bframes=2:cabac-idc=1", ["-profile:v", "high"]),
    ("cabac-idc-2", 320, 60, f"{BASE}:keyint=30:bframes=2:cabac-idc=2", ["-profile:v", "high"]),
    ("cabac-idc-1-qp18", 320, 60, f"{BASE}:keyint=30:bframes=2:cabac-idc=1:qp=18", ["-profile:v", "high"]),
    ("cabac-idc-1-qp40", 320, 60, f"{BASE}:keyint=30:bframes=2:cabac-idc=1:qp=40", ["-profile:v", "high"]),
    ("cabac-idc-2-qp40", 320, 60, f"{BASE}:keyint=30:bframes=2:cabac-idc=2:qp=40", ["-profile:v", "high"]),
    ("cabac-idc-1-main", 320, 60, f"{BASE}:keyint=30:bframes=2:cabac-idc=1:8x8dct=0", ["-profile:v", "main"]),
    ("cabac-idc-2-main", 320, 60, f"{BASE}:keyint=30:bframes=2:cabac-idc=2:8x8dct=0", ["-profile:v", "main"]),
    ("bframes-16", 320, 90, f"{BASE}:keyint=90:bframes=16:b-adapt=0:ref=2", ["-profile:v", "high"]),
    ("b-pyramid-strict", 320, 90, f"{BASE}:keyint=60:bframes=3:b-pyramid=strict:ref=4", ["-profile:v", "high"]),
    ("temporal-weightb", 320, 90, f"{BASE}:keyint=60:bframes=3:direct=temporal:weightb=1:ref=3", ["-profile:v", "high"]),
    ("temporal-pyramid-ref4", 320, 90, f"{BASE}:keyint=60:bframes=5:b-pyramid=normal:direct=temporal:ref=4", ["-profile:v", "high"]),
    ("slices-4-deblock-offsets", 320, 60, f"{BASE}:keyint=30:bframes=2:slices=4:deblock=2,-2", ["-profile:v", "high"]),
    ("slices-7-cavlc-b", 322, 60, f"{BASE}:keyint=30:bframes=2:slices=7:cabac=0", ["-profile:v", "high"]),
    ("ref-16-b", 320, 90, f"{BASE}:keyint=90:bframes=3:ref=16:mixed-refs=1", ["-profile:v", "high"]),
    ("i-pcm-attempt", 320, 30, f"{BASE}:keyint=30:bframes=0:qp=1", ["-profile:v", "high", "@noise"]),
    ("i-pcm-attempt-cavlc", 320, 30, f"{BASE}:keyint=30:bframes=0:qp=1:cabac=0:8x8dct=0", ["-profile:v", "baseline", "@noise"]),
]

# cabac_init_idc 1 with the 8x8 transform allowed: refused for now (see the README)
EXPECT_REFUSED = {"cabac-idc-1", "cabac-idc-1-qp18", "cabac-idc-1-qp40"}

# controls: a comparison that must fail (and one that must still pass) to show the checks can tell
CONTROLS: list[tuple[str, list[str], bool]] = [
    ("high-8x8", ["--shift", "1"], False),
    ("baseline-cavlc", ["--shift", "1"], False),
    ("bframes-3-pyramid", ["--shift", "1"], False),
    ("high-8x8", ["--no-deblock"], False),
    ("baseline-cavlc", ["--no-deblock"], False),
    ("slices-4", ["--no-deblock"], False),
    ("deblock-off", ["--no-deblock"], True),
    ("intra-cavlc-nodeblock", ["--no-deblock"], True),
]

# synthetic sources for the fade and high-motion streams (made from the 320 source by FFmpeg filters)
SYNTH = {
    "fade": "fade=t=in:st=0:d=1.5,fade=t=out:st=2.5:d=1.5",
    "motion": "scroll=horizontal=0.03:vertical=0.02",
    "noise": "noise=alls=100:allf=t+u",
}
STREAMS += [
    ("fade-weightp", 320, 120, f"{BASE}:keyint=120:bframes=2:weightp=2:weightb=1:ref=3", ["-profile:v", "high", "@fade"]),
    ("fade-weightp-cavlc", 320, 120, f"{BASE}:keyint=120:bframes=0:weightp=2:cabac=0", ["-profile:v", "high", "@fade"]),
    ("high-motion", 320, 120, f"{BASE}:keyint=120:bframes=3:ref=4:me=umh:merange=32", ["-profile:v", "high", "@motion"]),
]


def run(cmd: list[str], **kw) -> subprocess.CompletedProcess:
    return subprocess.run(cmd, capture_output=True, text=True, check=False, **kw)


def source(size: int) -> Path:
    return ROOT / "work" / f"src{size}.yuv"


def make(name: str, size: int, frames: int, params: str, extra: list[str]) -> Path:
    WORK.mkdir(parents=True, exist_ok=True)
    mp4 = WORK / f"{name}.mp4"
    if mp4.exists():
        return mp4
    w, h = (320, 240) if size == 320 else (322, 242)
    vf = []
    ffx = []
    for e in extra:
        if e.startswith("@"):
            vf.append(SYNTH[e[1:]])
        else:
            ffx.append(e)
    cmd = ["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-f", "rawvideo", "-pix_fmt", "yuv420p", "-s", f"{w}x{h}", "-r", "30", "-i", str(source(size))]
    if vf:
        cmd += ["-vf", ",".join(vf)]
    cmd += ["-frames:v", str(frames), "-c:v", "libx264", "-x264-params", params, *ffx, "-an", str(mp4)]
    r = run(cmd)
    if r.returncode != 0:
        raise RuntimeError(f"{name}: encode failed: {r.stderr.strip()[-400:]}")
    return mp4


def reference(mp4: Path) -> Path:
    yuv = mp4.with_suffix(".ref.yuv")
    if not yuv.exists():
        r = run(["ffmpeg", "-hide_banner", "-loglevel", "error", "-y", "-hwaccel", "none", "-threads", "1", "-i", str(mp4), "-f", "rawvideo", "-pix_fmt", "yuv420p", str(yuv)])
        if r.returncode != 0:
            raise RuntimeError(f"{mp4.name}: reference decode failed: {r.stderr.strip()[-400:]}")
    return yuv


def compare(mp4: Path, ref: Path, *extra: str) -> dict:
    r = run([str(TOOL), "compare", str(mp4), str(ref), *extra], timeout=120)
    try:
        return json.loads(r.stdout.strip().splitlines()[-1])
    except (IndexError, json.JSONDecodeError):
        return {"error": (r.stderr or r.stdout).strip()[-300:], "frames": 0, "differ": -1}


def controls() -> int:
    by_name = {st[0]: st for st in STREAMS}
    wrong = 0
    for name, extra, must_match in CONTROLS:
        _, size, frames, params, opts = by_name[name]
        mp4 = make(name, size, frames, params, opts)
        res = compare(mp4, reference(mp4), *extra)
        matched = res.get("differ") == 0 and res.get("frames", 0) > 0 and not res.get("error")
        good = matched == must_match
        wrong += not good
        want = "must match" if must_match else "must differ"
        print(f"{'ok  ' if good else 'FAIL'} control {name:24} {' '.join(extra):12} {want}: frames {res.get('frames')}, differ {res.get('differ')} {res.get('error', '')[:60]}", flush=True)
    print(f"{len(CONTROLS) - wrong} of {len(CONTROLS)} controls behaved")
    return 1 if wrong else 0


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--only", default="")
    ap.add_argument("--list", action="store_true")
    ap.add_argument("--json", default="")
    ap.add_argument("--controls", action="store_true", help="run the controls instead of the matrix")
    a = ap.parse_args()
    if a.controls:
        return controls()
    rows = []
    failed = 0
    refused = 0
    for name, size, frames, params, extra in STREAMS:
        if a.only and a.only not in name:
            continue
        if a.list:
            print(f"{name:28} {size} {frames:4} {params} {' '.join(extra)}")
            continue
        mp4 = make(name, size, frames, params, extra)
        ref = reference(mp4)
        res = compare(mp4, ref)
        if name in EXPECT_REFUSED:
            # a stream the decoder must turn down (and say so), not decode wrongly
            ok = bool(res.get("refused")) and res.get("differ") == 0
            refused += ok
        else:
            ok = res.get("differ") == 0 and res.get("frames", 0) == frames and res.get("damaged", 1) == 0 and res.get("reference_left", 1) == 0 and not res.get("error") and not res.get("refused")
        failed += not ok
        res.update(name=name, x264=params, size=f"{320 if size == 320 else 322}x{240 if size == 320 else 242}", ok=ok)
        rows.append(res)
        extra_txt = "" if ok else f"  first differing frame {res.get('first_diff')} (macroblock {res.get('first_mb')}), max diff {res.get('max_diff')}, {res.get('error', '')}"
        word = "FAIL" if not ok else ("refd" if name in EXPECT_REFUSED else "ok  ")
        print(f"{word} {name:28} frames {res.get('frames')}, differ {res.get('differ')}{extra_txt} {res.get('refused', '')[:80]}", flush=True)
    if a.json:
        Path(a.json).write_text(json.dumps(rows, indent=1))
    if not a.list:
        print(f"{len(rows)} streams: {len(rows) - failed - refused} identical, {refused} refused as expected, {failed} failed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
