"""A sound file reaches ENDED at its end (it stayed PLAYING, at its last position, for ever: the device is fed silence
after the end, so "everything written was played" never came). Muted; hidden and shown windows alike."""
from __future__ import annotations

import time
from pathlib import Path

import pytest

import reelport as rp

ROOT = Path(__file__).resolve().parents[2]
FX = ROOT / "reelport" / "fixtures"


@pytest.mark.parametrize("name", ["s64.flac", "s64.wav", "s64.ogg"])
@pytest.mark.parametrize("hidden", [True, False])
@pytest.mark.sound_output
def test_a_sound_file_ends(name, hidden):
    with rp.Player(FX / name, muted=True, hidden=hidden) as p:
        assert p.wait_state(rp.State.PLAYING, timeout=10) == rp.State.PLAYING
        t0 = time.monotonic()
        assert p.wait_state(rp.State.ENDED, timeout=p.duration + 2.0) == rp.State.ENDED, p.stats()
        took = time.monotonic() - t0
        st = p.stats()
        assert st["ended"] and abs(st["position"] - p.duration) < 0.06, st
        # not before the sound is played out: within 0.3 s of its length after PLAYING
        assert p.duration - 0.1 <= took <= p.duration + 0.3, took
        # Play after the end starts again from the start, and ends again
        p.play()
        assert p.wait_state(rp.State.PLAYING, timeout=5) == rp.State.PLAYING
        assert p.wait_state(rp.State.ENDED, timeout=p.duration + 2.0) == rp.State.ENDED, p.stats()
