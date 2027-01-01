"""Motion JPEG without FFmpeg: the films of older cameras and of capture cards, in AVI, MOV and Matroska, on reelport's own
decoder; interlaced ones, whose chunks hold two JPEGs, deinterlaced and shown a picture a field.

The j64 fixtures: 64x48, 15 frames at 25 a second (reelport/fixtures, made by work/fixturegen/make-mjpeg.py): 4:2:0 with
sound, 4:2:2, 4:4:4; j64-tv.avi with levels of 16 to 235; j63.mkv 63x47; j64-i.avi and j64-ib.avi a moving box in fields, the upper or the lower one first;
j64-is.avi and j64-ibs.avi the box over a picture that stands still, with markers that name the wrong field; j64-poster.mov a
JPEG track before the H.264 one."""
from __future__ import annotations

import os
import shutil
import subprocess
import time
from pathlib import Path

import pytest

import reelport as rp

FX = Path(__file__).resolve().parents[2] / "reelport" / "fixtures"
WHOLE = [FX / "j64.avi", FX / "j64-422.mov", FX / "j64-444.mkv", FX / "j64-tv.avi"]
FIELDS = [FX / "j64-i.avi", FX / "j64-ib.avi"]
WRONG = [FX / "j64-is.avi", FX / "j64-ibs.avi"]  # marked the wrong way round
FF = os.environ.get("REELPORT_FFMPEG") or shutil.which("ffmpeg") or ""
# (as in make-mjpeg.py)
MOVING = "color=gray:s=64x48:r=50[g];color=white:s=12x24:r=50[w];[g][w]overlay=x=n*1.7:y=12:eval=frame"
STANDING = MOVING.replace("color=gray:s=64x48:r=50", "mandelbrot=s=64x48:r=50:start_scale=0.3:end_scale=0.3")
needs_ffmpeg = pytest.mark.skipif(not FF, reason="no FFmpeg (REELPORT_FFMPEG or the PATH)")


@pytest.fixture(autouse=True)
def no_ffmpeg():
    before = rp.ffmpeg()
    rp.set_ffmpeg(None)
    yield
    rp.set_ffmpeg(before or None)


def video(path: Path) -> dict:
    return next(t for t in rp.probe(path)["tracks"] if t["kind"] == "video")


def played(path: Path) -> tuple[rp.State, int, str]:
    """The state at the end, the pictures shown and the decoder."""
    with rp.Player(path, hidden=True, muted=True) as p:
        end = time.monotonic() + 8
        while p.state not in (rp.State.ENDED, rp.State.ERROR) and time.monotonic() < end:
            time.sleep(0.01)
        s = p.stats()
        return p.state, s["shown"], s["decoder"]


def test_motion_jpeg_plays_to_the_end_without_ffmpeg():
    for path in [*WHOLE, *FIELDS]:
        v = video(path)
        assert (v["codec"], v["playable"], v["ffmpeg"], v["why"]) == ("Motion JPEG", True, False, ""), (path.name, v)
        state, shown, decoder = played(path)
        assert state == rp.State.ENDED and decoder.startswith("reelport's Motion JPEG decoder"), (path.name, state, decoder)
        # 15 frames; in fields, a picture for each
        frames = 30 if path in FIELDS else 15
        assert frames - 2 <= shown <= frames + 1, (path.name, shown)


def test_a_seek_lands_on_the_very_picture_and_a_step_back_on_the_one_before():
    with rp.Player(WHOLE[0], host_frames=True, paused=True, muted=True) as p:
        for k in (11, 3, 14, 0, 7):
            p.seek(k / 25)
            end, got = time.monotonic() + 5, None
            while time.monotonic() < end and (got is None or abs(got - k / 25) > 1e-3):
                f = p.take_frame()
                got = f[0].pts if f else got
                time.sleep(0.002)
            assert got is not None and abs(got - k / 25) < 1e-3, (k, got)


def test_a_damaged_picture_is_left_out_and_the_film_goes_on(tmp_path):
    # the sixth picture without its headers; and the sixth frame's second field gone
    for path, nth, right in [(WHOLE[0], 5, 14), (FIELDS[0], 11, 29)]:
        b = bytearray(path.read_bytes())
        at = b.index(b"movi")
        for _ in range(nth + 1):
            at = b.index(b"\xff\xd8\xff", at + 1)
        b[at:at + 200] = bytes(200)
        broken = tmp_path / path.name
        broken.write_bytes(b)
        state, shown, _ = played(broken)
        assert state == rp.State.ENDED and right - 2 <= shown <= right + 2, (path.name, state, shown)


def test_a_poster_before_the_film_is_not_the_film():
    with rp.Player(FX / "j64-poster.mov", hidden=True, paused=True) as p:
        end = time.monotonic() + 5
        while p.state == rp.State.OPENING and time.monotonic() < end:
            time.sleep(0.01)
        assert "JPEG" not in p.stats()["decoder"], p.stats()["decoder"]


def pictures(path: Path, times: list[float]) -> list:
    """The picture shown at each time, as BGRA."""
    np = pytest.importorskip("numpy")
    out = []
    with rp.Player(path, hidden=True, paused=True, muted=True) as p:
        for t in times:
            p.seek(t)
            end = time.monotonic() + 5
            while not (p.state == rp.State.PAUSED and abs(p.position - t) < 0.021) and time.monotonic() < end:
                time.sleep(0.005)
            time.sleep(0.05)
            w, h, bgra = p.snapshot()
            out.append(np.frombuffer(bgra, np.uint8).reshape(h, w, 4)[..., :3].astype(int))
    return out


@needs_ffmpeg
def test_the_colours_are_ffmpegs():
    """4:2:2 and 4:4:4 are shown with their colours averaged to 4:2:0, so FFmpeg does the same first."""
    np = pytest.importorskip("numpy")
    for path in WHOLE:
        halved = "" if "4" not in path.stem[3:] else "scale=flags=area+full_chroma_inp,format=yuvj420p,"
        raw = subprocess.run([FF, "-v", "error", "-i", str(path), "-vf", halved + "scale=out_color_matrix=bt601:flags=accurate_rnd+full_chroma_int+bilinear,format=bgr24", "-f", "rawvideo", "-"], capture_output=True, check=True).stdout
        truth = np.frombuffer(raw, np.uint8).reshape(-1, 48, 64, 3).astype(int)
        for k, got in zip((0, 6, 12), pictures(path, [0, 6 / 25, 12 / 25]), strict=True):
            apart = np.abs(got - truth[k])
            assert apart.mean() < 0.1, (path.name, k, apart.mean())
            # the control: the picture five later is further off
            assert np.abs(got - truth[(k + 5) % 15]).mean() > apart.mean() + 0.3, (path.name, k)


def test_a_snapshot_of_an_odd_sized_film_is_the_picture_drawn():
    np = pytest.importorskip("numpy")
    path = FX / "j63.mkv"
    (snapshot,) = pictures(path, [0.2])
    drawn = None
    with rp.Player(path, host_frames=True, paused=True, muted=True, start=0.2) as p:
        end = time.monotonic() + 5
        while time.monotonic() < end and (drawn is None or abs(drawn[0].pts - 0.2) > 1e-3):
            drawn = p.take_frame() or drawn
            time.sleep(0.002)
    frame = np.frombuffer(drawn[1], np.uint8).reshape(drawn[0].height, drawn[0].width, 4)[..., :3].astype(int)
    assert frame.shape == snapshot.shape == (47, 63, 3)
    assert np.abs(frame - snapshot).mean() < 0.5


@needs_ffmpeg
def test_the_field_said_to_be_first_is_shown_first():
    np = pytest.importorskip("numpy")
    # the film the fields were taken from, 50 pictures a second
    raw = subprocess.run([FF, "-v", "error", "-filter_complex", MOVING, "-frames:v", "30", "-f", "rawvideo", "-pix_fmt", "bgr24", "-"], capture_output=True, check=True).stdout
    film = np.frombuffer(raw, np.uint8).reshape(-1, 48, 64, 3).astype(int)
    for path in FIELDS:
        # a frame is stopped at on its first field: film picture 2k, not 2k + 1
        for k, got in zip((4, 9), pictures(path, [4 / 25, 9 / 25]), strict=True):
            right, other = (np.abs(got[16:32] - film[2 * k + j][16:32]).mean() for j in (0, 1))
            assert right < 1.5 and other > 3 * right, (path.name, k, right, other)


@needs_ffmpeg
def test_what_stands_still_says_which_field_is_on_top_when_the_marker_is_wrong():
    np = pytest.importorskip("numpy")
    raw = subprocess.run([FF, "-v", "error", "-filter_complex", STANDING, "-frames:v", "30", "-f", "rawvideo", "-pix_fmt", "gray", "-"], capture_output=True, check=True).stdout
    film = np.frombuffer(raw, np.uint8).reshape(-1, 48, 64).astype(int)
    for path in WRONG:
        for k, got in zip((4, 9), pictures(path, [4 / 25, 9 / 25]), strict=True):
            # above and below the box; jagged: the lines of a pair changed places, as they would be with the marker's word
            grey, still = got @ np.array([0.114, 0.587, 0.299]), np.r_[2:10, 38:46]
            jagged = film[2 * k].reshape(24, 2, 64)[:, ::-1].reshape(48, 64)
            right, other = (np.abs(grey[still] - of[still]).mean() for of in (film[2 * k], jagged))
            assert other > 3 * right, (path.name, k, right, other)


@needs_ffmpeg
def test_ffmpeg_still_plays_them_when_asked(monkeypatch):
    rp.set_ffmpeg(FF)
    monkeypatch.setenv("REELPORT_TEST_MJPEG", "ffmpeg")
    v = video(WHOLE[0])
    assert (v["playable"], v["ffmpeg"]) == (True, True), v
    state, _, decoder = played(WHOLE[0])
    assert state == rp.State.ENDED and "FFmpeg" in decoder, decoder
