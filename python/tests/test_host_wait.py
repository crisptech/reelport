"""Pictures for the host on every system: waiting for them as an event loop does, seeking, pausing, the sound clock."""

import select
import sys
import time
from pathlib import Path

import pytest

import reelport as rp

FIXTURES = Path(__file__).resolve().parents[2] / "reelport" / "fixtures"
FILM = next((p for p in (FIXTURES / "h64.mp4", FIXTURES / "h64.mkv") if p.exists()), None)

pytestmark = pytest.mark.skipif(FILM is None, reason="the fixtures are missing")


def wait(p: rp.Player, seconds: float) -> bool:
    """Until a picture waits, as an event loop finds out."""
    if sys.platform == "win32":
        import ctypes
        k = ctypes.windll.kernel32
        k.WaitForSingleObject.argtypes = [ctypes.c_void_p, ctypes.c_uint32]
        return k.WaitForSingleObject(p.frames_event, int(seconds * 1000)) == 0
    return bool(select.select([p.frames_event], [], [], seconds)[0])


def test_pictures_come_when_they_are_told_of_and_the_wait_is_quiet_between():
    with rp.Player(FILM, host_frames=True, paused=True, muted=True) as p:
        assert wait(p, 10)
        info, data = p.take_frame()
        assert len(data) == info.width * info.height * 4 and len(set(data[::5])) > 20   # (a picture, not one colour)
        # paused: nothing more comes, and nothing says so
        assert not wait(p, 0.3) and p.take_frame() is None


def test_playing_shows_every_time_once_and_a_seek_lands():
    with rp.Player(FILM, host_frames=True, paused=False, muted=True) as p:
        times, end = [], time.monotonic() + 10
        while len(times) < 25 and time.monotonic() < end:
            if wait(p, 0.5) and (got := p.take_frame()):
                times.append(got[0].pts)
        assert len(times) == 25 and times == sorted(set(times)), times
        p.pause()
        length = p.duration
        p.seek(length / 2)
        end, at = time.monotonic() + 10, None
        while time.monotonic() < end and (at is None or abs(at - length / 2) > 0.05):
            if wait(p, 0.2) and (got := p.take_frame()) and not got[0].preview:
                at = got[0].pts
        assert at is not None and abs(at - length / 2) <= 0.05


def test_the_clock_runs_as_fast_as_the_computers():
    with rp.Player(FILM, host_frames=True, paused=False, muted=True) as p:
        end = time.monotonic() + 5
        while p.position < 0.2 and time.monotonic() < end:
            time.sleep(0.005)
        a, t = p.position, time.perf_counter()
        time.sleep(0.8)
        ran, real = p.position - a, time.perf_counter() - t
        assert abs(ran - real) < 0.06, (ran, real)
