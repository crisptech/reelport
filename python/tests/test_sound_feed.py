"""SoundFeed: sound pushed as it goes, played on the default output (interface version 18). Only zeros are
pushed, so nothing is heard."""

from __future__ import annotations

import time

import pytest

import reelport as rp

np = pytest.importorskip("numpy")


@pytest.fixture
def feed() -> rp.SoundFeed:
    try:
        f = rp.SoundFeed(44100, 2)
    except rp.ReelportError as e:
        pytest.skip(f"no sound device: {e}")
    yield f
    f.close()


def test_the_feed_says_its_format_and_the_devices(feed: rp.SoundFeed) -> None:
    i = feed.info
    assert (i["rate"], i["channels"]) == (44100, 2)
    assert i["device_rate"] > 0 and i["device_channels"] > 0
    assert i["queue"] == 11025


def test_pushed_sound_plays_from_the_time_given(feed: rp.SoundFeed) -> None:
    zeros = np.zeros((512, 2), np.float32)
    feed.play(10.0)
    end = time.perf_counter() + 0.5
    while time.perf_counter() < end:
        if feed.push(zeros) == 0:
            time.sleep(0.005)
    assert 10.25 <= feed.now() <= 10.55
    feed.stop(2.0)
    assert feed.now() == 2.0 and feed.queued() == 0


def test_a_push_takes_only_what_fits_and_a_closed_feed_raises(feed: rp.SoundFeed) -> None:
    big = np.zeros((44100, 2), np.float32)
    assert feed.push(big) == 11025
    # the writer thread moves queued sound into the device's buffer (about 200 ms) whether or not it plays, so a
    # second push right after may find room that timing opened; the queue still fills up and then takes nothing
    taken = 0
    end = time.monotonic() + 3.0
    while time.monotonic() < end:
        n = feed.push(big)
        taken += n
        if n == 0:
            time.sleep(0.1)
            if feed.push(big) == 0:
                break
    assert feed.push(big) == 0
    assert taken <= 11025 + 11025, taken
    feed.close()
    with pytest.raises(rp.ReelportError):
        feed.push(big)


def test_a_feed_of_no_channels_is_refused() -> None:
    with pytest.raises(rp.ReelportError):
        rp.SoundFeed(44100, 0)
