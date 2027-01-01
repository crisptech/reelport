"""A camera on a lossy network keeps moving: a lost packet damages pictures, and those are shown (the lost part filled
from the picture before) instead of the last good picture being held until the camera's next keyframe.

The camera is rtsp_h264_camera.py in a process of its own on 127.0.0.1 with its "lossy" network: the second keyframe
sent loses its first slice (what took 2 s freezes before: an NVIDIA card fills a keyframe's lost slice with grey and
the pictures after it carry the grey to the next keyframe) and a picture 30 later its first packet. The stream is
FFmpeg's testsrc2 in 4 slices a picture (25 a second, a keyframe every 2 s, no B-frames), so every picture differs
from its neighbours.
Each picture the player gives the host is matched, by its top slice (the rows the loss falls in), against FFmpeg's
own decode of the stream: one within MATCH of a source picture shows that picture. A freeze is a stretch over 1 s
with no new source picture shown. Measured: the concealed top slice is 7.0 to 7.8 off its source picture until the
next keyframe (a clean one 0.9 to 1.1), the grey one 61. The control is the same camera with concealment switched off
(REELPORT_TEST_RTSP=noconceal, the way before): it shows a 2 s freeze.
Every player is muted and takes its pictures as the host."""
from __future__ import annotations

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
W, H = 320, 240
MATCH = 12.0  # mean luma difference to the nearest source picture's top slice
TOP = H // 4  # the rows of the first slice (the one the lossy camera loses)
pytestmark = pytest.mark.skipif(not FF, reason="no FFmpeg (REELPORT_FFMPEG or the PATH) to make the camera's stream")


@pytest.fixture(scope="module")
def stream(tmp_path_factory):
    import numpy as np
    d = tmp_path_factory.mktemp("rtsploss")
    ts = d / "cam.ts"
    subprocess.run([FF, "-v", "error", "-y", "-f", "lavfi", "-i", f"testsrc2=size={W}x{H}:rate=25:duration=12",
                    "-c:v", "libx264", "-preset", "veryfast", "-g", "50", "-keyint_min", "50", "-sc_threshold", "0",
                    "-bf", "0", "-x264-params", "slices=4", "-pix_fmt", "yuv420p", "-f", "mpegts", str(ts)], check=True, creationflags=NO_WINDOW)
    es = subprocess.run([FF, "-v", "error", "-i", str(ts), "-c", "copy", "-bsf:v", "h264_mp4toannexb", "-f", "h264",
                         "-"], capture_output=True, check=True, creationflags=NO_WINDOW).stdout
    raw = subprocess.run([FF, "-v", "error", "-i", str(ts), "-f", "rawvideo", "-pix_fmt", "gray", "-"],
                         capture_output=True, check=True, creationflags=NO_WINDOW).stdout
    src = np.frombuffer(raw, np.uint8).reshape(-1, H, W).astype(np.int16)
    (d / "cam.h264").write_bytes(es)
    (d / "cam.pts").write_text(" ".join(str(3600 * i) for i in range(len(src))))
    return d / "cam.h264", d / "cam.pts", src


def watch(stream, seconds: float, *args: str) -> tuple[list[tuple[float, int, float]], dict]:
    """A camera of its own (`args`: "lossy"), played `seconds`: each picture's (time, nearest source picture, its
    difference), and the player's statistics."""
    import numpy as np
    src = stream[2]
    cam = subprocess.Popen([sys.executable, str(CAMERA), str(stream[0]), str(stream[1]), *args],
                           stdout=subprocess.PIPE, text=True, creationflags=NO_WINDOW)
    try:
        port = int(cam.stdout.readline())
        time.sleep(1.3)  # the camera's clock runs: the join lands mid-GOP
        got = []
        with rp.Player(None, host_frames=True, frames_box=(W, H), muted=True) as p:
            p.load(f"rtsp://127.0.0.1:{port}/cam", muted=True)
            t0 = time.perf_counter()
            while time.perf_counter() - t0 < seconds:
                f = p.take_frame()
                if f is None:
                    time.sleep(0.002)
                    continue
                info, data = f
                if (info.width, info.height) != (W, H):
                    continue
                a = np.frombuffer(data, np.uint8).reshape(H, W, 4).astype(np.float32)
                g = (0.114 * a[:, :, 0] + 0.587 * a[:, :, 1] + 0.299 * a[:, :, 2]).astype(np.int16)
                diff = np.abs(src[:, :TOP] - g[:TOP]).mean(axis=(1, 2))
                k = int(diff.argmin())
                got.append((time.perf_counter(), k, float(diff[k])))
            assert p.muted
            st = p.stats()
        return got, st
    finally:
        cam.kill()
        cam.wait()


def freezes(got: list[tuple[float, int, float]], end: float) -> list[float]:
    """The stretches over 1 s with no new source picture shown (a picture held, or none near any source picture)."""
    shown = [(t, k) for t, k, d in got if d <= MATCH]
    out, last_t, last_k = [], None, None
    for t, k in shown:
        if k != last_k:
            if last_t is not None and t - last_t > 1.0:
                out.append(t - last_t)
            last_t, last_k = t, k
    if last_t is not None and end - last_t > 1.0:
        out.append(end - last_t)
    return out


def test_a_camera_that_loses_packets_shows_no_freeze_over_1_s(stream):
    got, st = watch(stream, 9.0)
    clean = freezes(got, got[-1][0]) if got else [9.0]
    print(f"no loss: {len(got)} pictures, worst difference {max(d for _, _, d in got):.2f}, freezes {clean}")
    assert not clean and len(got) > 180, (clean, len(got))  # the check passes a clean camera
    got, st = watch(stream, 9.0, "lossy")
    lossy = freezes(got, got[-1][0]) if got else [9.0]
    worst = sorted(d for _, _, d in got)[-5:]
    print(f"lossy: {len(got)} pictures, freezes {lossy}, worst differences {worst}, concealed {st.get('concealed')}, "
          f"rtsp {st['hls'].get('rtsp')}")
    assert len(got) > 180, len(got)
    assert not lossy, lossy


def test_the_control_without_concealment_a_lossy_camera_freezes(stream, monkeypatch):
    monkeypatch.setenv("REELPORT_TEST_RTSP", "noconceal")
    got, st = watch(stream, 9.0, "lossy")
    lossy = freezes(got, got[-1][0]) if got else [9.0]
    print(f"lossy, no concealment: {len(got)} pictures, freezes {lossy}, concealed {st.get('concealed')}")
    assert lossy and max(lossy) > 1.0, "the check can't see a freeze"
