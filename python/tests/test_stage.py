"""The stage, the video editor's picture (reelport.stage): layers of clips, stills and plain colours laid over each other on the
graphics card and read back. Clips are made with FFmpeg in a scratch folder (the tests skip where there is none, or no card to
draw on); every expected picture is worked out here in numpy from the colours that went in (the colour matrices, the blend
formulas, the bilinear filter, the frame's own number), never from what the stage gave. Each group has its control: a
neighbour that must not match (the wrong matrix, the next frame, the other turn, the wrong blend), so that a check that can't
tell is seen to fail."""

from __future__ import annotations

import ctypes
import gc
import itertools
import math
import os
import random
import shutil
import subprocess
import sys
import time
from ctypes import wintypes
from pathlib import Path

import pytest

import reelport as rp
from reelport import stage as st

np = pytest.importorskip("numpy")

FF = os.environ.get("REELPORT_FFMPEG") or shutil.which("ffmpeg") or ""


# ---- what is needed to run -----------------------------------------------------------------------------------------------

@pytest.fixture(scope="module", autouse=True)
def card():
    """Skips the file where reelport.dll has no stage or there is no graphics card to open one on."""
    try:
        s = st.Stage(8, 8)
    except (rp.ReelportError, OSError) as e:
        pytest.skip(f"no stage to draw on here: {e}")
    s.close()


@pytest.fixture(scope="module")
def ff():
    if not FF:
        pytest.skip("no ffmpeg on PATH (or REELPORT_FFMPEG) to make clips with")
    return FF


@pytest.fixture(scope="module")
def work(tmp_path_factory):
    return tmp_path_factory.mktemp("stage")


@pytest.fixture
def stage_of():
    """Opens stages that are closed after the test."""
    made: list[st.Stage] = []

    def make(width: int, height: int) -> st.Stage:
        s = st.Stage(width, height)
        made.append(s)
        return s
    yield make
    for s in made:
        s.close()


# ---- reading and putting pictures ----------------------------------------------------------------------------------------

def px8(s: st.Stage) -> np.ndarray:
    """The 8-bit read as height x width x 4 of red, green, blue, alpha (the colours multiplied by the alpha)."""
    w, h = s.size
    return np.frombuffer(s.read(), np.uint8).reshape(h, w, 4)[..., [2, 1, 0, 3]].astype(np.int32)


def half(s: st.Stage) -> np.ndarray:
    """The half-float read, as 0 to 1 floats of red, green, blue, alpha."""
    w, h = s.size
    return np.frombuffer(s.read(True), np.float16).reshape(h, w, 4).astype(np.float64)


def still_f(s: st.Stage, a: np.ndarray, number: int = 0) -> int:
    """A still of float pixels (red first, colours multiplied by the alpha)."""
    return s.still(np.ascontiguousarray(a, np.float32), number)


def still_8(s: st.Stage, a: np.ndarray, number: int = 0) -> int:
    """A still of 8-bit red, green, blue, alpha (multiplied by the alpha), given to the stage blue first."""
    return s.still(np.ascontiguousarray(a[..., [2, 1, 0, 3]], np.uint8), number)


def over(a: np.ndarray) -> tuple[float, ...]:
    """The place that puts a picture of this array's size on the stage pixel for pixel."""
    return at(a.shape[1], a.shape[0])


def at(w: float, h: float, x: float = 0.0, y: float = 0.0, sx: float = 1.0, sy: float = 1.0) -> tuple[float, ...]:
    """The place of a picture w x h drawn with its top left corner at stage pixel (x, y), sx and sy times as large."""
    return (1 / (w * sx), 0.0, -x / (w * sx), 0.0, 1 / (h * sy), -y / (h * sy), 0.0, 0.0, 1.0)


def colour_layer(rgba: tuple[float, ...], **kw) -> st.Layer:
    return st.Layer(0, colour=rgba, **kw)


def random_pixels(w: int, h: int, seed: int, alpha: bool = True) -> np.ndarray:
    """Float pixels of random colours with every kind of alpha (0, 1, between), multiplied by it."""
    r = np.random.default_rng(seed)
    a = r.random((h, w, 4))
    if alpha:
        a[..., 3] = np.where(r.random((h, w)) < 0.25, 0.0, np.where(r.random((h, w)) < 0.4, 1.0, a[..., 3]))
    else:
        a[..., 3] = 1.0
    a[..., :3] *= a[..., 3:]
    return a.astype(np.float32).astype(np.float64)


def bilinear(img: np.ndarray, u: np.ndarray, v: np.ndarray) -> np.ndarray:
    """The picture at (u, v) in 0 to 1 by bilinear filtering, texel centres at half pixels, the edges held."""
    h, w = img.shape[:2]
    x, y = u * w - 0.5, v * h - 0.5
    x0, y0 = np.floor(x), np.floor(y)
    fx, fy = (x - x0)[..., None], (y - y0)[..., None]
    x0, y0 = x0.astype(int), y0.astype(int)

    def tap(i, j):
        return img[np.clip(j, 0, h - 1), np.clip(i, 0, w - 1)]
    return (tap(x0, y0) * (1 - fx) * (1 - fy) + tap(x0 + 1, y0) * fx * (1 - fy)
            + tap(x0, y0 + 1) * (1 - fx) * fy + tap(x0 + 1, y0 + 1) * fx * fy)


def placed(img: np.ndarray, m: tuple[float, ...], size: tuple[int, int], margin: float = 1.5) -> tuple[np.ndarray, np.ndarray, np.ndarray]:
    """What the picture `img` looks like on a stage of size (w, h) with place `m`: (the picture where it is well inside, a mask
    of those pixels, a mask of the pixels well outside)."""
    w, h = size
    m = np.array(m).reshape(3, 3)
    xs, ys = np.meshgrid(np.arange(w) + 0.5, np.arange(h) + 0.5)
    q = m @ np.stack([xs.ravel(), ys.ravel(), np.ones(w * h)])
    u, v = (q[0] / q[2]).reshape(h, w), (q[1] / q[2]).reshape(h, w)
    eu, ev = margin * math.hypot(m[0, 0], m[0, 1]), margin * math.hypot(m[1, 0], m[1, 1])
    inside = (u >= eu) & (u <= 1 - eu) & (v >= ev) & (v <= 1 - ev)
    outside = (u < -eu) | (u > 1 + eu) | (v < -ev) | (v > 1 + ev)
    return bilinear(img, np.clip(u, 0, 1), np.clip(v, 0, 1)), inside, outside


def near(got: np.ndarray, want: np.ndarray, tol: float, where: np.ndarray | None = None) -> bool:
    d = np.abs(got - want)
    if where is not None:
        d = d[where]
    return bool(d.size) and float(d.max()) <= tol


def worst(got: np.ndarray, want: np.ndarray) -> float:
    return float(np.abs(got - want).max())


# ---- clips: made with FFmpeg ---------------------------------------------------------------------------------------------

CODECS = {
    "h264": (["-c:v", "libx264", "-crf", "6", "-g", "12", "-bf", "2", "-threads", "2"], "mp4"),
    "hevc": (["-c:v", "libx265", "-crf", "6", "-g", "12", "-bf", "2", "-x265-params", "log-level=error:pools=2:frame-threads=1"], "mp4"),
    "av1": (["-c:v", "libaom-av1", "-cpu-used", "8", "-crf", "8", "-b:v", "0", "-g", "12", "-threads", "2"], "mkv"),
    "vp9": (["-c:v", "libvpx-vp9", "-crf", "8", "-b:v", "0", "-deadline", "realtime", "-cpu-used", "8", "-g", "12", "-threads", "2"], "webm"),
}
MATRIX_TAG = {"bt601": "smpte170m", "bt709": "bt709", "bt2020": "bt2020nc"}


def run_ff(*args: str, data: bytes | None = None) -> bytes:
    r = subprocess.run([FF, "-v", "error", "-y", *args], input=data, capture_output=True, timeout=120, check=False)
    assert r.returncode == 0, r.stderr.decode(errors="replace")[-500:]
    return r.stdout


BARS = [(255, 255, 255), (255, 255, 0), (0, 255, 255), (0, 255, 0), (255, 0, 255), (255, 0, 0), (0, 0, 255), (0, 0, 0),
        (128, 128, 128), (200, 100, 50), (50, 100, 200), (30, 160, 90), (90, 30, 160), (160, 160, 40), (220, 60, 120), (16, 16, 16)]
"""Two rows of eight bars: the saturated ones of a colour test, then others with every channel unlike."""


def bars(w: int, h: int) -> np.ndarray:
    a = np.zeros((h, w, 3), np.uint8)
    for i, c in enumerate(BARS):
        row, col = divmod(i, 8)
        a[row * (h // 2):(row + 1) * (h // 2), col * (w // 8):(col + 1) * (w // 8)] = c
    return a


def cells(img: np.ndarray, rows: int = 2, cols: int = 8, margin: int = 2) -> np.ndarray:
    """The mean colour inside each cell of a grid of bars (the edges, where the chroma runs into the next, left out)."""
    h, w = img.shape[:2]
    bh, bw = h // rows, w // cols
    out = []
    for r in range(rows):
        for c in range(cols):
            part = img[r * bh + margin:(r + 1) * bh - margin, c * bw + margin:(c + 1) * bw - margin, :3]
            out.append(part.reshape(-1, 3).mean(0))
    return np.array(out)


KK = {"bt601": (0.299, 0.114), "bt709": (0.2126, 0.0722), "bt2020": (0.2627, 0.0593)}


def to_codes(rgb: np.ndarray, matrix: str, full: bool, bits: int) -> np.ndarray:
    """What a colour is stored as (Y, Cb, Cr, not rounded) by a matrix, a range and a depth."""
    kr, kb = KK[matrix]
    r, g, b = (rgb[..., i] / 255.0 for i in range(3))
    y = kr * r + (1 - kr - kb) * g + kb * b
    cb, cr = (b - y) / (2 * (1 - kb)), (r - y) / (2 * (1 - kr))
    s, top = 1 << (bits - 8), (1 << bits) - 1
    if full:
        return np.stack([y * top, cb * top + (top + 1) / 2, cr * top + (top + 1) / 2], -1)
    return np.stack([16 * s + y * 219 * s, 128 * s + cb * 224 * s, 128 * s + cr * 224 * s], -1)


def from_codes(c: np.ndarray, matrix: str, full: bool, bits: int) -> np.ndarray:
    """The colour (0 to 255) that stored codes mean by a matrix, a range and a depth."""
    kr, kb = KK[matrix]
    s, top = 1 << (bits - 8), (1 << bits) - 1
    if full:
        y, cb, cr = c[..., 0] / top, (c[..., 1] - (top + 1) / 2) / top, (c[..., 2] - (top + 1) / 2) / top
    else:
        y, cb, cr = (c[..., 0] - 16 * s) / (219 * s), (c[..., 1] - 128 * s) / (224 * s), (c[..., 2] - 128 * s) / (224 * s)
    r, b = y + 2 * (1 - kr) * cr, y + 2 * (1 - kb) * cb
    g = (y - kr * r - kb * b) / (1 - kr - kb)
    return np.clip(np.stack([r, g, b], -1) * 255, 0, 255)


def bars_clip(work: Path, codec: str, bits: int = 8, matrix: str = "bt709", full: bool = False, tagged: bool = True,
              w: int = 64, h: int = 48) -> Path:
    """A clip of five pictures of `bars`, stored by `matrix` and range; tagged with them, or (untagged) with no colour named."""
    args, ext = CODECS[codec]
    name = f"bars-{codec}-{bits}-{matrix}-{'full' if full else 'tv'}-{'t' if tagged else 'u'}-{w}x{h}.{ext}"
    path = work / name
    if path.exists():
        return path
    rng = "pc" if full else "tv"
    fmt = "yuv420p" + ("10le" if bits == 10 else "")
    data = bars(w, h).tobytes() * 5
    scale = f"scale=out_color_matrix={matrix}:out_range={rng},format={fmt}"
    if tagged:
        run_ff("-f", "rawvideo", "-pix_fmt", "rgb24", "-s", f"{w}x{h}", "-r", "25", "-i", "-", "-vf", scale, *args,
               "-colorspace", MATRIX_TAG[matrix], "-color_range", rng, str(path), data=data)
    else:  # converted first into raw pictures, which name no colours
        raw = run_ff("-f", "rawvideo", "-pix_fmt", "rgb24", "-s", f"{w}x{h}", "-i", "-", "-vf", scale, "-f", "rawvideo", "-", data=data)
        run_ff("-f", "rawvideo", "-pix_fmt", fmt, "-s", f"{w}x{h}", "-r", "25", "-i", "-", *args, str(path), data=raw)
    return path


NW, NH = 64, 16


def number_pictures(n: int) -> bytes:
    """Pictures that tell their own number: eight bars of 8 pixels, a white one for each bit of it that is set."""
    out = bytearray()
    for i in range(n):
        f = np.zeros((NH, NW), np.uint8)
        for b in range(8):
            if i >> b & 1:
                f[:, 8 * b:8 * b + 8] = 255
        out += f.tobytes()
    return bytes(out)


def number_clip(work: Path, codec: str, n: int = 48, fps: int = 25, how: str = "", ext: str = "", filt: str = "null", *more: str) -> Path:
    """`n` pictures that tell their own number, a key frame every 12 and B pictures (a file's order is not its time's)."""
    args, e = CODECS[codec]
    path = work / f"number-{codec}-{n}-{fps}-{how}.{ext or e}"
    if not path.exists():
        run_ff("-f", "rawvideo", "-pix_fmt", "gray", "-s", f"{NW}x{NH}", "-r", str(fps), "-i", "-", "-vf", f"{filt},format=yuv420p",
               *args, *more, str(path), data=number_pictures(n))
    return path


def number(s: st.Stage, clip: int, t: float) -> int:
    """The number the picture drawn at time `t` tells (the stage is NW x NH)."""
    s.draw([st.Layer(clip, t, place=at(NW, NH))])
    a = px8(s)
    return sum(int(a[8, 8 * i + 4, 1] > 127) << i for i in range(8))


def test_the_number_pictures_can_be_told_apart():
    # the control of every frame check below: a number is read back as itself, and never as its neighbour
    got = np.frombuffer(number_pictures(256), np.uint8).reshape(256, NH, NW)
    told = [sum(int(f[8, 8 * i + 4] > 127) << i for i in range(8)) for f in got]
    assert told == list(range(256))


# ---- the python face -----------------------------------------------------------------------------------------------------

def test_the_lists_of_blends_and_changes_have_the_engines_number_of_entries():
    assert len(st.BLENDS) == 27 and len(set(st.BLENDS)) == 27 and st.BLENDS[:3] == ("normal", "dissolve", "darken")
    assert len(st.CHANGES) == 10 and st.CHANGES[0] == "" and st.ITSELF == 0xFFFFFFFF


def test_a_blend_or_change_that_is_no_name_is_refused_in_words():
    for bad in ({"blend": "nope"}, {"blend": "Normal"}):
        with pytest.raises(ValueError, match="blend"):
            st.Layer(**bad)._c()


def test_a_change_that_is_no_name_is_refused_in_words():
    with pytest.raises(ValueError, match="change"):
        st.Layer(change="spin")._c()


def test_stage_sizes_are_whole_numbers_from_1_to_16384():
    for w, h in ((0, 5), (5, 0), (16385, 5), (5, 16385), (-1, 5)):
        with pytest.raises(ValueError):
            st.Stage(w, h)
    for bad in (True, 2.5, "8", None):
        with pytest.raises(TypeError):
            st.Stage(bad, 8)


def test_a_stage_gives_up_its_handle_when_closed_or_let_go():
    s = st.Stage(8, 8)
    h = s.handle
    assert h
    s.close()
    s.close()  # twice is harmless
    with pytest.raises(rp.ReelportError) as e:
        _ = s.handle
    assert e.value.code == rp.Code.HANDLE and "closed" in str(e.value)
    with st.Stage(8, 8) as s2:
        h2 = s2.handle
    with pytest.raises(rp.ReelportError):
        s2.draw([])
    # let go without close: the finalizer closed it, so closing the number again says there is no such stage (the control: a
    # stage still held is closed by the same call, once)
    s3 = st.Stage(8, 8)
    h3 = s3.handle
    d = st._lib()
    assert d.rp_stage_close(h2) < 0
    assert d.rp_stage_close(h3) == 0 and d.rp_stage_close(h3) < 0
    s4 = st.Stage(8, 8)
    h4 = s4.handle
    del s4
    gc.collect()
    assert d.rp_stage_close(h4) < 0


# ---- sizes and formats ---------------------------------------------------------------------------------------------------

CASES = [("h264", 8), ("hevc", 8), ("hevc", 10), ("av1", 8), ("av1", 10), ("vp9", 8), ("vp9", 10)]
TOL = {8: 4, 10: 2}
"""How far a bar may be from its colour (of 255): 8-bit pictures hold a colour to 1.5 (the steps of Y and of the chroma at its
worst, a half of each, at the limited range's scale), the 0.5 of the read's dither and the card's rounding; the 10-bit ones to a
quarter of that. What was seen over all the clips here: 3 and 1."""


def drawn_cells(s: st.Stage, path: Path, w: int, h: int, t: float = 0.0) -> tuple[np.ndarray, st.ClipInfo]:
    c = s.clip(path)
    s.draw([st.Layer(c, t, place=at(w, h))])
    return cells(px8(s)), s.info(c)


@pytest.mark.parametrize("codec,bits", CASES)
def test_a_clip_of_bars_shows_its_colours(ff, work, stage_of, codec, bits):
    s = stage_of(64, 48)
    got, info = drawn_cells(s, bars_clip(work, codec, bits), 64, 48)
    want = np.array(BARS, float)
    assert (info.width, info.height, info.rotation, info.pixel) == (64, 48, 0, 1.0)
    assert worst(got, want) <= TOL[bits], np.round(got - want, 1).tolist()
    # the control: another bar's colour is far (the checks above would tell the bars from each other)
    assert worst(got[1:], want[:-1]) > 40


@pytest.mark.parametrize("matrix", ["bt601", "bt709", "bt2020"])
@pytest.mark.parametrize("full", [False, True], ids=["limited", "full"])
@pytest.mark.parametrize("codec,bits", [("h264", 8), ("hevc", 10)])
def test_the_matrix_and_range_a_clip_names_decide_its_colours(ff, work, stage_of, codec, bits, matrix, full):
    s = stage_of(64, 48)
    got, _ = drawn_cells(s, bars_clip(work, codec, bits, matrix, full), 64, 48)
    want = np.array(BARS, float)
    assert worst(got, want) <= TOL[bits], np.round(got - want, 1).tolist()
    # the controls: read as any other matrix or range these codes would give other colours, by far more than the tolerance
    codes = to_codes(want, matrix, full, bits)
    for m2, f2 in itertools.product(KK, (False, True)):
        if (m2, f2) != (matrix, full):
            other = from_codes(codes, m2, f2, bits)
            assert worst(other, want) > 2 * TOL[bits] + 1, (m2, f2)


UNTAGGED = [(64, 48, "bt601", "bt601"), (64, 48, "bt709", "bt601"), (1280, 64, "bt709", "bt709"), (1280, 64, "bt601", "bt709"),
            (1278, 64, "bt709", "bt601"), (1278, 64, "bt601", "bt601"), (64, 578, "bt709", "bt709"), (64, 576, "bt601", "bt601")]


@pytest.mark.parametrize("w,h,made,read", UNTAGGED)
def test_a_clip_that_names_no_matrix_is_read_as_601_when_small_and_709_from_1280_wide_or_over_576_lines(ff, work, stage_of, w, h, made, read):
    s = stage_of(w, h)
    got, _ = drawn_cells(s, bars_clip(work, "h264", 8, made, tagged=False, w=w, h=h), w, h)
    want = from_codes(to_codes(np.array(BARS, float), made, False, 8), read, False, 8)
    tol = TOL[8] if made == read else 8  # a picture read by the other matrix has its chroma's steps made larger
    assert worst(got, want) <= tol, (np.round(got - want, 1).tolist())
    # the control: the matrix not read would have given other colours (so the two are told apart)
    notread = "bt709" if read == "bt601" else "bt601"
    assert worst(from_codes(to_codes(np.array(BARS, float), made, False, 8), notread, False, 8), want) > 2 * tol


@pytest.mark.parametrize("codec", ["hevc", "av1", "vp9"])
def test_an_untagged_clip_of_the_other_codecs_follows_the_same_size_rule(ff, work, stage_of, codec):
    for w, h, made, read in ((64, 48, "bt709", "bt601"), (1280, 64, "bt601", "bt709")):
        s = stage_of(w, h)
        got, _ = drawn_cells(s, bars_clip(work, codec, 8, made, tagged=False, w=w, h=h), w, h)
        want = from_codes(to_codes(np.array(BARS, float), made, False, 8), read, False, 8)
        assert worst(got, want) <= 8, (codec, w, h)


@pytest.mark.parametrize("sar", [(2, 1), (4, 3), (1, 2)])
def test_a_clip_of_non_square_pixels_says_how_wide_a_pixel_is_and_draws_the_stored_pixels(ff, work, stage_of, sar):
    path = work / f"sar-{sar[0]}-{sar[1]}.mp4"
    if not path.exists():
        run_ff("-f", "rawvideo", "-pix_fmt", "rgb24", "-s", "64x48", "-r", "25", "-i", "-",
               "-vf", f"scale=out_color_matrix=bt709:out_range=tv,format=yuv420p,setsar={sar[0]}/{sar[1]}", *CODECS["h264"][0],
               "-colorspace", "bt709", "-color_range", "tv", str(path), data=bars(64, 48).tobytes() * 5)
    s = stage_of(64, 48)
    got, info = drawn_cells(s, path, 64, 48)
    assert (info.width, info.height) == (64, 48)  # the stored size, whatever the pixel's shape
    assert info.pixel == pytest.approx(sar[0] / sar[1], abs=1e-3)
    assert worst(got, np.array(BARS, float)) <= TOL[8]
    assert abs(info.pixel - 1.0) > 0.3  # the control: it is not the square one


# ---- rotated files -------------------------------------------------------------------------------------------------------

def turned_clip(work: Path, deg: int) -> Path:
    base = bars_clip(work, "h264", 8, "bt709", w=64, h=32)
    path = work / f"turned-{deg}.mp4"
    if not path.exists():
        run_ff("-display_rotation", str(deg), "-i", str(base), "-c", "copy", str(path))
    return path


def turn_place(deg: int, stored: tuple[int, int]) -> tuple[float, ...]:
    """The place that shows a stored picture turned `deg` degrees counter-clockwise on a stage of its turned size, written from
    where a pixel of the turned picture comes from in the stored one."""
    sw, sh = stored
    w, h = (sh, sw) if deg % 180 else (sw, sh)
    # turned (x, y) -> stored (u, v): 90: (1 - y/h, x/w); 180: (1 - x/w, 1 - y/h); 270: (y/h, 1 - x/w)
    rows = {0: (1 / w, 0, 0, 0, 1 / h, 0), 90: (0, -1 / h, 1, 1 / w, 0, 0), 180: (-1 / w, 0, 1, 0, -1 / h, 1), 270: (0, 1 / h, 0, -1 / w, 0, 1)}[deg]
    return (*rows, 0.0, 0.0, 1.0)


@pytest.mark.parametrize("deg", [90, 180, 270])
def test_a_rotated_file_reports_its_turn_and_shows_upright_with_it(ff, work, stage_of, deg):
    path = turned_clip(work, deg)
    src = bars(64, 32).astype(float)
    k = deg // 90
    upright = np.rot90(src, k)  # counter-clockwise, as the clip's display matrix says
    w, h = upright.shape[1], upright.shape[0]
    s = stage_of(w, h)
    c = s.clip(path)
    info = s.info(c)
    assert (info.width, info.height) == (64, 32)  # stored, not turned
    assert info.rotation % 360 == deg
    s.draw([st.Layer(c, 0.0, place=turn_place(deg, (64, 32)))])
    got = px8(s)
    rows, cols = (2, 8) if deg == 180 else (8, 2)
    want = cells(upright, rows, cols)
    assert worst(cells(got, rows, cols), want) <= TOL[8]
    # the controls: the other turns, and the picture as stored, are not what was drawn
    for other in {0, 1, 2, 3} - {k}:
        wrong = np.rot90(src, other)
        if wrong.shape == upright.shape:
            assert worst(cells(wrong, rows, cols), want) > 40, other
    # an unturned file reports no turn
    s2 = stage_of(64, 32)
    assert s2.info(s2.clip(bars_clip(work, "h264", 8, "bt709", w=64, h=32))).rotation == 0


# ---- interlaced clips ----------------------------------------------------------------------------------------------------

IW, IH = 720, 576  # below some size the card takes fields apart in another way, half a frame off


def interlaced_clip(work: Path) -> Path:
    """A white bar on grey that moves 4 pixels a field, 50 fields a second, as MPEG-2 in a transport stream, two fields to a
    frame (top first)."""
    path = work / "interlaced.ts"
    if not path.exists():
        fr = bytearray()
        for n in range(80):
            f = np.full((IH, IW), 40, np.uint8)
            f[:, 4 * n:4 * n + 16] = 200
            fr += f.tobytes()
        run_ff("-f", "rawvideo", "-pix_fmt", "gray", "-s", f"{IW}x{IH}", "-r", "50", "-i", "-", "-vf", "interlace=scan=tff,format=yuv420p",
               "-c:v", "mpeg2video", "-flags", "+ildct+ilme", "-b:v", "6M", "-r", "25", str(path), data=bytes(fr))
    return path


def bar_edges(s: st.Stage) -> tuple[list[int], int]:
    """The left edge of the white bar in every row, and how many pixels are neither grey nor white."""
    g = px8(s)[..., 1]
    return [int(np.argmax(r > 120)) for r in g], int(((g > 70) & (g < 170)).sum())


def field_at(s: st.Stage, c: int, t: float) -> int:
    s.draw([st.Layer(c, t, place=at(IW, IH))])
    edges, _ = bar_edges(s)
    assert max(edges) - min(edges) <= 1, f"rows disagree at {t}: a comb {sorted(set(edges))}"
    return round(edges[IH // 2] / 4)


def test_the_interlaced_fixture_really_combs_when_the_fields_are_woven(ff, work):
    raw = np.frombuffer(run_ff("-i", str(interlaced_clip(work)), "-f", "rawvideo", "-pix_fmt", "gray", "-"), np.uint8).reshape(-1, IH, IW)
    edges = [int(np.argmax(r > 120)) for r in raw[12]]
    assert max(edges) - min(edges) >= 3  # a woven frame is two times in one picture


def test_an_interlaced_clip_is_shown_a_field_at_a_time_with_no_comb(ff, work, stage_of):
    s = stage_of(IW, IH)
    c = s.clip(interlaced_clip(work))
    info = s.info(c)
    assert info.frame == pytest.approx(0.02, abs=1e-6) and info.duration == pytest.approx(1.6, abs=1e-6)  # a field's time
    seen = []
    for k in range(25, -1, -1):  # backwards: every picture is a new start, and each is drawn once
        s.draw([st.Layer(c, k * 0.02, place=at(IW, IH))])
        edges, mixed = bar_edges(s)
        assert max(edges) - min(edges) <= 1, (k, sorted(set(edges)))  # steady: one time in every row
        assert mixed <= IH * 2, (k, mixed)  # not two fields blended (that leaves a band of mid greys)
        seen.append(round(edges[IH // 2] / 4))
    assert seen == list(range(25, -1, -1))
    assert len(set(seen)) == 26  # the control: every field is a picture of its own


def test_a_jump_to_a_time_shows_the_field_of_that_time_whatever_came_before(ff, work):
    path = interlaced_clip(work)
    order = list(range(29))
    random.Random(4).shuffle(order)
    got = {}
    for k in order:
        with st.Stage(IW, IH) as s:  # a clip of its own for each jump, drawn once
            got[k] = field_at(s, s.clip(path), k * 0.02 + 0.005)
    assert got == {k: k for k in range(29)}


def test_drawing_the_same_time_twice_shows_the_same_field(ff, work, stage_of):
    s = stage_of(IW, IH)
    c = s.clip(interlaced_clip(work))
    assert [field_at(s, c, 0.10) for _ in range(4)] == [5] * 4


def test_stepping_forward_shows_the_same_field_as_a_jump_to_the_same_time(ff, work, stage_of):
    s = stage_of(IW, IH)
    c = s.clip(interlaced_clip(work))
    assert [field_at(s, c, 0.08), field_at(s, c, 0.10)] == [4, 5]


# ---- frame exactness -----------------------------------------------------------------------------------------------------

def frame_times_cfr(n: int, fps: int) -> list[float]:
    return [i / fps for i in range(n)]


def all_times(starts: list[float], after: float) -> list[tuple[float, int]]:
    """For each frame: the time it starts, the middle of its time and just before the next one, all showing it."""
    out = []
    for i, t0 in enumerate(starts):
        t1 = starts[i + 1] if i + 1 < len(starts) else t0 + after
        out += [(t0, i), ((t0 + t1) / 2, i), (t1 - 0.004, i)]
    return out


def check_exact(s: st.Stage, c: int, starts: list[float], after: float, seed: int = 1) -> None:
    want = all_times(starts, after)
    firsts = [(t, i) for t, i in want if t in starts]
    fwd = [(t, i, number(s, c, t)) for t, i in want]
    assert [x for x in fwd if x[1] != x[2]] == [], "forward"
    assert len({g for _, _, g in fwd}) == len(starts)  # the control: every frame told apart
    restarts = s.info(c).restarts
    assert restarts <= 2, restarts  # going forward never starts again at a key frame, bar a first one
    back = [(t, i, number(s, c, t)) for t, i in reversed(want)]
    assert [x for x in back if x[1] != x[2]] == [], "backward"
    assert s.info(c).restarts > len(starts) // 4  # the control: going backward does (so the count above is a count)
    jumps = random.Random(seed).sample(want, min(len(want), 80))
    assert [x for x in ((t, i, number(s, c, t)) for t, i in jumps) if x[1] != x[2]] == [], "jumps"
    # before the start the first picture, past the end the last
    assert number(s, c, -3.0) == 0 and number(s, c, starts[-1] + after + 5.0) == len(starts) - 1
    assert number(s, c, 1e6) == len(starts) - 1
    assert [x for x in firsts if number(s, c, x[0]) != x[1]] == []


@pytest.mark.parametrize("codec", ["h264", "hevc", "av1", "vp9"])
def test_every_picture_of_a_clip_is_shown_at_its_own_time_forward_backward_and_by_jumps(ff, work, stage_of, codec):
    s = stage_of(NW, NH)
    c = s.clip(number_clip(work, codec, 48))
    check_exact(s, c, frame_times_cfr(48, 25), 0.04)
    info = s.info(c)
    assert info.duration == pytest.approx(48 / 25, abs=0.005) and info.frame == pytest.approx(0.04, abs=1e-6)
    assert info.decoded >= 48 and isinstance(info.hardware, bool)


def test_a_picture_that_comes_at_a_thousandth_of_a_second_rounded_is_still_the_one_for_its_time(ff, work, stage_of):
    # 30 pictures a second in Matroska: the file rounds 1/30 to a thousandth, and a time asked for is a time asked for
    s = stage_of(NW, NH)
    c = s.clip(number_clip(work, "hevc", 60, 30, ext="mkv"))
    bad = [(i, number(s, c, i / 30)) for i in range(60) if number(s, c, i / 30) != i]
    assert bad == []
    assert [number(s, c, i / 30 - 0.003) for i in (10, 20, 31)] == [9, 19, 30]  # 3 ms before: the one before (the control)


def test_a_clip_made_of_pictures_at_uneven_times_shows_each_at_its_time(ff, work, stage_of):
    s = stage_of(NW, NH)
    path = number_clip(work, "h264", 40, 25, "vfr", "", "setpts='(N+2*floor(N/4))/(25*TB)'", "-fps_mode", "passthrough")
    c = s.clip(path)
    starts = [(i + 2 * (i // 4)) / 25 for i in range(40)]
    assert s.info(c).duration == pytest.approx(starts[-1] + 0.04, abs=0.005)
    check_exact(s, c, starts, 0.04)
    gaps = {round(b - a, 3) for a, b in itertools.pairwise(starts)}
    assert gaps == {0.04, 0.12}  # the control: the times really are uneven


def test_a_file_that_begins_later_than_zero_counts_its_times_from_its_first_picture(ff, work, stage_of):
    s = stage_of(NW, NH)
    path = number_clip(work, "h264", 40, 25, "late", "mkv", "setpts=N/(25*TB)+2.0/TB", "-fps_mode", "passthrough")
    c = s.clip(path)
    assert s.info(c).duration == pytest.approx(1.6, abs=0.005)
    check_exact(s, c, frame_times_cfr(40, 25), 0.04)
    # the control: the second the file starts at is past its end, not its start
    assert number(s, c, 2.0) == 39 and number(s, c, 0.0) == 0


@pytest.mark.parametrize("codec", ["h264", "vp9"])
def test_info_names_the_picture_drawn_last(ff, work, stage_of, codec):
    s = stage_of(NW, NH)
    c = s.clip(number_clip(work, codec, 48))
    assert s.info(c).shown == -1 and s.info(c).decoded == 0
    for i in (0, 5, 30, 47, 12):
        number(s, c, i / 25 + 0.01)
        assert s.info(c).shown == pytest.approx(i / 25, abs=0.002)
    assert s.info(c).shown != 0.0  # the control: it moves


# ---- cue -----------------------------------------------------------------------------------------------------------------

def cued(s: st.Stage, c: int, t: float, most: int = 2) -> int:
    """How many calls it took to cue the clip to `t` (at most 200)."""
    for n in range(1, 201):
        if s.cue(c, t, most):
            return n
    raise AssertionError(f"not cued after 200 calls to {t}")


@pytest.mark.parametrize("codec", ["h264", "hevc"])
def test_a_cued_clip_shows_the_right_first_picture(ff, work, stage_of, codec):
    s = stage_of(NW, NH)
    path = number_clip(work, codec, 120)
    for i in (0, 53, 100, 119, 7):
        c = s.clip(path)
        calls = cued(s, c, i / 25)
        assert calls >= 1
        assert number(s, c, i / 25) == i, i
        assert number(s, c, (i + 1) / 25 + 0.01 if i < 119 else 0.0) != i  # the control: the neighbour is another picture


def test_a_cued_clip_is_ready_where_a_clip_that_was_not_is_not(ff, work, stage_of):
    s = stage_of(NW, NH)
    path = number_clip(work, "h264", 120)
    a, b = s.clip(path), s.clip(path)
    number(s, a, 0.0)
    cued(s, b, 4.4)  # picture 110 is 2 pictures after the key frame 108
    before = s.info(b).decoded
    assert number(s, b, 4.4) == 110
    cost_cued = s.info(b).decoded - before
    before = s.info(a).decoded
    assert number(s, a, 4.4) == 110
    cost_cold = s.info(a).decoded - before
    assert cost_cued <= 2 < cost_cold, (cost_cued, cost_cold)


def test_cueing_does_not_change_what_is_drawn(ff, work, stage_of):
    s = stage_of(NW, NH)
    path = number_clip(work, "h264", 120)
    a, b = s.clip(path), s.clip(path)
    assert number(s, a, 0.2) == 5
    before = s.read()
    s.cue(a, 3.0, 50)
    s.cue(b, 2.0, 50)
    assert s.read() == before  # the stage's picture is as it was
    assert number(s, a, 0.2) == 5  # and the clip still shows its own time (the cue did not move it)
    assert number(s, b, 3.0) == 75 and number(s, a, 3.0) == 75
    # a clip cued to one time and drawn at another shows the one drawn (the control: it isn't the cue's)
    s.cue(b, 1.0, 50)
    assert number(s, b, 0.4) == 10


def test_cue_past_the_end_is_ready_and_a_cue_for_no_clip_or_no_time_is_refused(ff, work, stage_of):
    s = stage_of(NW, NH)
    c = s.clip(number_clip(work, "h264", 48))
    assert cued(s, c, 1000.0, 50) == 1  # asked for enough pictures at once: ready on the first call
    assert cued(s, c, 0.9, 1) > 1 and cued(s, c, 0.9, 50) == 1  # (the control: one picture at a call takes more calls)
    assert number(s, c, 1000.0) == 47
    with pytest.raises(rp.ReelportError) as e:
        s.cue(c + 100, 0.0)
    assert e.value.code == rp.Code.ARG
    for bad in (float("nan"), float("inf")):
        with pytest.raises(rp.ReelportError):
            s.cue(c, bad)
    assert s.cue(c, 0.0, 0) in (True, False)  # no pictures to decode is a question, not a mistake


# ---- drawing: placing ----------------------------------------------------------------------------------------------------

def test_a_still_laid_on_the_stage_pixel_for_pixel_reads_back_as_it_is(stage_of):
    for w, h in ((1, 1), (3, 5), (16, 16), (17, 9), (64, 1), (1, 40), (255, 3)):
        s = stage_of(w, h)
        a = random_pixels(w, h, w * 100 + h)
        n = still_f(s, a)
        s.draw([st.Layer(n, place=over(a))], back=(0, 0, 0, 0))
        got = half(s)
        assert worst(got, a) <= 2e-3, (w, h)
        assert worst(px8(s), np.round(a * 255)) <= 1, (w, h)
        assert len(s.read()) == w * h * 4 and len(s.read(True)) == w * h * 8
        # the control: the picture shifted by a pixel is not it
        if w > 3:
            assert worst(np.roll(got, 1, axis=1), a) > 0.1


def test_an_8_bit_still_is_blue_first_and_a_float_one_red_first(stage_of):
    s = stage_of(2, 1)
    s.draw([st.Layer(s.still(np.array([[[10, 20, 30, 255], [0, 0, 255, 255]]], np.uint8)), place=at(2, 1))])
    got = px8(s)
    assert worst(got[0, 0, :3], np.array([30, 20, 10])) <= 1 and worst(got[0, 1, :3], np.array([255, 0, 0])) <= 1  # (the read is dithered by one)
    n = still_f(s, np.array([[[0.25, 0.5, 0.75, 1.0], [1, 0, 0, 1]]]))
    s.draw([st.Layer(n, place=at(2, 1))])
    assert np.allclose(half(s)[0, 0], [0.25, 0.5, 0.75, 1.0], atol=1e-3) and np.allclose(half(s)[0, 1], [1, 0, 0, 1], atol=1e-3)


def test_reading_twice_gives_the_same_octets_and_the_two_reads_agree(stage_of):
    s = stage_of(33, 17)
    a = random_pixels(33, 17, 5, alpha=False)
    s.draw([st.Layer(still_f(s, a), place=over(a))])
    first, second = bytes(s.read()), bytes(s.read())
    f1, f2 = bytes(s.read(True)), bytes(s.read(True))
    assert first == second and f1 == f2
    assert worst(px8(s), half(s) * 255) <= 1.01  # the 8-bit read is the float one rounded (dithered by a half step)
    assert first != bytes(len(first))  # the control: it isn't all zeros


def test_a_still_can_be_given_other_pixels_in_place_and_a_dropped_one_is_gone(stage_of):
    s = stage_of(4, 4)
    n = still_f(s, np.full((4, 4, 4), 0.25))
    s.draw([st.Layer(n, place=at(4, 4))])
    assert np.allclose(half(s)[..., 0], 0.25, atol=1e-3)
    assert still_f(s, np.full((4, 4, 4), 0.75), n) == n
    s.draw([st.Layer(n, place=at(4, 4))])
    assert np.allclose(half(s)[..., 0], 0.75, atol=1e-3)
    m = still_f(s, np.full((2, 2, 4), 0.5), n)  # other size, same number
    assert m == n
    s.draw([st.Layer(n, place=at(2, 2, 0, 0))], back=(0, 0, 0, 0))
    assert np.allclose(half(s)[:2, :2, 0], 0.5, atol=1e-3) and half(s)[2:, :, 0].max() == 0
    s.drop(n)
    with pytest.raises(rp.ReelportError):
        s.draw([st.Layer(n, place=at(4, 4))])
    with pytest.raises(rp.ReelportError):
        s.drop(n)
    with pytest.raises(rp.ReelportError):
        still_f(s, np.zeros((2, 2, 4)), n)


def test_a_picture_moved_by_whole_pixels_lands_there(stage_of):
    s = stage_of(20, 14)
    a = random_pixels(8, 6, 3, alpha=False)
    n = still_f(s, a)
    for dx, dy in ((0, 0), (3, 2), (12, 8), (-2, -1), (7, 5)):
        s.draw([st.Layer(n, place=at(8, 6, dx, dy))], back=(0, 0, 0, 1))
        want = np.zeros((14, 20, 4))
        want[..., 3] = 1
        for y in range(6):
            for x in range(8):
                if 0 <= x + dx < 20 and 0 <= y + dy < 14:
                    want[y + dy, x + dx] = a[y, x]
        assert worst(half(s), want) <= 2e-3, (dx, dy)
    # the control: the wrong direction is not it
    s.draw([st.Layer(n, place=at(8, 6, 3, 2))])
    assert worst(half(s)[:6, :8], a) > 0.05


@pytest.mark.parametrize("pixels", [
    (0.5, 0, 0, 0, 0.5, 0, 0, 0, 1),           # twice as large
    (1.0 / 1.5, 0, 0, 0, 1.0 / 1.5, 0, 0, 0, 1),  # one and a half
    (0.8, 0, 0, 0, 0.8, 0, 0, 0, 1),           # a little larger
    (1.25, 0, -3.0, 0, 1.25, -2.0, 0, 0, 1),   # a little smaller, moved
    (0.35, 0.2, -2.0, -0.2, 0.35, 5.0, 0, 0, 1),  # turned and larger
    (0.3, 0.3, -2.0, -0.3, 0.3, 8.0, 0, 0, 1),  # turned 45 degrees
    (0.4, 0.1, -3.0, 0.05, 0.4, -2.0, 0.004, 0.003, 1),  # with perspective
], ids=["x2", "x1.5", "x1.25", "smaller", "turned", "turn45", "perspective"])
def test_a_matrix_moves_scales_turns_and_tilts_the_picture(stage_of, pixels):
    """`pixels` takes a stage pixel to a pixel of the 16 x 12 picture (the place is that over the picture's size)."""
    s = stage_of(40, 32)
    a = random_pixels(16, 12, 11, alpha=False)
    m = tuple((np.diag([1 / 16, 1 / 12, 1]) @ np.array(pixels).reshape(3, 3)).ravel())
    n = still_f(s, a)
    s.draw([st.Layer(n, place=m)], back=(0, 0, 0, 1))
    want, inside, outside = placed(a, m, (40, 32))
    got = half(s)
    assert inside.sum() > 40 and outside.sum() > 40
    assert near(got[..., :3], want[..., :3], 4e-3, inside), worst(got[..., :3][inside], want[..., :3][inside])
    assert got[..., :3][outside].max() == 0 and np.all(got[..., 3] == 1)
    # the control: the picture as the matrix is read the other way about (its transpose) is another picture
    moved = np.array(m).reshape(3, 3)
    moved[0, 2] += 0.5 * m[0]  # half a stage pixel along
    other, _, _ = placed(a, tuple(moved.ravel()), (40, 32))
    assert not near(got[..., :3], other[..., :3], 4e-3, inside)


def test_a_picture_turned_a_quarter_is_the_array_rotated(stage_of):
    s = stage_of(6, 8)
    a = random_pixels(8, 6, 19, alpha=False)
    n = still_f(s, a)
    for k, m in ((1, turn_place(90, (8, 6))), (3, turn_place(270, (8, 6)))):
        s.draw([st.Layer(n, place=m)])
        assert worst(half(s)[..., :3], np.rot90(a, k)[..., :3]) <= 2e-3, k
    assert worst(np.rot90(a, 1), np.rot90(a, 3)) > 0.1  # the control
    s2 = stage_of(8, 6)
    n2 = still_f(s2, a)
    s2.draw([st.Layer(n2, place=turn_place(180, (8, 6)))])
    assert worst(half(s2)[..., :3], np.rot90(a, 2)[..., :3]) <= 2e-3


def test_a_picture_made_smaller_is_the_mean_of_the_pixels_it_covers(stage_of):
    s = stage_of(16, 16)
    a = random_pixels(32, 32, 7, alpha=False)
    n = still_f(s, a)
    s.draw([st.Layer(n, place=at(32, 32, 0, 0, 0.5, 0.5))])
    want = a.reshape(16, 2, 16, 2, 4).mean((1, 3))
    assert worst(half(s)[..., :3], want[..., :3]) <= 3e-3
    # a one-pixel chequerboard shrunk to a quarter is grey, not stripes (a single tap would be)
    cb = np.indices((64, 64)).sum(0) % 2
    chk = np.stack([cb, cb, cb, np.ones_like(cb)], -1).astype(np.float64)
    s2 = stage_of(16, 16)
    s2.draw([st.Layer(still_f(s2, chk), place=at(64, 64, 0, 0, 0.25, 0.25))])
    assert worst(half(s2)[..., :3], np.full((16, 16, 3), 0.5)) <= 0.07
    assert worst(chk[:16, :16, :3], np.full((16, 16, 3), 0.5)) > 0.4  # the control: the picture itself is far from grey


def test_a_picture_is_clamped_to_its_crop_and_the_crop_may_cut_it_anywhere(stage_of):
    s = stage_of(16, 16)
    a = random_pixels(16, 16, 23, alpha=False)
    n = still_f(s, a)
    s.draw([st.Layer(n, place=over(a), crop=(0.25, 0.5, 0.75, 1.0))])
    got = half(s)
    want = np.zeros((16, 16, 4))
    want[..., 3] = 1
    want[8:16, 4:12] = a[8:16, 4:12]
    assert worst(got, want) <= 2e-3
    assert worst(want, a) > 0.1


def test_the_edge_of_a_layer_covers_a_pixel_by_the_share_of_it_that_is_inside(stage_of):
    # a line drawn as a thin layer: x from 4.25 to 5.75 covers 3/4 of the pixels 4 and 5, and not 3, 6
    s = stage_of(16, 8)
    s.draw([colour_layer((1, 1, 1, 1), place=at(16, 8), crop=(4.25 / 16, 0, 5.75 / 16, 1))])
    row = half(s)[3, :, 0]
    x = np.arange(16)
    want = np.clip(np.minimum(5.75, x + 1) - np.maximum(4.25, x), 0, 1)  # the length of the line inside each pixel
    assert worst(row, want) <= 2e-3
    assert np.all(half(s)[..., 0] == half(s)[3:4, :, 0])  # the same in every row
    # a thick edge at a fraction: the line from y 2.5 to 6 has half a pixel on its first row
    s2 = stage_of(8, 8)
    s2.draw([colour_layer((1, 1, 1, 1), place=at(8, 8), crop=(0, 2.5 / 8, 1, 6.0 / 8))])
    col = half(s2)[:, 3, 0]
    assert worst(col, np.array([0, 0, 0.5, 1, 1, 1, 0, 0])) <= 2e-3
    assert worst(col, np.array([0, 0, 1, 1, 1, 1, 0, 0])) > 0.4  # the control: no edge shares


def test_a_line_that_is_turned_covers_as_much_as_it_is_long_and_thick(stage_of):
    s = stage_of(64, 64)
    thick, length = 2.0, 40.0
    c, sn = math.cos(math.radians(30)), math.sin(math.radians(30))
    # stage pixel -> the line's own (u, v) of a picture length x thick, its middle at (32, 32), turned 30 degrees
    m = np.array([[c / length, sn / length, 0.5 - (c * 32 + sn * 32) / length], [-sn / thick, c / thick, 0.5 - (-sn * 32 + c * 32) / thick], [0, 0, 1]])
    s.draw([colour_layer((1, 1, 1, 1), place=tuple(m.ravel()))])
    got = half(s)[..., 0]
    assert got.sum() == pytest.approx(thick * length, rel=0.03)
    assert got.max() <= 1.0 + 1e-3 and (got > 0).sum() > 40
    ys, xs = np.nonzero(got > 0.5)
    assert abs(np.polyfit(xs, ys, 1)[0] - math.tan(math.radians(30))) < 0.05  # it runs at 30 degrees
    assert abs(np.polyfit(xs, ys, 1)[0] - 1.0) > 0.3  # the control: not at 45


def test_softening_the_edges_ramps_over_that_many_pixels(stage_of):
    s = stage_of(40, 8)
    soft = 8.0
    s.draw([colour_layer((1, 1, 1, 1), place=at(40, 8), crop=(10 / 40, -1, 30 / 40, 2), soft=soft)])
    row = half(s)[4, :, 0]
    x = np.arange(40) + 0.5
    far = np.minimum(x - 10, 30 - x)  # pixels from the nearest edge
    assert np.all(row[far <= 0] == 0) and worst(row[far >= soft], np.ones((far >= soft).sum())) <= 2e-3
    ramp = far[(far > 0) & (far < soft)]
    got = row[(far > 0) & (far < soft)]
    assert np.all((got > 0) & (got < 1))
    order = np.argsort(ramp)
    assert np.all(np.diff(got[order]) >= -2e-3)  # it only rises with the distance
    # half way along it is half (the ramp is symmetric: the two pixels round the middle of it add to 1)
    assert abs(row[13] + row[14] - 1.0) < 0.03
    # the control: with no softness the same edge is one pixel
    s.draw([colour_layer((1, 1, 1, 1), place=at(40, 8), crop=(10 / 40, -1, 30 / 40, 2))])
    assert half(s)[4, 12, 0] == 1 and half(s)[4, 9, 0] == 0


# ---- drawing: opacity, blends, order, clearing ---------------------------------------------------------------------------

def test_a_plain_colour_layer_is_its_colour_multiplied_by_its_alpha_over_the_back(stage_of):
    s = stage_of(4, 4)
    s.draw([colour_layer((1.0, 0.5, 0.25, 0.5), place=at(4, 4))], back=(0, 0, 1, 1))
    # 0.5 of the colour over 0.5 of the back
    assert np.allclose(half(s)[1, 1], [0.5, 0.25, 0.125 + 0.5, 1.0], atol=2e-3)
    s.draw([colour_layer((1.0, 0.5, 0.25, 0.5), place=at(4, 4))], back=(0, 0, 0, 0))
    assert np.allclose(half(s)[1, 1], [0.5, 0.25, 0.125, 0.5], atol=2e-3)  # kept multiplied by its alpha


def test_opacity_weighs_a_layer_against_what_is_below_and_a_layer_of_none_draws_nothing(stage_of):
    s = stage_of(4, 4)
    bg = (0.2, 0.4, 0.8, 1.0)
    for o in (0.0, 0.25, 0.5, 1.0):
        s.draw([colour_layer((1, 0, 0, 1), place=at(4, 4), opacity=o)], back=bg)
        want = [o + (1 - o) * 0.2, (1 - o) * 0.4, (1 - o) * 0.8, 1.0]
        assert np.allclose(half(s)[2, 2], want, atol=2e-3), o
    s.draw([colour_layer((1, 0, 0, 1), place=at(4, 4), opacity=0.5)], back=bg)
    assert not np.allclose(half(s)[2, 2], [1, 0, 0, 1], atol=0.1)  # the control: it is not the layer alone


def test_layers_are_laid_first_at_the_bottom(stage_of):
    s = stage_of(4, 4)
    s.draw([colour_layer((1, 0, 0, 1), place=at(4, 4)), colour_layer((0, 1, 0, 1), place=at(4, 4), opacity=0.5)])
    assert np.allclose(half(s)[0, 0], [0.5, 0.5, 0, 1], atol=2e-3)
    s.draw([colour_layer((0, 1, 0, 1), place=at(4, 4), opacity=0.5), colour_layer((1, 0, 0, 1), place=at(4, 4))])
    assert np.allclose(half(s)[0, 0], [1, 0, 0, 1], atol=2e-3)  # the other way round the red hides it


def test_clearing_draws_the_back_and_none_keeps_what_was_there(stage_of):
    s = stage_of(5, 3)
    s.draw([], back=(0.2, 0.4, 0.6, 1.0))
    assert np.allclose(half(s), [0.2, 0.4, 0.6, 1.0], atol=2e-3)
    s.draw([], back=(0.2, 0.4, 0.6, 0.5))
    assert np.allclose(half(s), [0.1, 0.2, 0.3, 0.5], atol=2e-3)  # multiplied by the alpha
    s.draw([colour_layer((1, 1, 1, 1), place=at(5, 3), crop=(0, 0, 0.4, 1))], back=(0, 0, 0, 1))
    mid = half(s).copy()
    s.draw([], back=None)  # over what is there: nothing added
    assert np.array_equal(half(s), mid)
    s.draw([colour_layer((0, 0, 1, 1), place=at(5, 3), crop=(0.6, 0, 1, 1))], back=None)
    got = half(s)
    assert np.allclose(got[:, :2, :3], 1, atol=2e-3) and np.allclose(got[:, 3:, :3], [0, 0, 1], atol=2e-3)  # the white is still there
    assert np.allclose(got[:, 2], [0, 0, 0, 1], atol=2e-3)
    s.draw([], back=(0, 0, 0, 0))
    assert np.all(half(s) == 0) and np.all(np.frombuffer(s.read(), np.uint8) == 0)


def lum(c):
    return 0.3 * c[..., 0] + 0.59 * c[..., 1] + 0.11 * c[..., 2]


def clip_colour(c):
    ell = lum(c)[..., None]
    lo, hi = c.min(-1, keepdims=True), c.max(-1, keepdims=True)
    out = np.where(lo < 0, ell + (c - ell) * ell / np.where(ell - lo == 0, 1, ell - lo), c)
    return np.where(hi > 1, ell + (out - ell) * (1 - ell) / np.where(hi - ell == 0, 1, hi - ell), out)


def set_lum(c, ell):
    return clip_colour(c + (ell - lum(c))[..., None])


def set_sat(c, sat):
    lo, hi = c.min(-1, keepdims=True), c.max(-1, keepdims=True)
    return np.where(hi > lo, (c - lo) * sat[..., None] / np.where(hi > lo, hi - lo, 1), 0.0)


def sat_of(c):
    return c.max(-1) - c.min(-1)


def dodge(b, s):
    return np.where(b <= 0, 0.0, np.where(s >= 1, 1.0, np.minimum(1.0, b / np.where(s >= 1, 1.0, 1 - s))))


def burn(b, s):
    return np.where(b >= 1, 1.0, np.where(s <= 0, 0.0, 1 - np.minimum(1.0, (1 - b) / np.where(s <= 0, 1.0, s))))


def hard_light(b, s):
    return np.where(s <= 0.5, b * 2 * s, b + (2 * s - 1) - b * (2 * s - 1))


def soft_light(b, s):
    d = np.where(b <= 0.25, ((16 * b - 12) * b + 4) * b, np.sqrt(b))
    return np.where(s <= 0.5, b - (1 - 2 * s) * b * (1 - b), b + (2 * s - 1) * (d - b))


BLEND = {
    "normal": lambda b, s: s,
    "darken": np.minimum,
    "multiply": lambda b, s: b * s,
    "color-burn": burn,
    "linear-burn": lambda b, s: np.maximum(b + s - 1, 0),
    "darker-color": lambda b, s: np.where((lum(s) < lum(b))[..., None], s, b),
    "lighten": np.maximum,
    "screen": lambda b, s: b + s - b * s,
    "color-dodge": dodge,
    "linear-dodge": lambda b, s: np.minimum(b + s, 1),
    "lighter-color": lambda b, s: np.where((lum(s) > lum(b))[..., None], s, b),
    "overlay": lambda b, s: hard_light(s, b),
    "soft-light": soft_light,
    "hard-light": hard_light,
    "vivid-light": lambda b, s: np.where(s <= 0.5, burn(b, 2 * s), dodge(b, 2 * s - 1)),
    "linear-light": lambda b, s: np.clip(b + 2 * s - 1, 0, 1),
    "pin-light": lambda b, s: np.where(s <= 0.5, np.minimum(b, 2 * s), np.maximum(b, 2 * s - 1)),
    "hard-mix": lambda b, s: np.where(b + s >= 1, 1.0, 0.0),
    "difference": lambda b, s: np.abs(b - s),
    "exclusion": lambda b, s: b + s - 2 * b * s,
    "subtract": lambda b, s: np.maximum(b - s, 0),
    "divide": lambda b, s: np.where(s <= 0, np.where(b > 0, 1.0, 0.0), np.minimum(b / np.where(s <= 0, 1.0, s), 1.0)),
    "hue": lambda b, s: set_lum(set_sat(s, sat_of(b)), lum(b)),
    "saturation": lambda b, s: set_lum(set_sat(b, sat_of(s)), lum(b)),
    "color": lambda b, s: set_lum(s, lum(b)),
    "luminosity": lambda b, s: set_lum(b, lum(s)),
}


def composite(name: str, base: np.ndarray, src: np.ndarray, opacity: float) -> np.ndarray:
    """`src` laid over `base` (both multiplied by their alpha) by a blend mode, as the compositing model of the W3C says."""
    ab, a_src = base[..., 3:], src[..., 3:]
    cb = np.where(ab > 0, base[..., :3] / np.where(ab > 0, ab, 1), 0.0)
    cs = np.where(a_src > 0, src[..., :3] / np.where(a_src > 0, a_src, 1), 0.0)
    a = a_src * opacity
    mixed = BLEND[name](cb, cs)
    rgb = a * (1 - ab) * cs + a * ab * mixed + (1 - a) * base[..., :3]
    return np.concatenate([rgb, a + ab * (1 - a)], -1)


def unstable(name: str, base: np.ndarray, src: np.ndarray, opacity: float, step: float = 5e-4) -> np.ndarray:
    """The pixels where the formula moves by more than 3e-3 when the pictures move by a half float's rounding (`step`, in each
    colour on its own): a formula's cliffs (hard mix at b + s = 1), its steep parts (a burn by a small s) and the pictures
    near grey that a saturation is divided by. Over those the half floats the stage holds decide the answer."""
    here = composite(name, base, src, opacity)
    out = np.zeros(base.shape[:2], bool)
    r = np.random.default_rng(0)
    for _ in range(8):
        nb, ns = (np.clip(x + r.uniform(-step, step, x.shape) * [1, 1, 1, 0], 0, x[..., 3:]) for x in (base, src))
        out |= np.abs(composite(name, np.concatenate([nb[..., :3], base[..., 3:]], -1), np.concatenate([ns[..., :3], src[..., 3:]], -1), opacity) - here).max(-1) > 3e-3
    return out


def test_every_blend_has_its_formula():
    assert set(BLEND) == set(st.BLENDS) - {"dissolve"}  # this table has them all


@pytest.mark.parametrize("name", [b for b in st.BLENDS if b != "dissolve"])
def test_a_blend_mode_gives_its_formula_over_opaque_and_over_see_through_pictures(stage_of, name):
    s = stage_of(24, 20)
    for seed, alpha, opacity in ((1, False, 1.0), (2, True, 0.6), (3, True, 1.0)):
        base = random_pixels(24, 20, seed * 2, alpha)
        src = random_pixels(24, 20, seed * 2 + 1, alpha)
        # a base laid down on the stage is half floats: the formula starts from those
        stored = base.astype(np.float16).astype(np.float64)
        b, o = still_f(s, base), still_f(s, src)
        s.draw([st.Layer(b, place=over(base)), st.Layer(o, place=over(src), blend=name, opacity=opacity)], back=(0, 0, 0, 0))
        want = composite(name, stored, src, opacity)
        got = half(s)
        sure = ~unstable(name, stored, src, opacity)
        assert sure.mean() > 0.6, (name, seed, sure.mean())  # most of the picture is checked
        assert near(got, want, 4e-3, sure), (name, seed, worst(got[sure], want[sure]))
    # the control: the formula of another mode is another picture (the check can tell them apart)
    others = [n for n in BLEND if n != name]
    far = sum(not near(composite(n, stored, src, opacity), want, 4e-3, sure) for n in others)
    assert far >= len(others) - 6, far


def test_normal_is_not_multiply_and_a_blend_over_nothing_is_the_layer_itself(stage_of):
    s = stage_of(4, 4)
    for name in st.BLENDS:
        s.draw([colour_layer((0.3, 0.6, 0.9, 1), place=at(4, 4), blend=name)], back=(0, 0, 0, 0))
        got = half(s)[1, 1]
        if name == "dissolve":
            assert got[3] in (0.0, 1.0)
            continue
        assert np.allclose(got, [0.3, 0.6, 0.9, 1.0], atol=2e-3), name  # nothing below: the layer, whatever the blend
    s.draw([colour_layer((0.5, 0.5, 0.5, 1), place=at(4, 4)), colour_layer((0.5, 0.5, 0.5, 1), place=at(4, 4), blend="multiply")])
    assert np.allclose(half(s)[0, 0, :3], 0.25, atol=2e-3)


def test_dissolve_lights_that_share_of_the_pixels_and_each_pixel_is_all_or_nothing(stage_of):
    s = stage_of(64, 64)
    lit = {}
    for o in (0.0, 0.25, 0.5, 0.75, 1.0):
        s.draw([colour_layer((1, 1, 1, 1), place=at(64, 64), blend="dissolve", opacity=o)])
        v = half(s)[..., 0]
        assert set(np.unique(v)) <= {0.0, 1.0}, o
        lit[o] = v == 1.0
        assert abs(lit[o].mean() - o) <= 0.04, (o, lit[o].mean())
    for lo, hi in ((0.25, 0.5), (0.5, 0.75), (0.0, 0.25)):
        assert np.all(lit[hi] >= lit[lo])  # the pixels that are lit at less stay lit at more
    assert not np.array_equal(lit[0.5], np.roll(lit[0.5], 1, 1))  # an even spread, not stripes
    s.draw([colour_layer((1, 1, 1, 1), place=at(64, 64), opacity=0.5)])
    assert np.allclose(half(s)[..., 0], 0.5, atol=2e-3)  # the control: normal at the same opacity is grey


# ---- drawing: key, tables, masks, changes --------------------------------------------------------------------------------

def smoothstep(x):
    x = np.clip(x, 0, 1)
    return x * x * (3 - 2 * x)


def cbcr_709(c):
    y = 0.2126 * c[..., 0] + 0.7152 * c[..., 1] + 0.0722 * c[..., 2]
    return y, (c[..., 2] - y) / 1.8556, (c[..., 0] - y) / 1.5748


def test_a_green_screen_key_clears_what_is_near_its_colour_and_ramps_to_what_is_far(stage_of):
    s = stage_of(16, 16)
    r = np.random.default_rng(31)
    a = np.concatenate([r.random((16, 16, 3)), np.ones((16, 16, 1))], -1)
    a[:4, :4, :3] = (0.0, 1.0, 0.0)  # the screen itself
    a[4:8, :4, :3] = (0.2, 0.9, 0.2)  # near it
    a[12, :, :3] = np.linspace((0.0, 1.0, 0.0), (0.5, 0.5, 0.5), 16)  # from the screen's colour to a grey: every distance
    a = a.astype(np.float32).astype(np.float64)
    _, cb, cr = cbcr_709(np.array([0.0, 1.0, 0.0]))
    near_, far_ = 0.05, 0.3
    n = still_f(s, a)
    s.draw([st.Layer(n, place=over(a), key=(cb, cr, near_, far_))], back=(0, 0, 0, 0))
    _, pcb, pcr = cbcr_709(a)
    alpha = smoothstep((np.hypot(pcb - cb, pcr - cr) - near_) / (far_ - near_))
    got = half(s)
    want = np.concatenate([a[..., :3] * alpha[..., None], alpha[..., None]], -1)
    assert worst(got, want) <= 4e-3
    assert got[:4, :4].max() == 0  # the screen is gone
    assert 0.05 < alpha.mean() < 0.95 and len(np.unique(alpha.round(2))) > 10  # the control: a spread of kept and cleared
    # no key (key[3] of 0, as a Layer with none): everything is kept
    s.draw([st.Layer(n, place=over(a))], back=(0, 0, 0, 0))
    assert worst(half(s), a) <= 2e-3
    assert not near(half(s), got, 0.05)


def test_what_is_half_clear_loses_the_screens_share(stage_of):
    """Greys in front of a green screen, from all screen to all grey: mixed by hand, keyed, and laid over blue, each is the
    grey mixed with the blue in the same shares. Without the key's brightness the screen's share stays in."""
    s = stage_of(16, 16)
    screen, back = np.array([0.1, 0.6, 0.2]), np.array([0.1, 0.2, 0.9])
    grey = np.broadcast_to(np.linspace(0.2, 0.9, 16)[:, None, None], (16, 16, 3))
    y, cb, cr = cbcr_709(screen)
    size = np.hypot(cb, cr)
    share = np.linspace(0, 1, 16)[None, :, None]  # how much of the grey there is; the key's ramp makes this of it:
    alpha = smoothstep((share * size - 0.1 * size) / (0.8 * size))
    a = np.concatenate([grey * share + screen * (1 - share), np.ones((16, 16, 1))], -1).astype(np.float32)
    n = still_f(s, a)

    def drawn(light):
        s.draw([st.Layer(n, place=over(a), key=(cb, cr, 0.1 * size, 0.9 * size), key_light=light)], back=(*back, 1))
        return half(s)[..., :3]
    mixed = a[..., :3].astype(np.float64)
    front = np.clip((mixed - (1 - alpha) * screen) / np.maximum(alpha, 1e-3), 0, 1)
    assert worst(drawn(y)[..., :3], front * alpha + back * (1 - alpha)) <= 5e-3
    assert worst(drawn(0.0)[..., :3], mixed * alpha + back * (1 - alpha)) <= 5e-3  # as before
    truth = grey * share + back * (1 - share)
    ends = share[0, :, 0] > 0.3  # where the ramp and the share are near each other
    off = [np.abs(drawn(v) - truth)[:, ends].mean() for v in (0.0, y)]
    assert off[1] < 0.7 * off[0], off


def test_spill_takes_the_screens_light_off_what_stays(stage_of):
    s = stage_of(16, 16)
    r = np.random.default_rng(37)
    a = np.concatenate([r.random((16, 16, 3)), np.ones((16, 16, 1))], -1).astype(np.float32).astype(np.float64)
    _, kcb, kcr = cbcr_709(np.array([0.0, 1.0, 0.0]))
    n = still_f(s, a)
    way = np.array([kcb, kcr]) / np.hypot(kcb, kcr)
    wants = {}
    for spill in (0.0, 0.5, 1.0):
        s.draw([st.Layer(n, place=over(a), key=(kcb, kcr, 0.0, 1e-3), spill=spill)])  # nothing cleared but the screen's own colour
        y, cb, cr = cbcr_709(a)
        along = np.maximum(cb * way[0] + cr * way[1], 0) * spill
        cb2, cr2 = cb - way[0] * along, cr - way[1] * along
        red, blue = y + 1.5748 * cr2, y + 1.8556 * cb2
        want = np.stack([red, (y - 0.2126 * red - 0.0722 * blue) / 0.7152, blue], -1)
        keep = np.hypot(cb - kcb, cr - kcr) > 0.01
        got = half(s)[..., :3]
        assert near(got, want, 6e-3, keep), spill
        wants[spill] = want
    assert worst(wants[0.0], wants[1.0]) > 0.05  # the control: spill changes the picture


LUT_TOL = 8e-3
"""The graphics card weighs the two ends of a 3-D lookup in 8 bits (1/256 of the step between entries, 0.0039 over a whole 0 to 1
step): the least that a table of 2 entries a side gives back of the picture it should leave alone was 0.0057."""


def lut(side: int, f) -> np.ndarray:
    """A table whose entry at red i, green j, blue k is f(r, g, b); stored blue first, the fourth number free."""
    g = np.linspace(0, 1, side)
    b_, g_, r_ = np.meshgrid(g, g, g, indexing="ij")
    out = np.stack(f(r_, g_, b_) + (np.zeros_like(r_),), -1)
    return out.astype(np.float32)


@pytest.mark.parametrize("side", [2, 5, 17, 33, 129])
def test_a_table_that_changes_nothing_changes_nothing(stage_of, side):
    s = stage_of(24, 12)
    a = random_pixels(24, 12, side, alpha=True)
    n = still_f(s, a)
    t = s.table(lut(side, lambda r, g, b: (r, g, b)))
    s.draw([st.Layer(n, place=over(a), table=t)], back=(0, 0, 0, 0))
    assert worst(half(s), a) <= LUT_TOL, side


def test_a_table_maps_colours_as_its_entries_say_and_never_touches_the_alpha(stage_of):
    s = stage_of(24, 12)
    a = random_pixels(24, 12, 41, alpha=True)
    n = still_f(s, a)
    un = np.where(a[..., 3:] > 0, a[..., :3] / np.where(a[..., 3:] > 0, a[..., 3:], 1), 0.0)
    mix = np.array([[0.5, 0.3, 0.1], [0.1, 0.6, 0.2], [0.2, 0.05, 0.7]])
    cases = {
        "invert": (lambda r, g, b: (1 - r, 1 - g, 1 - b), lambda c: 1 - c),
        "swap": (lambda r, g, b: (g, b, r), lambda c: c[..., [1, 2, 0]]),
        "one channel": (lambda r, g, b: (r * 0.5, g, b), lambda c: c * [0.5, 1, 1]),
        "mix": (lambda r, g, b: tuple(mix[i, 0] * r + mix[i, 1] * g + mix[i, 2] * b for i in range(3)), lambda c: c @ mix.T),
        "square": (lambda r, g, b: (r * r, g * g, b * b), lambda c: c * c),
    }
    seen = []
    for name, (f, g) in cases.items():
        t = s.table(lut(33, f))
        s.draw([st.Layer(n, place=over(a), table=t)], back=(0, 0, 0, 0))
        got = half(s)
        want = np.concatenate([g(un) * a[..., 3:], a[..., 3:]], -1)
        assert worst(got, want) <= LUT_TOL, name
        seen.append(want)
    assert all(worst(x, y) > 0.05 for x, y in itertools.combinations(seen, 2))  # the control: the five are different pictures
    assert worst(seen[0], a) > 0.05


def test_a_table_works_on_a_plain_colour_and_in_place_and_a_dropped_or_missing_one_is_refused(stage_of):
    s = stage_of(4, 4)
    t = s.table(lut(5, lambda r, g, b: (b, r, g)))
    s.draw([colour_layer((0.25, 0.5, 1.0, 1), place=at(4, 4), table=t)])
    assert np.allclose(half(s)[0, 0], [1.0, 0.25, 0.5, 1], atol=3e-3)
    assert s.table(lut(5, lambda r, g, b: (r, g, b)), t) == t  # new entries in place
    s.draw([colour_layer((0.25, 0.5, 1.0, 1), place=at(4, 4), table=t)])
    assert np.allclose(half(s)[0, 0], [0.25, 0.5, 1.0, 1], atol=3e-3)
    s.drop(t)
    with pytest.raises(rp.ReelportError):
        s.draw([colour_layer((0.25, 0.5, 1.0, 1), place=at(4, 4), table=t)])
    with pytest.raises(rp.ReelportError):
        s.table(lut(5, lambda r, g, b: (r, g, b)), 99)
    for side in (1, 130):
        with pytest.raises((rp.ReelportError, TypeError)):
            s.table(np.zeros((side,) * 3 + (4,), np.float32))
    for bad in (np.zeros((4, 4, 4, 4), np.float64), np.zeros((4, 4, 3, 4), np.float32), np.zeros((4, 4, 4, 3), np.float32)):
        with pytest.raises(TypeError):
            s.table(bad)


def mask_pictures() -> dict[str, np.ndarray]:
    """Alpha pictures of 16 x 16: a rectangle, an ellipse, a feathered ellipse and a ramp (colours multiplied: only alpha matters)."""
    g = (np.arange(16) + 0.5) / 16 * 2 - 1
    x, y = np.meshgrid(g, g)
    rect = ((np.abs(x) < 0.5) & (np.abs(y) < 0.75)).astype(float)
    ell = (np.hypot(x / 0.8, y / 0.6) < 1).astype(float)
    feather = np.clip((1 - np.hypot(x, y)) / 0.5, 0, 1)
    ramp = np.tile((np.arange(16) + 0.5) / 16, (16, 1))
    return {"rectangle": rect, "ellipse": ell, "feathered": feather, "ramp": ramp}


@pytest.mark.parametrize("shape", ["rectangle", "ellipse", "feathered", "ramp"])
@pytest.mark.parametrize("turned", [False, True], ids=["shows", "inverted"])
def test_a_mask_shows_the_layer_where_its_alpha_says_and_inverted_where_it_does_not(stage_of, shape, turned):
    s = stage_of(16, 16)
    alpha = mask_pictures()[shape]
    m = still_f(s, np.stack([alpha * 0.5, alpha * 0.5, alpha * 0.5, alpha], -1))
    s.draw([colour_layer((1, 0.5, 0.25, 1), place=at(16, 16), mask=m, mask_place=at(16, 16), mask_turned=turned)], back=(0, 0, 0, 0))
    k = (1 - alpha) if turned else alpha
    want = np.stack([k, k * 0.5, k * 0.25, k], -1)
    assert worst(half(s), want) <= 3e-3
    assert 0.1 < k.mean() < 0.9 or shape == "ramp"  # the control: a mask that hides some and shows some
    assert worst(want, np.stack([1 - k, (1 - k) * 0.5, (1 - k) * 0.25, 1 - k], -1)) > 0.2  # and the inverse is another picture


def test_a_mask_may_be_moved_scaled_and_hides_what_lies_outside_it(stage_of):
    s = stage_of(32, 32)
    alpha = np.ones((8, 8))
    alpha[:, :4] = 0.0  # its left half is clear
    m = still_f(s, np.stack([alpha, alpha, alpha, alpha], -1))
    # the mask drawn 16 x 16 at (8, 8): clear where it is clear, and outside it nothing shows
    s.draw([colour_layer((1, 1, 1, 1), place=at(32, 32), mask=m, mask_place=at(8, 8, 8, 8, 2, 2))], back=(0, 0, 0, 0))
    got = half(s)[..., 0]
    want = np.zeros((32, 32))
    want[8:24, 16:24] = 1
    want[8:24, 15], want[8:24, 16] = 0.25, 0.75  # the mask's own edge between its clear and its shown halves is a ramp of two pixels
    assert worst(got, want) <= 3e-3
    s.draw([colour_layer((1, 1, 1, 1), place=at(32, 32), mask=m, mask_place=at(8, 8, 8, 8, 2, 2), mask_turned=True)], back=(0, 0, 0, 0))
    assert worst(half(s)[..., 0], 1 - want) <= 3e-3  # inverted: what lay outside shows
    with pytest.raises(rp.ReelportError):
        s.draw([colour_layer((1, 1, 1, 1), place=at(32, 32), mask=m + 50)])


def two_stills(s: st.Stage, w: int = 32, h: int = 32) -> tuple[int, int, np.ndarray, np.ndarray]:
    x = (np.arange(w) + 0.5) / w
    y = (np.arange(h) + 0.5) / h
    a = np.zeros((h, w, 4))
    a[..., 0] = x[None, :] * 0.9 + 0.05  # a ramp across, in red
    a[..., 1] = y[:, None] * 0.5
    a[..., 3] = 1
    b = np.zeros((h, w, 4))
    b[..., 2] = x[None, :] * 0.8 + 0.1
    b[..., 1] = 0.9 - y[:, None] * 0.5
    b[..., 3] = 1
    a, b = a.astype(np.float32).astype(np.float64), b.astype(np.float32).astype(np.float64)
    return still_f(s, a), still_f(s, b), a, b


def change_to(s, a, b, kind, far, soft=0.0, angle=0.0):
    s.draw([st.Layer(a, place=at(32, 32), second=b, change=kind, far=far, change_soft=soft, angle=angle)])
    return half(s)


@pytest.mark.parametrize("kind,angle", [(c, a) for c in st.CHANGES if c for a in (0.0, math.pi / 2, 2.3) if c not in ("push", "slide") or a != 2.3])
def test_every_change_is_the_first_picture_at_the_start_and_the_second_at_the_end(stage_of, kind, angle):
    s = stage_of(32, 32)
    a, b, ia, ib = two_stills(s)
    assert worst(change_to(s, a, b, kind, 0.0, 0.0, angle), ia) <= 3e-3
    assert worst(change_to(s, a, b, kind, 1.0, 0.0, angle), ib) <= 3e-3
    assert worst(change_to(s, a, b, kind, 1.0, 0.0, angle), ia) > 0.1  # the control: they are two pictures
    mid = change_to(s, a, b, kind, 0.5, 0.0, angle)
    assert worst(mid, ia) > 0.05 and worst(mid, ib) > 0.05  # half way it is neither


def test_a_dissolve_is_the_mean_of_the_pictures_and_a_dip_goes_through_black_or_white(stage_of):
    s = stage_of(32, 32)
    a, b, ia, ib = two_stills(s)
    for k in (0.1, 0.5, 0.9):
        assert worst(change_to(s, a, b, "dissolve", k), ia * (1 - k) + ib * k) <= 3e-3
    assert worst(change_to(s, a, b, "black", 0.25), ia * 0.5 * np.array([1, 1, 1, 0]) + [0, 0, 0, 1]) <= 3e-3  # half way down to black
    assert worst(change_to(s, a, b, "black", 0.5), np.array([0, 0, 0, 1.0])) <= 3e-3  # black at the middle
    assert worst(change_to(s, a, b, "black", 0.75), ib * 0.5 * np.array([1, 1, 1, 0]) + [0, 0, 0, 1]) <= 3e-3
    white = np.array([1, 1, 1, 1.0])
    assert worst(change_to(s, a, b, "white", 0.5), white) <= 3e-3
    assert worst(change_to(s, a, b, "white", 0.25), (ia + white) / 2) <= 3e-3
    assert worst(change_to(s, a, b, "white", 0.75), (ib + white) / 2) <= 3e-3


def region(img, rows, cols, ref, tol=3e-3):
    return worst(img[rows, cols], ref[rows, cols]) <= tol


def test_a_wipe_moves_across_the_picture_in_the_direction_of_its_angle(stage_of):
    s = stage_of(32, 32)
    a, b, ia, ib = two_stills(s)
    k = 0.5
    right = change_to(s, a, b, "wipe", k, 0.02, 0.0)  # the second shows first on the left, and the edge moves to the right
    assert region(right, slice(None), slice(0, 12), ib) and region(right, slice(None), slice(20, 32), ia)
    down = change_to(s, a, b, "wipe", k, 0.02, math.pi / 2)
    assert region(down, slice(0, 12), slice(None), ib) and region(down, slice(20, 32), slice(None), ia)
    left = change_to(s, a, b, "wipe", k, 0.02, math.pi)
    assert region(left, slice(None), slice(20, 32), ib) and region(left, slice(None), slice(0, 12), ia)
    for kk in (0.25, 0.75):  # how far it has come
        got = change_to(s, a, b, "wipe", kk, 0.02, 0.0)
        edge = 32 * kk
        assert region(got, slice(None), slice(0, int(edge) - 3), ib) and region(got, slice(None), slice(int(edge) + 3, 32), ia)
    soft = change_to(s, a, b, "wipe", 0.5, 0.5, 0.0)  # a soft edge: between the two and wider
    mixed = [x for x in range(32) if worst(soft[:, x], ia[:, x]) > 3e-3 and worst(soft[:, x], ib[:, x]) > 3e-3]
    hard = [x for x in range(32) if worst(right[:, x], ia[:, x]) > 3e-3 and worst(right[:, x], ib[:, x]) > 3e-3]
    assert len(mixed) > len(hard) + 6


def test_a_circle_opens_from_the_middle_a_clock_sweeps_from_the_top_and_doors_open_from_the_middle_line(stage_of):
    s = stage_of(32, 32)
    a, b, ia, ib = two_stills(s)
    c = change_to(s, a, b, "circle", 0.5, 0.02)
    assert region(c, slice(14, 18), slice(14, 18), ib) and region(c, slice(0, 3), slice(0, 3), ia) and region(c, slice(29, 32), slice(29, 32), ia)
    ys, xs = np.mgrid[0:32, 0:32]
    radius = np.hypot(xs + 0.5 - 16, ys + 0.5 - 16)
    is_b = np.abs(c - ib).max(-1) < 3e-3
    assert is_b[radius < 0.5 * 22.6 - 2].all() and not is_b[radius > 0.5 * 22.6 + 2].any()  # a half of the way to the corner
    clock = change_to(s, a, b, "clock", 0.25, 0.01)  # a quarter turn: the top right is second
    assert region(clock, slice(2, 14), slice(18, 30), ib) and region(clock, slice(18, 30), slice(18, 30), ia) and region(clock, slice(2, 14), slice(2, 14), ia)
    clock = change_to(s, a, b, "clock", 0.5, 0.01)
    assert region(clock, slice(2, 30), slice(18, 30), ib) and region(clock, slice(2, 30), slice(2, 14), ia)
    clock = change_to(s, a, b, "clock", 0.75, 0.01)
    assert region(clock, slice(18, 30), slice(2, 14), ib) and region(clock, slice(2, 14), slice(2, 14), ia)
    doors = change_to(s, a, b, "doors", 0.5, 0.02)
    assert region(doors, slice(None), slice(10, 22), ib) and region(doors, slice(None), slice(0, 6), ia) and region(doors, slice(None), slice(26, 32), ia)
    doors = change_to(s, a, b, "doors", 0.5, 0.02, math.pi / 2)
    assert region(doors, slice(10, 22), slice(None), ib) and region(doors, slice(0, 6), slice(None), ia)


def test_a_push_moves_both_pictures_and_a_slide_moves_the_second_over_the_first(stage_of):
    s = stage_of(32, 32)
    a, b, ia, ib = two_stills(s)
    push = change_to(s, a, b, "push", 0.5)
    assert worst(push[:, :16], ib[:, 16:]) <= 3e-3 and worst(push[:, 16:], ia[:, :16]) <= 3e-3
    slide = change_to(s, a, b, "slide", 0.5)
    assert worst(slide[:, :16], ib[:, 16:]) <= 3e-3 and worst(slide[:, 16:], ia[:, 16:]) <= 3e-3
    up = change_to(s, a, b, "push", 0.5, 0.0, -math.pi / 2)  # up: the first leaves at the top
    assert worst(up[:16], ia[16:]) <= 3e-3 and worst(up[16:], ib[:16]) <= 3e-3
    assert worst(push, slide) > 0.05  # the control: they differ
    quarter = change_to(s, a, b, "push", 0.25)
    assert worst(quarter[:, :8], ib[:, 24:]) <= 3e-3 and worst(quarter[:, 8:], ia[:, :24]) <= 3e-3


@pytest.mark.parametrize("kind", ["push", "slide"])
def test_a_push_or_slide_at_a_slanting_angle_starts_from_the_first_picture(stage_of, kind):
    s = stage_of(32, 32)
    a, b, ia, _ = two_stills(s)
    assert worst(change_to(s, a, b, kind, 0.0, 0.0, 2.3), ia) <= 3e-3  # repro: Layer(a, second=b, change="push", far=0.0, angle=2.3)


def test_a_change_needs_a_second_picture_of_the_same_size(stage_of):
    s = stage_of(8, 8)
    a = still_f(s, np.ones((8, 8, 4)))
    small = still_f(s, np.ones((4, 4, 4)))
    with pytest.raises(rp.ReelportError):
        s.draw([st.Layer(a, place=at(8, 8), second=small, change="dissolve", far=0.5)])
    with pytest.raises(rp.ReelportError):
        s.draw([st.Layer(a, place=at(8, 8), second=999, change="dissolve", far=0.5)])


# ---- drawing into canvases -----------------------------------------------------------------------------------------------

def scene(s: st.Stage, w: int, h: int, seed: int) -> list[st.Layer]:
    """Layers with every kind of change from the one below (normal, blends, opacity, a mask, a place)."""
    a = random_pixels(w, h, seed, alpha=True)
    b = random_pixels(w // 2, h // 2, seed + 1, alpha=False)
    m = still_f(s, np.stack([np.tile(np.linspace(0.2, 1, w), (h, 1))] * 4, -1))
    return [st.Layer(still_f(s, a), place=at(w, h)),
            st.Layer(still_f(s, b), place=at(w // 2, h // 2, 3, 2), blend="multiply", opacity=0.8),
            colour_layer((0.2, 0.7, 0.4, 0.6), place=at(w, h), crop=(0.3, 0.1, 0.9, 0.7), blend="screen"),
            colour_layer((1, 0.3, 0.1, 1), place=at(w, h), mask=m, mask_place=at(w, h), opacity=0.5, blend="difference")]


def test_layers_drawn_into_a_canvas_and_the_canvas_drawn_are_the_layers_drawn(stage_of):
    s = stage_of(24, 20)
    layers = scene(s, 24, 20, 51)
    s.draw(layers, back=(0, 0, 0, 0))
    direct = half(s)
    cv = s.canvas(24, 20)
    s.draw(layers, back=(0, 0, 0, 0), into=cv)
    s.draw([], back=(0, 0, 0, 0))
    assert half(s).max() == 0  # drawing into the canvas left the stage alone (and the clear cleared it)
    s.draw([st.Layer(cv, place=at(24, 20))], back=(0, 0, 0, 0))
    assert worst(half(s), direct) <= 3e-3
    assert direct.max() > 0.3 and direct[..., 3].min() < 1  # the control: a picture with something in it
    # a canvas is empty at first, and drawn again into it, over what was there (back None)
    cv2 = s.canvas(24, 20)
    s.draw([st.Layer(cv2, place=at(24, 20))], back=(0, 0, 0, 0))
    assert half(s).max() == 0
    s.draw(layers[:1], back=(0, 0, 0, 0), into=cv2)
    s.draw(layers[1:], back=None, into=cv2)
    s.draw([st.Layer(cv2, place=at(24, 20))], back=(0, 0, 0, 0))
    assert worst(half(s), direct) <= 3e-3


def test_a_canvas_in_a_canvas_and_a_canvas_of_another_size_drawn_larger(stage_of):
    s = stage_of(32, 24)
    layers = scene(s, 16, 12, 77)
    cv = s.canvas(16, 12)
    s.draw(layers, back=(0, 0, 0, 0), into=cv)
    outer = s.canvas(32, 24)
    s.draw([colour_layer((0.1, 0.2, 0.3, 1), place=at(32, 24)), st.Layer(cv, place=at(16, 12, 4, 6, 1, 1))], back=(0, 0, 0, 0), into=outer)
    s.draw([st.Layer(outer, place=at(32, 24))], back=(0, 0, 0, 0))
    got_nested = half(s)
    s.draw([colour_layer((0.1, 0.2, 0.3, 1), place=at(32, 24))] + [
        st.Layer(cv, place=at(16, 12, 4, 6))], back=(0, 0, 0, 0))
    assert worst(got_nested, half(s)) <= 3e-3
    s.draw([st.Layer(cv, place=at(16, 12, 0, 0, 2, 2))], back=(0, 0, 0, 0))
    got = half(s)
    s2 = stage_of(16, 12)
    s2_layers = scene(s2, 16, 12, 77)
    s2.draw(s2_layers, back=(0, 0, 0, 0))
    small = half(s2)
    want, inside, _ = placed(small, at(16, 12, 0, 0, 2, 2), (32, 24))
    assert near(got, want, 5e-3, inside)
    assert small.max() > 0.3


def test_the_stage_itself_can_be_a_layer_of_a_canvas(stage_of):
    s = stage_of(16, 12)
    a = random_pixels(16, 12, 61, alpha=False)
    s.draw([st.Layer(still_f(s, a), place=at(16, 12))])
    cv = s.canvas(8, 6)
    s.draw([st.Layer(st.ITSELF, place=at(16, 12, 0, 0, 0.5, 0.5))], back=(0, 0, 0, 0), into=cv)
    s.draw([], back=(0, 0, 0, 1))
    s.draw([st.Layer(cv, place=at(8, 6, 0, 0, 2, 2))])
    want, inside, _ = placed(a.reshape(6, 2, 8, 2, 4).mean((1, 3)), at(8, 6, 0, 0, 2, 2), (16, 12))
    assert near(half(s)[..., :3], want[..., :3], 5e-3, inside)
    # drawn on the stage itself, the stage cannot be a layer (a picture can't be drawn into itself)
    with pytest.raises(rp.ReelportError, match="itself"):
        s.draw([st.Layer(st.ITSELF)])
    with pytest.raises(rp.ReelportError, match="itself"):
        s.draw([st.Layer(cv)], into=cv)
    with pytest.raises(rp.ReelportError, match="itself"):
        s.draw([st.Layer(0, mask=cv)], into=cv)


def test_a_canvas_can_be_made_in_place_and_something_that_is_no_canvas_is_refused(stage_of):
    s = stage_of(8, 8)
    plain = s.still(np.zeros((8, 8, 4), np.uint8))
    with pytest.raises(rp.ReelportError):
        s.draw([], into=plain)  # a still that was put there can't be drawn into
    with pytest.raises(rp.ReelportError):
        s.draw([], into=12345)
    cv = s.canvas(4, 4)
    assert s.canvas(6, 2, cv) == cv  # the same number, new size
    s.draw([colour_layer((1, 0, 0, 1), place=at(6, 2))], into=cv, back=(0, 0, 0, 0))
    s.draw([st.Layer(cv, place=at(6, 2))], back=(0, 0, 0, 0))
    assert np.allclose(half(s)[:2, :6, 0], 1, atol=2e-3) and half(s)[2:].max() == 0
    with pytest.raises(rp.ReelportError):
        s.canvas(4, 4, 999)
    with pytest.raises(ValueError):
        s.canvas(0, 4)


# ---- clips as layers -----------------------------------------------------------------------------------------------------

def test_a_clip_is_drawn_with_a_place_an_opacity_a_blend_and_a_table_like_any_layer(ff, work, stage_of):
    s = stage_of(80, 64)
    c = s.clip(bars_clip(work, "h264"))
    bars_rgb = np.array(BARS, float)
    # placed 8 across and 4 down, with nothing round it
    s.draw([st.Layer(c, 0.0, place=at(64, 48, 8, 4))], back=(0, 0, 0, 1))
    got = px8(s)
    assert worst(cells(got[4:52, 8:72]), bars_rgb) <= TOL[8]
    assert got[:2, :, :3].max() == 0 and got[:, :4, :3].max() == 0 and got[54:, :, :3].max() == 0  # nothing outside it
    # half opaque over a blue back
    s.draw([st.Layer(c, 0.0, place=at(64, 48), opacity=0.5)], back=(0.0, 0.0, 1.0, 1.0))
    want = bars_rgb * 0.5 + np.array([0, 0, 255.0]) * 0.5
    assert worst(cells(px8(s)[:48, :64]), want) <= TOL[8]
    assert worst(cells(px8(s)[:48, :64]), bars_rgb) > 60  # the control: it is not the picture alone
    # multiplied by a colour
    s.draw([st.Layer(c, 0.0, place=at(64, 48)), colour_layer((1.0, 0.5, 0.0, 1), place=at(64, 48), blend="multiply")], back=(0, 0, 0, 1))
    assert worst(cells(px8(s)[:48, :64]), bars_rgb * [1.0, 0.5, 0.0]) <= TOL[8]
    # an inverting table
    t = s.table(lut(17, lambda r, g, b: (1 - r, 1 - g, 1 - b)))
    s.draw([st.Layer(c, 0.0, place=at(64, 48), table=t)])
    assert worst(cells(px8(s)[:48, :64]), 255 - bars_rgb) <= TOL[8]


def test_a_clip_can_be_keyed_like_a_still(ff, work, stage_of):
    s = stage_of(64, 48)
    c = s.clip(bars_clip(work, "h264"))
    _, cb, cr = cbcr_709(np.array([0.0, 1.0, 0.0]))
    s.draw([st.Layer(c, 0.0, place=at(64, 48), key=(cb, cr, 0.05, 0.2))], back=(0, 0, 0, 0))
    got = cells(px8(s))
    want = np.array(BARS, float)
    assert got[3].max() <= TOL[8]  # the bar of the key's own colour (0, 255, 0) is gone
    assert px8(s)[10, 28, 3] == 0 and px8(s)[10, 4, 3] == 255  # and clear, not black (the white bar beside the others is kept)
    for i in (0, 5, 6):  # white, red and blue are far from green
        assert worst(got[i], want[i]) <= TOL[8], i
    s.draw([st.Layer(c, 0.0, place=at(64, 48))], back=(0, 0, 0, 0))
    assert worst(cells(px8(s))[3], want[3]) <= TOL[8]  # the control: with no key the green bar is there


def test_the_same_clip_shows_one_time_in_a_picture_and_two_openings_show_two(ff, work, stage_of):
    path = number_clip(work, "h264", 48)
    s = stage_of(NW, NH)
    a = s.clip(path)
    with pytest.raises(rp.ReelportError, match="one time"):
        s.draw([st.Layer(a, 0.2, place=at(NW, NH)), st.Layer(a, 1.0, place=at(NW, NH))])
    s.draw([st.Layer(a, 0.2, place=at(NW, NH)), st.Layer(a, 0.2, place=at(NW, NH), opacity=0.5)])  # the same time twice is fine
    assert number(s, a, 0.2) == 5
    s2 = stage_of(NW * 2, NH)
    a2, b2 = s2.clip(path), s2.clip(path)
    assert a2 != b2
    s2.draw([st.Layer(a2, 0.2, place=at(NW, NH)), st.Layer(b2, 1.0, place=at(NW, NH, NW, 0))])
    got = px8(s2)
    left = sum(int(got[8, 8 * i + 4, 1] > 127) << i for i in range(8))
    right = sum(int(got[8, NW + 8 * i + 4, 1] > 127) << i for i in range(8))
    assert (left, right) == (5, 25)


# ---- the whole stage: size ------------------------------------------------------------------------------------------------

def test_resizing_makes_the_stage_another_size_and_reading_gives_the_new_one(stage_of):
    s = stage_of(8, 8)
    s.draw([colour_layer((1, 0, 0, 1), place=at(8, 8))])
    for w, h in ((16, 4), (3, 7), (8, 8), (1, 1)):
        s.resize(w, h)
        assert s.size == (w, h) and len(s.read()) == w * h * 4 and len(s.read(True)) == w * h * 8
        s.draw([colour_layer((0.0, 1, 0, 1), place=at(w, h))])
        assert np.allclose(half(s), [0, 1, 0, 1], atol=2e-3)
    for bad in ((0, 4), (4, 0), (16385, 4)):
        with pytest.raises(ValueError):
            s.resize(*bad)
    assert s.size == (1, 1)


def test_a_large_stage_reads_all_its_rows(stage_of):
    s = stage_of(1999, 301)
    s.draw([colour_layer((0.25, 0.5, 0.75, 1), place=at(1999, 301), crop=(0, 0, 1, 0.5))], back=(0, 0, 0, 1))
    a = px8(s)
    assert a.shape == (301, 1999, 4)
    assert np.abs(a[:150, :, :3] - [64, 128, 191]).max() <= 1 and a[151:, :, :3].max() == 0
    assert np.abs(a[150, :, :3] - [32, 64, 96]).max() <= 2  # the row cut in half


# ---- the window ----------------------------------------------------------------------------------------------------------

class _Bitmap(ctypes.Structure):
    _fields_ = [("size", wintypes.DWORD), ("width", ctypes.c_long), ("height", ctypes.c_long), ("planes", wintypes.WORD),
                ("bits", wintypes.WORD), ("compression", wintypes.DWORD), ("rest", wintypes.DWORD * 7)]


def window_pixels(width: int, height: int, draw) -> np.ndarray:
    """Opens a window (out of sight) whose client area is width x height, calls draw(hwnd), and captures what it shows: rows of
    red, green, blue (None if the window can't be captured here). Windows puts the picture there when it gets to it: a window
    still in its own white is captured again, for up to 5 s."""
    u, g = ctypes.WinDLL("user32"), ctypes.WinDLL("gdi32")
    u.CreateWindowExW.restype = wintypes.HWND
    u.CreateWindowExW.argtypes = [wintypes.DWORD, wintypes.LPCWSTR, wintypes.LPCWSTR, wintypes.DWORD] + [ctypes.c_int] * 4 + \
        [wintypes.HWND, wintypes.HMENU, wintypes.HINSTANCE, wintypes.LPVOID]
    u.GetDC.restype = g.CreateCompatibleDC.restype = wintypes.HDC
    g.CreateCompatibleDC.argtypes = [wintypes.HDC]
    g.SelectObject.argtypes = [wintypes.HDC, wintypes.HANDLE]
    g.CreateDIBSection.restype = wintypes.HANDLE
    g.CreateDIBSection.argtypes = [wintypes.HDC, ctypes.c_void_p, wintypes.UINT, ctypes.POINTER(ctypes.c_void_p), wintypes.HANDLE, wintypes.DWORD]
    u.PrintWindow.argtypes = [wintypes.HWND, wintypes.HDC, wintypes.UINT]
    frame = wintypes.RECT(0, 0, width, height)
    u.AdjustWindowRectEx(ctypes.byref(frame), 0xCF0000, False, 0)
    hwnd = u.CreateWindowExW(0, "Static", "stage", 0xCF0000 | 0x10000000, -20000, -20000, frame.right - frame.left, frame.bottom - frame.top, None, None, None, None)
    if not hwnd:
        return None
    try:
        draw(hwnd)
        dc = g.CreateCompatibleDC(u.GetDC(None))
        bmp = _Bitmap(ctypes.sizeof(_Bitmap), width, -height, 1, 32)
        bits = ctypes.c_void_p()
        g.SelectObject(dc, g.CreateDIBSection(dc, ctypes.byref(bmp), 0, ctypes.byref(bits), None, 0))
        end = time.monotonic() + 5
        while True:
            if not u.PrintWindow(hwnd, dc, 3):
                return None
            got = np.frombuffer((ctypes.c_ubyte * (width * height * 4)).from_address(bits.value), np.uint8).reshape(height, width, 4)[..., 2::-1].astype(int)
            if got.min() < 255 or time.monotonic() > end:
                return got
            time.sleep(0.05)
    finally:
        u.DestroyWindow(hwnd)


@pytest.mark.skipif(sys.platform != "win32", reason="a Windows window")
def test_the_picture_shown_in_a_window_is_as_large_as_fits_over_the_back_colour(stage_of):
    s = stage_of(40, 20)
    s.draw([colour_layer((1, 0, 0, 1), place=at(40, 20))])

    def show(hwnd):
        s.attach(hwnd)
        s.show(100, 60, (0.0, 0.0, 1.0, 1.0), 0)
        time.sleep(0.2)
        s.show(100, 60, (0.0, 0.0, 1.0, 1.0), 0)
    got = window_pixels(100, 60, show)
    if got is None or got.max() == 0:
        pytest.skip("a window can't be captured here")
    # 40 x 20 into 100 x 60: 100 x 50, with 5 rows of the back colour above and below
    assert got[30, 50].tolist() == [255, 0, 0] and got[10, 5].tolist() == [255, 0, 0] and got[54, 95].tolist() == [255, 0, 0]
    assert got[1, 50].tolist() == [0, 0, 255] and got[58, 50].tolist() == [0, 0, 255]  # the control: the bars are the back
    s.attach(0)
    with pytest.raises(rp.ReelportError):
        s.show(100, 60)  # in none: nowhere to show


def test_showing_with_no_window_is_refused_in_words(stage_of):
    s = stage_of(8, 8)
    with pytest.raises(rp.ReelportError) as e:
        s.show(8, 8)
    assert e.value.code == rp.Code.STATE and "window" in str(e.value)
    s.attach(0)  # in none: allowed


# ---- errors --------------------------------------------------------------------------------------------------------------

def test_what_cannot_be_done_is_said_in_an_exception_with_the_stage_still_working(ff, work, stage_of):
    s = stage_of(8, 8)
    n = s.still(np.zeros((8, 8, 4), np.uint8))
    path = number_clip(work, "h264", 12)
    bad_layers = [
        ([st.Layer(0, place=(float("nan"),) * 9)], rp.Code.ARG),
        ([st.Layer(0, opacity=1.5)], rp.Code.ARG),
        ([st.Layer(0, opacity=-0.1)], rp.Code.ARG),
        ([st.Layer(0, time=float("inf"))], rp.Code.ARG),
        ([st.Layer(0, crop=(0, 0, float("nan"), 1))], rp.Code.ARG),
        ([st.Layer(0, colour=(0, 0, float("inf"), 1))], rp.Code.ARG),
        ([st.Layer(0, soft=float("nan"))], rp.Code.ARG),
        ([st.Layer(7777)], None),
        ([st.Layer(n, table=9999)], None),
        ([st.Layer(n, mask=9999)], None),
    ]
    for layers, code in bad_layers:
        with pytest.raises(rp.ReelportError) as e:
            s.draw(layers)
        assert str(e.value) and (code is None or e.value.code == code), layers
        s.draw([st.Layer(n, place=at(8, 8))])  # and the stage goes on
    with pytest.raises(rp.ReelportError) as e:
        s.clip(work / "there is no such file.mp4")
    assert e.value.code in (rp.Code.IO, rp.Code.NOT_FOUND) and "no such file" in str(e.value)
    with pytest.raises(rp.ReelportError):
        s.clip(work)  # a folder
    c = s.clip(path)
    s.drop(c)
    for f in (lambda: s.draw([st.Layer(c)]), lambda: s.info(c), lambda: s.cue(c, 0.0), lambda: s.drop(c)):
        with pytest.raises(rp.ReelportError):
            f()
    with pytest.raises(rp.ReelportError):
        s.draw([st.Layer(0) for _ in range(5000)])  # more layers than a picture may have
    assert s.draw([st.Layer(0, colour=(1, 0, 0, 1))]) is None  # still working


def test_wrong_pictures_and_tables_are_refused_before_the_engine_sees_them(stage_of):
    s = stage_of(4, 4)
    for bad in (np.zeros((4, 4, 3), np.uint8), np.zeros((4, 4, 4), np.float64), np.zeros((4, 4), np.uint8), np.zeros((4, 4, 4), np.int16),
                np.zeros((4, 4, 4), np.uint8)[:, ::2]):
        with pytest.raises(TypeError):
            s.still(bad)
    with pytest.raises(rp.ReelportError) as e:
        s.still(np.zeros((4, 17000, 4), np.uint8))
    assert e.value.code == rp.Code.ARG
    with pytest.raises(rp.ReelportError):
        s.still(np.zeros((4, 4, 4), np.uint8), 4242)


def test_a_clip_that_is_not_a_video_or_is_damaged_is_refused_without_a_crash(ff, work, stage_of):
    s = stage_of(8, 8)
    good = number_clip(work, "h264", 48)
    raw = good.read_bytes()
    cases = {
        "empty": b"",
        "text": b"this is not a video\n" * 100,
        "random": os.urandom(5000),
        "cut-short": raw[:700],
        "header-only": raw[:40],
    }
    for name, data in cases.items():
        p = work / f"bad-{name}.mp4"
        p.write_bytes(data)
        with pytest.raises(rp.ReelportError) as e:
            s.clip(p)
        assert len(str(e.value)) > 10, name
    s.draw([colour_layer((1, 1, 1, 1), place=at(8, 8))])  # alive
    assert good.read_bytes() == raw  # the control: the good one was left alone, and still opens
    assert s.clip(good) > 0


def risky(script: str, args: list[str] = ()) -> subprocess.CompletedProcess:
    """Runs a script in another process, with the same reelport (a crash is its exit code)."""
    env = dict(os.environ, PYTHONPATH=str(Path(rp.__file__).resolve().parent.parent), REELPORT_DLL=str(rp.dll_path()))
    return subprocess.run([sys.executable, "-c", script, *args], env=env, capture_output=True, text=True, timeout=120, check=False)


def test_the_process_check_sees_a_crash_and_a_clean_run():
    assert risky("import os; os._exit(3)").returncode == 3  # the control: a crash is seen
    assert risky("raise SystemExit(5)").returncode == 5
    r = risky("print('fine')")
    assert r.returncode == 0 and r.stdout.strip() == "fine"


def test_a_clip_damaged_in_its_pictures_is_refused_or_drawn_never_a_crash(ff, work):
    good = number_clip(work, "h264", 48)
    raw = bytearray(good.read_bytes())
    first = raw.find(b"mdat") + 8
    last = raw.find(b"moov") if raw.find(b"moov") > first else len(raw)  # the pictures' own octets
    rnd = random.Random(8)
    paths = []
    for i in range(12):
        d = bytearray(raw)
        for _ in range(12 if i % 2 else 40):  # a few damaged octets, and many, in the later part of the pictures
            d[rnd.randrange(first + (last - first) // 3, last)] ^= 0xFF
        p = work / f"flip-{i}.mp4"
        p.write_bytes(bytes(d))
        paths.append(str(p))
    paths.append(str(good))  # the control: the undamaged file draws, in the same run
    script = (
        "import sys\n"
        "import numpy as np\n"
        "from reelport import stage as st, ReelportError\n"
        "s = st.Stage(64, 16)\n"
        "for p in sys.argv[1:]:\n"
        "    try:\n"
        "        c = s.clip(p)\n"
        "    except ReelportError as e:\n"
        "        print('refused', e.code); continue\n"
        "    for t in (0.0, 0.5, 1.0, 1.5, 0.2, 1.9, 0.0):\n"
        "        try:\n"
        "            s.draw([st.Layer(c, t, place=(1/64, 0, 0, 0, 1/16, 0, 0, 0, 1))]); s.read()\n"
        "        except ReelportError as e:\n"
        "            print('error', e.code); break\n"
        "    else:\n"
        "        print('drawn')\n"
        "s.draw([st.Layer(0, colour=(1, 0, 0, 1))])\n"
        "print('alive' if bytes(s.read())[2] > 200 else 'broken')\n")
    r = risky(script, paths)
    words = r.stdout.split()
    assert r.returncode == 0, (r.returncode, r.stdout, r.stderr[-400:])
    assert words[-1] == "alive" and words[-2] == "drawn"  # the stage still draws, and the good file did
    outcomes = [w for w in words if w in ("refused", "error", "drawn")]
    assert len(outcomes) == 13 and outcomes.count("drawn") == 1  # one outcome for each file, every damaged one an error


def test_misuse_in_another_process_is_an_exception_never_a_crash(ff, work):
    clip = number_clip(work, "h264", 12)
    tries = [
        ("dropped clip", "s.draw([st.Layer(c, 0.5)])", True),
        ("dropped clip cue", "s.cue(c, 0.5)", True),
        ("dropped clip info", "s.info(c)", True),
        ("dropped table", "s.draw([st.Layer(n, table=t)])", True),
        ("dropped still", "s.draw([st.Layer(n)])", True),
        ("dropped mask", "s.draw([st.Layer(0, mask=n)])", True),
        ("nan place", "s.draw([st.Layer(0, place=(float('nan'),) * 9)])", True),
        ("zero place", "s.draw([st.Layer(0, place=(0.0,) * 9)])", None),
        ("flat place", "s.draw([st.Layer(0, place=(1, 0, 0, 0, 1, 0, 0, 0, 0))])", None),
        ("canvas into itself", "s.draw([st.Layer(cv, second=cv, change='wipe', far=0.5)], into=cv)", True),
        ("inside out crop", "s.draw([st.Layer(0, crop=(1, 1, 0, 0))])", None),
        ("odd key", "s.draw([st.Layer(0, key=(0, 0, 0.5, 0.1), spill=5.0)])", None),
        ("far over 1", "s.draw([st.Layer(cv, far=7.0, change='black', second=cv2)])", None),
        ("huge stage", "s.resize(16385, 1)", True),
    ]
    script = (
        "import sys\n"
        "import numpy as np\n"
        "from reelport import stage as st, ReelportError\n"
        "def attempt(label, f):\n"
        "    try:\n"
        "        f()\n"
        "    except (ReelportError, ValueError, TypeError) as e:\n"
        "        print(label.replace(' ', '_') + ':said')\n"
        "    else:\n"
        "        print(label.replace(' ', '_') + ':allowed')\n"
        "s = st.Stage(16, 16)\n"
        "c = s.clip(sys.argv[1])\n"
        "n = s.still(np.zeros((16, 16, 4), np.uint8))\n"
        "t = s.table(np.zeros((2, 2, 2, 4), np.float32))\n"
        "cv, cv2 = s.canvas(16, 16), s.canvas(16, 16)\n"
        "s.drop(c); s.drop(t); s.drop(n)\n"
        + "".join(f"attempt({label!r}, lambda: {code})\n" for label, code, _ in tries)
        + "s.draw([st.Layer(0, colour=(0, 1, 0, 1))])\n"
        "print('alive' if bytes(s.read())[1] > 200 else 'broken')\n"
        "s.close()\n"
        "for label, f in (('draw', lambda: s.draw([])), ('read', lambda: s.read()), ('clip', lambda: s.clip(sys.argv[1])),\n"
        "                 ('still', lambda: s.still(np.zeros((2, 2, 4), np.uint8))), ('cue', lambda: s.cue(c, 0.0)),\n"
        "                 ('resize', lambda: s.resize(4, 4)), ('show', lambda: s.show(4, 4)), ('attach', lambda: s.attach(0)),\n"
        "                 ('table', lambda: s.table(np.zeros((2, 2, 2, 4), np.float32))), ('canvas', lambda: s.canvas(4, 4)),\n"
        "                 ('info', lambda: s.info(c)), ('drop', lambda: s.drop(c)), ('close again', lambda: s.close())):\n"
        "    attempt('closed ' + label, f)\n"
        "print('end')\n")
    r = risky(script, [str(clip)])
    assert r.returncode == 0 and r.stdout.split()[-1] == "end", (r.returncode, r.stdout, r.stderr[-400:])
    got = dict(line.split(":") for line in r.stdout.split() if ":" in line)
    for label, _, said in tries:
        if said:
            assert got[label.replace(" ", "_")] == "said", label  # an exception, in words
    assert "alive" in r.stdout.split()  # and the stage went on after all of them
    closed = {k: v for k, v in got.items() if k.startswith("closed_")}
    assert len(closed) == 13 and all(v == "said" for k, v in closed.items() if k != "closed_close_again"), closed
    assert closed["closed_close_again"] == "allowed"  # closing twice is harmless (the control: not everything says no)


# ---- no growth -----------------------------------------------------------------------------------------------------------

class _Counters(ctypes.Structure):
    _fields_ = [("cb", wintypes.DWORD), ("faults", wintypes.DWORD), ("peak_ws", ctypes.c_size_t), ("ws", ctypes.c_size_t),
                ("q1", ctypes.c_size_t), ("q2", ctypes.c_size_t), ("q3", ctypes.c_size_t), ("q4", ctypes.c_size_t),
                ("pagefile", ctypes.c_size_t), ("peak_pagefile", ctypes.c_size_t), ("private", ctypes.c_size_t)]


def process_use() -> tuple[int, float]:
    """This process's open handles and private memory in megabytes."""
    k, p = ctypes.windll.kernel32, ctypes.windll.psapi
    k.GetCurrentProcess.restype = wintypes.HANDLE
    k.GetProcessHandleCount.argtypes = [wintypes.HANDLE, ctypes.POINTER(wintypes.DWORD)]
    p.GetProcessMemoryInfo.argtypes = [wintypes.HANDLE, ctypes.POINTER(_Counters), wintypes.DWORD]
    c = _Counters()
    c.cb = ctypes.sizeof(c)
    p.GetProcessMemoryInfo(k.GetCurrentProcess(), ctypes.byref(c), c.cb)
    n = wintypes.DWORD()
    k.GetProcessHandleCount(k.GetCurrentProcess(), ctypes.byref(n))
    return n.value, c.private / 2**20


def one_life(w: int = 256, h: int = 256, keep: list | None = None) -> None:
    s = st.Stage(w, h)
    a = np.zeros((h, w, 4), np.uint8)
    n = s.still(a)
    s.canvas(w, h)
    s.table(lut(5, lambda r, g, b: (r, g, b)))
    s.draw([st.Layer(n, place=at(w, h)), colour_layer((1, 0, 0, 1), place=at(w, h), blend="multiply")])
    s.read()
    s.read(True)
    if keep is None:
        s.close()
    else:
        keep.append(s)


@pytest.mark.skipif(sys.platform != "win32", reason="counts Windows handles")
def test_ten_stages_opened_and_closed_leave_no_growth(ff, work):
    clip = number_clip(work, "h264", 12)
    for _ in range(3):  # the card's own caches fill first
        one_life()
    gc.collect()
    h0, m0 = process_use()
    for _ in range(10):
        one_life()
        s = st.Stage(NW, NH)
        s.draw([st.Layer(s.clip(clip), 0.1, place=at(NW, NH))])
        s.close()
    gc.collect()
    h1, m1 = process_use()
    assert h1 - h0 <= 8, (h0, h1)
    assert m1 - m0 <= 24, (m0, m1)
    # the control: ten stages kept open do grow it, so that the check above can see growth
    keep: list[st.Stage] = []
    for _ in range(10):
        one_life(keep=keep)
    h2, m2 = process_use()
    assert h2 - h1 > 100 or m2 - m1 > 60, (h1, h2, m1, m2)
    for s in keep:
        s.close()
