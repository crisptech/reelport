"""reelport's VP9 uncompressed headers against FFmpeg's reading of the same file, syntax element by element.

FFmpeg is run as a black box: `ffmpeg -i FILE -c copy -bsf:v trace_headers -f null -` prints every syntax
element it reads, one "Frame" per frame (the frames of a superframe one by one). reelport's side is the
`vp9headers` example (cargo build --release --examples). Every element FFmpeg prints that reelport also reports
(directly, or through the value the specification derives from it) is compared; the rest are not compared.
The size of the uncompressed header is derived from the bit position FFmpeg prints for header_size_in_bytes.

    python tools/vp9trace.py FILE [FILE...] [--frames N] [--shift K]

--shift K pairs reelport's frame i with FFmpeg's frame i + K: a control that must fail. Prints one line per
file and exits 1 when any element differs (or, with --shift, when none does).
"""
import argparse
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
EXE = ROOT / "target" / "release" / "examples" / "vp9headers.exe"
ELEMENT = re.compile(r"^\[trace_headers @ [0-9a-f]+\] (\d+) +(\S+) +[01]* = (-?\d+)$")
LITERAL_TO_TYPE = (1, 0, 2, 3)
DIRECT = ("profile_low_bit", "profile_high_bit", "show_existing_frame", "frame_to_show_map_idx", "frame_type",
          "show_frame", "error_resilient_mode", "intra_only", "reset_frame_context", "color_space", "color_range",
          "refresh_frame_flags", "allow_high_precision_mv", "refresh_frame_context", "frame_parallel_decoding_mode",
          "frame_context_idx", "loop_filter_level", "loop_filter_sharpness", "loop_filter_delta_enabled",
          "loop_filter_delta_update", "base_q_idx", "segmentation_enabled", "segmentation_update_map",
          "segmentation_temporal_update", "segmentation_update_data", "segmentation_abs_or_delta_update",
          "tile_cols_log2", "tile_rows_log2", "header_size_in_bytes")
DIRECT_ARRAYS = ("ref_frame_idx[", "ref_frame_sign_bias[", "found_ref[", "update_ref_delta[", "loop_filter_ref_deltas[",
                 "update_mode_delta[", "loop_filter_mode_deltas[")
SUPERFRAME = ("superframe_marker", "bytes_per_framesize_minus_1", "frames_in_superframe_minus_1", "frame_sizes[")


def trace(path: Path, frames: int | None) -> list[dict]:
    """FFmpeg's frames in decoding order, each with its packet and the bit position of each element."""
    cmd = ["ffmpeg", "-hide_banner", "-i", str(path), "-map", "0:v:0", "-c", "copy", "-bsf:v", "trace_headers"]
    if frames:
        cmd += ["-frames:v", str(frames)]
    p = subprocess.run(cmd + ["-f", "null", "-"], capture_output=True, text=True, errors="replace", check=False)
    out, cur, pk = [], None, -1
    for line in p.stderr.splitlines():
        if "] Packet: " in line:
            pk += 1
            cur = None
            continue
        if line.endswith("] Frame"):
            cur = {"pk": pk, "_pos": {}}
            out.append(cur)
            continue
        m = ELEMENT.match(line)
        if not m or cur is None:
            continue
        pos, name, value = int(m.group(1)), m.group(2), int(m.group(3))
        if name.startswith(SUPERFRAME):
            continue
        if name not in cur:
            cur[name] = value
            cur["_pos"][name] = pos
    return out


def ours(path: Path, frames: int | None) -> list[dict]:
    cmd = [str(EXE), str(path)] + (["--frames", str(frames)] if frames else [])
    p = subprocess.run(cmd, capture_output=True, text=True, check=False)
    if p.returncode != 0:
        raise RuntimeError(p.stderr.strip())
    return [{k: int(v) for k, v in (kv.split("=") for kv in line.split())} for line in p.stdout.splitlines()]


def expected(t: dict) -> dict:
    """What FFmpeg's elements say each reported value must be (names as vp9headers prints them)."""
    e = {}
    for name, v in t.items():
        if name == "_pos":
            continue
        if name == "pk" or name in DIRECT or name.startswith(DIRECT_ARRAYS):
            e[name] = v
        elif name == "ten_or_twelve_bit":
            e["BitDepth"] = 12 if v else 10
        elif name in ("frame_width_minus_1", "frame_height_minus_1"):
            e["FrameWidth" if "width" in name else "FrameHeight"] = v + 1
        elif name in ("render_width_minus_1", "render_height_minus_1"):
            e["render_width" if "width" in name else "render_height"] = v + 1
        elif name == "is_filter_switchable" and v == 1:
            e["interpolation_filter"] = 4
        elif name == "raw_interpolation_filter_type":
            e["interpolation_filter"] = LITERAL_TO_TYPE[v]
        elif name.endswith(".delta_coded"):
            base = name[: -len(".delta_coded")]
            e[base] = t.get(base + ".delta_q", 0) if v else 0
        elif name.endswith(".prob_coded"):
            base = name[: -len(".prob_coded")]
            e[base] = t.get(base + ".prob", 0) if v else 255
        elif name.startswith("feature_enabled["):
            idx = name[len("feature_enabled"):]
            e["FeatureEnabled" + idx] = v
            mag = t.get("feature_value" + idx, 0) if v else 0
            e["FeatureData" + idx] = -mag if t.get("feature_sign" + idx, 0) else mag
    if t.get("frame_type") == 0 and t.get("show_existing_frame") == 0 and "ten_or_twelve_bit" not in t:
        e["BitDepth"] = 8
    if t.get("segmentation_update_map") == 1 and t.get("segmentation_temporal_update") == 0:
        for i in range(3):
            e[f"segmentation_pred_prob[{i}]"] = 255
    if "header_size_in_bytes" in t:
        e["UncompressedHeaderSize"] = (t["_pos"]["header_size_in_bytes"] + 16 + 7) // 8
    return e


def check(path: Path, frames: int | None, shift: int) -> dict:
    theirs = trace(path, frames)
    first = next((i for i, h in enumerate(theirs) if h.get("show_existing_frame") == 0 and h.get("frame_type") == 0), 0)
    theirs = theirs[first:]
    mine = ours(path, frames)
    pairs = list(zip(mine, theirs[shift:]))
    compared = differing = 0
    first_diff = None
    for i, (o, t) in enumerate(pairs):
        for name, v in expected(t).items():
            if name == "pk" and shift:
                continue
            if name not in o:
                continue
            compared += 1
            if o[name] != v:
                differing += 1
                if first_diff is None:
                    first_diff = (i, name, o[name], v)
    return {"file": path.name, "frames_reelport": len(mine), "frames_ffmpeg": len(theirs), "paired": len(pairs),
            "elements_compared": compared, "differing": differing, "first_difference": first_diff,
            "hidden": sum(1 for o in mine if o.get("show_frame") == 0),
            "shown_again": sum(1 for o in mine if o.get("show_existing_frame") == 1)}


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("files", nargs="+", type=Path)
    ap.add_argument("--frames", type=int)
    ap.add_argument("--shift", type=int, default=0)
    a = ap.parse_args()
    bad = 0
    for f in a.files:
        r = check(f, a.frames, a.shift)
        print(r, flush=True)
        failed = r["differing"] > 0 or r["elements_compared"] == 0 or (not a.shift and r["frames_reelport"] != r["frames_ffmpeg"])
        bad += failed if not a.shift else not r["differing"]
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
