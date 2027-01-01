"""Stretcher: sound sped up or slowed down with its pitch kept, over a whole piece (interface version 18). The
length, pitch, level and click timing are measured on synthetic sound; nothing is played."""

from __future__ import annotations

import threading

import pytest

import reelport as rp

np = pytest.importorskip("numpy")

RATE = 48000
SPEEDS = (0.25, 0.5, 0.8, 1.0, 1.25, 2.0, 4.0)


def noise(frames: int, channels: int, seed: int = 1) -> np.ndarray:
    r = np.random.default_rng(seed)
    t = np.arange(frames)[:, None]
    return (r.uniform(-0.2, 0.2, (frames, channels)) + 0.2 * np.sin(t * 0.003)).astype(np.float32)


def tone(frames: int, hz: float = 440.0, amp: float = 0.25, channels: int = 1) -> np.ndarray:
    t = np.arange(frames) / RATE
    return np.repeat((amp * np.sin(2 * np.pi * hz * t))[:, None], channels, axis=1).astype(np.float32)


def run(x: np.ndarray, speed: float, push: int = 4096, pull: int = 5000, rate: int = RATE) -> np.ndarray:
    """The whole piece through a Stretcher, pushed `push` frames and pulled `pull` frames at a time."""
    parts = []
    room = 2 * len(x) / min(speed, 1.0) + 100_000  # frames that can come out at most: more is a loop gone wrong
    with rp.Stretcher(rate, x.shape[1], speed) as s:
        for i in range(0, len(x), push):
            s.push(x[i:i + push])
            while True:
                p = s.pull(pull)
                parts.append(p)
                room -= len(p)
                assert room > 0 and not s.ended
                if len(p) < pull:
                    break
        s.finish()
        while not s.ended:
            parts.append(s.pull(pull))
            room -= len(parts[-1]) or 1  # an empty pull after finish counts too
            assert room > 0, "pulling after finish does not end"
        assert len(s.pull(10)) == 0 and s.ended
    return np.concatenate(parts) if parts else np.empty((0, x.shape[1]), np.float32)


@pytest.mark.parametrize("channels", [1, 2])
@pytest.mark.parametrize("speed", SPEEDS)
def test_the_length_is_the_inputs_over_the_speed(speed: float, channels: int) -> None:
    x = noise(RATE * 3 + 123, channels)
    out = run(x, speed)
    assert out.dtype == np.float32 and out.ndim == 2 and out.shape[1] == channels
    assert abs(len(out) - len(x) / speed) <= 1.0


def test_the_output_starts_with_the_input_and_one_x_gives_it_back_bit_for_bit() -> None:
    x = noise(RATE * 2 + 77, 2)
    out = run(x, 1.0, push=1000, pull=777)
    assert out.shape == x.shape and out.tobytes() == x.tobytes()
    for speed in (0.5, 2.0):
        click = np.zeros((RATE, 1), np.float32)
        click[0] = 1.0
        assert np.flatnonzero(np.abs(run(click, speed)[:, 0]) > 0.1)[0] <= 1


@pytest.mark.parametrize("speed", [0.5, 0.8, 1.25, 2.0])
def test_a_tone_keeps_its_pitch_and_level(speed: float) -> None:
    out = run(tone(RATE * 4), speed)[:, 0]
    mid = out[len(out) // 4:len(out) * 3 // 4]
    i = np.flatnonzero((mid[:-1] < 0) & (mid[1:] >= 0))
    at = i + (-mid[i] / (mid[i + 1] - mid[i]))  # upward zero crossings, placed between samples
    hz = (len(at) - 1) * RATE / (at[-1] - at[0])
    db = 20 * np.log10(np.sqrt(np.mean(mid.astype(np.float64) ** 2)) / (0.25 / np.sqrt(2)))
    assert abs(hz - 440.0) < 0.5 and abs(db) < 0.5, (hz, db)


@pytest.mark.parametrize("speed", [0.5, 0.8, 1.25, 2.0, 4.0])
def test_clicks_a_second_apart_end_up_a_speed_th_apart(speed: float) -> None:
    x = np.zeros((RATE * 8, 1), np.float32)
    x[RATE // 2::RATE][:6] = 0.9
    x[RATE // 2 + 6 * RATE:] = 0.0
    out = run(x, speed)[:, 0]
    at = np.flatnonzero((np.abs(out) > 0.4) & (np.concatenate([[0.0], np.abs(out[:-1])]) <= 0.4))
    assert len(at) == 6
    assert np.all(np.abs(np.diff(at) / RATE - 1.0 / speed) < 0.010)


def test_silence_stays_silent_and_nothing_gives_nothing() -> None:
    for speed in (0.25, 1.0, 3.0):
        assert not run(np.zeros((RATE * 2, 2), np.float32), speed).any()
        assert run(np.zeros((0, 2), np.float32), speed).shape == (0, 2)
    for n in (1, 2, 5, 1023, 1025):
        x = noise(n, 2)
        for speed in (0.25, 1.0, 4.0):
            out = run(x, speed, push=3, pull=2)
            assert abs(len(out) - n / speed) <= 1.0
            if speed == 1.0:
                assert out.tobytes() == x.tobytes()


def test_the_cutting_of_input_and_output_changes_nothing() -> None:
    for channels, speed in [(1, 0.8), (2, 1.25), (2, 0.25), (2, 4.0)]:
        x = tone(RATE * 3, 220.0, 0.2, channels)
        x[30000::25000] += 0.7
        one = run(x, speed, push=1 << 30, pull=1 << 20)
        for push, pull in [(1, 1), (7, 4096), (1000, 13), (48000, 1000)]:
            assert run(x, speed, push, pull).tobytes() == one.tobytes(), (channels, speed, push, pull)


def test_ended_tells_a_need_for_input_from_the_end() -> None:
    with rp.Stretcher(RATE, 1, 2.0) as s:
        assert len(s.pull(100)) == 0 and not s.ended and s.wanted > 0
        s.push(noise(RATE, 1))
        got = 0
        while True:
            n = len(s.pull(4096))
            got += n
            if n < 4096:
                break
        assert not s.ended and got > 0
        s.finish()
        assert s.wanted == 0
        while not s.ended:
            got += len(s.pull(4096))
        assert abs(got - RATE / 2) <= 1


def test_the_whole_piece_in_one_call() -> None:
    x = noise(RATE * 5 + 11, 2)
    out = rp.stretch(x, RATE, 1.25)
    assert abs(len(out) - len(x) / 1.25) <= 1.0
    assert out.tobytes() == run(x, 1.25).tobytes()
    assert rp.stretch(np.zeros((0, 2), np.float32), RATE, 2.0).shape == (0, 2)


def test_rates_and_channels_at_the_limits() -> None:
    for rate, channels in [(8000, 1), (44100, 2), (96000, 6), (192000, 8), (384000, 1)]:
        x = noise(rate * 2, channels)
        out = run(x, 0.8, rate=rate)
        assert abs(len(out) - len(x) / 0.8) <= 1.0 and np.isfinite(out).all()


def test_stretchers_side_by_side_in_threads_do_not_disturb_each_other() -> None:
    x = noise(RATE * 4, 2)
    want = run(x, 1.25).tobytes()
    got: list[bytes] = []

    def go() -> None:
        got.append(run(x, 1.25).tobytes())

    threads = [threading.Thread(target=go) for _ in range(3)]
    [t.start() for t in threads]
    [t.join() for t in threads]
    assert got == [want] * 3


def test_wrong_arguments_are_refused() -> None:
    for rate, channels, speed in [(7999, 2, 1.0), (384001, 2, 1.0), (48000, 0, 1.0), (48000, 9, 1.0),
                                  (48000, 2, 0.24), (48000, 2, 4.01), (48000, 2, float("nan")),
                                  (48000, 2, float("inf")), (48000, 2, -1.0)]:
        with pytest.raises(ValueError):
            rp.Stretcher(rate, channels, speed)
    for bad in [(True, 2, 1.0), (48000.5, 2, 1.0), (48000, 2.0, 1.0), (48000, 2, "1.0"), (48000, 2, None),
                (48000, 2, True)]:
        with pytest.raises(TypeError):
            rp.Stretcher(*bad)
    with rp.Stretcher(RATE, 2, 1.5) as s:
        x = noise(100, 2)
        with pytest.raises(ValueError):
            s.push(noise(100, 1))
        for bad in (x.astype(np.float64), x[::2], np.asfortranarray(x), x[:, 0], x.ravel(), x.astype(np.int16), b"abcd"):
            with pytest.raises(TypeError):
                s.push(bad)
        for nope in (np.nan, np.inf, -np.inf):
            y = x.copy()
            y[5, 1] = nope
            with pytest.raises(rp.ReelportError) as e:
                s.push(y)
            assert e.value.code == rp.Code.ARG
        for n in (-1, 1.5, True, 1 << 29):
            with pytest.raises((TypeError, ValueError)):
                s.pull(n)
        s.push(x)  # a refused push took nothing; this one is fine
        s.push(x[:0])
        assert len(s.pull(0)) == 0
        s.finish()
        s.finish()
        with pytest.raises(rp.ReelportError) as e:
            s.push(x)
        assert e.value.code == rp.Code.STATE
    with pytest.raises(rp.ReelportError) as e:
        s.push(x)
    assert e.value.code == rp.Code.HANDLE
    for call in (s.finish, lambda: s.pull(1), lambda: s.wanted):
        with pytest.raises(rp.ReelportError):
            call()
    s.close()  # twice is fine


def test_a_stretcher_gone_without_close_frees_its_handle() -> None:
    import gc

    s = rp.Stretcher(RATE, 1, 1.0)
    h = s.handle
    del s
    gc.collect()
    assert rp.lib().rp_stretch_close(h) == rp.Code.HANDLE


def test_stretch_raises_instead_of_waiting_for_ever(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setattr(rp.Stretcher, "pull", lambda self, n: np.empty((0, self.channels), np.float32))
    with pytest.raises(rp.ReelportError):
        rp.stretch(noise(1000, 1), RATE, 1.0)


@pytest.mark.parametrize("sound", ["music", "voice"])
def test_the_better_stretcher_keeps_length_pitch_and_level_however_it_is_fed(sound: str) -> None:
    x = tone(RATE, channels=2)
    for speed in (0.6, 1.0, 1.7):
        whole = []
        for push in (RATE, 1000):
            with rp.Stretcher(RATE, 2, speed, sound) as s:
                parts = []
                for i in range(0, len(x), push):
                    s.push(x[i:i + push])
                    parts.append(s.pull(3000))
                s.finish()
                while not s.ended:
                    parts.append(s.pull(3000))
            whole.append(np.concatenate(parts))
        assert np.array_equal(*whole) and len(whole[0]) == round(RATE / speed)
        if speed == 1.0:
            assert np.array_equal(whole[0], x)
        mid = whole[0][len(whole[0]) // 4:len(whole[0]) * 3 // 4, 0]
        f = np.abs(np.fft.rfft(mid * np.hanning(len(mid)), 1 << 19))
        assert abs(np.argmax(f) * RATE / (1 << 19) - 440) < 1
        assert abs(np.sqrt((mid ** 2).mean()) - 0.25 / 2 ** 0.5) < 0.01


def test_an_unknown_kind_of_sound_is_refused() -> None:
    with pytest.raises(ValueError, match="voice"):
        rp.Stretcher(RATE, 1, 0.5, "speech")
