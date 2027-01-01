"""The visualizer without a window (RP_VISUAL_HOST): the host gives the size, asks for the frames and shows them. The
only way off Windows."""
from __future__ import annotations

import math
import struct
import time
import wave
from pathlib import Path

import pytest

import reelport as rp

W, H = 640, 360
BACKGROUND, BAR = (0xF7, 0xF7, 0xF8), (0xC2, 0x41, 0x0C)


def tone(path: Path, hz: float, seconds: float = 20.0, left: float = 0.5, right: float = 0.5) -> Path:
    n = 48000
    one = b"".join(struct.pack("<hh", *(round(32767 * v * math.sin(2 * math.pi * hz * i / n)) for v in (left, right))) for i in range(n))
    with wave.open(str(path), "wb") as w:
        w.setparams((2, 2, n, 0, "NONE", ""))
        w.writeframes(one * round(seconds))
    return path


@pytest.fixture
def play(tmp_path):
    open_ = []

    def start(hz: float = 1000.0, **k) -> rp.Player:
        p = rp.Player(tone(tmp_path / "t.wav", hz, **k), host_frames=True, muted=True)
        open_.append(p)
        p.visual_attach(0, host=True)
        p.visual_colours(None, None, rp.Theme.LIGHT)
        p.visual_size(W, H)
        end = time.monotonic() + 5
        while p.stats()["position"] < 0.3 and time.monotonic() < end:
            time.sleep(0.02)
        return p
    yield start
    for p in open_:
        p.close()


def pixel(frame: tuple[int, int, bytes], x: int, y: int) -> tuple[int, int, int]:
    w, _, d = frame
    return tuple(d[4 * (y * w + x):][:3][::-1])


def inked(frame: tuple[int, int, bytes], x: int, y: int) -> bool:
    return max(abs(a - b) for a, b in zip(pixel(frame, x, y), BAR)) < 90 and pixel(frame, x, y)[2] < 100


@pytest.mark.sound_output
def test_the_frames_come_at_the_size_given_and_show_what_plays(play):
    p = play(1000.0)
    f = p.visual_snapshot()
    assert f[:2] == (W, H) and len(f[2]) == 4 * W * H
    assert max(abs(a - b) for a, b in zip(pixel(f, 0, 0), BACKGROUND)) <= 1  # around the card
    st = p.visual_stats()
    assert st["adapter"] == "the processor" and st["frames"] >= 1
    # a bar stands high in the middle of the spectrum (1 kHz) and nowhere at its ends
    high = [x for x in range(W) if inked(f, x, H // 2)]
    assert high and abs(sum(high) / len(high) - W / 2) < W * 0.1, high
    # another size, another scale, another style
    p.visual_size(300, 200, 1.5)
    assert p.visual_snapshot()[:2] == (300, 200)
    p.visual_size(W, H)
    p.visual_style(rp.Visual.LEVELS)
    time.sleep(0.1)
    f = p.visual_snapshot()
    assert f[:2] == (W, H) and sum(inked(f, x, y) for x in range(0, W, 4) for y in range(0, H, 4)) > 100


@pytest.mark.sound_output
def test_the_meters_show_each_channel(play):
    p = play(1000.0, left=0.5, right=0.01)
    p.visual_style(rp.Visual.LEVELS)
    time.sleep(0.2)
    f = p.visual_snapshot()
    rows = [sum(inked(f, x, y) for x in range(W)) for y in range(H)]
    upper, lower = max(rows[:H // 2]), max(rows[H // 2:])
    assert upper > 1.8 * lower > 0, (upper, lower)


@pytest.mark.sound_output
def test_at_most_60_a_second_and_none_that_nobody_asks_for(play):
    p = play()
    t, n = time.monotonic(), 0
    while time.monotonic() - t < 1.0:
        p.visual_snapshot()
        n += 1
    assert 25 <= n <= 62, n
    before = p.visual_stats()["frames"]
    time.sleep(0.3)
    assert p.visual_stats()["frames"] - before <= 1


def test_paused_it_still_gives_a_frame_and_off_none(play):
    p = play()
    p.pause()
    time.sleep(0.2)
    assert p.visual_snapshot()[:2] == (W, H)
    p.visual_style(rp.Visual.OFF)
    with pytest.raises(rp.ReelportError):
        p.visual_snapshot()
    p.visual_attach(0)  # it stops
    with pytest.raises(rp.ReelportError):
        p.visual_size(W, H)


def test_a_wrong_size_or_window_is_refused(play):
    p = play()
    for w, h, s in ((20000, 10, 1.0), (10, 20000, 1.0), (10, 10, 0.0), (10, 10, float("nan"))):
        with pytest.raises(rp.ReelportError):
            p.visual_size(w, h, s)
    with pytest.raises(rp.ReelportError):
        p.visual_attach(12345, host=True)
