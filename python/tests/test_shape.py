"""Display shape (interface version 8): a video whose pixels are not square (a DVD, HDV, a VCD) is shown at its
display shape, from the container's shape (MP4 pasp, Matroska's display size) or else the stream's (H.264 and HEVC
VUI). The probe and the track list give display_width, display_height and sar; rp_stats gives display_width and
display_height; frames for the host and timeline pictures come at the display shape. The test switch
TEST_SQUARE_PIXELS (1 << 19) draws every picture at its stored shape: the control the shape checks must fail with.

The fixtures (FFmpeg, black box; ffprobe gives each the SAR expected here): b64-sar.ts, b64-ext.ts and h64-sar.ts are
b64.mp4's and h64.mp4's streams with the SPS's aspect_ratio_idc rewritten (4:3; 5:4 needs Extended_SAR) in MPEG-TS,
which has no shape of its own; b64-pasp.mp4 and b64-disp.mkv are b64.mp4 copied with -aspect 16:9 (b64's SPS says
1:1); b64-conf.mp4 says 4:3 in its SPS and 1:1 in its pasp box, and shows square, as FFmpeg and VLC show it."""
from __future__ import annotations

import os
import shutil
import subprocess
import time
from pathlib import Path

import pytest

import reelport as rp

ROOT = Path(__file__).resolve().parents[2]
FX = ROOT / "reelport" / "fixtures"
SQUARE_PIXELS = 1 << 19
FF = os.environ.get("REELPORT_FFMPEG") or shutil.which("ffmpeg") or ""
NO_WINDOW = 0x08000000

SHAPES = [
    ("b64.mp4", "1:1", (64, 48)),
    ("b64-sar.ts", "4:3", (85, 48)),
    ("b64-ext.ts", "5:4", (80, 48)),
    ("h64-sar.ts", "4:3", (85, 48)),
    ("b64-pasp.mp4", "4:3", (85, 48)),
    ("b64-disp.mkv", "4:3", (85, 48)),
    ("b64-conf.mp4", "1:1", (64, 48)),
]


def until(f, timeout: float = 10.0) -> bool:
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if f():
            return True
        time.sleep(0.01)
    return bool(f())


@pytest.fixture(autouse=True)
def nothing_left_alive():
    before = rp.ffmpeg()
    yield
    rp.set_ffmpeg(before or None)
    assert until(lambda: rp.debug_live() == {"sessions": 0, "playbacks": 0, "threads": 0, "windows": 0}, 5), rp.debug_live()


def video_of(info: dict) -> dict:
    return next(t for t in info["tracks"] if t["kind"] == "video")


@pytest.mark.parametrize(("name", "sar", "display"), SHAPES)
def test_the_probe_gives_the_display_shape(name, sar, display):
    v = video_of(rp.probe(FX / name))
    assert (v["width"], v["height"], v["sar"], (v["display_width"], v["display_height"])) == (64, 48, sar, display)


@pytest.mark.parametrize(("name", "sar", "display"), SHAPES)
def test_frames_for_the_host_and_the_stats_come_at_the_display_shape(name, sar, display):
    if name.startswith("h64"):
        # 64 x 48 HEVC is below the graphics cards' smallest size here: FFmpeg decodes it, and its pipe carries the
        # shape it gives the pictures
        if not FF:
            pytest.skip("no FFmpeg (REELPORT_FFMPEG or the PATH)")
        rp.set_ffmpeg(FF)
    with rp.Player(FX / name, host_frames=True, paused=True, muted=True) as p:
        assert until(lambda: p.frames_counts()[0] > 0), name
        st = p.stats()
        assert (st["width"], st["height"], st["display_width"], st["display_height"]) == (64, 48, *display), name
        frame = p.take_frame()
        assert frame is not None and (frame[0].width, frame[0].height) == display, name
        track = next(t for t in p.tracks() if t.kind == rp.TrackKind.VIDEO)
        assert (track.sar, track.display_width, track.display_height) == (sar, *display)
    # the control: square pixels drawn whatever the file says (the anamorphic fixtures then fail the check above)
    with rp.Player(FX / name, host_frames=True, paused=True, muted=True, flags=SQUARE_PIXELS) as p:
        assert until(lambda: p.frames_counts()[0] > 0), name
        frame = p.take_frame()
        assert frame is not None and (frame[0].width, frame[0].height) == (64, 48), name
        assert (p.stats()["display_width"], p.stats()["display_height"]) == (64, 48)


def test_a_box_fits_the_display_shape_not_the_stored_one():
    # 85.3 x 48 shown, in a 64 x 64 box: 64 x 36 (the stored shape would give 64 x 48)
    with rp.Player(FX / "b64-sar.ts", host_frames=True, frames_box=(64, 64), paused=True, muted=True) as p:
        assert until(lambda: p.frames_counts()[0] > 0)
        frame = p.take_frame()
        assert frame is not None and (frame[0].width, frame[0].height) == (64, 36)


def test_a_window_reports_the_display_size():
    with rp.Player(FX / "b64-disp.mkv", hidden=True, paused=True, muted=True) as p:
        assert until(lambda: p.stats()["shown"] > 0)
        assert (p.stats()["display_width"], p.stats()["display_height"]) == (85, 48)


def test_timeline_pictures_have_the_display_shape():
    # 48 tall: 85.3 wide, made even (84); square pixels would give 64
    assert {(q.width, q.height) for q in rp.strip(FX / "b64-sar.ts", count=3, height=48)} == {(84, 48)}
    assert {(q.width, q.height) for q in rp.strip(FX / "b64.mp4", count=3, height=48)} == {(64, 48)}


def test_snapshots_keep_the_stored_pixels():
    # the S key's picture is the decoded frame, pixel for pixel (Latheport: "the same pixels as FFmpeg's own picture")
    with rp.Player(FX / "b64-sar.ts", hidden=True, paused=True, muted=True) as p:
        assert until(lambda: p.stats()["shown"] > 0)
        w, h, _ = p.snapshot()
        assert (w, h) == (64, 48)


@pytest.mark.skipif(not FF, reason="no FFmpeg (REELPORT_FFMPEG or the PATH)")
def test_ffmpegs_pictures_show_at_the_shape_ffmpeg_gives(tmp_path):
    # a PAL DVD's shape (720 x 576, pixels 64:45): 1024 x 576 shown, through FFmpeg (CineForm, which reelport
    # doesn't decode), on reelport's own decoder (4:2:2) and on the graphics card (4:2:0)
    rp.set_ffmpeg(FF)
    for fmt, codec, form, ffmpeg, decoder in (("yuv422p10le", "cfhd", "mov", True, "FFmpeg"), ("yuv444p10le", "prores_ks", "mov", False, "ProRes"), ("yuv422p", "mpeg2video", "vob", False, "MPEG-2"),
                                              ("yuv420p", "mpeg2video", "vob", False, "MPEG-2 VLD")):
        out = tmp_path / f"dvd-{fmt}.{form}"
        r = subprocess.run([FF, "-hide_banner", "-nostdin", "-v", "error", "-f", "lavfi", "-i",
                            "testsrc=size=720x576:rate=25:duration=1", "-vf", "setsar=64/45", "-c:v", codec,
                            "-pix_fmt", fmt, "-f", form, str(out)], capture_output=True, creationflags=NO_WINDOW, check=False)
        assert r.returncode == 0, r.stderr[-300:]
        v = video_of(rp.probe(out))
        assert (v["ffmpeg"], v["sar"], v["display_width"], v["display_height"]) == (ffmpeg, "64:45", 1024, 576), fmt
        with rp.Player(out, host_frames=True, paused=True, muted=True) as p:
            assert until(lambda: p.frames_counts()[0] > 0, 15)
            frame = p.take_frame()
            assert frame is not None and (frame[0].width, frame[0].height) == (1024, 576), fmt
            assert decoder in p.stats()["decoder"], p.stats()["decoder"]
