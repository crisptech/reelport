"""AV1 decoded on the processor by reelport's own decoder (stage 12f). With the test switch REELPORT_TEST_AV1=own it
plays, pauses and seeks on it (the stats name it; no FFmpeg is set). The last resort: with no FFmpeg set and the
graphics card's AV1 decoder left out (REELPORT_TEST_AV1_NO_CARD=1) an AV1 file still plays, on reelport's decoder;
the control leaves reelport's decoder out as well (REELPORT_TEST_AV1=gpu), and then the file needs FFmpeg.
REELPORT_TEST_AV1=ffmpeg sends AV1 to FFmpeg (the probe says so too).

The a64 fixtures: a64.mp4 (128x72, 30 frames at 24 a second), a64-10.mkv (10-bit, 20 frames) and a64-grain.webm
(film grain, 24 frames), reelport/fixtures."""
from __future__ import annotations

import itertools
import os
import shutil
import time
from pathlib import Path

import pytest

import reelport as rp

ROOT = Path(__file__).resolve().parents[2]
FX = ROOT / "reelport" / "fixtures"
FILES = [FX / "a64.mp4", FX / "a64-10.mkv", FX / "a64-grain.webm"]
WAIT = 10.0
FF = os.environ.get("REELPORT_FFMPEG") or shutil.which("ffmpeg") or ""


def near(a: float, b: float, frames: float = 0.25) -> bool:
    return abs(a - b) < frames / 24


def frames_until(p: rp.Player, done, timeout: float = WAIT) -> list[tuple[rp.FrameInfo, bytes]]:
    """Takes every frame handed over (with its picture) until done(frames taken) holds, or the timeout."""
    got: list[tuple[rp.FrameInfo, bytes]] = []
    end = time.monotonic() + timeout
    while time.monotonic() < end and not done(got):
        f = p.take_frame()
        if f is None:
            time.sleep(0.003)
            continue
        got.append(f)
    return got


def outcome(path: Path) -> tuple[int | None, rp.State, str]:
    """The error code (None when it plays), the state, and the video decoder."""
    with rp.Player(path, hidden=True, muted=True) as p:
        code = None
        for ev in p.events(timeout=10):
            if ev.kind == rp.EventKind.ERROR:
                code = ev.code
            if ev.kind == rp.EventKind.STATE and ev.code in (rp.State.ERROR, rp.State.PLAYING):
                break
        return code, p.state, p.stats().get("decoder", "")


@pytest.fixture(autouse=True)
def no_ffmpeg(monkeypatch):
    before = rp.ffmpeg()
    rp.set_ffmpeg(None)
    for name in ("REELPORT_TEST_AV1", "REELPORT_TEST_AV1_NO_CARD", "REELPORT_TEST_AV1_THREADS"):
        monkeypatch.delenv(name, raising=False)
    yield
    rp.set_ffmpeg(before or None)


def test_av1_plays_pauses_and_seeks_on_reelports_own_decoder(monkeypatch):
    monkeypatch.setenv("REELPORT_TEST_AV1", "own")
    for path in FILES:
        with rp.Player(path, hidden=True, muted=True, host_frames=True, paused=True) as p:
            first = frames_until(p, lambda g: g)
            assert first and near(first[-1][0].pts, 0.0), path.name
            decoder = p.stats().get("decoder", "")
            assert decoder.startswith("reelport's AV1 decoder") and "FFmpeg" not in decoder, decoder
            picture0 = first[-1][1]
            # an exact seek to frame 12 (between key frames or not, that frame last), then back to the start: the
            # first picture again, octet for octet
            p.seek(12 / 24)
            got = frames_until(p, lambda g: g and near(g[-1][0].pts, 0.5))
            assert got and near(got[-1][0].pts, 0.5), (path.name, [f[0].pts for f in got])
            assert got[-1][1] != picture0, path.name  # the control: another picture
            p.seek(0.0)
            back = frames_until(p, lambda g: g and near(g[-1][0].pts, 0.0))
            assert back and back[-1][1] == picture0, (path.name, [f[0].pts for f in back])
            # playing: the frames come one after another; paused: they stop
            p.play()
            run = frames_until(p, lambda g: len(g) >= 8, timeout=5)
            times = [f[0].pts for f in run]
            assert len(run) >= 8 and all(b > a for a, b in itertools.pairwise(times)), (path.name, times)
            p.pause()
            time.sleep(0.2)
            while p.take_frame() is not None:
                pass
            time.sleep(0.4)
            assert p.take_frame() is None, path.name
            assert p.stats().get("decoder", "") == decoder


def test_av1_plays_without_ffmpeg_or_the_cards_decoder_as_the_last_resort(monkeypatch):
    monkeypatch.setenv("REELPORT_TEST_AV1_NO_CARD", "1")
    for path in FILES:
        code, state, decoder = outcome(path)
        assert (code, state) == (None, rp.State.PLAYING), (path.name, code, state)
        assert decoder.startswith("reelport's AV1 decoder") and "FFmpeg" not in decoder, decoder
    # the control: reelport's decoder left out as well, nothing here can decode it without FFmpeg
    monkeypatch.setenv("REELPORT_TEST_AV1", "gpu")
    assert outcome(FILES[0])[0] == rp.Code.NEEDS_FFMPEG


def test_av1_goes_to_ffmpeg_with_its_test_switch(monkeypatch):
    monkeypatch.setenv("REELPORT_TEST_AV1", "ffmpeg")
    v = next(t for t in rp.probe(FILES[0])["tracks"] if t["kind"] == "video")
    assert (v["codec"], v["playable"], v["ffmpeg"]) == ("AV1", False, False) and "REELPORT_TEST_AV1=ffmpeg" in v["why"], v
    assert outcome(FILES[0])[0] == rp.Code.NEEDS_FFMPEG
    if FF:
        rp.set_ffmpeg(FF)
        v = next(t for t in rp.probe(FILES[0])["tracks"] if t["kind"] == "video")
        assert (v["playable"], v["ffmpeg"]) == (True, True), v
        code, state, decoder = outcome(FILES[0])
        assert (code, state) == (None, rp.State.PLAYING) and "FFmpeg" in decoder, (code, decoder)


def test_a_picture_after_a_larger_one_from_the_processor_is_the_same_as_in_a_fresh_player(monkeypatch):
    """A picture from the processor goes into a texture whose rows the card reads a little past the picture's width
    at the right edge. Each row's rest is zeroed: before, the first picture of a 10-bit file played after a larger
    one (a64.mp4, 128x72, on reelport's AV1 decoder) kept 49 to 54 values of the earlier file's memory on its last
    column and rows, 1 to 2 off the same picture shown again after a seek."""
    monkeypatch.setenv("REELPORT_TEST_AV1", "own")
    monkeypatch.setenv("REELPORT_TEST_VP9", "own")
    with rp.Player(FILES[0], hidden=True, muted=True, host_frames=True, paused=True) as p:
        assert frames_until(p, lambda g: g)
        p.seek(0.5)
        assert frames_until(p, lambda g: g and near(g[-1][0].pts, 0.5))
        p.seek(0.0)
        assert frames_until(p, lambda g: g and near(g[-1][0].pts, 0.0))
    with rp.Player(FX / "v64-10.mkv", hidden=True, muted=True, host_frames=True, paused=True) as p:
        first = frames_until(p, lambda g: g)
        assert first and near(first[-1][0].pts, 0.0)
        p.seek(0.5)
        got = frames_until(p, lambda g: g and near(g[-1][0].pts, 0.5))
        assert got and got[-1][1] != first[-1][1]  # the control: another picture
        p.seek(0.0)
        back = frames_until(p, lambda g: g and near(g[-1][0].pts, 0.0))
        assert back and back[-1][1] == first[-1][1]
