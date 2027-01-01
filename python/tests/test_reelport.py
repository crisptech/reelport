"""reelport's Python package on real playback of the small test files (hidden windows, muted)."""
from __future__ import annotations

import ctypes
import re
import subprocess
import sys
import threading
import time
from ctypes import wintypes
from pathlib import Path
from unittest.mock import MagicMock

import pytest

import reelport as rp

ROOT = Path(__file__).resolve().parents[2]
FX = ROOT / "reelport" / "fixtures"
T64 = FX / "t64.mkv"
T64MP4 = FX / "t64.mp4"
SOUND = FX / "s64.flac"
B64 = FX / "b64.mp4"
WAIT = 10.0
_KEEP: list = []

# Windows' own windows, which the tests marked `windows` look at; elsewhere the rest of the file still runs
WINDLL = ctypes.windll if sys.platform == "win32" else MagicMock()
windows = pytest.mark.skipif(sys.platform != "win32", reason="looks at a window of Windows")
user32 = WINDLL.user32
user32.GetParent.restype = wintypes.HWND
user32.GetParent.argtypes = [wintypes.HWND]
user32.GetWindow.restype = wintypes.HWND
user32.GetWindow.argtypes = [wintypes.HWND, ctypes.c_uint]
user32.GetAncestor.restype = wintypes.HWND
user32.GetAncestor.argtypes = [wintypes.HWND, ctypes.c_uint]
user32.GetWindowRect.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.RECT)]
user32.GetClientRect.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.RECT)]
user32.ClientToScreen.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.POINT)]
user32.IsWindowVisible.argtypes = [wintypes.HWND]
user32.MonitorFromWindow.restype = wintypes.HMONITOR
user32.MonitorFromWindow.argtypes = [wintypes.HWND, wintypes.DWORD]


class MONITORINFO(ctypes.Structure):
    _fields_ = [("cbSize", wintypes.DWORD), ("rcMonitor", wintypes.RECT), ("rcWork", wintypes.RECT), ("dwFlags", wintypes.DWORD)]


def rect(hwnd: int, client: bool = False) -> tuple[int, int, int, int]:
    r = wintypes.RECT()
    (user32.GetClientRect if client else user32.GetWindowRect)(hwnd, ctypes.byref(r))
    return r.left, r.top, r.right - r.left, r.bottom - r.top


def until(f, timeout: float = WAIT) -> bool:
    end = time.monotonic() + timeout
    while time.monotonic() < end:
        if f():
            return True
        time.sleep(0.01)
    return bool(f())


def player(path: Path | None = T64, **kw) -> rp.Player:
    kw.setdefault("hidden", True)
    kw.setdefault("muted", True)
    return rp.Player(path, **kw)


@pytest.fixture(autouse=True)
def nothing_left_alive():
    yield
    # every test closes what it opened: no session, playback, thread or window may be left
    assert until(lambda: rp.debug_live() == {"sessions": 0, "playbacks": 0, "threads": 0, "windows": 0}, 5), rp.debug_live()


def test_every_function_in_the_header_is_exported_and_the_structs_match():
    header = (ROOT / "reelport" / "reelport.h").read_text()
    names = sorted(set(re.findall(r"\b(rp_[a-z_]+)\s*\(", header)) - {"rp_event_cb", "rp_frame_cb"})
    missing = [n for n in names if not hasattr(rp.lib(), n)]
    assert not missing and len(names) >= 50, missing
    assert ctypes.sizeof(rp._Options) == 72 and ctypes.sizeof(rp._Event) == 24 + rp.EVENT_TEXT
    assert ctypes.sizeof(rp._VisualColours) == 28
    assert rp.api_version() == 19
    assert ctypes.sizeof(rp._Frame) == 48
    # the control: a name that is not there is reported missing
    assert not hasattr(rp.lib(), "rp_not_a_function")


def test_a_video_file_plays_with_its_tracks_chapters_and_info():
    with player() as p:
        assert p.wait_state(rp.State.PLAYING) == rp.State.PLAYING
        tracks = p.tracks()
        assert [(t.kind, t.id, t.codec, t.language, t.name, t.selected) for t in tracks] == [
            (rp.TrackKind.VIDEO, 1, "H.264", "und", "", True),
            (rp.TrackKind.SOUND, 2, "FLAC", "eng", "Main tone", True),
            (rp.TrackKind.SOUND, 3, "FLAC", "fra", "Second tone", False),
        ]
        # the stored format as ffprobe names it (yuv420p, no matrix named); sound tracks leave it empty
        assert [(t.pix_fmt, t.color_space) for t in tracks] == [("yuv420p", "unknown"), ("", ""), ("", "")]
        assert [(c.title, round(c.start, 3), round(c.end, 3)) for c in p.chapters()] == [("Opening", 0, 0.5), ("Middle part", 0.5, 1.0), ("End", 1.0, 1.5)]
        info = p.media_info()
        assert (info["container"], info["title"], round(info["duration"], 2)) == ("Matroska", "Test Card", 1.5)
        assert ["ARTIST", "Pure Tech"] in info["tags"]
        assert p.wait_state(rp.State.ENDED) == rp.State.ENDED
        st = p.stats()
        assert st["shown"] >= 40 and st["ended"] and st["width"] == 64


def test_mp4_chapters_from_the_chapter_track():
    with player(T64MP4) as p:
        assert p.wait_state(rp.State.PLAYING) == rp.State.PLAYING
        assert [c.title for c in p.chapters()] == ["Opening", "Middle part", "End"]
        assert [t.name for t in p.tracks() if t.kind == rp.TrackKind.SOUND] == ["Main tone", "Second tone"]


@pytest.mark.sound_output
def test_a_sound_file_plays_and_refuses_what_needs_a_picture():
    with player(SOUND) as p:
        assert p.wait_state(rp.State.PLAYING) == rp.State.PLAYING
        with pytest.raises(rp.ReelportError) as e:
            p.frame_step(1)
        assert e.value.code == rp.Code.UNSUPPORTED
        with pytest.raises(rp.ReelportError) as e:
            p.snapshot()
        assert e.value.code == rp.Code.UNSUPPORTED
        assert until(lambda: p.position > 0.1)


def test_events_come_in_order_and_none_is_missed():
    with player(paused=True) as p:
        seen = []
        end = time.monotonic() + WAIT
        while time.monotonic() < end and rp.EventKind.EOF not in [e.kind for e in seen]:
            ev = p.next_event(0.2)
            if ev and ev.kind != rp.EventKind.TICK:
                seen.append(ev)
            if ev and ev.state == rp.State.PAUSED:
                p.play()
        kinds = [(rp.EventKind(e.kind).name, e.code) for e in seen]
        # opening, paused at the first picture, the tracks, playing, ended and the end
        assert kinds[:2] == [("STATE", rp.State.OPENING), ("STATE", rp.State.PAUSED)], kinds
        assert ("TRACKS", 0) in kinds and ("STATE", rp.State.PLAYING) in kinds, kinds
        assert kinds[-2:] == [("STATE", rp.State.ENDED), ("EOF", 0)], kinds


def test_ticks_while_playing():
    with player(B64) as p:
        ticks = []
        end = time.monotonic() + 1.6
        while time.monotonic() < end:
            ev = p.next_event(0.1)
            if ev and ev.kind == rp.EventKind.TICK:
                ticks.append(ev.a)
        assert len(ticks) >= 3 and ticks == sorted(ticks), ticks


def test_pause_seek_step_and_stop():
    with player() as p:
        assert p.wait_state(rp.State.PLAYING) == rp.State.PLAYING
        p.pause()
        assert p.wait_state(rp.State.PAUSED) == rp.State.PAUSED
        p.seek(1.0)
        assert until(lambda: abs(p.stats()["shown_pts"] - 1.0) < 1e-3)
        p.frame_step(1)
        assert until(lambda: abs(p.stats()["shown_pts"] - (1.0 + 1 / 30)) < 1e-3), p.stats()["shown_pts"]
        p.frame_step(-1)
        assert until(lambda: abs(p.stats()["shown_pts"] - 1.0) < 1e-3), p.stats()["shown_pts"]
        p.seek(0.7, exact=False)
        # the keyframe at or before 0.7 s (every 15 frames: 0.5 s)
        assert until(lambda: abs(p.stats()["shown_pts"] - 0.5) < 1e-3), p.stats()["shown_pts"]
        p.stop()
        assert p.wait_state(rp.State.STOPPED) == rp.State.STOPPED
        assert until(lambda: p.position == 0.0)
        p.play()
        assert p.wait_state(rp.State.PLAYING) == rp.State.PLAYING


def test_sound_controls_and_their_ranges():
    with player(SOUND) as p:
        p.speed = 1.53
        assert p.speed == 1.55
        p.volume = 0.5
        p.muted = False
        assert (p.volume, p.muted) == (0.5, False)
        p.eq_preset("rock")
        on, _pre, bands = p.eq_get()
        assert on and bands == rp.eq_presets()["rock"][1]
        assert len(rp.eq_presets()) == 14 and rp.eq_bands() == [60, 170, 310, 600, 1000, 3000, 6000, 12000, 14000, 16000]
        for bad in (lambda: setattr(p, "speed", 4.5), lambda: setattr(p, "speed", 0.2), lambda: setattr(p, "volume", 2.5), lambda: p.seek(-1), lambda: p.seek(float("nan")),
                    lambda: p.eq_set(True, 0, [25] + [0] * 9)):
            with pytest.raises(rp.ReelportError) as e:
                bad()
            assert e.value.code == rp.Code.ARG
        # the settings carry over to the next file loaded
        p.load(B64, paused=True)
        assert p.wait_state(rp.State.PAUSED) == rp.State.PAUSED
        assert (p.speed, p.volume, p.eq_get()[0]) == (1.55, 0.5, True)
        assert p.stats()["speed"] == 1.55


def test_speed_moves_the_clock_at_that_speed():
    with player(T64) as p:
        assert p.wait_state(rp.State.PLAYING) == rp.State.PLAYING
        p.pause()
        p.seek(0.0)
        p.speed = 2.0
        assert until(lambda: p.position == 0.0)
        p.play()
        assert until(lambda: p.position > 0.2)  # on Linux the sound took up to 0.3 s to start
        a, ta = p.position, time.perf_counter()
        time.sleep(0.4)
        b, tb = p.position, time.perf_counter()
        rate = (b - a) / (tb - ta)
        assert 1.8 < rate < 2.2, rate


@pytest.mark.sound_output
def test_sound_track_selection():
    with player() as p:
        assert p.wait_state(rp.State.PLAYING) == rp.State.PLAYING
        p.select_track(rp.TrackKind.SOUND, 3)
        assert until(lambda: p.stats()["sound_track"] == 3)
        assert [t.id for t in p.tracks() if t.selected] == [1, 3]
        assert "FLAC" in p.stats()["sound"]
        with pytest.raises(rp.ReelportError) as e:
            p.select_track(rp.TrackKind.SOUND, 9)
        assert e.value.code == rp.Code.NOT_FOUND
        evs = [e.kind for e in p.events(timeout=0.3)]
        assert evs.count(rp.EventKind.TRACKS) >= 2


def test_video_track_selection_restarts_at_the_position():
    with player(paused=True) as p:
        assert p.wait_state(rp.State.PAUSED) == rp.State.PAUSED
        p.seek(1.0)
        assert until(lambda: abs(p.position - 1.0) < 1e-3)
        hwnd = p.window
        p.select_track(rp.TrackKind.VIDEO, 1)
        assert p.wait_state(rp.State.PAUSED, rp.State.ERROR) == rp.State.PAUSED
        assert until(lambda: abs(p.stats()["shown_pts"] - 1.0) < 1e-3), p.stats()["shown_pts"]
        assert p.window == hwnd


def nv12_to_bgra(y: bytes, uv: bytes, w: int, h: int) -> bytes:
    """BT.601, limited range: the reference the snapshot is checked against (written separately from the DLL's)."""
    np = pytest.importorskip("numpy")

    Y = (np.frombuffer(y, np.uint8).reshape(h, w).astype(np.float64) - 16) / 219
    C = np.frombuffer(uv, np.uint8).reshape(h // 2, w // 2, 2).astype(np.float64)
    C = (C.repeat(2, 0).repeat(2, 1) - 128) / 224
    cb, cr = C[..., 0], C[..., 1]
    r = Y + 1.402 * cr
    b = Y + 1.772 * cb
    g = (Y - 0.299 * r - 0.114 * b) / 0.587
    out = np.stack([b, g, r, np.ones_like(r)], -1)
    return (np.clip(np.round(out * 255), 0, 255)).astype(np.uint8).tobytes()


def test_snapshot_matches_the_decoded_frame():
    np = pytest.importorskip("numpy")

    frames = []
    CB = ctypes.CFUNCTYPE(ctypes.c_int32, ctypes.c_void_p, ctypes.c_uint32, ctypes.c_double, ctypes.POINTER(ctypes.c_uint8), ctypes.c_size_t, ctypes.c_uint32, ctypes.c_uint32)

    def got(ctx, i, pts, data, n, w, h):
        frames.append((w, h, ctypes.string_at(data, n)))
        return 0

    f = rp.lib().rp_decode_frames
    f.argtypes = [rp._wide, ctypes.c_double, ctypes.c_uint32, ctypes.c_uint32, CB, ctypes.c_void_p]
    f.restype = ctypes.c_int32
    assert f(str(T64), 1.0, 1, 0, CB(got), None) == 1
    w, h, nv12 = frames[0]
    ref = nv12_to_bgra_bilinear(nv12[: w * h], nv12[w * h:], w, h).reshape(-1)
    blocky = np.frombuffer(nv12_to_bgra(nv12[: w * h], nv12[w * h:], w, h), np.uint8).astype(int)
    with player(paused=True, start=1.0) as p:
        assert p.wait_state(rp.State.PAUSED) == rp.State.PAUSED
        assert until(lambda: abs(p.stats()["shown_pts"] - 1.0) < 1e-3)
        sw, sh, px = p.snapshot()
    assert (sw, sh, len(px)) == (64, 48, 64 * 48 * 4)
    got_px = np.frombuffer(px, np.uint8).astype(int)
    assert np.abs(got_px - ref).mean() <= 0.25, np.abs(got_px - ref).mean()
    # the controls: colours repeated over their blocks, and red and blue swapped, must fail the same comparison
    assert np.abs(got_px - blocky).mean() > 1.0
    swapped = got_px.reshape(-1, 4)[:, [2, 1, 0, 3]].reshape(-1)
    assert np.abs(swapped - ref).mean() > 10


@windows
@pytest.mark.sound_output
def test_load_keeps_the_window():
    with player(B64) as p:
        hwnd = p.window
        assert hwnd and p.wait_state(rp.State.PLAYING) == rp.State.PLAYING
        p.load(T64)
        assert p.wait_state(rp.State.PLAYING) == rp.State.PLAYING
        assert p.window == hwnd and p.media_info()["title"] == "Test Card"
        p.load(SOUND)
        assert p.wait_state(rp.State.PLAYING) == rp.State.PLAYING
        assert p.window == hwnd
        with pytest.raises(rp.ReelportError) as e:
            p.load(FX / "no-such-file.mkv")
        assert e.value.code == rp.Code.IO


def test_an_empty_session_then_a_file():
    with player(None) as p:
        assert p.state == rp.State.IDLE
        with pytest.raises(rp.ReelportError) as e:
            p.play()
        assert e.value.code == rp.Code.STATE
        p.load(T64, paused=True)
        assert p.wait_state(rp.State.PAUSED) == rp.State.PAUSED


@windows
def test_a_child_window_follows_its_rectangle():
    with player(B64, paused=True) as host:
        parent = host.window
        with player(T64, parent=parent, rect=(8, 4, 32, 24), paused=True) as p:
            child = p.window
            assert child and user32.GetParent(child) == parent
            assert until(lambda: rect(child, True)[2:] == (32, 24)), rect(child, True)
            p.set_rect(0, 0, 40, 30)
            assert until(lambda: rect(child, True)[2:] == (40, 30)), rect(child, True)
            with pytest.raises(rp.ReelportError) as e:
                p.fullscreen = True
            assert e.value.code == rp.Code.UNSUPPORTED
            assert p.wait_state(rp.State.PAUSED) == rp.State.PAUSED


@windows
def test_full_screen_and_back():
    with player(paused=True) as p:
        hwnd = p.window
        before = rect(hwnd)
        p.fullscreen = True
        mi = MONITORINFO(cbSize=ctypes.sizeof(MONITORINFO))
        user32.GetMonitorInfoW(user32.MonitorFromWindow(hwnd, 2), ctypes.byref(mi))
        m = mi.rcMonitor
        assert until(lambda: rect(hwnd) == (m.left, m.top, m.right - m.left, m.bottom - m.top)), (rect(hwnd), m.right)
        assert p.fullscreen
        p.fullscreen = False
        assert until(lambda: rect(hwnd) == before), (rect(hwnd), before)
        assert not user32.IsWindowVisible(hwnd)


@windows
def test_overlay_window_over_the_video():
    with player(paused=True) as p:
        hwnd = p.window
        p.set_overlay(0, 20, 64, 20)
        assert until(lambda: p.overlay_window != 0)
        ov = p.overlay_window
        pt = wintypes.POINT(0, 20)
        user32.ClientToScreen(hwnd, ctypes.byref(pt))
        assert until(lambda: rect(ov) == (pt.x, pt.y, 64, 20)), (rect(ov), pt.x, pt.y)
        assert user32.GetWindow(ov, 4) == user32.GetAncestor(hwnd, 2)  # GW_OWNER: the video's top-level window
        assert not user32.IsWindowVisible(ov)  # hidden test windows stay hidden


@windows
def test_handover_reaches_a_session_that_takes_them():
    assert not rp.handover(T64, 500)
    with player(None, accept_handover=True) as p:
        assert until(lambda: p.window != 0)
        assert rp.handover(T64, 2000)
        evs = [e for e in p.events(timeout=0.5) if e.kind == rp.EventKind.HANDOVER]
        assert [e.text for e in evs] == [str(T64)]


WM_KEYDOWN, WM_MOUSEMOVE, WM_LBUTTONDBLCLK, WM_MOUSEWHEEL, WM_CONTEXTMENU, WM_DROPFILES = 0x100, 0x200, 0x203, 0x20A, 0x7B, 0x233
user32.PostMessageW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
user32.IsWindow.argtypes = [wintypes.HWND]
kernel32 = WINDLL.kernel32
kernel32.GlobalAlloc.restype = ctypes.c_void_p
kernel32.GlobalAlloc.argtypes = [wintypes.UINT, ctypes.c_size_t]
kernel32.GlobalLock.restype = ctypes.c_void_p
kernel32.GlobalLock.argtypes = [ctypes.c_void_p]
kernel32.GlobalUnlock.argtypes = [ctypes.c_void_p]


def post_input(hwnd: int, files: list[str]) -> None:
    """A key (F), a right arrow, a double-click, a wheel notch, the same mouse move twice, a context menu and a
    drop of `files`: what a user does to the window."""
    def lp(x: int, y: int) -> int:
        return (y & 0xFFFF) << 16 | (x & 0xFFFF)
    user32.PostMessageW(hwnd, WM_KEYDOWN, 0x46, 1)
    user32.PostMessageW(hwnd, WM_KEYDOWN, 0x27, 1)
    user32.PostMessageW(hwnd, WM_LBUTTONDBLCLK, 1, lp(10, 12))
    user32.PostMessageW(hwnd, WM_MOUSEWHEEL, (120 << 16), lp(10, 12))
    user32.PostMessageW(hwnd, WM_MOUSEMOVE, 0, lp(30, 20))
    user32.PostMessageW(hwnd, WM_MOUSEMOVE, 0, lp(30, 20))  # not moved: no second event
    user32.PostMessageW(hwnd, WM_CONTEXTMENU, hwnd, lp(-1, -1))
    head = 20  # DROPFILES: pFiles, pt (2 LONGs), fNC, fWide
    names = ("\0".join(files) + "\0\0").encode("utf-16-le")
    h = kernel32.GlobalAlloc(0x0042, head + len(names))  # GHND: moveable, zeroed
    p = kernel32.GlobalLock(h)
    ctypes.memmove(p, (ctypes.c_uint32 * 5)(head, 0, 0, 0, 1), head)
    ctypes.memmove(p + head, names, len(names))
    kernel32.GlobalUnlock(h)
    user32.PostMessageW(hwnd, WM_DROPFILES, h, 0)  # the window's DragFinish frees it


def inputs(p: rp.Player, timeout: float = 0.6) -> list[tuple]:
    return [(rp.Input(e.code).name, e.a, e.b, e.text) for e in p.events(timeout=timeout) if e.kind == rp.EventKind.INPUT]


@windows
def test_host_input_comes_as_events_and_esc_leaves_full_screen_only():
    if any(user32.GetAsyncKeyState(k) & 0x8000 for k in (0x10, 0x11, 0x12)):  # the window reads these from the real keyboard
        pytest.skip("Shift, Ctrl or Alt is held down on this PC, so the keys would mean something else")
    files = [str(T64), str(SOUND)]
    with player(paused=True, host_input=True) as p:
        hwnd = p.window
        assert p.wait_state(rp.State.PAUSED) == rp.State.PAUSED
        list(p.events(timeout=0.2))
        post_input(hwnd, files)
        got = inputs(p)
        assert got == [("KEY", 0x46, 0, ""), ("KEY", 0x27, 0, ""), ("DOUBLE_CLICK", 10, 12, ""), ("WHEEL", 1.0, 0, ""),
                       ("MOUSE_MOVE", 30, 20, ""), ("MENU", -1, -1, ""), ("DROP", 0, 0, files[0]), ("DROP", 0, 0, files[1])], got
        # Esc outside full screen is a key for the host, and the window stays open
        user32.PostMessageW(hwnd, WM_KEYDOWN, 0x1B, 1)
        assert inputs(p) == [("KEY", 0x1B, 0, "")]
        assert p.is_open
        # full screen on, then Esc: the window leaves it by itself and says so; no key event
        p.fullscreen = True
        assert inputs(p) == [("FULLSCREEN", 1, 0, "")]
        user32.PostMessageW(hwnd, WM_KEYDOWN, 0x1B, 1)
        assert inputs(p) == [("FULLSCREEN", 0, 0, "")]
        assert not p.fullscreen and p.is_open
        # Space: the window plays by itself, no key event
        user32.PostMessageW(hwnd, WM_KEYDOWN, 0x20, 1)
        assert p.wait_state(rp.State.PLAYING, rp.State.ENDED) in (rp.State.PLAYING, rp.State.ENDED)
        assert not [i for i in inputs(p) if i[0] == "KEY"]


@windows
def test_without_host_input_no_input_events_and_esc_closes():
    # the control for the test above: the same input on a window without the flag gives no INPUT event
    with player(paused=True) as p:
        hwnd = p.window
        assert p.wait_state(rp.State.PAUSED) == rp.State.PAUSED
        post_input(hwnd, [str(T64)])
        assert inputs(p) == []
        user32.PostMessageW(hwnd, WM_KEYDOWN, 0x1B, 1)
        assert p.wait(5.0) and not p.is_open  # Esc closes, as before


def test_adopt_takes_over_a_session_opened_through_the_dll():
    o = rp._Options(size=ctypes.sizeof(rp._Options), flags=rp.Flag.HIDDEN | rp.Flag.START_MUTED | rp.Flag.START_PAUSED, volume=1.0)
    h = rp.lib().rp_open(str(T64), ctypes.byref(o))
    p = rp.Player.adopt(h)
    try:
        assert p.wait_state(rp.State.PAUSED) == rp.State.PAUSED and p.muted
    finally:
        p.close()
    with pytest.raises(rp.ReelportError):
        rp.Player.adopt(h)  # the control: a closed handle is refused


@pytest.mark.sound_output
def test_sound_outputs_and_switching():
    devs = rp.devices()
    assert sum(d["default"] for d in devs) <= 1
    if not devs:
        pytest.skip("no sound output on this machine")
    with player(SOUND) as p:
        assert p.wait_state(rp.State.PLAYING) == rp.State.PLAYING
        target = next(d for d in devs if d["default"]) if any(d["default"] for d in devs) else devs[0]
        p.device = target["id"]
        evs = []
        assert until(lambda: evs.extend(e for e in p.events(timeout=0.1) if e.kind == rp.EventKind.DEVICE) or bool(evs))
        assert evs[0].text == target["id"] and p.device == target["id"]
        assert until(lambda: p.state == rp.State.PLAYING and p.position > 0.1)
        with pytest.raises(rp.ReelportError) as e:
            p.device = "not a device"
        assert e.value.code == rp.Code.NOT_FOUND


def test_a_closed_player_and_made_up_handles():
    p = player()
    p.close()
    p.close()
    with pytest.raises(rp.ReelportError) as e:
        p.play()
    assert e.value.code == rp.Code.HANDLE
    for bogus in (0, 1, 12345, 2**63):
        assert rp.lib().rp_play(bogus) == rp.Code.HANDLE
        assert rp.lib().rp_close(bogus) == rp.Code.HANDLE


def test_a_damaged_file_ends_in_error_not_a_hang():
    bad = ROOT / "work" / "pytest" / "damaged.mkv"
    bad.parent.mkdir(parents=True, exist_ok=True)
    data = bytearray(T64.read_bytes())
    data[200:4000] = b"\xff" * 3800
    bad.write_bytes(bytes(data))
    with player(bad) as p:
        assert p.wait_state(rp.State.ERROR, rp.State.PLAYING) in (rp.State.ERROR, rp.State.PLAYING)


def test_calls_from_many_threads_with_closes_under_them():
    players = [player(), player(SOUND)]
    errors: list[BaseException] = []

    def worker(seed: int) -> None:
        import random

        r = random.Random(seed)
        for _ in range(300):
            p = players[r.randrange(len(players))]
            calls = [p.play, p.pause, lambda p=p: p.seek(r.random()), lambda p=p: setattr(p, "speed", 0.5 + r.random()), p.stats, p.tracks,
                     lambda p=p: p.next_event(0.001), lambda p=p: p.eq_set(r.random() < 0.5, 0, [r.uniform(-12, 12) for _ in range(10)]),
                     lambda p=p: p.state]
            try:
                calls[r.randrange(len(calls))]()
            except rp.ReelportError as e:
                if e.code not in (rp.Code.HANDLE, rp.Code.STATE, rp.Code.CLOSED):
                    errors.append(e)
            except BaseException as e:  # noqa: BLE001
                errors.append(e)

    ts = [threading.Thread(target=worker, args=(i,)) for i in range(4)]
    try:
        for t in ts:
            t.start()
        time.sleep(0.3)
        players[0].close()
        for t in ts:
            t.join(timeout=60)
        assert not any(t.is_alive() for t in ts) and not errors, errors
    finally:
        for p in players:
            p.close()


def test_on_event_handler_may_close_its_player():
    done = threading.Event()
    p = player(B64)
    states = []

    def handler(ev: rp.Event) -> None:
        if ev.kind == rp.EventKind.STATE:
            states.append(ev.code)
        if ev.state == rp.State.PLAYING:
            p.close()
            done.set()

    p.on_event(handler)
    assert done.wait(WAIT) and p.closed
    assert rp.State.PLAYING in states


def test_a_c_callback_on_the_event_thread_may_close_its_session():
    lib = rp.lib()
    CB = ctypes.CFUNCTYPE(None, ctypes.c_void_p, ctypes.POINTER(rp._Event))
    lib.rp_set_callback.argtypes = [ctypes.c_void_p, CB, ctypes.c_void_p]
    lib.rp_set_callback.restype = ctypes.c_int32
    p = player(B64)
    h = p.handle
    got = []
    closed = threading.Event()

    def cb(ctx, ev):
        got.append((ev.contents.kind, ev.contents.code))
        if ev.contents.kind == rp.EventKind.STATE and ev.contents.code == rp.State.PLAYING:
            got.append(("close", lib.rp_close(h)))
            closed.set()

    keep = CB(cb)
    # the callback must stay valid until it has returned, even after rp_close from inside it
    _KEEP.append(keep)
    assert lib.rp_set_callback(h, keep, None) == 0
    assert closed.wait(WAIT), got
    assert ("close", 0) in got
    p._h = None  # closed from the callback
    with pytest.raises(rp.ReelportError):
        rp.Player.state.fget(p)


def test_the_interpreter_exits_with_players_open_and_a_handler_running():
    code = (
        f"import sys, time; sys.path.insert(0, {str(ROOT / 'python')!r}); import reelport as rp\n"
        f"p = rp.Player({str(B64)!r}, hidden=True, muted=True); q = rp.Player({str(SOUND)!r}, hidden=True, muted=True)\n"
        "p.on_event(lambda e: time.sleep(0.01)); time.sleep(0.5); print('leaving')\n"
    )
    t0 = time.monotonic()
    r = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, timeout=60, check=False)
    assert r.returncode == 0 and "leaving" in r.stdout, (r.returncode, r.stderr[-400:])
    assert time.monotonic() - t0 < 30


# ---- the visualizer ----------------------------------------------------------------------------------------------
user32.CreateWindowExW.restype = wintypes.HWND
user32.CreateWindowExW.argtypes = [wintypes.DWORD, wintypes.LPCWSTR, wintypes.LPCWSTR, wintypes.DWORD, ctypes.c_int, ctypes.c_int,
                                   ctypes.c_int, ctypes.c_int, wintypes.HWND, wintypes.HMENU, wintypes.HINSTANCE, wintypes.LPVOID]
user32.ShowWindow.argtypes = [wintypes.HWND, ctypes.c_int]
user32.PostMessageW.argtypes = [wintypes.HWND, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]
user32.GetMessageW.argtypes = [ctypes.POINTER(wintypes.MSG), wintypes.HWND, wintypes.UINT, wintypes.UINT]
user32.PostThreadMessageW.argtypes = [wintypes.DWORD, wintypes.UINT, wintypes.WPARAM, wintypes.LPARAM]


class HostWindow:
    """A window of the test's own for the visualizer to draw into: a shown pop-up far off the screen (nothing of it
    is seen, yet Windows counts it visible), made and served on a thread with its own message loop, as a host's."""

    def __init__(self, width: int = 640, height: int = 240):
        self.hwnd = 0
        self._tid = 0
        self._ready = threading.Event()
        self._t = threading.Thread(target=self._run, args=(width, height), daemon=True)
        self._t.start()
        assert self._ready.wait(5) and self.hwnd

    def _run(self, width: int, height: int) -> None:
        self._tid = WINDLL.kernel32.GetCurrentThreadId()
        ex = 0x00000080 | 0x08000000  # WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE
        self.hwnd = user32.CreateWindowExW(ex, "Static", "reelport visualizer test", 0x80000000 | 0x10000000,  # popup, visible
                                           -4000, -4000, width, height, None, None, None, None) or 0
        self._ready.set()
        msg = wintypes.MSG()
        while user32.GetMessageW(ctypes.byref(msg), None, 0, 0) > 0:
            user32.TranslateMessage(ctypes.byref(msg))
            user32.DispatchMessageW(ctypes.byref(msg))

    def show(self, on: bool) -> None:
        user32.ShowWindow(self.hwnd, 4 if on else 0)  # SW_SHOWNOACTIVATE, SW_HIDE

    def close(self) -> None:
        user32.PostMessageW(self.hwnd, 0x0010, 0, 0)  # WM_CLOSE: the Static class's own procedure destroys it
        user32.PostThreadMessageW(self._tid, 0x0012, 0, 0)  # WM_QUIT
        self._t.join(5)


def sine_wav(path: Path, freq: float, seconds: float = 6.0, rate: int = 48000, amp: float = 0.5) -> Path:
    import array
    import math
    import wave

    a = array.array("h")
    for i in range(int(seconds * rate)):
        v = round(amp * 32767 * math.sin(2 * math.pi * freq * i / rate))
        a.extend((v, v))
    with wave.open(str(path), "wb") as w:
        w.setnchannels(2)
        w.setsampwidth(2)
        w.setframerate(rate)
        w.writeframes(a.tobytes())
    return path


def frames_in(p: rp.Player, seconds: float) -> int:
    """Frames the visualizer draws over `seconds` (after a moment for what was asked to take hold)."""
    time.sleep(0.25)
    f0 = p.visual_stats()["frames"]
    time.sleep(seconds)
    return p.visual_stats()["frames"] - f0


def drawn_bar_heights(st: dict, w: int, h: int, px: bytes) -> list[int]:
    """Each bar's height in pixels, read from the picture: per column, the pixels unlike the card's colour."""
    left, top, right, bottom = (round(v) for v in st["inner"])
    n = len(st["centres"])
    pitch = (right - left) / n

    def at(x: int, y: int) -> bytes:
        return px[(y * w + x) * 4:(y * w + x) * 4 + 3]

    card = at(w // 2, max(top - 4, 1))
    heights = [0] * n
    for x in range(left, right):
        i = min(n - 1, int((x - left) / pitch))
        heights[i] = max(heights[i], sum(at(x, y) != card for y in range(top, bottom)))
    return heights


@windows
def test_the_visualizer_needs_attaching_and_checks_its_arguments():
    win = HostWindow()
    try:
        with player(SOUND) as p:
            with pytest.raises(rp.ReelportError) as e:
                p.visual_style(rp.Visual.BARS)
            assert e.value.code == rp.Code.STATE
            with pytest.raises(rp.ReelportError) as e:
                p.visual_attach(0x7FFF0000)
            assert e.value.code == rp.Code.ARG
            p.visual_attach(win.hwnd)
            with pytest.raises(rp.ReelportError) as e:
                p.visual_style(3)
            assert e.value.code == rp.Code.ARG
            with pytest.raises(rp.ReelportError) as e:
                p.visual_colours(None, None, 3)
            assert e.value.code == rp.Code.ARG
            p.visual_colours(rp.VisualColours.from_hex(background="#000000", surface="#101010", border="#202020", bar="#ff0000",
                                                        bar_low="#400000", peak="#ffffff", hot="#ffff00"), None, rp.Theme.LIGHT)
            p.visual_attach(0)
            with pytest.raises(rp.ReelportError) as e:
                p.visual_style(rp.Visual.LEVELS)
            assert e.value.code == rp.Code.STATE
    finally:
        win.close()


@windows
@pytest.mark.sound_output
def test_the_visualizer_shows_a_sine_in_its_band_and_draws_only_while_playing_and_visible(tmp_path):
    wav = sine_wav(tmp_path / "sine1k.wav", 1000.0)
    win = HostWindow()
    try:
        with player(wav) as p:  # muted: the visualizer reads the sound before the volume
            assert p.wait_state(rp.State.PLAYING) == rp.State.PLAYING
            p.visual_attach(win.hwnd)
            assert until(lambda: p.visual_stats().get("frames", 0) >= 20), p.visual_stats()
            st = p.visual_stats()
            c, b = st["centres"], st["bands_db"]
            k = max(range(len(b)), key=b.__getitem__)
            assert abs(c[k] - 1000.0) < 1e-6, (c[k], b[k])
            assert b[k] - max(b[k - 1], b[k + 1]) >= 30, b[k - 2:k + 3]
            assert abs(b[k] + 6.0) < 1.5, b[k]  # amplitude 0.5 is -6 dB
            # what was drawn: the tallest bar of the picture is the 1 kHz one, its neighbours far lower
            w, h, px = p.visual_snapshot()
            assert (w, h) == (640, 240)
            heights = drawn_bar_heights(p.visual_stats(), w, h, px)
            tallest = max(range(len(heights)), key=heights.__getitem__)
            assert tallest == k and heights[k] - max(heights[k - 1], heights[k + 1]) >= 60, heights
            # the control: graded against the 100 Hz bar, the same picture fails
            k100 = min(range(len(c)), key=lambda i: abs(c[i] - 100.0))
            assert tallest != k100 and heights[k100] < heights[k] / 3
            # paused: nothing drawn; playing again (the control): it draws
            p.pause()
            assert p.wait_state(rp.State.PAUSED) == rp.State.PAUSED
            assert frames_in(p, 0.6) == 0
            p.play()
            assert p.wait_state(rp.State.PLAYING) == rp.State.PLAYING
            assert frames_in(p, 0.6) >= 10
            # hidden (as minimised): nothing drawn; shown again: it draws
            win.show(False)
            assert frames_in(p, 0.6) == 0
            win.show(True)
            assert frames_in(p, 0.6) >= 10
            # levels: both channels at -6 dBFS
            p.visual_style(rp.Visual.LEVELS)
            assert until(lambda: len(p.visual_stats()["levels_db"]) == 2 and all(abs(v + 6.02) < 0.3 for v in p.visual_stats()["levels_db"]))
            # off: nothing drawn
            p.visual_style(rp.Visual.OFF)
            assert frames_in(p, 0.6) == 0
            p.visual_attach(0)
    finally:
        win.close()


# ---- frames for the host, pause at a time, probe and strip (interface version 5) -------------------------------------
kernel32 = WINDLL.kernel32
kernel32.WaitForSingleObject.argtypes = [wintypes.HANDLE, wintypes.DWORD]
kernel32.WaitForSingleObject.restype = wintypes.DWORD


def frames_until(p: rp.Player, done, timeout: float = WAIT) -> list[rp.FrameInfo]:
    """Takes every frame handed over until done(frames taken) holds (or the timeout)."""
    got: list[rp.FrameInfo] = []
    end = time.monotonic() + timeout
    while time.monotonic() < end and not done(got):
        f = p.take_frame()
        if f is None:
            time.sleep(0.003)
            continue
        got.append(f[0])
    return got


def near(a: float, b: float, frames: float = 0.25) -> bool:
    return abs(a - b) < frames / 30


@windows
def test_frames_for_the_host_come_scaled_with_their_time_and_number():
    with player(B64, host_frames=True, paused=True, frames_box=(32, 32)) as p:
        assert p.window == 0
        ev = p.frames_event
        # the event is set when the first frame waits
        assert ev and kernel32.WaitForSingleObject(ev, 10000) == 0
        info, data = p.take_frame()
        assert (info.width, info.height, info.pts, info.seq, len(data)) == (32, 24, 0.0, 1, 32 * 24 * 4)
        assert data[3::4] == b"\xff" * (32 * 24)
        # the control: nothing new, nothing taken
        assert p.take_frame() is None and kernel32.WaitForSingleObject(ev, 0) != 0
        # a bigger box: the frame on show is drawn again, at the video's own size at most
        p.frames_size(1000, 1000)
        got = frames_until(p, lambda g: g)
        assert [(f.width, f.height, f.pts, f.seq) for f in got] == [(64, 48, 0.0, 2)]
        # a buffer too small: told the size, the frame keeps waiting
        p.frames_size(0, 24)
        assert until(lambda: p.take_frame_into(None) is not None)
        small = p.take_frame_into(bytearray(10))
        assert small is not None and not small.copied and (small.width, small.height) == (32, 24)
        full = p.take_frame_into(bytearray(small.nbytes))
        assert full is not None and full.copied and full.seq == small.seq
        assert p.state == rp.State.PAUSED
        for call in (lambda: p.set_rect(0, 0, 10, 10), lambda: setattr(p, "fullscreen", True), lambda: p.set_overlay(0, 0, 4, 4)):
            with pytest.raises(rp.ReelportError) as e:
                call()
            assert e.value.code == rp.Code.UNSUPPORTED
    # the control: a session with a window has no frames for the host
    with player(B64, paused=True) as p:
        assert p.frames_event == 0
        with pytest.raises(rp.ReelportError) as e:
            p.take_frame()
        assert e.value.code == rp.Code.UNSUPPORTED


def test_host_frames_have_the_decoded_frames_colours():
    np = pytest.importorskip("numpy")

    frames = []
    CB = ctypes.CFUNCTYPE(ctypes.c_int32, ctypes.c_void_p, ctypes.c_uint32, ctypes.c_double, ctypes.POINTER(ctypes.c_uint8), ctypes.c_size_t, ctypes.c_uint32, ctypes.c_uint32)

    def got(ctx, i, pts, data, n, w, h):
        frames.append((w, h, ctypes.string_at(data, n)))
        return 0

    f = rp.lib().rp_decode_frames
    f.argtypes = [rp._wide, ctypes.c_double, ctypes.c_uint32, ctypes.c_uint32, CB, ctypes.c_void_p]
    f.restype = ctypes.c_int32
    assert f(str(T64), 1.0, 1, 0, CB(got), None) == 1
    w, h, nv12 = frames[0]
    # the GPU looks colours up between their samples (bilinear, in line with the left pixel), so the reference does
    # the same; each sample repeated over its 2 x 2 block is the control below
    ref = nv12_to_bgra_bilinear(nv12[: w * h], nv12[w * h:], w, h).reshape(-1)
    blocky = np.frombuffer(nv12_to_bgra(nv12[: w * h], nv12[w * h:], w, h), np.uint8).astype(int)
    with player(T64, host_frames=True, paused=True, start=1.0) as p:
        taken = frames_until(p, lambda g: g and near(g[-1].pts, 1.0))
        assert taken and near(taken[-1].pts, 1.0), [x.pts for x in taken]
        p.seek(1.0)
        buf = bytearray(64 * 48 * 4)

        def took_it():
            i = p.take_frame_into(buf)
            return i is not None and i.copied and near(i.pts, 1.0)

        assert until(took_it)
    px = np.frombuffer(bytes(buf), np.uint8).astype(int)
    assert np.abs(px - ref).mean() <= 0.25 and np.abs(px - ref).max() <= 2, (np.abs(px - ref).mean(), np.abs(px - ref).max())
    # the controls: red and blue swapped, and the blocky chroma reference, must fail the same comparison
    assert np.abs(px.reshape(-1, 4)[:, [2, 1, 0, 3]].reshape(-1) - ref).mean() > 10
    assert np.abs(px - blocky).mean() > 1.0


def nv12_to_bgra_bilinear(y: bytes, uv: bytes, w: int, h: int):
    """BT.601 limited range with chroma interpolated between its samples, which lie in line with the left one of their two
    pixels and between two rows (clamped at the edges)."""
    np = pytest.importorskip("numpy")

    Y = (np.frombuffer(y, np.uint8).reshape(h, w).astype(np.float64) - 16) / 219
    C = np.frombuffer(uv, np.uint8).reshape(h // 2, w // 2, 2).astype(np.float64)

    def axis(n, m, aside=0.0):
        t = np.clip((np.arange(n) + 0.5 + aside) / 2 - 0.5, 0, m - 1)
        i0 = np.floor(t).astype(int)
        return i0, np.minimum(i0 + 1, m - 1), t - i0

    y0, y1, fy = axis(h, h // 2)
    x0, x1, fx = axis(w, w // 2, 0.5)
    rows = C[y0] * (1 - fy)[:, None, None] + C[y1] * fy[:, None, None]
    C = (rows[:, x0] * (1 - fx)[None, :, None] + rows[:, x1] * fx[None, :, None] - 128) / 224
    cb, cr = C[..., 0], C[..., 1]
    r = Y + 1.402 * cr
    b = Y + 1.772 * cb
    g = (Y - 0.299 * r - 0.114 * b) / 0.587
    out = np.stack([b, g, r, np.ones_like(r)], -1)
    return np.clip(np.round(out * 255), 0, 255).astype(int)


def test_host_frames_seek_step_speed_and_newest_only():
    with player(T64, host_frames=True, paused=True) as p:
        frames_until(p, lambda g: g)
        # an exact seek to a frame between keyframes (every 15 frames): the keyframe may come first, the frame last
        p.seek(24 / 30)
        got = frames_until(p, lambda g: g and near(g[-1].pts, 0.8))
        assert near(got[-1].pts, 0.8) and all(f.pts <= 0.8 + 1e-6 for f in got), [f.pts for f in got]
        p.frame_step(1)
        assert near(frames_until(p, lambda g: g)[-1].pts, 25 / 30)
        p.frame_step(-1)
        back = frames_until(p, lambda g: g)
        # step back shows only the frame before (no keyframe on the way)
        assert [round(f.pts * 30) for f in back] == [24], [f.pts for f in back]
        # newest only: frames drawn while the host looks away are replaced, the one taken is the newest
        drawn0, skipped0 = p.frames_counts()
        p.seek(0.0)
        p.play()
        time.sleep(0.6)
        drawn, skipped = p.frames_counts()
        f = p.take_frame()
        assert f is not None and f[0].seq >= drawn, (f, drawn)
        assert drawn - drawn0 >= 10 and skipped - skipped0 >= drawn - drawn0 - 3, (drawn - drawn0, skipped - skipped0)
        # 2x: the frames' time runs twice as fast as the wall clock
        p.pause()
        p.seek(0.0)
        frames_until(p, lambda g: g and near(g[-1].pts, 0.0))
        p.speed = 2.0
        t0 = time.monotonic()
        p.play()
        got = frames_until(p, lambda g: g and g[-1].pts >= 1.0, timeout=3)
        wall = time.monotonic() - t0
        assert got and got[-1].pts >= 1.0 and 0.35 < wall < 0.75, (wall, got[-1].pts if got else None)


def test_a_step_on_right_after_opening_shows_the_next_frame():
    # k64-h264.ts has no B-frames, so each picture comes out as it is decoded (the first one was queued as well as
    # shown, and the first step on showed it again); b64.mp4 reorders (the control, right before and after)
    for path in (FX / "k64-h264.ts", B64):
        with player(path, host_frames=True, paused=True) as p:
            first = frames_until(p, lambda g: g)
            assert first, path.name
            p.frame_step(1)
            nxt = frames_until(p, lambda g: g)
            assert nxt and nxt[-1].pts > first[-1].pts + 1e-6, (path.name, first[-1].pts, [f.pts for f in nxt])
            p.frame_step(1)
            then = frames_until(p, lambda g: g)
            assert then and then[-1].pts > nxt[-1].pts + 1e-6, (path.name, [f.pts for f in then])


def settled(p: rp.Player, quiet: float = 0.3) -> rp.FrameInfo | None:
    """The last frame handed over once none has come for `quiet` s (a seek shows its keyframe first)."""
    last, calm, quiet_end = None, time.monotonic() + WAIT, 0.0
    while time.monotonic() < calm:
        f = p.take_frame()
        if f is None:
            if last is not None and time.monotonic() > quiet_end:
                break
            time.sleep(0.003)
            continue
        last, quiet_end = f[0], time.monotonic() + quiet
    return last


@pytest.mark.parametrize("name", ["o64-100.mp4", "o64-100.mkv", "o64-100.flv"])
def test_times_count_from_the_files_start(name):
    # o64-100.*: b64's frames copied by FFmpeg with -output_ts_offset 100 (the file's clock starts at 100 s; ffprobe
    # start_time 100). Opening at 0.5, seeking, stepping, pause_at, the position, the length, the probe and the strip
    # count from the file's start, as b64.mp4 does (the control; before this, 100.5 opened on 100.0 and seeks stayed
    # there)
    for path in (B64, FX / name):
        with player(path, host_frames=True, paused=True, start=0.5) as p:
            f = settled(p)
            assert f is not None and round(f.pts * 30) == 15 and near(p.position, 0.5), (path.name, f and f.pts, p.position)
            assert abs(p.duration - 1.0) < 0.07, (path.name, p.duration)
            p.seek(0.8)
            f = settled(p)
            assert round(f.pts * 30) == 24 and near(p.position, 0.8), (path.name, f.pts, p.position)
            p.frame_step(-1)
            assert round(settled(p).pts * 30) == 23, path.name
            p.seek(0.1)
            settled(p)
            p.pause_at(0.4)
            p.play()
            assert p.wait_state(rp.State.PAUSED) == rp.State.PAUSED
            f = settled(p)
            assert round(f.pts * 30) == 12 and near(p.position, 0.4), (path.name, f.pts, p.position)
        assert abs(rp.probe(path)["duration"] - 1.0) < 0.07, path.name
        assert all(pic.pts < 1.0 for pic in rp.strip(path, 3, 24)), (path.name, [pic.pts for pic in rp.strip(path, 3, 24)])


SLOW_SEEK = 1 << 20  # test switch: each picture on a seek's way to its frame takes 20 ms more


def marks(frames: list[rp.FrameInfo]) -> list[tuple[int, bool]]:
    return [(round(f.pts * 30), f.preview) for f in frames]


def test_host_frames_say_which_are_previews():
    # t64.mkv: a keyframe every 15 frames. Opening at 24/30 and an exact seek to 20/30 show the keyframe at 15/30
    # first, marked a preview, then their frame, not marked; a seek onto a keyframe, a fast seek and a step back show
    # no preview (each picture on the way takes 20 ms more, so the preview is always taken before its frame comes)
    with player(T64, host_frames=True, paused=True, start=24 / 30, flags=SLOW_SEEK) as p:
        got = frames_until(p, lambda g: g and not g[-1].preview)
        assert marks(got) == [(15, True), (24, False)], marks(got)
        for seek, want in (((20 / 30, True), [(15, True), (20, False)]), ((15 / 30, True), [(15, False)]),
                           ((20 / 30, False), [(15, False)])):
            p.seek(*seek)
            got = frames_until(p, lambda g: g and not g[-1].preview)
            got += frames_until(p, lambda g: False, timeout=0.3)
            assert marks(got) == want, (seek, marks(got))
        p.seek(15 / 30)
        frames_until(p, lambda g: g and not g[-1].preview)
        p.frame_step(-1)
        got = frames_until(p, lambda g: g and not g[-1].preview)
        assert marks(got) == [(14, False)], marks(got)
    # an rp_frame of the first interface 5 builds (no flags, 40 octets) is still filled, up to `skipped`
    with player(B64, host_frames=True, paused=True) as p:
        assert until(lambda: p.take_frame_into(None) is not None)
        short = rp._Frame(size=40, flags=7)
        assert rp.lib().rp_frame_take(p.handle, None, 0, ctypes.byref(short)) == rp.Code.BUFFER
        assert (short.width, short.height, short.seq, short.flags) == (64, 48, 1, 7), (short.width, short.seq, short.flags)


def test_a_frame_drawn_before_a_seek_is_not_handed_over_after_it():
    # the host looks away while a seek to 10/30 lands, then seeks to 2/30: the 10/30 frame waiting is withdrawn, so
    # everything taken after the seek is for 2/30 (its keyframe at 0, a preview, then its frame)
    with player(T64, host_frames=True, paused=True) as p:
        settled(p)
        p.seek(10 / 30)
        assert until(lambda: near(p.stats()["seek_landed"], 10 / 30) and p.take_frame_into(None) is not None)
        time.sleep(0.1)
        # the control: before the seek, the 10/30 frame waits to be taken
        waiting = p.take_frame_into(None)
        assert waiting is not None and round(waiting.pts * 30) == 10, waiting
        skipped = p.frames_counts()[1]
        p.seek(2 / 30)
        got = frames_until(p, lambda g: g and not g[-1].preview)
        assert marks(got) in ([(0, True), (2, False)], [(2, False)]), marks(got)
        assert p.frames_counts()[1] >= skipped + 1


def test_a_newer_seek_replaces_one_on_its_way():
    # SLOW_SEEK: seek 28/30 decodes on from the keyframe at 15/30 for about 190 ms (9 pictures, 20 ms each; those
    # nothing refers to are skipped). Seeks to 20/30 and 2/30 come 60 ms into it: 28/30 gives up, 20/30 (queued
    # behind 2/30) is left out, and 2/30 lands as soon as its own pictures are decoded (about 65 ms; it took over
    # 250 before); nothing for 28/30 or 20/30 is handed over after them
    with player(T64, host_frames=True, paused=True, flags=SLOW_SEEK) as p:
        settled(p)
        p.seek(28 / 30)
        time.sleep(0.06)
        t0 = time.monotonic()
        p.seek(20 / 30)
        p.seek(2 / 30)
        got = frames_until(p, lambda g: g and not g[-1].preview)
        ms = (time.monotonic() - t0) * 1000
        got += frames_until(p, lambda g: False, timeout=0.4)
        s = p.stats()
        assert marks(got) == [(0, True), (2, False)], marks(got)
        assert s["superseded"] == 2 and s["seeks"] == 1 and ms < 130, (s["superseded"], s["seeks"], ms)
        assert near(p.position, 2 / 30)
        # the control: the same seek with nothing after it goes all the way, in its 190 ms
        t0 = time.monotonic()
        p.seek(28 / 30)
        got = frames_until(p, lambda g: g and not g[-1].preview)
        ms = (time.monotonic() - t0) * 1000
        assert marks(got) == [(15, True), (28, False)] and ms > 150 and p.stats()["superseded"] == 2, (marks(got), ms)
    # opening at a time gives up the same way: a seek asked while the open decodes on to its frame
    with player(T64, host_frames=True, paused=True, start=28 / 30, flags=SLOW_SEEK) as p:
        first = frames_until(p, lambda g: g)
        assert marks(first) == [(15, True)], marks(first)
        time.sleep(0.06)
        t0 = time.monotonic()
        p.seek(2 / 30)
        got = frames_until(p, lambda g: g and not g[-1].preview)
        ms = (time.monotonic() - t0) * 1000
        got += frames_until(p, lambda g: False, timeout=0.4)
        assert marks(got) == [(0, True), (2, False)] and ms < 130 and p.stats()["superseded"] == 1, (marks(got), ms)


def test_a_seek_past_the_last_picture_shows_it():
    # o64-late.mkv: b64's pictures from 0.5 s to 1.5 s, the sound to 2 s (the file's length): a seek to 1.9 shows the
    # last picture (it showed the keyframe it decoded from); control: a seek inside the pictures lands on its frame
    with player(FX / "o64-late.mkv", host_frames=True, paused=True) as p:
        settled(p)
        p.seek(1.9)
        f = settled(p)
        assert f is not None and abs(f.pts - (0.5 + 29 / 30)) < 1e-3, f and f.pts
        p.seek(1.0)
        assert abs(settled(p).pts - 1.0) < 1e-3


def test_pause_at_stops_on_its_frame_and_a_seek_clears_it():
    with player(T64, host_frames=True, paused=True) as p:
        frames_until(p, lambda g: g)
        p.seek(0.2)
        frames_until(p, lambda g: g and near(g[-1].pts, 0.2))
        p.pause_at(0.6)
        p.play()
        got = frames_until(p, lambda g: g and g[-1].pts >= 0.6 - 1e-6)
        assert p.wait_state(rp.State.PAUSED) == rp.State.PAUSED
        time.sleep(0.3)
        after = frames_until(p, lambda g: False, timeout=0.3)
        assert round(got[-1].pts * 30) == 18 and not after, ([f.pts for f in got[-3:]], [f.pts for f in after])
        assert near(p.position, 0.6)
        # a seek clears it: playing on goes past 0.6 to the end
        p.pause_at(0.9)
        p.seek(0.6)
        p.play()
        assert p.wait_state(rp.State.ENDED) == rp.State.ENDED
        # the control: without pause_at the same play does not stop at 0.6
        p.seek(0.2)
        p.play()
        got = frames_until(p, lambda g: g and g[-1].pts > 0.8)
        assert got[-1].pts > 0.8
    # a window's session takes it too; a sound file does not
    with player(T64, paused=True) as p:
        assert p.wait_state(rp.State.PAUSED) == rp.State.PAUSED
        p.pause_at(0.3)
        p.play()
        assert until(lambda: p.state == rp.State.PAUSED and near(p.stats()["shown_pts"], 0.3)), p.stats()["shown_pts"]
    with player(SOUND) as p:
        with pytest.raises(rp.ReelportError) as e:
            p.pause_at(0.3)
        assert e.value.code == rp.Code.UNSUPPORTED


def test_pause_at_stops_on_its_frame_when_decoding_cant_keep_up():
    """Far behind the clock pictures are left out to catch up, but never the one to pause at."""
    slow_play = 1 << 31  # test switch: each picture takes 20 ms more to decode while playing
    wrong = []
    for frame in range(8, 27, 3):
        with player(T64, host_frames=True, paused=True, speed=4.0, flags=slow_play) as p:
            assert p.wait_state(rp.State.PAUSED) == rp.State.PAUSED
            p.pause_at(frame / 30)
            p.play()
            assert until(lambda at=frame / 30: p.stats()["shown_pts"] >= at - 1e-3 or p.state == rp.State.ENDED)
            assert until(lambda: p.state in (rp.State.PAUSED, rp.State.ENDED))
            got = round(p.stats()["shown_pts"] * 30)
            if got != frame or p.state != rp.State.PAUSED:
                wrong.append((frame, got))
    assert not wrong, wrong


def test_probe_without_a_session():
    m = rp.probe(B64)
    v = [t for t in m["tracks"] if t["kind"] == "video"]
    assert m["container"] == "MP4" and (v[0]["codec"], v[0]["width"], v[0]["height"], v[0]["rotation"]) == ("H.264", 64, 48, 0)
    assert abs(v[0]["fps"] - 30) < 0.01
    for name, turn in (("b64-r90.mp4", 90), ("b64-r180.mp4", 180), ("b64-r270.mkv", -90)):
        assert [t["rotation"] for t in rp.probe(FX / name)["tracks"] if t["kind"] == "video"] == [turn], name
    # the pixel format and matrix as ffprobe names them (ffprobe: k64-col6-vui709.mkv yuv420p smpte170m, the
    # container's Colour over the codec's BT.709; k64-rgb.mkv gbrp gbr, H.264 4:4:4 that FFmpeg decodes); a codec whose
    # headers reelport doesn't read leaves them empty (k64-cfhd.mov), with its stored size; ProRes
    looks = {n: [(t["pix_fmt"], t["color_space"], t["width"], t["playable"]) for t in rp.probe(FX / n)["tracks"]
                 if t["kind"] == "video"] for n in ("k64-col6-vui709.mkv", "k64-rgb.mkv", "k64-cfhd.mov", "k64-prores.mov", "k64.ogv")}
    assert looks == {"k64-col6-vui709.mkv": [("yuv420p", "smpte170m", 64, True)], "k64-rgb.mkv": [("gbrp", "gbr", 64, False)],
                     "k64-cfhd.mov": [("", "", 64, False)],
                     "k64-prores.mov": [("yuv422p10le", "unknown", 64, True)], "k64.ogv": [("yuv420p", "unknown", 64, False)]}
    assert [(t["kind"], t["rate"], t["playable"]) for t in rp.probe(FX / "k64-aac96.m4a")["tracks"]] == [("sound", 96000, True)]
    s = rp.probe(SOUND)
    # ffprobe: flac, 8000 Hz, 2 channels
    assert [(t["kind"], t["codec"], t["rate"], t["channels"]) for t in s["tracks"]] == [("sound", "FLAC", 8000, 2)]
    # what reelport can't read says so (the host falls back to FFmpeg)
    for bad in (ROOT / "README.md", FX / "no-such-file.mp4"):
        with pytest.raises(rp.ReelportError) as e:
            rp.probe(bad)
        assert e.value.code == rp.Code.IO and "reelport can't read this file" in e.value.message
    assert rp.debug_live()["sessions"] == 0


def test_strip_pictures_spread_along_the_video():
    pics = rp.strip(T64, 6, 24)
    assert [(p.width, p.height, len(p.bgra)) for p in pics] == [(32, 24, 32 * 24 * 4)] * 6
    want = [(i + 0.5) * 1.5 / 6 for i in range(6)]
    assert all(abs(p.pts - w) <= 0.5 / 30 + 1e-6 for p, w in zip(pics, want)), [p.pts for p in pics]
    # the control: one slot later is not where they are
    assert not all(abs(p.pts - w - 0.25) <= 0.5 / 30 for p, w in zip(pics, want))
    # turned as the file says: 90 degrees, 18 wide
    assert {(p.width, p.height) for p in rp.strip(FX / "b64-r90.mp4", 3, 24)} == {(18, 24)}
    # no video, no strip: an error that says so
    for bad in (SOUND, FX / "no-such-file.mp4"):
        with pytest.raises(rp.ReelportError) as e:
            rp.strip(bad, 4, 24)
        assert e.value.code == rp.Code.IO and "reelport can't make this file's pictures" in e.value.message
    with pytest.raises(rp.ReelportError) as e:
        rp.strip(T64, 0, 24)
    assert e.value.code == rp.Code.ARG


_WARM_CHILD = """
import sys, time
import reelport as rp
if sys.argv[1] == "warm":
    assert rp.warm() is True
    assert rp.warm() is False  # one is kept already: none made
p = rp.Player(sys.argv[2], hidden=True, muted=True, paused=True, host_frames=True)
end = time.monotonic() + 10
while p.take_frame() is None and time.monotonic() < end:
    time.sleep(0.002)
print("REUSED" if "device reused" in p.trace() else "MADE")
p.close()
"""


def test_warm_makes_the_device_the_first_player_takes():
    # each in a process of its own (the device pool is the process's): warmed, the first player takes the device
    # made ahead; the control, not warmed, makes its own
    said = {}
    for mode in ("warm", "cold"):
        out = subprocess.run([sys.executable, "-c", _WARM_CHILD, mode, str(T64MP4)], capture_output=True, text=True,
                             timeout=60, check=False)
        said[mode] = out.stdout.strip().splitlines()[-1] if out.stdout.strip() else out.stderr[-400:]
    assert said == {"warm": "REUSED", "cold": "MADE"}, said
