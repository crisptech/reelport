"""Cameras and microphones (interface version 16).

The tests without a device run always. Those that open the PC's own camera or microphone run only with
REELPORT_CAMERA_TESTS=1 (the camera light comes on): they keep numbers only, never a picture or a sound. Microphone
timing is checked on the loopback capture (what the default output plays; silence is enough), which needs no
microphone."""
from __future__ import annotations

import ctypes
import itertools
import os
import statistics
import sys
import time

import pytest

import reelport as rp

psutil = pytest.importorskip("psutil")
LIVE = os.environ.get("REELPORT_CAMERA_TESTS") == "1"
windows = sys.platform == "win32"
live = pytest.mark.skipif(not LIVE, reason="opens the PC's camera and microphone: set REELPORT_CAMERA_TESTS=1")


@pytest.fixture(autouse=True)
def nothing_left_open():
    yield
    assert rp.debug_capture() == {"cameras": 0, "camera_threads": 0, "mics": 0, "mic_threads": 0}


def test_the_interface_is_version_16_with_its_codes_and_options():
    assert rp.api_version() >= 16
    assert (rp.Code.BUSY, rp.Code.DENIED, rp.Code.GONE) == (-17, -18, -19)
    assert ctypes.sizeof(rp._CameraOptions) == 40
    # the clock frame and sound times are on is perf_counter's
    assert abs(rp.clock() - time.perf_counter()) < 0.01


@pytest.mark.skipif(windows, reason="Windows shows a camera in a window")
def test_off_windows_a_camera_plays_without_a_window_and_a_window_is_refused():
    assert isinstance(rp.cameras(), list)          # whatever there is; none is no error
    with pytest.raises(rp.ReelportError) as e:
        rp.Camera("reelport:pattern", hwnd=7)
    assert e.value.code == rp.Code.DEVICE and "without one" in e.value.message


def test_the_test_pattern_plays_and_hands_over_its_pictures_on_every_system():
    with rp.Camera("reelport:pattern", width=1280, height=720, flags=rp.Camera.HIDDEN) as c:
        end = time.perf_counter() + 6
        while (c.state() != rp.State.PLAYING or c.stats()["frames"] < 20) and time.perf_counter() < end:
            time.sleep(0.02)
        assert c.state() == rp.State.PLAYING
        s = c.stats()
        assert (s["width"], s["height"], s["fps"], s["gaps"], s["error"]) == (1280, 720, 30.0, 0, None) and s["frames"] >= 20
        # frame n is timed at n / 30 s of the clock Python reads too
        times = [t for t, _, _ in c.log()]
        assert len(times) >= 15 and all(abs(t * 30 - round(t * 30)) < 1e-3 for t in times)
        assert all(abs((b - a) * 30 - 1) < 1e-3 for a, b in itertools.pairwise(times))
        assert abs(times[-1] - time.perf_counter()) < 0.5
        p = c.snapshot()
        green = p.bgra[1::4]
        assert (p.width, p.height) == (1280, 720) and len(green) == 1280 * 720 and min(green) < 40 and max(green) > 200


def test_a_camera_that_does_not_exist_is_not_found_in_plain_words():
    with pytest.raises(rp.ReelportError) as e:
        rp.Camera(r"\\?\usb#vid_0000&pid_0000#no-such-camera#{e5323777-f976-4f5b-9b55-b94699c46e44}\global" if windows else "/dev/video63")
    assert e.value.code == rp.Code.NOT_FOUND
    assert "isn't connected" in e.value.message
    with pytest.raises(rp.ReelportError) as e:
        rp.camera_formats("")
    assert e.value.code == rp.Code.ARG


def sound_server() -> None:
    try:
        rp.mics()
    except rp.ReelportError as e:
        if windows:
            raise
        pytest.skip(f"no sound server: {e.message}")


@pytest.fixture
def silence_playing(tmp_path):
    """Silence played on the default output: Windows' loopback capture hands over nothing while no app renders
    (0 frames a second here then; 48,000 while this plays), so the test can't lean on another app's sound. A sound
    server's outputs record as silence by themselves."""
    if not windows:
        sound_server()
        yield
        return
    import wave
    import winsound
    wav = tmp_path / "silence.wav"
    with wave.open(str(wav), "wb") as w:
        w.setnchannels(2)
        w.setsampwidth(2)
        w.setframerate(48000)
        w.writeframes(bytes(48000 * 4 * 5))
    winsound.PlaySound(str(wav), winsound.SND_FILENAME | winsound.SND_ASYNC)
    time.sleep(0.3)
    yield
    winsound.PlaySound(None, 0)


def test_the_loopback_capture_runs_at_its_rate_on_the_performance_counter(silence_playing):
    with rp.Mic(loopback=True) as m:
        s = m.stats()
        assert s["loopback"] and s["rate"] >= 8000 and s["channels"] >= 1
        t0 = time.perf_counter()
        m.read(10 * m.rate)                       # what came while opening
        time.sleep(1.0)
        data, first = m.read(10 * m.rate)
        frames = len(data) // m.channels
        # a second of sound, give or take the device's packets
        assert 0.8 * m.rate < frames < 1.25 * m.rate, frames
        assert abs(first - t0) < 0.3, first - t0
        peak, rms = m.level()
        assert 0.0 <= rms <= peak <= 1.0
        assert m.stats()["error"] is None


def test_a_closed_microphone_or_camera_handle_is_refused():
    sound_server()
    m = rp.Mic(loopback=True)
    h = m.handle
    m.close()
    assert rp.lib().rp_mic_close(h) == rp.Code.HANDLE
    assert rp.lib().rp_camera_close(h) == rp.Code.HANDLE
    assert rp.lib().rp_mic_level(h, None, None) == rp.Code.HANDLE


def first_camera() -> str:
    cams = rp.cameras()
    if not cams:
        pytest.skip("no camera on this PC")
    return cams[0]["id"]


def lit_mean(p: rp.Picture) -> float:
    return statistics.fmean(p.bgra[0::97])


@live
def test_the_camera_shows_frames_through_the_renderer():
    cid = first_camera()
    formats = rp.camera_formats(cid)
    assert formats and all(f["path"] in ("direct", "repacked", "decoded") for f in formats)
    t = time.perf_counter()
    with rp.Camera(cid, flags=rp.Camera.HIDDEN) as c:
        assert time.perf_counter() - t < 3.0
        end = time.perf_counter() + 6
        while c.state() != rp.State.PLAYING and time.perf_counter() < end:
            time.sleep(0.02)
        assert c.state() == rp.State.PLAYING
        time.sleep(1.0)
        s = c.stats()
        assert s["frames"] > 0 and s["shown"] == s["frames"] and s["error"] is None
        assert 0 < s["first_frame_ms"] <= s["first_shown_ms"] < 6000
        log = c.log()
        assert log and all(t0 <= a <= sh for t0, a, sh in log if sh), log[:3]
        # frame times are performance-counter seconds of the last second or so
        assert abs(log[-1][0] - time.perf_counter()) < 1.0
        p = c.snapshot()
        assert (p.width, p.height) == (s["width"] & ~1, s["height"] & ~1) and len(p.bgra) == p.width * p.height * 4


@live
def test_frames_are_never_shown_with_presenting_switched_off():
    # the control for the test above: the shown count and the playing state come from presents
    with rp.Camera(first_camera(), flags=rp.Camera.HIDDEN | rp.Camera.TEST_NO_PRESENT) as c:
        time.sleep(2.0)
        s = c.stats()
        assert s["frames"] > 0 and s["shown"] == 0 and c.state() == rp.State.OPENING


@live
@pytest.mark.parametrize("subtype,path,output", [("NV12", "direct", "NV12"), ("YUY2", "repacked", "YUY2"), ("MJPG", "decoded", "NV12")])
def test_each_format_kind_reaches_the_screen(subtype, path, output):
    cid = first_camera()
    if not any(f["subtype"] == subtype for f in rp.camera_formats(cid)):
        pytest.skip(f"the camera offers no {subtype}")
    with rp.Camera(cid, subtype=subtype, flags=rp.Camera.HIDDEN) as c:
        s = c.stats()
        assert (s["subtype"], s["path"], s["output"]) == (subtype, path, output)
        p = c.snapshot()
        end = time.perf_counter() + 6
        while c.stats()["shown"] == 0 and time.perf_counter() < end:
            time.sleep(0.05)
        assert c.stats()["shown"] > 0
        # a picture, not a black or a flat one (a dark room still gives some light and noise)
        assert lit_mean(p) > 3 and max(p.bgra[0::97]) > 20


@live
def test_a_format_the_camera_does_not_offer_is_refused_never_a_near_one():
    cid = first_camera()
    with pytest.raises(rp.ReelportError) as e:
        rp.Camera(cid, width=801, height=599, flags=rp.Camera.HIDDEN)
    assert e.value.code == rp.Code.UNSUPPORTED and "801x599" in e.value.message
    with pytest.raises(rp.ReelportError) as e:
        rp.Camera(cid, fps=1000.0, flags=rp.Camera.HIDDEN)
    assert e.value.code == rp.Code.UNSUPPORTED and "1000 fps" in e.value.message


@live
def test_the_microphone_gives_its_level_and_sound_on_the_counter():
    if not rp.mics():
        pytest.skip("no microphone")
    with rp.Mic() as m:
        time.sleep(1.0)
        s = m.stats()
        assert s["frames"] > 0.7 * s["rate"] and s["error"] is None
        assert 0 <= s["delay_ms"] < 500
        peak, rms = m.level()
        assert 0.0 <= rms <= peak <= 1.0
        data, first = m.read(4 * m.rate)
        assert len(data) // m.channels > 0.7 * m.rate and abs(first - time.perf_counter()) < 2.5


def counts() -> tuple[int, int]:
    p = psutil.Process()
    return p.num_handles(), p.num_threads()


@live
def test_fifty_opens_and_closes_leave_no_handles_or_threads():
    cid = first_camera()
    for kind in ("camera", "mic", "loopback"):
        if kind == "mic" and not rp.mics():
            continue
        # one round first: Media Foundation and the graphics driver keep what they load once
        opener = {"camera": lambda: rp.Camera(cid, flags=rp.Camera.HIDDEN), "mic": rp.Mic, "loopback": lambda: rp.Mic(loopback=True)}[kind]
        x = opener()
        if kind == "camera":
            x.snapshot()
        x.close()
        time.sleep(0.5)
        before = counts()
        for _ in range(50):
            t = time.perf_counter()
            x = opener()
            if kind == "camera":
                x.snapshot()           # a frame came: the reader and the renderer ran
            x.close()
            assert time.perf_counter() - t < 10, f"{kind}: an open and close took {time.perf_counter() - t:.1f} s"
            assert rp.debug_capture() == {"cameras": 0, "camera_threads": 0, "mics": 0, "mic_threads": 0}
        time.sleep(1.0)
        after = counts()
        print(f"{kind}: handles {before[0]} -> {after[0]}, threads {before[1]} -> {after[1]}")
        assert after[0] - before[0] <= 10, (kind, before, after)
        assert after[1] - before[1] <= 2, (kind, before, after)


@live
def test_the_camera_draws_into_the_hosts_window():
    tk = pytest.importorskip("tkinter")
    root = tk.Tk()
    try:
        root.geometry("480x270+60+60")
        root.update()
        hwnd = root.winfo_id()
        with rp.Camera(first_camera(), hwnd=hwnd) as c:
            end = time.perf_counter() + 6
            while c.stats()["shown"] < 5 and time.perf_counter() < end:
                root.update()
                time.sleep(0.02)
            s = c.stats()
            assert s["hwnd"] == hwnd and s["shown"] >= 5 and s["error"] is None
    finally:
        root.destroy()
