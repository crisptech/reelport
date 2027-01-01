"""The stage read back as an encoder takes it (NV12 and P010), against the same sums done here on the stage's own floats."""
import numpy as np
import pytest

import reelport as rp
from reelport import stage as st

W, H = 96, 64
FIT = (1 / W, 0, 0, 0, 1 / H, 0, 0, 0, 1)
MATRIX = {False: (0.2126, 0.0722), True: (0.2627, 0.0593)}  # BT.709's and BT.2020's shares of red and blue


@pytest.fixture(params=[False, True], ids=["ordinary", "hdr"])
def stage(request):
    try:
        s = st.Stage(W, H, hdr=request.param)
    except (rp.ReelportError, OSError) as e:
        pytest.skip(f"no graphics card: {e}")
    s.is_hdr = request.param
    with s:
        yield s


def draw(stage, x):
    """Puts pixels (red first) on the stage; what it then holds."""
    a = np.full((H, W, 4), 255, np.uint8)
    a[..., :3] = x
    stage.draw([st.Layer(stage.still(a), 0, FIT)])
    return np.frombuffer(stage.read(True), np.float16).reshape(H, W, 4)[..., :3].astype(float)


def noise(seed=1):
    return np.random.default_rng(seed).integers(0, 256, (H, W, 3), np.uint8)


def wanted(rgb, hdr, deep):
    """Brightness, and both colours, not yet rounded: -1 0 9 16 9 0 -1 across and -1 9 9 -1 down, in line with the left pixel of
    each two."""
    kr, kb = MATRIX[hdr]
    k = 4 if deep else 1
    rgb = np.clip(rgb, 0, 1)
    y = rgb @ [kr, 1 - kr - kb, kb]
    two = np.stack([(rgb[..., 2] - y) / (2 - 2 * kb), (rgb[..., 0] - y) / (2 - 2 * kr)], -1)
    p = np.pad(two, ((1, 1), (3, 3), (0, 0)), "edge")
    p = sum(n * p[i:i + H:2] for i, n in enumerate((-1, 9, 9, -1))) / 16
    two = sum(n * p[:, i:i + W:2] for i, n in enumerate((-1, 0, 9, 16, 9, 0, -1))) / 32
    return k * (16 + 219 * y), np.clip(k * (128 + 224 * two), k, 254 * k)


def planes(stage, deep):
    a = np.frombuffer(stage.planes(deep), np.uint16 if deep else np.uint8)
    assert len(a) == W * H * 3 // 2
    if deep:
        assert not (a & 63).any()  # P010's ten bits are the upper ones
        a = a >> 6
    return a[:W * H].reshape(H, W).astype(float), a[W * H:].reshape(H // 2, W // 2, 2).astype(float)


def test_p010_holds_the_stages_numbers(stage):
    y, c = wanted(draw(stage, noise()), stage.is_hdr, True)
    got_y, got_c = planes(stage, True)
    assert np.abs(got_y - y).max() < 0.52 and np.abs(got_c - c).max() < 0.52
    assert abs((got_y - y).mean()) < 0.05 and abs((got_c - c).mean()) < 0.05


def test_the_other_matrix_would_not_do(stage):
    y, _ = wanted(draw(stage, noise()), not stage.is_hdr, True)
    assert np.abs(planes(stage, True)[0] - y).max() > 10


def test_nv12_is_dithered_and_right_on_average(stage):
    rgb = draw(stage, noise(2))
    if stage.is_hdr:
        with pytest.raises(rp.ReelportError):
            stage.planes()  # eight bits are not enough for HDR
        return
    y, c = wanted(rgb, False, False)
    got_y, got_c = planes(stage, False)
    assert np.abs(got_y - y).max() < 1.01 and np.abs(got_c - c).max() < 1.01
    assert abs((got_y - y).mean()) < 0.03 and abs((got_c - c).mean()) < 0.05


def test_a_slow_gradient_keeps_its_steps_apart(stage):
    if stage.is_hdr:
        pytest.skip("eight bits only")
    ramp = np.repeat(np.linspace(100, 104, W)[None, :, None], H, 0).repeat(3, 2)
    a = np.dstack([ramp / 255, np.ones((H, W))]).astype(np.float32)
    stage.draw([st.Layer(stage.still(a), 0, FIT)])
    y = planes(stage, False)[0]
    assert np.abs(y.mean(0) - (16 + 219 * ramp[0, :, 0] / 255)).max() < 0.12  # without a dither: up to 0.5


def test_black_white_and_grey_have_no_colour(stage):
    x = np.zeros((H, W, 3), np.uint8)
    x[:, 32:64] = 255
    x[:, 64:] = 128
    rgb = draw(stage, x)
    y, c = planes(stage, True)
    assert (y[:, :32] == 64).all() and np.abs(c - 512).max() <= 1
    assert np.abs(y[:, 32:64] - (64 + 876 * np.clip(rgb[:, 32:64, 0], 0, 1))).max() <= 1
    if not stage.is_hdr:
        assert (y[:, 32:64] == 940).all()


@pytest.mark.graphics_card
def test_brighter_than_the_top_stays_at_the_top():
    with st.Stage(W, H) as s:
        s.draw([st.Layer(s.still(np.full((H, W, 4), 4, np.float32)), 0, FIT)])
        y, c = planes(s, True)
        assert (y == 940).all() and (c == 512).all()


def test_it_takes_turns_and_sizes(stage):
    x = draw(stage, noise(3))
    first = bytes(stage.planes(True))
    stage.read()
    if not stage.is_hdr:
        stage.planes(False)
    assert bytes(stage.planes(True)) == first
    assert (np.frombuffer(stage.read(True), np.float16).reshape(H, W, 4)[..., :3] == x).all()
    buf = bytearray(W * H * 3)
    assert stage.planes(True, buf) is buf and bytes(buf) == first
    with pytest.raises(rp.ReelportError):
        stage.planes(True, bytearray(10))
    stage.resize(W, H + 1)
    with pytest.raises(rp.ReelportError):
        stage.planes(True)
    stage.resize(W // 2, H)
    assert len(stage.planes(True)) == W * H * 3 // 2


def test_nothing_else_is_a_format(stage):
    import ctypes
    buf = (ctypes.c_char * (W * H * 8))()
    assert st._lib().rp_stage_read(stage.handle, 4, ctypes.addressof(buf), len(buf)) != 0


def test_the_outermost_numbers_stay_free(stage):
    """Pure colours side by side overshoot in the filter; 0 and 255 (0 to 3 and 1020 to 1023) are kept for marks."""
    x = np.zeros((H, W, 3), np.uint8)
    x[:, (np.arange(W) // 4) % 2 == 0] = (0, 0, 255)
    x[:, (np.arange(W) // 4) % 2 == 1] = (255, 255, 0)
    draw(stage, x)
    for deep in (True,) if stage.is_hdr else (True, False):
        c = planes(stage, deep)[1]
        assert c.min() >= (4 if deep else 1) and c.max() <= (1016 if deep else 254)
        if not stage.is_hdr:
            assert c.max() > (960 if deep else 240)  # it does overshoot
