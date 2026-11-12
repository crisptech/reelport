"""Builds the M1 spike's two hosts into one output folder.

    python spike/build.py --out <folder> [--python <python with PySide6 and PyInstaller>] [--skip-a]

<folder>/hostB/: reelport-host.exe and reelport.dll (cargo build --release).
<folder>/hostA/: hostA.exe, a one-folder windowed PyInstaller app of spike/host_a/host_a.py with PySide6 and
reelport.dll bundled. PyInstaller's work files go to <folder>/build/."""

from __future__ import annotations

import argparse
import shutil
import subprocess
import sys
import time
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--python", default=sys.executable)
    ap.add_argument("--skip-a", action="store_true", help="build the native host only")
    args = ap.parse_args()
    out = args.out.resolve()
    subprocess.run(["cargo", "build", "--release"], cwd=REPO, check=True)
    release = REPO / "target" / "release"
    host_b = out / "hostB"
    host_b.mkdir(parents=True, exist_ok=True)
    for name in ("reelport.dll", "reelport-host.exe"):
        shutil.copy2(release / name, host_b / name)
    print(f"hostB: {host_b}")
    if args.skip_a:
        return
    t0 = time.perf_counter()
    subprocess.run([args.python, "-m", "PyInstaller", "--noconfirm", "--clean", "--log-level", "WARN", "--onedir",
                    "--windowed", "--name", "hostA", "--distpath", str(out), "--workpath", str(out / "build"),
                    "--specpath", str(out / "build"), "--add-binary", f"{release / 'reelport.dll'};.",
                    str(REPO / "spike" / "host_a" / "host_a.py")], check=True)
    print(f"hostA: {out / 'hostA'} ({time.perf_counter() - t0:.0f} s)")


if __name__ == "__main__":
    main()
