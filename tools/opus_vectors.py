"""Opus conformance on the official test vectors (RFC 6716 section 6, RFC 8251 section 11).

    python -I tools/opus_vectors.py [VECTOR_DIR] [--out RESULT.json] [--jobs N] [--no-controls]

VECTOR_DIR holds testvector01.bit .. testvector12.bit with testvectorNN.dec (decoded with CELT's 180-degree
phase shift) and testvectorNNm.dec (without it); default work/specs/opus-testvectors/unpacked/opus_newvectors.
Each vector is decoded by reelport (target/release/examples/sound.exe opusbit, built with
`cargo build --release --examples`) as `opus_demo -d 48000 2` and `opus_demo -d 48000 1` would:

  stereo: 2 channels, phase shift on, judged against .dec with opus_compare -s
  mono:   1 channel, phase shift off (RFC 8251 10: a mono downmix), judged against m.dec with opus_compare

A vector passes when the quality figure is at least 0 and every final range coder state the .bit carries
matches the decoder's. Also printed: the largest difference from the reference in 16-bit steps.

Controls that must fail (each counted apart): a SILK step broken (SOUND_FAULT=silk), a CELT step broken
(SOUND_FAULT=celt), the stereo output shifted by 2.5 ms (120 samples), and a .bit copy with one final range
changed (the range check must report it). A control "fails as it must" when at least one vector fails it.
Exit code 0 when every vector passes and every control fails; 1 otherwise. Temporary files go to
work/opusvec/ (kept).
"""
import json
import os
import subprocess
import sys
import time
from concurrent.futures import ProcessPoolExecutor
from pathlib import Path

import numpy as np

sys.path.insert(0, str(Path(__file__).resolve().parent))
import opus_compare

ROOT = Path(__file__).resolve().parent.parent
SOUND = ROOT / "target" / "release" / "examples" / "sound.exe"
WORK = ROOT / "work" / "opusvec"
SHIFT = 120


def decode(bit, out, channels, fault=None, inv=None):
    env = dict(os.environ)
    env.pop("SOUND_FAULT", None)
    if fault:
        env["SOUND_FAULT"] = fault
    cmd = [str(SOUND), "opusbit", str(bit), str(out), "--channels", str(channels)]
    if inv is not None:
        cmd.append("--inv" if inv else "--no-inv")
    p = subprocess.run(cmd, capture_output=True, text=True, env=env, check=False)
    if p.returncode != 0:
        return {"exit": p.returncode, "error": p.stderr.strip()}
    r = json.loads(p.stdout)
    r["exit"] = 0
    return r


def judge(ref_path, out_path, stereo, shift=0):
    x = np.fromfile(ref_path, dtype="<i2").astype(np.float64)
    y = np.fromfile(out_path, dtype="<i2").astype(np.float64)
    nch = 2 if stereo else 1
    if shift:
        y = np.concatenate([np.zeros(shift * nch), y[: len(y) - shift * nch]])
    x2 = x[: len(x) // 2 * 2].reshape(-1, 2)
    try:
        q, _err = opus_compare.compare(x2, y, stereo, 48000)
    except ValueError as e:
        return {"q": None, "error": str(e), "pass": False}
    ref = x2 if stereo else x2.mean(axis=1, keepdims=True)
    yy = y.reshape(-1, nch)
    n = min(len(ref), len(yy))
    diff = float(np.abs(ref[:n] - yy[:n]).max()) if n else None
    return {"q": round(q, 2), "pass": q >= 0, "max_diff": diff}


def one(task):
    name, bit, ref, channels, fault, inv, shift, tag = task
    out = WORK / f"{name}-{tag}.sw"
    d = decode(bit, out, channels, fault, inv)
    if d["exit"] != 0:
        return tag, name, {"decode": d, "pass": False}
    j = judge(ref, out, channels == 2, shift)
    ranges_ok = d["ranges_wrong"] == 0
    j["ranges"] = f"{d['ranges_checked'] - d['ranges_wrong']}/{d['ranges_checked']}"
    j["ranges_ok"] = ranges_ok
    j["lost"] = d["lost"]
    j["packets"] = d["packets"]
    j["pass"] = j["pass"] and ranges_ok and d["errors"] == 0
    return tag, name, j


def main(argv):
    a = list(argv)
    out_json = None
    jobs = 3
    controls = True
    if "--out" in a:
        i = a.index("--out")
        out_json = Path(a[i + 1])
        del a[i:i + 2]
    if "--jobs" in a:
        i = a.index("--jobs")
        jobs = int(a[i + 1])
        del a[i:i + 2]
    if "--no-controls" in a:
        controls = False
        a.remove("--no-controls")
    vdir = Path(a[0]) if a else ROOT / "work" / "specs" / "opus-testvectors" / "unpacked" / "opus_newvectors"
    if not SOUND.exists():
        print(f"{SOUND} is missing: cargo build --release --examples", file=sys.stderr)
        return 2
    WORK.mkdir(parents=True, exist_ok=True)
    names = [f"testvector{i:02d}" for i in range(1, 13)]
    tasks = []
    missing = []
    for n in names:
        bit, dec, mdec = vdir / f"{n}.bit", vdir / f"{n}.dec", vdir / f"{n}m.dec"
        if not (bit.exists() and dec.exists() and mdec.exists()):
            missing.append(n)
            continue
        tasks.append((n, bit, dec, 2, None, None, 0, "stereo"))
        tasks.append((n, bit, mdec, 1, None, None, 0, "mono"))
        # the other pairings, for the record (either set is compliant: RFC 8251 11)
        tasks.append((n, bit, mdec, 2, None, False, 0, "stereo-noinv-vs-m"))
        tasks.append((n, bit, dec, 1, None, True, 0, "mono-inv-vs-dec"))
        if controls:
            for ch, ref, mode in ((2, dec, "stereo"), (1, mdec, "mono")):
                tasks.append((n, bit, ref, ch, "silk", None, 0, f"ctl-silk-{mode}"))
                tasks.append((n, bit, ref, ch, "celt", None, 0, f"ctl-celt-{mode}"))
            tasks.append((n, bit, dec, 2, None, None, SHIFT, "ctl-shift-stereo"))
    if controls and tasks:
        # a copy of the first vector with one final range changed: the range check must report it
        src = (vdir / "testvector01.bit").read_bytes()
        bad = bytearray(src)
        at, k = 0, 0
        while at + 8 <= len(bad):
            ln = int.from_bytes(bad[at:at + 4], "big")
            if k == 10:
                bad[at + 4] ^= 0x01
                break
            at += 8 + ln
            k += 1
        (WORK / "range-control.bit").write_bytes(bytes(bad))
        tasks.append(("range-control", WORK / "range-control.bit", vdir / "testvector01.dec", 2, None, None, 0, "ctl-range"))
    t0 = time.time()
    res = {}
    with ProcessPoolExecutor(max_workers=jobs) as ex:
        for tag, name, j in ex.map(one, tasks):
            res.setdefault(tag, {})[name] = j
    secs = time.time() - t0
    print(f"{'vector':<13}{'stereo Q':>9}{'diff':>6}{'ranges':>11}{'mono Q':>9}{'diff':>6}{'ranges':>11}")
    for n in names:
        if n in missing:
            print(f"{n:<13}  not tested (files missing)")
            continue
        s, m = res["stereo"][n], res["mono"][n]
        print(f"{n:<13}{s['q']:>9}{s['max_diff']:>6.0f}{s['ranges']:>11}{m['q']:>9}{m['max_diff']:>6.1f}{m['ranges']:>11}"
              f"  {'PASS' if s['pass'] else 'FAIL'} {'PASS' if m['pass'] else 'FAIL'}")
    summary = {}
    for tag, v in res.items():
        passed = sum(1 for j in v.values() if j["pass"])
        summary[tag] = {"passed": passed, "failed": len(v) - passed}
    ctl_ok = {}
    for tag, s in summary.items():
        if tag.startswith("ctl-"):
            ctl_ok[tag] = s["failed"] > 0
    for tag in sorted(summary):
        s = summary[tag]
        extra = ""
        if tag.startswith("ctl-"):
            qs = [j["q"] for j in res[tag].values() if j.get("q") is not None]
            extra = f"  -> {'fails as it must' if ctl_ok[tag] else 'DID NOT FAIL'} (Q min {min(qs) if qs else None})"
        print(f"{tag:<22} passed {s['passed']:>2}, failed {s['failed']:>2}{extra}")
    ok = all(summary[t]["failed"] == 0 for t in ("stereo", "mono") if t in summary) and all(ctl_ok.values()) and not missing
    print(f"{len(tasks)} decodes in {secs:.0f} s; not tested: {len(missing)}; {'ALL GOOD' if ok else 'PROBLEMS'}")
    if out_json:
        out_json.write_text(json.dumps({"results": res, "summary": summary, "controls_fail_as_they_must": ctl_ok, "not_tested": missing, "seconds": round(secs, 1)}, indent=1))
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
