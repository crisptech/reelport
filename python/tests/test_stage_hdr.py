"""HDR video shown on an ordinary screen, and noise taken out, by the stage (stage.py) and the player.

HDR: patches of known light (nits) are written as PQ and HLG by this file's own numpy, encoded, and what comes back is
compared with this file's own reading of ITU-R BT.2390, BT.2087 and BT.2408. Noise: a picture whose clean version is known.
"""
from __future__ import annotations

import os
import shutil
import subprocess
import time

import pytest

import reelport as rp
from reelport import stage as st

np = pytest.importorskip("numpy")
FF = os.environ.get("REELPORT_FFMPEG") or shutil.which("ffmpeg") or ""
W, H = 1280, 360
TO_709 = np.array([[1.660491, -0.587641, -0.07285], [-0.12455, 1.1329, -0.008349], [-0.018151, -0.100579, 1.11873]])
GREYS = (0.5, 2, 10, 50, 100, 203, 400, 900)
SEEN = ((.5, .1, .1), (.1, .5, .1), (.1, .1, .5), (.6, .4, .3), (.9, .8, .1), (.3, .5, .8), (.02, .05, .03), (.9, .9, .8))
NITS = np.array([[n] * 3 for n in GREYS] + [list(np.linalg.inv(TO_709) @ (np.array(c) * 203)) for c in SEEN])


def pq(nits):
    p = (np.asarray(nits) / 1e4) ** 0.1593017578125
    return ((0.8359375 + 18.8515625 * p) / (1 + 18.6875 * p)) ** 78.84375


def pq_light(v):
    p = np.asarray(v) ** (1 / 78.84375)
    return 1e4 * (np.maximum(p - 0.8359375, 0) / (18.8515625 - 18.6875 * p)) ** (1 / 0.1593017578125)


def hlg(nits):
    light = np.maximum(nits / 1000, 1e-9)
    scene = np.clip(light * (light @ [0.2627, 0.678, 0.0593])[:, None] ** (-1 / 6), 0, 1)
    return np.where(scene <= 1 / 12, np.sqrt(3 * scene), 0.17883277 * np.log(np.maximum(12 * scene - 0.28466892, 1e-9)) + 0.55991073)


def wanted():
    """What an ordinary screen should show of NITS, 0 to 255: the largest colour bent as BT.2390 says, 1000 to 203 nits."""
    most, top = NITS.max(1), pq(1000)
    e, white = np.minimum(pq(most) / top, 1), pq(203) / top
    knee = 1.5 * white - 0.5
    t = np.clip((e - knee) / (1 - knee), 0, 1)
    bent = np.where(e < knee, e, (2 * t**3 - 3 * t**2 + 1) * knee + (t**3 - 2 * t**2 + t) * (1 - knee) + (3 * t**2 - 2 * t**3) * white)
    return np.clip((NITS * (pq_light(bent * top) / most)[:, None] / 203) @ TO_709.T, 0, 1) ** (1 / 2.4) * 255


def middles(a):
    return np.array([a[90 + 180 * j, 80 + 160 * i] for j in range(2) for i in range(8)], float)


def ffmpeg(frames, fmt, size, rate, vf, *enc):
    subprocess.run([FF, "-y", "-v", "error", "-threads", "2", "-f", "rawvideo", "-pix_fmt", fmt, "-s", size, "-r", rate, "-i", "-", "-vf", vf, *enc],
                   input=frames, check=True, timeout=120)


CODECS = {"hevc.mp4": ("-c:v", "libx265", "-crf", "8", "-x265-params", "log-level=error:pools=2", "-tag:v", "hvc1"),
          "vp9.mp4": ("-c:v", "libvpx-vp9", "-profile:v", "2", "-crf", "10", "-b:v", "0"),
          "vp9.webm": ("-c:v", "libvpx-vp9", "-profile:v", "2", "-crf", "10", "-b:v", "0"),
          "av1.mkv": ("-c:v", "libsvtav1", "-crf", "12"),
          "prores.mov": ("-c:v", "prores_ks", "-profile:v", "3")}


@pytest.fixture(scope="module")
def work(tmp_path_factory):
    if not FF:
        pytest.skip("needs ffmpeg")
    try:
        st.Stage(8, 8).close()
    except (rp.ReelportError, OSError) as e:
        pytest.skip(f"no graphics card: {e}")
    rp.set_ffmpeg(FF)
    yield tmp_path_factory.mktemp("hdr")
    rp.set_ffmpeg("")


def clip(work, kind, codec, says=True):
    out = work / f"{kind}-{says}-{codec}"
    if not out.exists():
        v = {"pq": pq, "hlg": hlg}[kind](NITS)
        a = np.repeat(np.repeat(v.reshape(2, 8, 3), 180, 0), 160, 1)
        raw = (np.broadcast_to(a, (5, *a.shape)) * 65535 + 0.5).astype("<u2").tobytes()
        trc = {"pq": "smpte2084", "hlg": "arib-std-b67"}[kind] if says else "bt709"
        ffmpeg(raw, "rgb48le", f"{W}x{H}", "25", "scale=out_color_matrix=bt2020nc:out_range=tv,format=yuv420p10le,"
               f"setparams=color_primaries=bt2020:color_trc={trc}:colorspace=bt2020nc:range=tv", *CODECS[codec], str(out))
    return out


def drawn(path, t=0.05):
    with st.Stage(W, H) as s:
        s.draw([st.Layer(s.clip(path), t, (1 / W, 0, 0, 0, 1 / H, 0, 0, 0, 1))])
        return np.frombuffer(s.read(), np.uint8).reshape(H, W, 4)[..., 2::-1]


@pytest.mark.parametrize("codec", CODECS)
@pytest.mark.parametrize("kind", ["pq", "hlg"])
def test_hdr_is_shown_as_the_standards_say(work, kind, codec):
    off = np.abs(middles(drawn(clip(work, kind, codec))) - wanted())
    assert off.max() <= 3 and off.mean() < 1.2, off.round(1)


def test_ordinary_video_in_the_same_numbers_is_left_alone(work):
    """The control: the same file saying BT.709 is shown as its numbers are, far from what HDR's light would give."""
    got = middles(drawn(clip(work, "pq", "hevc.mp4", says=False)))
    assert np.abs(got[:8] - pq(NITS)[:8] * 255).max() <= 2
    assert np.abs(got - wanted()).mean() > 25


@pytest.mark.parametrize("kind", ["pq", "hlg"])
def test_the_players_saved_picture_has_the_same_colours(work, kind):
    """The player's renderer and stage share a shader; a saved picture is made on the processor."""
    p = rp.Player(clip(work, kind, "hevc.mp4"), hidden=True, paused=True, muted=True)
    try:
        end = time.monotonic() + 10
        while True:
            try:
                w, h, px = p.snapshot()
                break
            except rp.ReelportError:
                assert time.monotonic() < end
                time.sleep(0.05)
    finally:
        p.close()
    assert (w, h) == (W, H)
    got = middles(np.frombuffer(px, np.uint8).reshape(h, w, 4)[..., 2::-1])
    assert np.abs(got - wanted()).max() <= 3


# ---- noise ---------------------------------------------------------------------------------------------------------------

def scene():
    y, x = np.mgrid[0:360, 0:640].astype(float)
    a = np.stack([0.45 + 0.25 * np.sin(x / 37 * k + y / 53) for k in (1, 1.2, 0.8)], -1)
    for k, (cx, cy) in enumerate(((120, 90), (330, 200), (520, 130))):
        a[np.hypot(x - cx, y - cy) < 50] = [(0.8, 0.3, 0.25), (0.2, 0.6, 0.7), (0.75, 0.75, 0.7)][k]
    a[250:300, 60:580] = (0.25 + 0.5 * ((x[250:300, 60:580] // 4 + y[250:300, 60:580] // 4) % 2))[..., None]
    return a


def psnr(a, b):
    return -10 * np.log10(np.mean((a[8:-8, 8:-8] - b[8:-8, 8:-8]) ** 2))


@pytest.mark.parametrize("way", ["video", "still"])
@pytest.mark.parametrize("much", [0.02, 0.05])
def test_noise_goes_and_detail_stays(work, way, much):
    clean = scene()
    noisy = np.clip(clean + np.random.default_rng(3).normal(0, much, clean.shape), 0, 1)
    place = (1 / 640, 0, 0, 0, 1 / 360, 0, 0, 0, 1)
    with st.Stage(640, 360) as s:
        if way == "video":
            f = work / f"noise{much}.mkv"
            ffmpeg((np.stack([noisy] * 3) * 65535).astype("<u2").tobytes(), "rgb48le", "640x360", "25", "scale=out_color_matrix=bt709:out_h_chr_pos=0:flags=bicubic+full_chroma_inp,format=yuv420p10le",
                   "-colorspace", "bt709", "-c:v", "libx265", "-x265-params", "lossless=1:log-level=error:pools=2", str(f))
            n = s.clip(f)
        else:
            n = s.still(np.concatenate([noisy, np.ones((360, 640, 1))], -1).astype(np.float32))

        def shown(clean_by):
            s.draw([st.Layer(n, 0.0, place, clean=clean_by)])
            return np.frombuffer(s.read(True), np.float16).reshape(360, 640, 4).astype(float)
        before, after, over = shown(0.0), shown(much), shown(much * 3)
    assert psnr(after[..., :3], clean) > psnr(before[..., :3], clean) + 4
    assert psnr(over[..., :3], clean) < psnr(after[..., :3], clean)  # three times as much takes detail with it
    assert np.abs(after[..., 3] - 1).max() < 1e-3
    board = np.s_[255:295, 70:570, 1]
    assert after[board].std() > 0.9 * clean[board].std() * (0.9 if way == "video" else 1.0)  # a fine pattern isn't taken for noise


def test_the_strength_of_cleaning_is_a_plain_number(work):
    with st.Stage(16, 16) as s:
        n = s.still(np.ones((16, 16, 4), np.float32))
        with pytest.raises(rp.ReelportError):
            s.draw([st.Layer(n, clean=float("nan"))])


@pytest.mark.parametrize("codec", ["hevc.mp4", "vp9.webm", "prores.mov"])
@pytest.mark.parametrize("kind", ["pq", "hlg"])
def test_the_player_draws_hdr_the_same(work, kind, codec):
    with rp.Player(clip(work, kind, codec), host_frames=True, paused=True, muted=True) as p:
        end = time.monotonic() + 10
        while (got := p.take_frame()) is None and time.monotonic() < end:
            time.sleep(0.02)
    info, px = got
    off = np.abs(middles(np.frombuffer(px, np.uint8).reshape(info.height, info.width, 4)[..., 2::-1]) - wanted())
    assert off.max() <= 3 and off.mean() < 1.2, off.round(1)


# ---- an HDR stage --------------------------------------------------------------------------------------------------------

def held(path=None, layers=None, hdr=True, floats=True):
    with st.Stage(W, H, hdr=hdr) as s:
        whole = (1 / W, 0, 0, 0, 1 / H, 0, 0, 0, 1)
        s.draw(layers(s, whole) if layers else [st.Layer(s.clip(path), 0.05, whole)])
        a = s.read(floats)
    return np.frombuffer(a, np.float16).reshape(H, W, 4)[..., :3].astype(float) if floats else np.frombuffer(a, np.uint8).reshape(H, W, 4)[..., 2::-1]


@pytest.mark.parametrize("kind", ["pq", "hlg"])
def test_an_hdr_stage_keeps_the_light(work, kind):
    got = middles(held(clip(work, kind, "hevc.mp4")))
    assert np.abs(got - hlg(NITS)).max() < 0.012
    # and on an ordinary screen it looks as the film does on an ordinary stage
    assert np.abs(middles(held(clip(work, kind, "hevc.mp4"), floats=False)) - wanted()).max() <= 4


def paper(rgb):
    """HLG's numbers for an ordinary picture's colour, its white at 203 nits."""
    return hlg(np.array([np.linalg.inv(TO_709) @ (203 * np.array(rgb, float) ** 2.4)]))[0]


@pytest.mark.parametrize("rgb", [(1, 1, 1), (0.5, 0.5, 0.5), (0.8, 0.3, 0.1), (0.1, 0.2, 0.9), (0, 0, 0)])
def test_ordinary_colours_stand_on_paper_white(work, rgb):
    def plain(s, p):
        return [st.Layer(colour=(*rgb, 1.0), place=p)]

    def still(s, p):
        return [st.Layer(s.still(np.full((H, W, 4), (*rgb, 1.0), np.float32)), place=p)]

    def nested(s, p):
        c = s.canvas(W, H)
        s.draw(still(s, p), (0, 0, 0, 0), c)
        return [st.Layer(c, place=p)]  # not raised a second time
    for how in (plain, still, nested):
        assert np.abs(held(layers=how)[H // 2, W // 2] - paper(rgb)).max() < 0.004, how.__name__
    assert abs(paper((1, 1, 1))[0] - 0.75) < 0.002  # BT.2408


def test_a_grade_on_an_hdr_stage_does_what_it_does_on_an_ordinary_one(work):
    """Half the light below paper white; the lights above it are still above it."""
    g = np.linspace(0, 1, 33)
    b, gr, r = np.meshgrid(g, g, g, indexing="ij")
    half = np.stack([r, gr, b, np.ones_like(r)], -1) * (0.5 ** (1 / 2.4), 0.5 ** (1 / 2.4), 0.5 ** (1 / 2.4), 1)

    def graded(s, p):
        return [st.Layer(s.clip(clip(work, "pq", "hevc.mp4")), 0.05, p, table=s.table(half.astype(np.float32)))]
    got = middles(held(layers=graded))
    assert np.abs(got - hlg(NITS / 2))[1:].max() < 0.02
    assert got[7].min() > got[5].max() + 0.1
