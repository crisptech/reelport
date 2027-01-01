"""ProRes on reelport's own decoder, in the player: the same pictures as through FFmpeg, at once after a jump, and the
colours its frame header names."""

import os
import shutil
import subprocess
import time
from pathlib import Path

import numpy as np
import pytest

import reelport as rp

FX = Path(__file__).resolve().parents[2] / "reelport" / "fixtures"
FF = os.environ.get("REELPORT_FFMPEG") or shutil.which("ffmpeg") or ""
needs_ff = pytest.mark.skipif(not FF, reason="no FFmpeg (REELPORT_FFMPEG or the PATH)")
NO_WINDOW = 0x08000000


@pytest.fixture(autouse=True)
def told():
    rp.set_ffmpeg(FF or None)
    yield
    rp.set_ffmpeg(None)


def made(path, vf, *args, seconds=2):
    subprocess.run([FF, "-v", "error", "-y", "-f", "lavfi", "-i", f"testsrc2=size=320x180:rate=25:duration={seconds}", "-vf", vf,
                    "-c:v", "prores_ks", *args, str(path)], check=True, creationflags=NO_WINDOW, timeout=60)
    return path


def frame(p, t, timeout=10.0):
    """The picture at `t` after a jump there."""
    p.seek(t)
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        got = p.take_frame()
        if got is not None and abs(got[0].pts - t) < 0.015:
            return np.frombuffer(got[1], np.uint8).reshape(got[0].height, got[0].width, 4)[..., :3].astype(int)
        time.sleep(0.002)
    raise AssertionError(f"no picture at {t}: {p.stats()}")


def pictures(path, times, monkeypatch, ffmpeg=False):
    if ffmpeg:
        monkeypatch.setenv("REELPORT_TEST_PRORES", "ffmpeg")
    else:
        monkeypatch.delenv("REELPORT_TEST_PRORES", raising=False)
    with rp.Player(path, host_frames=True, paused=True, muted=True) as p:
        out = [frame(p, t) for t in times]
        decoder = p.stats()["decoder"]
    assert ("FFmpeg" in decoder) == ffmpeg and "prores" in decoder.lower(), decoder
    return out


@needs_ff
@pytest.mark.parametrize("name, args", [("422", ("-profile:v", "3")), ("proxy", ("-profile:v", "0")), ("4444", ("-profile:v", "4", "-alpha_bits", "16"))])
def test_jumps_land_on_the_pictures_ffmpeg_gives(tmp_path, monkeypatch, name, args):
    fmt = "yuva444p10le" if name == "4444" else "yuv422p10le"
    f = made(tmp_path / f"{name}.mov", f"format={fmt}", *args)
    times = [1.0, 0.2, 1.8, 0.0, 1.04]
    own, theirs = pictures(f, times, monkeypatch), pictures(f, times, monkeypatch, ffmpeg=True)
    for t, a, b in zip(times, own, theirs):
        d = np.abs(a - b)
        # (4444's colours are halved across with other weights, which shows at the edges of a test card only)
        assert d.mean() < (2.0 if name == "4444" else 0.6), (t, d.mean())
    # the pictures differ from one another: a wrong one would show
    assert min(np.abs(own[0] - x).mean() for x in own[1:]) > 0.3 and np.abs(own[0] - own[1]).mean() > 3


@needs_ff
def test_without_ffmpeg_it_plays_to_its_end_and_drops_nothing(tmp_path):
    f = made(tmp_path / "a.mov", "format=yuv422p10le", "-profile:v", "2")
    rp.set_ffmpeg(None)
    track = next(t for t in rp.probe(f)["tracks"] if t["kind"] == "video")
    assert (track["codec"], track["playable"], track["ffmpeg"], track["pix_fmt"]) == ("ProRes", True, False, "yuv422p10le")
    with rp.Player(f, hidden=True, muted=True) as p:
        assert p.wait_state(rp.State.ENDED, rp.State.ERROR, timeout=10) == rp.State.ENDED
        s = p.stats()
    assert s["dropped"] == 0 and s["shown"] >= 49, s


@needs_ff
@pytest.mark.parametrize("order", ["tff", "bff"])
def test_two_fields_are_shown_one_after_the_other(tmp_path, order):
    # a white bar goes right, 8 pixels a field, the fields taken from 50 pictures a second
    n = 24
    raw = np.zeros((n, 96, 320), np.uint8) + 16
    for k in range(n):
        raw[k, :, 8 * k + 32:8 * k + 48] = 235
    f = tmp_path / f"{order}.mov"
    subprocess.run([FF, "-v", "error", "-y", "-f", "rawvideo", "-pix_fmt", "gray", "-s", "320x96", "-r", "50", "-i", "-", "-vf",
                    f"format=yuv422p10le,interlace=scan={order}:lowpass=0,setfield={order}", "-c:v", "prores_ks", "-profile:v", "2",
                    "-flags:v", "+ildct", str(f)], input=raw.tobytes(), check=True, creationflags=NO_WINDOW, timeout=60)
    at = {}
    with rp.Player(f, host_frames=True, muted=True) as p:
        end = time.monotonic() + 5
        while time.monotonic() < end and p.state != rp.State.ENDED:
            got = p.take_frame()
            if got is None:
                time.sleep(0.001)
                continue
            line = np.frombuffer(got[1], np.uint8).reshape(got[0].height, got[0].width, 4)[..., 1].astype(float).mean(axis=0)
            line[line < 60] = 0
            at[round(got[0].pts, 3)] = float((line * np.arange(320)).sum() / max(1, line.sum()))
        assert "ProRes" in p.stats()["decoder"]
    x = [at[t] for t in sorted(at)]
    assert len(x) >= 16, sorted(at)
    steps = np.diff(x)
    # the bar never goes back, as it would with the fields the wrong way round
    assert (steps > 0).all() and 6 < np.median(steps) < 10, steps


def test_the_frame_headers_own_colour_is_used(tmp_path):
    whole = (FX / "p64-422.mov").read_bytes()

    def told_of(matrix, transfer):
        d, at = bytearray(whole), -1
        while (at := whole.find(b"icpf", at + 1)) >= 0:
            d[at + 4 + 15], d[at + 4 + 16] = transfer, matrix
        # (the container's colour box would win)
        f = tmp_path / f"{matrix}-{transfer}.mov"
        f.write_bytes(bytes(d).replace(b"colr", b"free"))
        space = next(t for t in rp.probe(f)["tracks"] if t["kind"] == "video")["color_space"]
        with rp.Player(f, host_frames=True, paused=True, muted=True) as p:
            return space, frame(p, 0.0)
    (a, sdr), (b, wide), (c, pq) = told_of(1, 1), told_of(9, 1), told_of(9, 16)
    assert (a, b, c) == ("bt709", "bt2020nc", "bt2020nc")
    assert np.abs(sdr - wide).mean() > 1 and np.abs(wide - pq).mean() > 5
