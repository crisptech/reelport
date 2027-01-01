"""Makes the small DASH fixtures in reelport/fixtures/dash with FFmpeg's dash muxer, from the HLS fixture f/ (its
packets as they are, -c copy; nothing is fetched). Run tools/hls_fixtures.py first.

    python tools/dash_fixtures.py [--ffmpeg PATH]

  s/      f/'s picture and sound in separate AdaptationSets, 1 s segments by $Number$: init-0.m4s and seg-0-1.m4s ...
          seg-0-3.m4s (H.264), init-1.m4s and seg-1-1.m4s ... seg-1-3.m4s (AAC, 48 kHz, mono); FFmpeg's manifest.mpd

The tests write their own MPDs around these segments and f/'s (templates, timelines, lists, a SegmentBase file with
an index of their own, Periods, live, refusals)."""

from __future__ import annotations

import argparse
import shutil
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent / "reelport" / "fixtures"
OUT = ROOT / "dash"


def main() -> None:
    a = argparse.ArgumentParser()
    a.add_argument("--ffmpeg", default="ffmpeg")
    ff = a.parse_args().ffmpeg
    d = OUT / "s"
    shutil.rmtree(d, ignore_errors=True)
    d.mkdir(parents=True)
    r = subprocess.run(
        [ff, "-hide_banner", "-loglevel", "error", "-y", "-i", str(ROOT / "hls" / "f" / "index.m3u8"),
         "-map", "0:v", "-map", "0:a", "-c", "copy", "-f", "dash", "-seg_duration", "1", "-use_template", "1",
         "-use_timeline", "0", "-init_seg_name", "init-$RepresentationID$.m4s",
         "-media_seg_name", "seg-$RepresentationID$-$Number$.m4s", "-adaptation_sets", "id=0,streams=v id=1,streams=a",
         "manifest.mpd"],
        cwd=d, capture_output=True, stdin=subprocess.DEVNULL, check=False)
    if r.returncode:
        raise SystemExit(r.stderr.decode(errors="replace")[-600:])
    for p in sorted(OUT.rglob("*")):
        if p.is_file():
            print(p.relative_to(OUT), p.stat().st_size)


if __name__ == "__main__":
    main()
