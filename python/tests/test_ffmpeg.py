"""reelport's FFmpeg fallback (interface version 8): what reelport can't read or decode itself plays through FFmpeg
when its path is set, says it needs FFmpeg when not, and what reelport plays itself never goes through FFmpeg.

FFmpeg is taken from REELPORT_FFMPEG or the PATH; the tests that run it are skipped without one."""
from __future__ import annotations

import os
import shutil
import subprocess
import time
from pathlib import Path

import pytest

import reelport as rp

psutil = pytest.importorskip("psutil")

ROOT = Path(__file__).resolve().parents[2]
FX = ROOT / "reelport" / "fixtures"
CFHD = FX / "k64-cfhd.mov"  # a QuickTime file reelport reads, with a video codec it doesn't decode
OWN = FX / "b64.mp4"  # H.264 and AAC: reelport's own
FF = os.environ.get("REELPORT_FFMPEG") or shutil.which("ffmpeg") or ""
needs_ff = pytest.mark.skipif(not FF, reason="no FFmpeg (REELPORT_FFMPEG or the PATH)")
NO_WINDOW = 0x08000000


def until(f, timeout: float = 10.0) -> bool:
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if f():
            return True
        time.sleep(0.01)
    return bool(f())


def ffmpeg_children() -> list[str]:
    return [p.name() for p in psutil.Process().children(recursive=True) if p.name().lower().startswith(("ffmpeg", "ffprobe"))]


@pytest.fixture(autouse=True)
def nothing_left_alive():
    before = rp.ffmpeg()
    yield
    rp.set_ffmpeg(before or None)
    assert until(lambda: rp.debug_live() == {"sessions": 0, "playbacks": 0, "threads": 0, "windows": 0}, 5), rp.debug_live()
    # FFmpeg's processes end with the file
    assert until(lambda: not ffmpeg_children(), 5), ffmpeg_children()


def error_of(path: Path) -> tuple[int | None, str, rp.State]:
    """The ERROR event's code and text of a file that is opened and fails (None when it plays)."""
    with rp.Player(path, hidden=True, muted=True) as p:
        code, text = None, ""
        for ev in p.events(timeout=10):
            if ev.kind == rp.EventKind.ERROR:
                code, text = ev.code, ev.text
            if ev.kind == rp.EventKind.STATE and ev.code in (rp.State.ERROR, rp.State.PLAYING):
                break
        return code, text, p.state


def made(tmp_path: Path, name: str, args: list[str]) -> Path:
    """A 2 s file FFmpeg makes from its own test pictures and tone, in the test's temp folder."""
    out = tmp_path / name
    r = subprocess.run([FF, "-hide_banner", "-nostdin", "-v", "error", "-threads", "2", "-f", "lavfi", "-i",
                        "testsrc=size=64x48:rate=25:duration=2", "-f", "lavfi", "-i", "sine=frequency=440:duration=2",
                        *args, str(out)], capture_output=True, creationflags=NO_WINDOW, check=False)
    assert r.returncode == 0, r.stderr[-300:]
    return out


def test_the_path_is_set_read_back_cleared_and_refused_when_there_is_no_file(tmp_path):
    rp.set_ffmpeg(None)
    assert rp.ffmpeg() == "" and rp.api_version() == 19
    exe = tmp_path / "ffmpeg.exe"
    exe.write_bytes(b"")  # only its being there is checked when it is set
    rp.set_ffmpeg(exe)
    assert rp.ffmpeg() == str(exe)
    # the control: no file there is refused, and the path set before stays
    with pytest.raises(rp.ReelportError) as e:
        rp.set_ffmpeg(tmp_path / "missing" / "ffmpeg.exe")
    assert e.value.code == rp.Code.NOT_FOUND and rp.ffmpeg() == str(exe)
    rp.set_ffmpeg("")
    assert rp.ffmpeg() == ""


def test_without_ffmpeg_what_reelport_cant_decode_says_it_needs_ffmpeg():
    rp.set_ffmpeg(None)
    code, text, state = error_of(CFHD)
    assert (code, state) == (rp.Code.NEEDS_FFMPEG, rp.State.ERROR), (code, text)
    assert "FFmpeg may play it" in text, text
    # the probe still reads what reelport can, and says why the track needs FFmpeg
    v = next(t for t in rp.probe(CFHD)["tracks"] if t["kind"] == "video")
    assert (v["playable"], v["ffmpeg"]) == (False, False) and "rp_set_ffmpeg" in v["why"]
    # the control: a file reelport plays itself plays, and a file that is not there is not an FFmpeg matter
    assert error_of(OWN)[0] is None
    with pytest.raises(rp.ReelportError) as e:
        error_of(FX / "no-such-file.mp4")
    assert e.value.code == rp.Code.IO and "FFmpeg" not in e.value.message, e.value


@needs_ff
def test_a_file_reelport_does_not_know_says_so_not_that_it_is_damaged(tmp_path):
    # DV and ASF (WMV) once read as MP4 boxes: "damaged file: box ... claims N bytes"
    rp.set_ffmpeg(None)
    for name, args in (("a.dv", ["-map", "0:v", "-vf", "scale=720:576", "-r", "25", "-c:v", "dvvideo", "-pix_fmt", "yuv420p",
                                 "-f", "dv"]),
                       ("a.wmv", ["-c:v", "wmv2", "-c:a", "wmav2", "-f", "asf"])):
        f = made(tmp_path, name, args)
        code, text, _ = error_of(f)
        assert code == rp.Code.NEEDS_FFMPEG and "doesn't know this kind of file" in text and "claims" not in text, (name, text)


@needs_ff
def test_ffmpeg_plays_the_video_reelport_cant_decode_and_the_track_says_so():
    rp.set_ffmpeg(FF)
    v = next(t for t in rp.probe(CFHD)["tracks"] if t["kind"] == "video")
    assert (v["playable"], v["ffmpeg"], v["why"]) == (True, True, "")
    with rp.Player(CFHD, hidden=True, muted=True) as p:
        assert p.wait_state(rp.State.PLAYING, rp.State.ERROR) == rp.State.PLAYING
        assert "FFmpeg" in p.stats()["decoder"]
        assert [t.ffmpeg for t in p.tracks() if t.kind == rp.TrackKind.VIDEO] == [True]
        # its 3 pictures (0.3 s at 10 a second), then a seek back to the second
        assert until(lambda: p.state == rp.State.ENDED, 5) and p.stats()["shown"] >= 3, p.stats()
        p.seek(0.1)
        assert until(lambda: abs(p.stats()["seek_landed"] - 0.1) < 0.01, 5), p.stats()
        _, _, pixels = p.snapshot()
        assert any(pixels[i] for i in range(0, len(pixels), 4))  # a picture, not black


@needs_ff
def test_ffmpeg_plays_the_h264_reelport_cant_decode(tmp_path):
    # H.264 4:4:4 (k64-rgb.mkv) and 10-bit (High 10, made here): refused at the first picture before, an error and a
    # black window even with FFmpeg set; now refused at open, so they need FFmpeg and FFmpeg plays them
    hi10 = made(tmp_path, "hi10.mkv", ["-map", "0:v", "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p10le"])
    files = (FX / "k64-rgb.mkv", hi10)
    rp.set_ffmpeg(None)
    for path in files:
        code, text, state = error_of(path)
        assert (code, state) == (rp.Code.NEEDS_FFMPEG, rp.State.ERROR), (path.name, code, text)
    rp.set_ffmpeg(FF)
    for path in files:
        v = next(t for t in rp.probe(path)["tracks"] if t["kind"] == "video")
        assert (v["playable"], v["ffmpeg"]) == (True, True), (path.name, v)
        with rp.Player(path, hidden=True, muted=True) as p:
            assert p.wait_state(rp.State.PLAYING, rp.State.ERROR) == rp.State.PLAYING, path.name
            assert "FFmpeg" in p.stats()["decoder"], p.stats()
            assert until(lambda: p.stats()["shown"] >= 1, 5), p.stats()
            _, _, pixels = p.snapshot()
            assert any(pixels[i] for i in range(0, len(pixels), 4)), path.name  # a picture, not black
    # the control: 8-bit 4:2:0 H.264 stays reelport's own
    v = next(t for t in rp.probe(OWN)["tracks"] if t["kind"] == "video")
    assert (v["playable"], v["ffmpeg"]) == (True, False)


@needs_ff
def test_ffmpeg_plays_the_sound_reelport_cant_decode(tmp_path):
    f = made(tmp_path, "a.mka", ["-map", "1:a", "-c:a", "wmav2"])
    rp.set_ffmpeg(None)
    code, text, state = error_of(f)
    assert (code, state) == (rp.Code.NEEDS_FFMPEG, rp.State.ERROR), (code, text)
    rp.set_ffmpeg(FF)
    with rp.Player(f, hidden=True, muted=True) as p:
        assert p.wait_state(rp.State.PLAYING, rp.State.ERROR) == rp.State.PLAYING
        assert "decoded by FFmpeg" in p.stats()["sound"], p.stats()["sound"]
        # its 2 s are played (a sound file stays PLAYING at its end, as reelport's own FLAC does)
        assert abs(p.duration - 2.0) < 0.1 and until(lambda: p.position >= 1.9, 8), (p.position, p.duration)


@needs_ff
def test_a_container_reelport_cant_read_plays_with_ffprobes_tracks(tmp_path):
    f = made(tmp_path, "a.wmv", ["-c:v", "wmv2", "-c:a", "wmav2", "-f", "asf"])
    rp.set_ffmpeg(FF)
    m = rp.probe(f)
    assert [(t["kind"], t["ffmpeg"], t["playable"]) for t in m["tracks"]] == [("video", True, True), ("sound", True, True)]
    assert abs(m["duration"] - 2.0) < 0.1, m["duration"]
    with rp.Player(f, hidden=True, muted=True) as p:
        assert p.wait_state(rp.State.PLAYING, rp.State.ERROR) == rp.State.PLAYING
        assert until(lambda: p.state == rp.State.ENDED, 10), p.state


@needs_ff
def test_what_reelport_plays_itself_never_goes_through_ffmpeg():
    rp.set_ffmpeg(FF)
    assert not any(t["ffmpeg"] for t in rp.probe(OWN)["tracks"])
    seen: set[str] = set()
    with rp.Player(OWN, hidden=True, muted=True) as p:
        assert p.wait_state(rp.State.PLAYING, rp.State.ERROR) == rp.State.PLAYING
        end = time.monotonic() + 1.0
        while time.monotonic() < end:
            seen.update(ffmpeg_children())
            time.sleep(0.05)
        st = p.stats()
        assert "FFmpeg" not in st["decoder"] and "FFmpeg" not in st["sound"], st
        assert not any(t.ffmpeg for t in p.tracks())
    assert not seen, seen
