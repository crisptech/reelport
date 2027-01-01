"""reelport's AV1 frame headers against FFmpeg's reading of the same file, syntax element by syntax element.

FFmpeg is run as a black box: `ffmpeg -i FILE -c copy -bsf:v trace_headers -f null -` prints every syntax
element it reads. reelport's side is the `av1headers` example (cargo build --release --examples). Every
element FFmpeg prints for a frame header that reelport also reports (directly, or through the derived value
the specification defines) is compared; the rest are counted as not compared.

    python tools/av1trace.py FILE [FILE...] [--frames N] [--shift K]

--shift K pairs reelport's header i with FFmpeg's header i + K: a control that must fail. Prints one line per
file and exits 1 when any element differs (or, with --shift, when none does).
"""
import argparse
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
EXE = ROOT / "target" / "release" / "examples" / "av1headers.exe"
ELEMENT = re.compile(r"^\[trace_headers @ [0-9a-f]+\] +\d+ +(\S+) +[01]* = (-?\d+)$")
FRAME_OBUS = (3, 6)          # OBU_FRAME_HEADER, OBU_FRAME (OBU_REDUNDANT_FRAME_HEADER repeats one: skipped)
REMAP_LR_TYPE = (0, 3, 1, 2)
DIRECT_ARRAYS = ("ref_frame_idx[", "loop_filter_level[", "cdef_", "is_global[", "point_", "ar_coeffs_", "feature_enabled[",
                 "feature_value[", "segmentation_update_map", "segmentation_temporal_update")


def trace(path: Path, frames: int | None) -> tuple[list[dict], dict]:
    """FFmpeg's frame headers in decoding order, each with its temporal unit; and the sequence header."""
    cmd = ["ffmpeg", "-hide_banner", "-i", str(path), "-map", "0:v:0", "-c", "copy", "-bsf:v", "trace_headers"]
    if frames:
        cmd += ["-frames:v", str(frames)]
    p = subprocess.run(cmd + ["-f", "null", "-"], capture_output=True, text=True, errors="replace", check=False)
    headers, seq, cur, obu, tu = [], {}, None, None, -1
    for line in p.stderr.splitlines():
        if "] Packet: " in line:
            tu += 1
            continue
        m = ELEMENT.match(line)
        if not m:
            continue
        name, value = m.group(1), int(m.group(2))
        if name == "obu_type":
            obu, cur = value, None
            continue
        if obu == 1:
            seq[name] = value
        elif obu in FRAME_OBUS:
            if name == "show_existing_frame":
                cur = {"tu": tu}
                headers.append(cur)
            if cur is not None and name not in cur:
                cur[name] = value
    return headers, seq


def ours(path: Path, frames: int | None) -> list[dict]:
    cmd = [str(EXE), str(path)] + (["--frames", str(frames)] if frames else [])
    p = subprocess.run(cmd, capture_output=True, text=True, check=False)
    if p.returncode != 0:
        raise RuntimeError(p.stderr.strip())
    out = []
    for line in p.stdout.splitlines():
        out.append({k: int(v) for k, v in (kv.split("=") for kv in line.split())})
    return out


def expected(t: dict, seq: dict) -> dict:
    """What FFmpeg's elements say each reported value must be (names as av1headers prints them)."""
    e = {}
    for name, v in t.items():
        if name in ("tu", "show_existing_frame", "frame_to_show_map_idx", "frame_type", "show_frame", "showable_frame",
                    "error_resilient_mode", "disable_cdf_update", "allow_screen_content_tools", "force_integer_mv",
                    "order_hint", "primary_ref_frame", "refresh_frame_flags", "allow_intrabc", "allow_high_precision_mv",
                    "interpolation_filter", "is_motion_mode_switchable", "use_ref_frame_mvs",
                    "disable_frame_end_update_cdf", "tile_cols_log2", "tile_rows_log2", "context_update_tile_id",
                    "tile_size_bytes_minus1", "base_q_idx", "using_qmatrix", "qm_y", "qm_u", "qm_v",
                    "segmentation_enabled", "delta_q_present", "delta_q_res", "delta_lf_present", "delta_lf_res",
                    "delta_lf_multi", "loop_filter_sharpness", "loop_filter_delta_enabled", "cdef_damping_minus_3",
                    "cdef_bits", "tx_mode", "reference_select", "skip_mode_present", "allow_warped_motion",
                    "reduced_tx_set", "apply_grain", "grain_seed", "num_y_points", "chroma_scaling_from_luma",
                    "num_cb_points", "num_cr_points", "grain_scaling_minus_8", "ar_coeff_lag", "ar_coeff_shift_minus_6",
                    "grain_scale_shift", "cb_mult", "cb_luma_mult", "cb_offset", "cr_mult", "cr_luma_mult", "cr_offset",
                    "overlap_flag", "clip_to_restricted_range") or name.startswith(DIRECT_ARRAYS):
            e[name] = v
        elif name == "is_filter_switchable" and v == 1:
            e["interpolation_filter"] = 4
        elif name.startswith("loop_filter_ref_deltas["):
            e["LoopFilterRefDeltas" + name[len("loop_filter_ref_deltas"):]] = v
        elif name.startswith("loop_filter_mode_deltas["):
            e["LoopFilterModeDeltas" + name[len("loop_filter_mode_deltas"):]] = v
        elif name.startswith("lr_type["):
            e["FrameRestorationType" + name[len("lr_type"):]] = REMAP_LR_TYPE[v]
    if "force_integer_mv" in t and t.get("frame_type") in (0, 2):
        e["force_integer_mv"] = 1   # FrameIsIntra sets it after reading (5.9.2); FFmpeg prints the coded value
    if "base_q_idx" in t:
        def dq(n: str) -> int:
            return t.get(f"{n}.delta_q", 0) if t.get(f"{n}.delta_coded") else 0
        e["DeltaQYDc"] = dq("delta_q_y_dc")
        u_dc, u_ac = dq("delta_q_u_dc"), dq("delta_q_u_ac")
        e["DeltaQUDc"], e["DeltaQUAc"] = u_dc, u_ac
        diff = t.get("diff_uv_delta", 0)
        e["DeltaQVDc"] = dq("delta_q_v_dc") if diff else u_dc
        e["DeltaQVAc"] = dq("delta_q_v_ac") if diff else u_ac
    if "lr_unit_shift" in t:
        shift = t["lr_unit_shift"]
        if seq.get("use_128x128_superblock"):
            shift += 1
        else:
            shift += t.get("lr_unit_extra_shift", 0)
        size0 = 256 >> (2 - shift)
        uv = size0 >> t.get("lr_uv_shift", 0)
        e["LoopRestorationSize[0]"], e["LoopRestorationSize[1]"], e["LoopRestorationSize[2]"] = size0, uv, uv
    return e


def check(path: Path, frames: int | None, shift: int) -> dict:
    theirs, seq = trace(path, frames)
    # reelport starts at the first key frame; FFmpeg's list from there too
    first = next((i for i, h in enumerate(theirs) if h.get("show_existing_frame") == 0 and h.get("frame_type") == 0), 0)
    theirs = theirs[first:]
    mine = ours(path, frames)
    pairs = list(zip(mine, theirs[shift:]))
    compared = differing = 0
    first_diff = None
    for i, (o, t) in enumerate(pairs):
        for name, v in expected(t, seq).items():
            if name == "tu" and shift:
                continue
            if name not in o:
                continue
            compared += 1
            if o[name] != v:
                differing += 1
                if first_diff is None:
                    first_diff = (i, name, o[name], v)
    return {"file": path.name, "headers_reelport": len(mine), "headers_ffmpeg": len(theirs), "paired": len(pairs),
            "elements_compared": compared, "differing": differing, "first_difference": first_diff,
            "grain_headers": sum(1 for o in mine if o.get("apply_grain") == 1)}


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
        failed = r["differing"] > 0 or r["elements_compared"] == 0 or (not a.shift and r["headers_reelport"] != r["headers_ffmpeg"])
        bad += failed if not a.shift else not r["differing"]
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main())
