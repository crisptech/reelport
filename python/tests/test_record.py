"""Recording (interface version 17): the test pattern and the test tone (inside reelport, no device: no camera light)
recorded to MP4 and read back. The frames' numbers are read from the file's own pictures (reelport's decoder), so
"every frame there, none twice" is checked exactly; a recording killed half-way is played to where it stopped. All of
it runs twice: written by Windows (Media Foundation), and by FFmpeg, as on Linux and macOS."""
from __future__ import annotations

import ctypes
import os
import shutil
import subprocess
import sys
import time
from pathlib import Path

import pytest

import reelport as rp

psutil = pytest.importorskip("psutil")
FF = os.environ.get("REELPORT_FFMPEG") or shutil.which("ffmpeg") or ""


@pytest.fixture(params=["windows", "ffmpeg"], autouse=True)
def writer(request, monkeypatch):
    """Who writes the recordings (a child process finds it in its environment)."""
    if request.param == "windows":
        if sys.platform != "win32":
            pytest.skip("Media Foundation is Windows' own")
        monkeypatch.delenv("REELPORT_TEST_RECORD", raising=False)
    else:
        if not FF:
            pytest.skip("needs FFmpeg")
        monkeypatch.setenv("REELPORT_TEST_RECORD", "ffmpeg")
        monkeypatch.setenv("REELPORT_FFMPEG", FF)
    before = rp.ffmpeg()
    rp.set_ffmpeg(FF or None)
    yield request.param
    rp.set_ffmpeg(before or None)


COLS, ROWS, BITS = 16, 9, 80


@pytest.fixture(autouse=True)
def nothing_left_open():
    yield
    assert rp.debug_capture() == {"cameras": 0, "camera_threads": 0, "mics": 0, "mic_threads": 0}
    assert rp.debug_recordings() == 0


def crc16(data: bytes) -> int:
    c = 0xFFFF
    for b in data:
        c ^= b << 8
        for _ in range(8):
            c = ((c << 1) ^ 0x1021) & 0xFFFF if c & 0x8000 else (c << 1) & 0xFFFF
    return c


def read_pattern(luma: bytes, w: int, h: int) -> tuple[int, int] | None:
    """The frame number and time a test pattern picture carries (pattern.rs: cell centres, CRC-16)."""
    bits = []
    for i in range(BITS):
        c, r = i % COLS, i // COLS
        x, y = int((c + 0.5) / COLS * w), int((r + 0.5) / ROWS * h)
        v = luma[y * w + x]
        if v > 180:
            bits.append(1)
        elif v < 75:
            bits.append(0)
        else:
            return None
    b = bytes(sum(bits[k * 8 + j] << (7 - j) for j in range(8)) for k in range(10))
    if crc16(b[:8]) != int.from_bytes(b[8:], "little"):
        return None
    return int.from_bytes(b[:4], "little"), int.from_bytes(b[4:8], "little")


def frames_of(path: Path) -> list[tuple[float, tuple[int, int] | None]]:
    """Every picture of the file through reelport's decoder: (its time, what its pattern reads)."""
    out: list[tuple[float, tuple[int, int] | None]] = []
    cb_type = ctypes.CFUNCTYPE(ctypes.c_int32, ctypes.c_void_p, ctypes.c_uint32, ctypes.c_double,
                               ctypes.POINTER(ctypes.c_uint8), ctypes.c_size_t, ctypes.c_uint32, ctypes.c_uint32)

    def got(ctx, i, pts, data, n, w, h):
        out.append((pts, read_pattern(ctypes.string_at(data, w * h), w, h)))
        return 0

    f = rp.lib().rp_decode_frames
    f.argtypes = [rp._wide, ctypes.c_double, ctypes.c_uint32, ctypes.c_uint32, cb_type, ctypes.c_void_p]
    f.restype = ctypes.c_int32
    cb = cb_type(got)
    assert f(str(path), 0.0, 100000, 0, cb, None) >= 0, rp._last_error()
    return out


def record(path: Path, seconds: float, *, mic: bool = True, subtype: str = "NV12", flags: int = 0, **cam) -> dict:
    with rp.Camera(rp.PATTERN, subtype=subtype, flags=rp.Camera.HIDDEN, **cam) as c:
        m = rp.Mic(rp.TONE) if mic else None
        try:
            r = rp.Recording(c, path, m, flags=flags)
            time.sleep(seconds)
            return r.stop()
        finally:
            if m is not None:
                m.close()


def test_the_interface_is_version_17_with_recording():
    assert rp.api_version() >= 17
    assert ctypes.sizeof(rp._RecordOptions) == 16
    # the test pattern and the test tone are never listed as devices
    assert rp.PATTERN not in [c["id"] for c in rp.cameras()]
    assert rp.TONE not in [m["id"] for m in rp.mics()]
    assert len(rp.camera_formats(rp.PATTERN)) == 6


def test_the_pattern_frame_drawn_for_measuring_reads_back():
    nv12 = rp.pattern_frame(1280, 720, 123456, 987654)
    assert len(nv12) == 1280 * 720 * 3 // 2
    assert read_pattern(nv12[:1280 * 720], 1280, 720) == (123456, 987654)
    # the control: a cell flipped is refused by the CRC
    flipped = bytearray(nv12)
    x, y = int(2.5 / COLS * 1280), int(0.5 / ROWS * 720)
    flipped[y * 1280 + x] = 235 if flipped[y * 1280 + x] < 128 else 16
    assert read_pattern(bytes(flipped[:1280 * 720]), 1280, 720) is None


@pytest.mark.parametrize("subtype", ["NV12", "YUY2"])
def test_a_recording_has_every_frame_once_in_order_with_its_sound(tmp_path, subtype):
    path = tmp_path / f"pattern-{subtype}.mp4"
    res = record(path, 3.0, subtype=subtype, width=1280, height=720)
    assert res["finished"] and res["error"] is None and res["fragmented"], res
    assert res["frames"] >= 85 and res["dropped"] == 0, res
    assert res["sound"] and res["audio_frames"] >= 2.8 * 48000, res
    got = frames_of(path)
    numbers = [n[0] for _, n in got if n is not None]
    # every picture reads (no grey or damaged one), one per frame sent, consecutive: none missing, none twice
    assert len(numbers) == len(got) == res["frames"], (len(numbers), len(got), res["frames"])
    assert numbers == list(range(numbers[0], numbers[0] + len(numbers))), numbers[:5]
    # each frame at its own time: frame n was sent at n / 30 s, the file counts from the first
    pts = [t for t, _ in got]
    first = numbers[0] / 30.0
    worst = max(abs((p - pts[0]) - (n / 30.0 - first)) for p, n in zip(pts, numbers))
    assert worst < 0.002, worst
    info = rp.probe(path)
    kinds = sorted(t["kind"] for t in info["tracks"])
    assert kinds == ["sound", "video"] and abs(info["duration"] - 3.0) < 0.3, info["duration"]


def test_without_a_microphone_there_is_no_sound_track(tmp_path):
    path = tmp_path / "silent.mp4"
    res = record(path, 1.0, mic=False, width=1280, height=720)
    assert res["finished"] and not res["sound"] and res["audio_frames"] == 0
    assert [t["kind"] for t in rp.probe(path)["tracks"]] == ["video"]


def test_the_software_encoder_is_used_when_asked(tmp_path, writer):
    path = tmp_path / "software.mp4"
    res = record(path, 1.0, mic=False, flags=rp.Recording.SOFTWARE, width=1280, height=720)
    assert res["finished"] and not res["hardware"] and res["encoder"], res
    hw = record(tmp_path / "default.mp4", 1.0, mic=False, width=1280, height=720)
    # the graphics card's encoder when it has one (this PC: NVIDIA); either way a named encoder
    assert hw["encoder"] and (hw["hardware"] or hw["encoder"] == res["encoder"]), hw
    assert ("FFmpeg" in hw["encoder"]) == (writer == "ffmpeg")
    numbers = [n[0] for _, n in frames_of(path) if n is not None]
    assert len(numbers) == res["frames"] and numbers == list(range(numbers[0], numbers[0] + len(numbers)))


def test_a_file_already_there_is_never_written_over(tmp_path):
    path = tmp_path / "taken.mp4"
    path.write_bytes(b"mine")
    with rp.Camera(rp.PATTERN, width=1280, height=720, flags=rp.Camera.HIDDEN) as c:
        with pytest.raises(rp.ReelportError) as e:
            rp.Recording(c, path)
        assert e.value.code == rp.Code.UNSUPPORTED and "never writes over" in e.value.message
        with pytest.raises(rp.ReelportError) as e:
            rp.Recording(c, tmp_path / "no such folder" / "x.mp4")
        assert e.value.code == rp.Code.NOT_FOUND, e.value.message
        png = tmp_path / "taken.png"
        png.write_bytes(b"mine")
        with pytest.raises(rp.ReelportError):
            c.snapshot_png(png)
    assert path.read_bytes() == b"mine" and png.read_bytes() == b"mine"


def test_a_snapshot_is_written_as_png_at_the_frames_size(tmp_path):
    image = pytest.importorskip("PIL.Image")
    path = tmp_path / "snap.png"
    with rp.Camera(rp.PATTERN, width=1920, height=1080, fps=30, flags=rp.Camera.HIDDEN) as c:
        c.snapshot_png(path)
    with image.open(path) as im:
        assert im.format == "PNG" and im.size == (1920, 1080) and im.mode == "RGB"
        luma = im.convert("L").tobytes()
    # the pattern reads back from the PNG: the snapshot is the camera's frame, whole
    assert read_pattern(luma, 1920, 1080) is not None
    assert path.stat().st_size < 1920 * 1080  # compressed (the pattern is mostly flat)


CHILD = r'''
import os, sys, time, reelport as rp
rp.set_ffmpeg(os.environ.get('REELPORT_FFMPEG'))
cam = rp.Camera(rp.PATTERN, width=1280, height=720, fps=30, flags=rp.Camera.HIDDEN)
mic = rp.Mic(rp.TONE)
r = rp.Recording(cam, sys.argv[1], mic, flags=int(sys.argv[2]))
print("RECORDING", flush=True)
time.sleep(60)
'''


def killed(path: Path, flags: int, seconds: float = 3.0) -> int:
    """Records in a process of its own and ends that process (by its PID) after `seconds`: the app cut off."""
    env = dict(os.environ, REELPORT_DLL=str(rp.dll_path()))
    p = subprocess.Popen([sys.executable, "-c", CHILD, str(path), str(flags)], stdout=subprocess.PIPE, text=True, env=env)
    try:
        assert p.stdout is not None and p.stdout.readline().strip() == "RECORDING"
        time.sleep(seconds)
    finally:
        psutil.Process(p.pid).kill()
        p.wait(timeout=10)
    return p.returncode


def test_a_recording_cut_off_by_a_kill_plays_up_to_where_it_stopped(tmp_path):
    path = tmp_path / "killed.mp4"
    assert killed(path, 0) != 0
    info = rp.probe(path)
    # 3 s recorded; at most a fragment (0.3 s) and what was queued are lost
    assert 2.4 < info["duration"] <= 3.3, info["duration"]
    numbers = [n[0] for _, n in frames_of(path) if n is not None]
    assert len(numbers) >= 70 and numbers == list(range(numbers[0], numbers[0] + len(numbers)))


def test_a_plain_mp4_cut_off_by_a_kill_does_not_play(tmp_path):
    # the control for the test above: without fragments the index is written only at the end, and a kill loses it
    path = tmp_path / "killed-plain.mp4"
    assert killed(path, rp.Recording.TEST_PLAIN_MP4) != 0
    assert path.stat().st_size > 10000
    with pytest.raises(rp.ReelportError):
        rp.probe(path)


STALLED = r'''
import os, sys, time, reelport as rp
rp.set_ffmpeg(os.environ.get('REELPORT_FFMPEG'))
cam = rp.Camera(rp.PATTERN, width=1280, height=720, fps=30, flags=rp.Camera.HIDDEN)
mic = rp.Mic(rp.TONE)
r = rp.Recording(cam, sys.argv[1], mic)
print("RECORDING", flush=True)
time.sleep(4.0)
res = r.stop()
print("DONE", res["frames"], res["dropped"], flush=True)
'''


def test_frames_after_a_stall_keep_their_own_times(tmp_path):
    """The recording process held still for 0.6 s (a busy PC; or a camera that skips frames or sends fewer than its
    rate): the frames after the gap are still at their own times, so picture and sound stay together. MP4 fragments
    keep each frame's length, not its time: before each frame lasted one period, and the 18 frames of the gap pulled
    everything after it 0.6 s early (the video 0.6 s shorter than the sound)."""
    path = tmp_path / "stalled.mp4"
    env = dict(os.environ, REELPORT_DLL=str(rp.dll_path()))
    p = subprocess.Popen([sys.executable, "-c", STALLED, str(path)], stdout=subprocess.PIPE, text=True, env=env)
    try:
        assert p.stdout is not None and p.stdout.readline().strip() == "RECORDING"
        time.sleep(1.5)
        tree = [psutil.Process(p.pid), *psutil.Process(p.pid).children(recursive=True)]  # a venv's launcher too
        for q in tree:
            q.suspend()
        time.sleep(0.6)
        for q in tree:
            q.resume()
        assert p.stdout.readline().startswith("DONE")
    finally:
        p.wait(timeout=30)
    got = [(t, n) for t, n in frames_of(path) if n is not None]
    numbers = [n[0] for _, n in got]
    # the control: the stall really left a gap in the frames sent
    assert numbers[-1] - numbers[0] + 1 - len(numbers) >= 10, numbers
    t0, n0 = got[0][0], numbers[0]
    worst = max(abs((t - t0) - (n - n0) / 30.0) for (t, _), n in zip(got, numbers))
    assert worst < 0.002, worst
    # the picture lasts as long as the sound (the file's length)
    assert abs(got[-1][0] + 1 / 30 - got[0][0] - rp.probe(path)["duration"]) < 0.1, (got[-1][0], rp.probe(path))


def test_a_fragmented_recording_cut_mid_fragment_still_plays(tmp_path):
    # a power cut can leave half a fragment at the end: reelport's reader plays up to the last whole one
    path = tmp_path / "whole.mp4"
    record(path, 2.0, width=1280, height=720)
    data = path.read_bytes()
    cut = tmp_path / "cut.mp4"
    cut.write_bytes(data[: len(data) * 2 // 3])
    whole, part = rp.probe(path)["duration"], rp.probe(cut)["duration"]
    assert 0.3 * whole < part < whole, (part, whole)
    numbers = [n[0] for _, n in frames_of(cut) if n is not None]
    assert numbers == list(range(numbers[0], numbers[0] + len(numbers)))


def test_stopping_twice_and_a_dead_handle_are_refused_cleanly(tmp_path):
    with rp.Camera(rp.PATTERN, width=1280, height=720, flags=rp.Camera.HIDDEN) as c:
        # stopped before any frame came: nothing is kept, and it says so
        r0 = rp.Recording(c, tmp_path / "empty.mp4")
        none = r0.stop()
        assert not none["finished"] and "Nothing was recorded" in none["error"] and not (tmp_path / "empty.mp4").exists()
        r = rp.Recording(c, tmp_path / "a.mp4")
        h = r.handle
        time.sleep(0.3)
        first = r.stop()
        assert first["finished"] and r.stop() == first
        assert rp.lib().rp_record_stop(h, None, 0) == 0 and rp.lib().rp_last_code() == rp.Code.HANDLE
        assert rp.lib().rp_record_stats(h, None, 0) == 0
        # a recording outlives its camera: closing the camera first still finishes the file
        r2 = rp.Recording(c, tmp_path / "b.mp4")
        time.sleep(0.5)
    end = r2.stop()
    assert end["finished"] and end["frames"] > 5


def test_without_ffmpeg_it_is_said_and_no_file_is_left(tmp_path, writer):
    if writer == "windows":
        pytest.skip("Windows needs none")
    rp.set_ffmpeg(None)
    with rp.Camera(rp.PATTERN, width=1280, height=720, flags=rp.Camera.HIDDEN) as c, \
            pytest.raises(rp.ReelportError, match="needs FFmpeg"):
        rp.Recording(c, tmp_path / "x.mp4")
    assert list(tmp_path.iterdir()) == []


def test_ffmpeg_ending_early_is_told_and_what_it_wrote_plays(tmp_path, writer):
    if writer == "windows":
        pytest.skip("FFmpeg only")
    path = tmp_path / "a.mp4"
    with rp.Camera(rp.PATTERN, width=1280, height=720, fps=30, flags=rp.Camera.HIDDEN) as c:
        before = {p.pid for p in psutil.Process().children()}
        r = rp.Recording(c, path)
        mine, = [p for p in psutil.Process().children() if p.pid not in before]
        time.sleep(2.0)
        mine.kill()
        time.sleep(0.3)
        assert "Recording failed (FFmpeg" in (r.stats()["error"] or "")
        assert not r.stop()["finished"]
    assert len(frames_of(path)) >= 30


def test_frames_for_a_host_that_shows_the_camera_itself(writer):
    if writer == "ffmpeg" and sys.platform == "win32":
        pytest.skip("nothing is recorded here")
    with rp.Camera(rp.PATTERN, width=1920, height=1080, fps=30, flags=rp.Camera.HIDDEN) as c:
        frames = [c.frame(1000, 700) for _ in range(20)]
        numbers = []
        for w, h, d in frames:
            assert w == 1000 and h in (562, 563) and len(d) == w * h * 4
            got = read_pattern(bytes(d[1::4]), w, h)  # (green: the pattern is grey)
            assert got is not None
            numbers.append(got[0])
        # each once, in order, and next to none passed over (a busy computer)
        assert numbers == sorted(set(numbers)) and numbers[-1] - numbers[0] <= 22, numbers
        assert c.frame(100, 5000)[:2] == (100, 56) and c.frame(9999, 9999)[:2] == (1920, 1080)
