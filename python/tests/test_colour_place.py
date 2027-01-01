"""Where the colours of a film land. They are stored at half the size, in line with the left one of their two pixels or
between the two, as the standard or the file says; read the other way every coloured edge moves by half a pixel."""
import shutil
import subprocess
import time

import numpy as np
import pytest

import reelport as rp
from reelport import stage as st

W, H = 1280, 720
FF = shutil.which("ffmpeg")
Y, X = np.mgrid[0:H, 0:W].astype(float)
SHIFTS = np.arange(-1.0, 1.01, 0.1)


def blue(aside=0.0):
    """Slanted coloured edges of one brightness: their Cb, 0 to 1, the picture moved by so many pixels."""
    return 0.5 + 0.22 * np.tanh(np.sin((X + aside + 0.61 * Y) / 17) * 6)


def halved(across, down):
    """Half size: in line with the left pixel (or between the two), and with the upper row (or between the two)."""
    p = np.pad(blue(), ((1, 1), (1, 1)), "edge")
    p = (p[:, :-2] + 2 * p[:, 1:-1] + p[:, 2:]) / 4 if across == "left" else (p[:, 1:-1] + p[:, 2:]) / 2
    p = (p[:-2] + 2 * p[1:-1] + p[2:]) / 4 if down == "top" else (p[1:-1] + p[2:]) / 2
    return p[::2, ::2]


FILMS = {
    "h264, says nothing": ("left", "", ".mp4", ["-c:v", "libx264", "-crf", "3"]),
    "h264, says between": ("centre", "", ".mp4", ["-c:v", "libx264", "-crf", "3", "-x264-params", "chromaloc=1"]),
    "h264, says upper left": ("left", "top", ".mp4", ["-c:v", "libx264", "-crf", "3", "-x264-params", "chromaloc=2"]),
    "hevc, says nothing": ("left", "", ".mp4", ["-c:v", "libx265", "-crf", "3", "-x265-params", "log-level=error:pools=2", "-tag:v", "hvc1"]),
    "hevc, says upper left": ("left", "top", ".mp4", ["-c:v", "libx265", "-crf", "3", "-x265-params", "log-level=error:pools=2:chromaloc=2", "-tag:v", "hvc1"]),
    "vp9": ("left", "", ".webm", ["-c:v", "libvpx-vp9", "-crf", "4", "-b:v", "0", "-cpu-used", "5"]),
    "mpeg2": ("left", "", ".mpg", ["-c:v", "mpeg2video", "-q:v", "1", "-qmin", "1"]),
    "mpeg1": ("centre", "", ".mpg", ["-c:v", "mpeg1video", "-q:v", "1", "-qmin", "1"]),
    "jpeg": ("centre", "", ".mov", ["-c:v", "mjpeg", "-q:v", "1", "-qmin", "1", "-strict", "unofficial"]),
}


@pytest.fixture(scope="module")
def film(tmp_path_factory):
    if not FF:
        pytest.skip("needs ffmpeg")
    try:
        st.Stage(8, 8).close()
    except (rp.ReelportError, OSError) as e:
        pytest.skip(f"no graphics card: {e}")
    rp.set_ffmpeg(FF)
    folder = tmp_path_factory.mktemp("place")

    def make(name):
        across, down, suffix, codec = FILMS[name]
        f = folder / (name.replace(" ", "-").replace(",", "") + suffix)
        if not f.exists():
            c = np.round(128 + 224 * (halved(across, down) - 0.5)).astype(np.uint8).tobytes()
            raw = (np.full((H, W), 125, np.uint8).tobytes() + c + bytes([128]) * (W * H // 4)) * 6
            subprocess.run([FF, "-y", "-v", "error", "-threads", "2", "-f", "rawvideo", "-pix_fmt", "yuv420p", "-s", f"{W}x{H}", "-r", "25", "-i", "-",
                            "-vf", "setparams=colorspace=bt709:color_primaries=bt709:color_trc=bt709:range=tv", *codec, "-colorspace", "bt709",
                            "-bf", "0", str(f)], input=raw, check=True, timeout=120)
        return f
    yield make
    rp.set_ffmpeg(None)


def lands(rgb):
    """How far the colours of a picture (0 to 1, red first) have moved across (half a row down counts as 0.3)."""
    y = rgb @ [0.2126, 0.7152, 0.0722]
    cb = ((rgb[..., 2] - y) / 1.8556 + 0.5)[20:-20, 20:-20]
    assert cb.std() > 0.1  # there is something to see
    off = [np.mean((cb - blue(a)[20:-20, 20:-20]) ** 2) for a in SHIFTS]
    return -SHIFTS[int(np.argmin(off))]


@pytest.mark.parametrize("name", FILMS)
def test_the_stage_puts_colours_in_their_place(film, name):
    with st.Stage(W, H) as s:
        s.draw([st.Layer(s.clip(film(name)), 0.04, (1 / W, 0, 0, 0, 1 / H, 0, 0, 0, 1))])
        a = np.frombuffer(s.read(True), np.float16).reshape(H, W, 4)[..., :3].astype(float)
    assert abs(lands(a)) < 0.15


@pytest.mark.parametrize("name", FILMS)
def test_the_player_puts_colours_in_their_place(film, name):
    with rp.Player(film(name), host_frames=True, paused=True, muted=True) as p:
        end = time.monotonic() + 10
        while (got := p.take_frame()) is None and time.monotonic() < end:
            time.sleep(0.02)
        w, h, saved = p.snapshot()
    info, px = got
    assert (info.width, info.height) == (w, h) == (W, H)
    shown, saved = (np.frombuffer(b, np.uint8).reshape(H, W, 4)[..., 2::-1].astype(float) for b in (px, saved))
    assert abs(lands(shown / 255)) < 0.15 and abs(lands(saved / 255)) < 0.15
    assert np.abs(shown - saved).max() <= 2  # a saved picture is what the screen shows


def test_the_check_sees_half_a_pixel(film):
    """The control: a film that says the wrong place lands half a pixel off."""
    FILMS["wrong"] = ("left", "", ".mp4", FILMS["h264, says between"][3])
    try:
        with st.Stage(W, H) as s:
            s.draw([st.Layer(s.clip(film("wrong")), 0.04, (1 / W, 0, 0, 0, 1 / H, 0, 0, 0, 1))])
            a = np.frombuffer(s.read(True), np.float16).reshape(H, W, 4)[..., :3].astype(float)
    finally:
        del FILMS["wrong"]
    assert 0.35 < abs(lands(a)) < 0.65
