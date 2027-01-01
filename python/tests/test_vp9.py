"""VP9 decoded on the processor by reelport's own decoder (stage 12f). With the test switch REELPORT_TEST_VP9=own it
plays, pauses and seeks on it (the stats name it; no FFmpeg is set). The last resort: with no FFmpeg set and the
graphics card's VP9 decoder left out (REELPORT_TEST_VP9_NO_CARD=1) a VP9 file still plays, on reelport's decoder;
the control leaves reelport's decoder out as well (REELPORT_TEST_VP9=gpu), and then the file needs FFmpeg.
REELPORT_TEST_VP9=ffmpeg sends VP9 to FFmpeg (the probe says so too).

The v64 fixtures: v64.webm (96x56, 30 frames at 24 a second) and v64-10.mkv (10-bit, 20 frames), reelport/fixtures."""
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
FILES = [FX / "v64.webm", FX / "v64-10.mkv"]
WAIT = 10.0
FF = os.environ.get("REELPORT_FFMPEG") or shutil.which("ffmpeg") or ""


def near(a: float, b: float, frames: float = 0.25) -> bool:
    return abs(a - b) < frames / 30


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
    for name in ("REELPORT_TEST_VP9", "REELPORT_TEST_VP9_NO_CARD", "REELPORT_TEST_VP9_THREADS"):
        monkeypatch.delenv(name, raising=False)
    yield
    rp.set_ffmpeg(before or None)


def test_vp9_plays_pauses_and_seeks_on_reelports_own_decoder(monkeypatch):
    monkeypatch.setenv("REELPORT_TEST_VP9", "own")
    for path in FILES:
        with rp.Player(path, hidden=True, muted=True, host_frames=True, paused=True) as p:
            first = frames_until(p, lambda g: g)
            assert first and near(first[-1][0].pts, 0.0), path.name
            decoder = p.stats().get("decoder", "")
            assert decoder.startswith("reelport's VP9 decoder") and "FFmpeg" not in decoder, decoder
            picture0 = first[-1][1]
            # an exact seek to frame 15 (between key frames or not, that frame last), then back to the start: the
            # first picture again, octet for octet
            p.seek(15 / 30)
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


def test_vp9_plays_without_ffmpeg_or_the_cards_decoder_as_the_last_resort(monkeypatch):
    monkeypatch.setenv("REELPORT_TEST_VP9_NO_CARD", "1")
    for path in FILES:
        code, state, decoder = outcome(path)
        assert (code, state) == (None, rp.State.PLAYING), (path.name, code, state)
        assert decoder.startswith("reelport's VP9 decoder") and "FFmpeg" not in decoder, decoder
    # the control: reelport's decoder left out as well, nothing here can decode it without FFmpeg
    monkeypatch.setenv("REELPORT_TEST_VP9", "gpu")
    assert outcome(FILES[0])[0] == rp.Code.NEEDS_FFMPEG


def test_vp9_goes_to_ffmpeg_with_its_test_switch(monkeypatch):
    monkeypatch.setenv("REELPORT_TEST_VP9", "ffmpeg")
    v = next(t for t in rp.probe(FILES[0])["tracks"] if t["kind"] == "video")
    assert (v["codec"], v["playable"], v["ffmpeg"]) == ("VP9", False, False) and "REELPORT_TEST_VP9=ffmpeg" in v["why"], v
    assert outcome(FILES[0])[0] == rp.Code.NEEDS_FFMPEG
    if FF:
        rp.set_ffmpeg(FF)
        v = next(t for t in rp.probe(FILES[0])["tracks"] if t["kind"] == "video")
        assert (v["playable"], v["ffmpeg"]) == (True, True), v
        code, state, decoder = outcome(FILES[0])
        assert (code, state) == (None, rp.State.PLAYING) and "FFmpeg" in decoder, (code, decoder)
