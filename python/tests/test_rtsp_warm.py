"""An RTSP camera opened after another in the same process (the graphics device reused, so playing starts the moment
the start cushion is in): every picture is shown, none late or dropped. (With too small a cushion such a second camera
dropped a picture every 0.25 to 0.5 s for as long as it played, while the first, whose device took ~0.46 s to start,
dropped none.) The control: no cushion at all, and the second camera drops pictures.

The camera is rtsp_h264_camera.py in a process of its own on 127.0.0.1, sending FFmpeg's H.264 (testsrc2, 25 a
second, a keyframe every second) at real time; every player is muted and takes its pictures as the host."""
from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

import pytest

import reelport as rp

FF = os.environ.get("REELPORT_FFMPEG") or shutil.which("ffmpeg") or ""
NO_WINDOW = 0x08000000
CAMERA = Path(__file__).with_name("rtsp_h264_camera.py")
pytestmark = pytest.mark.skipif(not FF, reason="no FFmpeg (REELPORT_FFMPEG or the PATH) to make the camera's stream")


@pytest.fixture(scope="module")
def stream(tmp_path_factory):
    d = tmp_path_factory.mktemp("rtspwarm")
    ts = d / "cam.ts"
    subprocess.run([FF, "-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=320x240:rate=25:duration=12",
                    "-c:v", "libx264", "-preset", "veryfast", "-g", "25", "-keyint_min", "25", "-sc_threshold", "0",
                    "-bf", "2", "-pix_fmt", "yuv420p", "-f", "mpegts", str(ts)], check=True, creationflags=NO_WINDOW)
    es = subprocess.run([FF, "-v", "error", "-i", str(ts), "-c", "copy", "-bsf:v", "h264_mp4toannexb", "-f", "h264",
                         "-"], capture_output=True, check=True, creationflags=NO_WINDOW).stdout
    probe = str(Path(FF).with_name("ffprobe.exe")) if Path(FF).with_name("ffprobe.exe").exists() else "ffprobe"
    pk = json.loads(subprocess.run([probe, "-v", "error", "-select_streams", "v", "-show_entries", "packet=pts", "-of",
                                    "json", str(ts)], capture_output=True, text=True, check=True,
                                   creationflags=NO_WINDOW).stdout)["packets"]
    (d / "cam.h264").write_bytes(es)
    (d / "cam.pts").write_text(" ".join(str(p["pts"]) for p in pk))
    return d / "cam.h264", d / "cam.pts"


def watch(stream, seconds: float) -> tuple[int, dict]:
    """A camera of its own, played `seconds`: (pictures taken, the player's statistics)."""
    cam = subprocess.Popen([sys.executable, str(CAMERA), str(stream[0]), str(stream[1])], stdout=subprocess.PIPE,
                           text=True, creationflags=NO_WINDOW)
    try:
        port = int(cam.stdout.readline())
        time.sleep(1.3)  # the camera's clock runs: the join lands mid-GOP
        n = 0
        with rp.Player(None, host_frames=True, frames_box=(320, 240), muted=True) as p:
            p.load(f"rtsp://127.0.0.1:{port}/cam", muted=True)
            t0 = time.perf_counter()
            while time.perf_counter() - t0 < seconds:
                if p.take_frame() is None:
                    time.sleep(0.002)
                    continue
                n += 1
            assert p.muted
            st = p.stats()
        return n, st
    finally:
        cam.kill()
        cam.wait()


def test_a_second_camera_in_the_same_process_shows_every_picture(stream):
    watch(stream, 2.0)  # the first: the graphics device starts (and stays for the next player)
    n, st = watch(stream, 6.0)
    print(f"second camera: {n} pictures, late {st['late']}, dropped {st['dropped']}")
    assert n > 90, n
    assert st["late"] == 0 and st["dropped"] == 0, (st["late"], st["dropped"])


def test_the_control_without_a_start_cushion_the_second_camera_drops_pictures(stream, monkeypatch):
    monkeypatch.setenv("REELPORT_TEST_RTSP", "nocushion")
    watch(stream, 2.0)
    n, st = watch(stream, 6.0)
    print(f"no cushion: {n} pictures, late {st['late']}, dropped {st['dropped']}")
    assert st["late"] + st["dropped"] > 0, "the check can't see dropped pictures"
