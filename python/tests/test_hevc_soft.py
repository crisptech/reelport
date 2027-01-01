"""HEVC decoded on the processor by reelport's own decoder (stage 12f). With the test switch REELPORT_TEST_HEVC=own it
plays, pauses and seeks on it (the stats name it; no FFmpeg is set). The last resort: with no FFmpeg set and the
graphics card's HEVC decoder left out (REELPORT_TEST_HEVC_NO_CARD=1) an HEVC file still plays, on reelport's decoder;
the control leaves reelport's decoder out as well (REELPORT_TEST_HEVC=gpu), and then the file needs FFmpeg.
REELPORT_TEST_HEVC=ffmpeg sends HEVC to FFmpeg (the probe says so too); software decoding asked for (flag 2048) takes
reelport's decoder even with FFmpeg set.

The fixtures: h64.mkv and h64.mp4 (64x48, 30 frames at 30 a second, B-frames) and k64-hevc10.mkv (10-bit, 3 frames
at 10 a second), reelport/fixtures."""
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
# (file, frames a second, frames)
FILES = [(FX / "h64.mkv", 30, 30), (FX / "h64.mp4", 30, 30), (FX / "k64-hevc10.mkv", 10, 3)]
WAIT = 10.0
FF = os.environ.get("REELPORT_FFMPEG") or shutil.which("ffmpeg") or ""


def near(a: float, b: float, rate: float) -> bool:
    return abs(a - b) < 0.25 / rate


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
def no_ffmpeg(monkeypatch):
    before = rp.ffmpeg()
    rp.set_ffmpeg(None)
    for name in ("REELPORT_TEST_HEVC", "REELPORT_TEST_HEVC_NO_CARD", "REELPORT_TEST_HEVC_THREADS"):
        monkeypatch.delenv(name, raising=False)
    yield
    rp.set_ffmpeg(before or None)


def test_hevc_plays_pauses_and_seeks_on_reelports_own_decoder(monkeypatch):
    monkeypatch.setenv("REELPORT_TEST_HEVC", "own")
    for path, rate, count in FILES:
        with rp.Player(path, hidden=True, muted=True, host_frames=True, paused=True) as p:
            first = frames_until(p, lambda g: g)
            assert first and near(first[-1][0].pts, 0.0, rate), path.name
            decoder = p.stats().get("decoder", "")
            assert decoder.startswith("reelport's HEVC decoder") and "FFmpeg" not in decoder, decoder
            picture0 = first[-1][1]
            # an exact seek to a frame in the middle (that frame last), then back to the start: the first picture
            # again, octet for octet
            k = count // 2
            p.seek(k / rate)
            got = frames_until(p, lambda g, k=k, rate=rate: g and near(g[-1][0].pts, k / rate, rate))
            assert got and near(got[-1][0].pts, k / rate, rate), (path.name, [f[0].pts for f in got])
            assert got[-1][1] != picture0, path.name  # the control: another picture
            p.seek(0.0)
            back = frames_until(p, lambda g, rate=rate: g and near(g[-1][0].pts, 0.0, rate))
            assert back and back[-1][1] == picture0, (path.name, [f[0].pts for f in back])
            # playing: the frames come one after another; paused: they stop
            want = min(8, count - 1)
            p.play()
            run = frames_until(p, lambda g, want=want: len(g) >= want, timeout=5)
            times = [f[0].pts for f in run]
            assert len(run) >= want and all(b > a for a, b in itertools.pairwise(times)), (path.name, times)
            p.pause()
            time.sleep(0.2)
            while p.take_frame() is not None:
                pass
            time.sleep(0.4)
            assert p.take_frame() is None, path.name
            assert p.stats().get("decoder", "") == decoder


def test_hevc_plays_without_ffmpeg_or_the_cards_decoder_as_the_last_resort(monkeypatch):
    monkeypatch.setenv("REELPORT_TEST_HEVC_NO_CARD", "1")
    for path, _, _ in FILES:
        code, state, decoder = outcome(path)
        assert (code, state) == (None, rp.State.PLAYING), (path.name, code, state)
        assert decoder.startswith("reelport's HEVC decoder") and "FFmpeg" not in decoder, decoder
    # the control: reelport's decoder left out as well, nothing here can decode it without FFmpeg
    monkeypatch.setenv("REELPORT_TEST_HEVC", "gpu")
    assert outcome(FILES[0][0])[0] == rp.Code.NEEDS_FFMPEG


def test_hevc_goes_to_ffmpeg_with_its_test_switch(monkeypatch):
    path = FILES[0][0]
    monkeypatch.setenv("REELPORT_TEST_HEVC", "ffmpeg")
    v = next(t for t in rp.probe(path)["tracks"] if t["kind"] == "video")
    assert (v["codec"], v["playable"], v["ffmpeg"]) == ("HEVC", False, False) and "REELPORT_TEST_HEVC=ffmpeg" in v["why"], v
    assert outcome(path)[0] == rp.Code.NEEDS_FFMPEG
    if FF:
        rp.set_ffmpeg(FF)
        v = next(t for t in rp.probe(path)["tracks"] if t["kind"] == "video")
        assert (v["playable"], v["ffmpeg"]) == (True, True), v
        code, state, decoder = outcome(path)
        assert (code, state) == (None, rp.State.PLAYING) and "FFmpeg" in decoder, (code, decoder)


@pytest.mark.skipif(not FF, reason="needs ffmpeg (REELPORT_FFMPEG or on PATH) for the control")
def test_software_decoding_asked_for_takes_reelports_hevc_decoder_even_with_ffmpeg_set():
    rp.set_ffmpeg(FF)
    for path, _, _ in FILES:
        code, state, decoder = outcome(path, flags=2048)
        assert (code, state) == (None, rp.State.PLAYING), (path.name, code, state)
        assert decoder.startswith("reelport's HEVC decoder") and "FFmpeg" not in decoder, (path.name, decoder)
    # the control: without the flag the same file goes to the graphics card or to FFmpeg, never to reelport's decoder
    code, state, decoder = outcome(FILES[0][0])
    assert (code, state) == (None, rp.State.PLAYING) and not decoder.startswith("reelport's HEVC decoder"), decoder
