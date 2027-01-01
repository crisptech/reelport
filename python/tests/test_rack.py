"""The editor's effects (interface version 18): the Python wrappers refuse arrays that would be read as the wrong
memory, and the effects do what they say on sounds whose answer is known."""

from __future__ import annotations

import math

import pytest

import reelport as rp

np = pytest.importorskip("numpy")


def test_biquads_give_the_impulse_response_the_coefficients_say() -> None:
    x = np.zeros((50, 2))
    x[0] = 1.0
    state = np.zeros(8)
    coef = np.array([[0.5, 0.0, 0.0, -0.5, 0.0], [1.0, 1.0, 0.0, 0.0, 0.0]])
    rp.rack_biquads(x, coef, state)
    h = 0.5 ** np.arange(1, 51)
    assert np.allclose(x[:, 0], h + np.concatenate([[0.0], h[:-1]]), atol=1e-15) and np.array_equal(x[:, 0], x[:, 1])
    assert state.any()


def test_a_steady_level_is_compressed_by_the_ratio() -> None:
    x = np.full((48000, 1), 0.5)  # -6.02 dB, 13.98 over a threshold of -20
    f = math.exp(-1.0 / (0.005 * 48000))
    rp.rack_compress(x, np.array([-20.0, 0.25, 0.0, f, f, 0.0, 1.0, 0.0]), np.zeros(2))
    want = -20.0 + (20 * math.log10(0.5) + 20.0) / 4
    assert abs(20 * math.log10(x[-1, 0]) - want) < 1e-9 and x[0, 0] > 0.49


def test_the_limiter_holds_its_ceiling_and_comes_out_late() -> None:
    x = np.full((4000, 2), 0.01)
    x[2000] = 3.0
    rp.rack_limit(x, -6.0, 0.99, 48, np.zeros(1 + 48 * 4))
    assert np.abs(x).max() <= 10 ** (-6 / 20) and np.argmax(x[:, 0]) == 2048
    assert (x[:48] == 0.0).all() and x[48, 0] == 0.01


def test_arrays_of_the_wrong_kind_are_refused() -> None:
    good, state = np.zeros((8, 2)), np.zeros(4)
    coef = np.array([[1.0, 0.0, 0.0, 0.0, 0.0]])
    rp.rack_biquads(good, coef, state)
    for bad in (good.astype(np.float32), np.zeros((8, 4))[:, ::2], np.asfortranarray(good), np.zeros(16)):
        with pytest.raises(TypeError):
            rp.rack_biquads(bad, coef, state)
    frozen = np.zeros((8, 2))
    frozen.flags.writeable = False
    with pytest.raises(TypeError):
        rp.rack_biquads(frozen, coef, state)
    with pytest.raises(rp.ReelportError):
        rp.rack_biquads(good, coef, np.zeros(3))
    with pytest.raises(rp.ReelportError):
        rp.rack_limit(good, -1.0, 0.9, 10, np.zeros(4))
    with pytest.raises(ValueError):
        rp.rack_compress(good, np.zeros(7), state)
