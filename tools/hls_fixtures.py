"""Makes the small HLS fixtures in reelport/fixtures/hls with FFmpeg (from its own test pattern; nothing is fetched).

    python tools/hls_fixtures.py [--ffmpeg PATH]

  a/      64x48, 30 frames a second, 3 s: H.264 (a keyframe every second, B-frames) and AAC (48 kHz, mono) in
          MPEG-TS, three 1 s segments (seg0.ts ... seg2.ts) and index.m3u8
  b/      the same at 96x64 (a second variant on the same clock)
  f/      a/ as fragmented MP4: init.mp4, seg0.m4s ... seg2.m4s, index.m3u8
  e/      a/ encrypted with AES-128 (key.bin, the IV in index.m3u8)

The tests write their own playlists around these segments (masters, discontinuities, byte ranges, live windows)."""

from __future__ import annotations

import argparse
import shutil
import subprocess
from pathlib import Path

OUT = Path(__file__).resolve().parent.parent / "reelport" / "fixtures" / "hls"
KEY = bytes.fromhex("000102030405060708090a0b0c0d0e0f")
IV = "101112131415161718191a1b1c1d1e1f"


def run(cmd: list[str], cwd: Path) -> None:
    r = subprocess.run(cmd, cwd=cwd, capture_output=True, stdin=subprocess.DEVNULL, check=False)
    if r.returncode:
        raise SystemExit(r.stderr.decode(errors="replace")[-600:])


def make(ffmpeg: str, name: str, size: str, extra: list[str]) -> None:
    d = OUT / name
    shutil.rmtree(d, ignore_errors=True)
    d.mkdir(parents=True)
    run([ffmpeg, "-hide_banner", "-loglevel", "error", "-y",
         "-f", "lavfi", "-i", f"testsrc2=size={size}:rate=30:duration=3",
         "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=3",
         "-map", "0:v", "-map", "1:a", "-c:v", "libx264", "-preset", "veryfast", "-g", "30", "-keyint_min", "30",
         "-sc_threshold", "0", "-bf", "2", "-pix_fmt", "yuv420p", "-c:a", "aac", "-b:a", "48k", "-ac", "1",
         "-f", "hls", "-hls_time", "1", "-hls_list_size", "0", "-hls_playlist_type", "vod", *extra,
         "index.m3u8"], d)


def main() -> None:
    a = argparse.ArgumentParser()
    a.add_argument("--ffmpeg", default="ffmpeg")
    ff = a.parse_args().ffmpeg
    make(ff, "a", "64x48", ["-hls_segment_filename", "seg%d.ts"])
    make(ff, "b", "96x64", ["-hls_segment_filename", "seg%d.ts"])
    make(ff, "f", "64x48", ["-hls_segment_type", "fmp4", "-hls_fmp4_init_filename", "init.mp4",
                            "-hls_segment_filename", "seg%d.m4s"])
    e = OUT / "e"
    shutil.rmtree(e, ignore_errors=True)
    e.mkdir(parents=True)
    (e / "key.bin").write_bytes(KEY)
    (e / "keyinfo").write_text(f"key.bin\n{e / 'key.bin'}\n{IV}\n", encoding="utf-8")
    # a/'s packets as they are (-c copy), so the clear and the encrypted segments hold the same pictures
    run([ff, "-hide_banner", "-loglevel", "error", "-y", "-i", str(OUT / "a" / "index.m3u8"), "-c", "copy",
         "-f", "hls", "-hls_time", "1", "-hls_list_size", "0", "-hls_playlist_type", "vod",
         "-hls_segment_filename", "seg%d.ts", "-hls_key_info_file", "keyinfo", "index.m3u8"], e)
    (e / "keyinfo").unlink()
    for p in sorted(OUT.rglob("*")):
        if p.is_file():
            print(p.relative_to(OUT), p.stat().st_size)


if __name__ == "__main__":
    main()
