"""MPEG-2 and MPEG-1 video without FFmpeg: DVD-style program streams, transport streams and Matroska on the graphics card,
interlaced ones a picture a field; 4:2:2, MPEG-1 and whatever the card has no decoder for (flag 1 << 18 hides it) on
reelport's own decoder.

The m64 fixtures: 64x48, 15 frames at 25 a second (reelport/fixtures, made by work/fixturegen/make-mpeg2.py). m64-fields.vob
(field pictures) and m64-old.mpg (MPEG-1 with sound) are described in soft/mpeg2/tests.rs."""
from __future__ import annotations

import os
import shutil
import sys
import time
from pathlib import Path

import numpy as np
import pytest

import reelport as rp

ROOT = Path(__file__).resolve().parents[2]
FX = ROOT / "reelport" / "fixtures"
INTERLACED = FX / "m64-i.vob"
PROGRESSIVE = [FX / "m64.ts", FX / "m64.mkv"]
YUV422 = FX / "m64-422.mkv"
FIELDS = FX / "m64-fields.vob"
STILL = FX / "m64-still.ts"  # a still picture with a box moving over it
MPEG1 = [FX / "m64-old.mpg", FX / "m64-old.mkv"]
NO_MPEG2_DECODER = 1 << 18
SOFTWARE = 1 << 11
FF = os.environ.get("REELPORT_FFMPEG") or shutil.which("ffmpeg") or ""
needs_mpeg2_card = pytest.mark.skipif(sys.platform != "win32", reason="needs a graphics card's MPEG-2 decoder, reached through Direct3D video on Windows only")


def until(f, timeout: float = 10.0) -> bool:
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if f():
            return True
        time.sleep(0.01)
    return bool(f())


def outcome(path: Path, flags: int = 0) -> tuple[int | None, rp.State, str]:
    """The error code (None when it plays), the state, and the video decoder."""
    with rp.Player(path, hidden=True, muted=True, flags=flags) as p:
        code = None
        for ev in p.events(timeout=10):
            if ev.kind == rp.EventKind.ERROR:
                code = ev.code
            if ev.kind == rp.EventKind.STATE and ev.code in (rp.State.ERROR, rp.State.PLAYING):
                break
        return code, p.state, p.stats().get("decoder", "")


@pytest.fixture(autouse=True)
def no_ffmpeg():
    before = rp.ffmpeg()
    rp.set_ffmpeg(None)
    yield
    rp.set_ffmpeg(before or None)


@needs_mpeg2_card
@pytest.mark.graphics_card
def test_mpeg2_plays_on_the_graphics_card_without_ffmpeg():
    for path in [INTERLACED, *PROGRESSIVE]:
        v = next(t for t in rp.probe(path)["tracks"] if t["kind"] == "video")
        assert (v["codec"], v["playable"], v["ffmpeg"], v["why"]) == ("MPEG-2 video", True, False, ""), (path.name, v)
        code, state, decoder = outcome(path)
        assert (code, state) == (None, rp.State.PLAYING), (path.name, code)
        assert "MPEG-2 VLD" in decoder and "FFmpeg" not in decoder, decoder
        # only interlaced video goes through the deinterlacer
        assert ("deinterlaced" in decoder) == (path == INTERLACED), decoder


@needs_mpeg2_card
def test_interlaced_mpeg2_shows_a_picture_a_field():
    shown = {}
    for path in (INTERLACED, PROGRESSIVE[0]):
        with rp.Player(path, hidden=True, muted=True) as p:
            assert p.wait_state(rp.State.PLAYING, rp.State.ERROR) == rp.State.PLAYING
            assert until(lambda: p.state == rp.State.ENDED, 5), p.state
            shown[path.name] = p.stats()["shown"]
    # 15 frames: 30 fields shown at 50 a second, the progressive control 15 at 25
    assert shown["m64-i.vob"] >= 28 and shown["m64.ts"] <= 16, shown


def test_what_the_card_does_not_take_plays_on_reelports_own_decoder():
    for path, flags, name in [(YUV422, 0, "MPEG-2"), (PROGRESSIVE[0], NO_MPEG2_DECODER, "MPEG-2"), (INTERLACED, SOFTWARE, "MPEG-2"), (FIELDS, SOFTWARE, "MPEG-2"), *((m, 0, "MPEG-1") for m in MPEG1)]:
        v = next(t for t in rp.probe(path)["tracks"] if t["kind"] == "video")
        assert (v["codec"], v["playable"], v["ffmpeg"], v["why"]) == (f"{name} video", True, False, ""), (path.name, v)
        code, state, decoder = outcome(path, flags)
        assert (code, state) == (None, rp.State.PLAYING), (path.name, code)
        assert f"reelport's {name} decoder" in decoder, (path.name, decoder)


def test_field_pictures_and_interlaced_video_play_to_the_end_a_picture_a_field():
    for path, flags, frames in [(INTERLACED, SOFTWARE, 15), (FIELDS, SOFTWARE, 5), (FIELDS, 0, 5), (MPEG1[0], 0, 10)]:
        with rp.Player(path, hidden=True, muted=True, flags=flags) as p:
            assert until(lambda: p.state in (rp.State.ENDED, rp.State.ERROR), 8) and p.state == rp.State.ENDED, (path.name, p.state)
            shown = p.stats()["shown"]
        fields = path not in MPEG1
        assert frames * (1 + fields) - 2 <= shown <= frames * (1 + fields) + 1, (path.name, flags, shown)


@pytest.mark.parametrize("flags", [SOFTWARE, pytest.param(0, marks=needs_mpeg2_card)])
def test_a_field_come_to_by_a_seek_is_the_one_come_to_by_steps(flags):
    # a field is half the lines: where nothing moves the others come from the fields before it, which a seek has to come by
    # (it had half the detail until the next picture was shown); and a frame's second field was one left from an earlier
    # seek. Frame 6 is a keyframe
    with rp.Player(STILL, hidden=True, paused=True, muted=True, flags=flags) as p:
        assert until(lambda: p.state == rp.State.PAUSED), p.state
        start = p.stats()["shown_pts"]

        def picture():
            w, h, bgra = p.snapshot()
            return np.frombuffer(bgra, np.uint8).reshape(h, w, 4)[..., :3].astype(int)

        def there(field: int) -> bool:
            return until(lambda: abs(p.stats()["shown_pts"] - start - field / 50) < 0.005, 5)

        stepped = []
        for field in range(20):
            assert there(field), (field, p.stats()["shown_pts"] - start)
            stepped.append(picture())
            p.frame_step(1)
        apart = {}
        for field in (18, 13, 7, 12, 14, 19, 15):
            p.seek(field / 50 + 0.0001)
            assert there(field), (field, p.stats()["shown_pts"] - start)
            got = picture()
            apart[field] = [round(float(np.abs(got - stepped[k]).mean()), 2) for k in (field, field - 3, field - 1)]
    print(flags, apart)
    # the very picture, and not the one before it or the one three before
    assert all(same < 0.5 and other > 2 and before > 2 for same, other, before in apart.values()), apart


@pytest.mark.skipif(not FF, reason="no FFmpeg (REELPORT_FFMPEG or the PATH)")
def test_ffmpeg_still_plays_them_when_asked(monkeypatch):
    rp.set_ffmpeg(FF)
    monkeypatch.setenv("REELPORT_TEST_MPEG2", "ffmpeg")
    v = next(t for t in rp.probe(YUV422)["tracks"] if t["kind"] == "video")
    assert (v["playable"], v["ffmpeg"]) == (True, True), v
    code, state, decoder = outcome(YUV422)
    assert (code, state) == (None, rp.State.PLAYING) and "FFmpeg" in decoder, (code, decoder)
