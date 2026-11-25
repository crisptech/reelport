"""reelport: plays sound and video without FFmpeg. A thin ctypes wrapper around reelport.dll (see reelport.h).

Every call is safe from any thread. Events come through `Player.next_event`, `Player.events` or
`Player.on_event`, which read them on a Python thread (reelport never calls into Python from its own threads).
"""
from __future__ import annotations

import atexit
import contextlib
import ctypes
import json
import os
import threading
import weakref
from collections.abc import Callable, Iterator, Sequence
from ctypes import (
    POINTER,
    Structure,
    byref,
    c_char,
    c_char_p,
    c_double,
    c_int32,
    c_int64,
    c_size_t,
    c_uint8,
    c_uint32,
    c_uint64,
    c_void_p,
    c_wchar_p,
)
from dataclasses import dataclass
from enum import IntEnum
from pathlib import Path
from typing import Any, final

__all__ = [
    "Chapter", "Event", "EventKind", "Flag", "FrameInfo", "Input", "Picture", "Player", "ReelportError", "State", "Theme",
    "Track", "TrackKind", "Visual", "VisualColours", "api_version", "debug_live", "devices", "dll_path", "eq_bands",
    "eq_presets", "handover", "probe", "strip", "warm",
]

API_VERSION = 5


class Code(IntEnum):
    OK = 0
    HANDLE = -1
    ARG = -2
    STATE = -3
    UNSUPPORTED = -4
    IO = -5
    TIMEOUT = -6
    BUFFER = -7
    DEVICE = -8
    CLOSED = -9
    NOT_FOUND = -10


class State(IntEnum):
    IDLE = 0
    OPENING = 1
    PLAYING = 2
    PAUSED = 3
    STOPPED = 4
    ENDED = 5
    ERROR = 6
    CLOSED = 7


class EventKind(IntEnum):
    STATE = 1
    TICK = 2
    EOF = 3
    ERROR = 4
    TRACKS = 5
    HANDOVER = 6
    DEVICE = 7
    INPUT = 8


class Input(IntEnum):
    """What an INPUT event is (its code): see reelport.h."""
    KEY = 1
    DOUBLE_CLICK = 2
    MOUSE_MOVE = 3
    WHEEL = 4
    DROP = 5
    FULLSCREEN = 6
    MENU = 7


class TrackKind(IntEnum):
    VIDEO = 1
    SOUND = 2


class Flag(IntEnum):
    HIDDEN = 4096
    START_PAUSED = 8192
    START_MUTED = 16384
    ACCEPT_HANDOVER = 32768
    HOST_INPUT = 65536
    HOST_FRAMES = 131072


class Visual(IntEnum):
    """The visualizer's styles (rp_visual_style)."""
    OFF = 0
    BARS = 1
    LEVELS = 2


class Theme(IntEnum):
    """Which of the visualizer's palettes is used: Windows' app theme, or one of them."""
    SYSTEM = 0
    LIGHT = 1
    DARK = 2


VISUAL_LOG = 1


@dataclass(frozen=True)
class VisualColours:
    """A visualizer palette, 0xRRGGBB each (rp_visual_colours)."""
    background: int
    surface: int
    border: int
    bar: int
    bar_low: int
    peak: int
    hot: int

    @classmethod
    def from_hex(cls, **colours: str) -> VisualColours:
        """From "#rrggbb" strings by field name."""
        return cls(**{k: int(v.lstrip("#"), 16) for k, v in colours.items()})


class _VisualColours(Structure):
    _fields_ = [(name, c_uint32) for name in ("background", "surface", "border", "bar", "bar_low", "peak", "hot")]


EVENT_TEXT = 4096


class _Event(Structure):
    _fields_ = [("kind", c_int32), ("code", c_int32), ("a", c_double), ("b", c_double), ("text", c_char * EVENT_TEXT)]


class _Options(Structure):
    _fields_ = [
        ("size", c_uint32), ("flags", c_uint32), ("parent", c_void_p),
        ("x", c_int32), ("y", c_int32), ("width", c_int32), ("height", c_int32),
        ("start", c_double), ("video_track", c_int64), ("sound_track", c_int64), ("volume", c_double), ("speed", c_double),
    ]


@dataclass(frozen=True)
class Event:
    kind: int
    code: int
    a: float
    b: float
    text: str

    @property
    def state(self) -> State | None:
        """For a STATE event: the new state."""
        return State(self.code) if self.kind == EventKind.STATE else None


@dataclass(frozen=True)
class Chapter:
    start: float
    end: float
    title: str


@dataclass(frozen=True)
class Track:
    kind: TrackKind
    id: int
    codec: str
    language: str
    name: str
    default: bool
    playable: bool
    why: str
    rate: int
    channels: int
    width: int
    height: int
    fps: float | None
    selected: bool
    rotation: int = 0
    pix_fmt: str = ""
    color_space: str = ""


class _Frame(Structure):
    _fields_ = [("size", c_uint32), ("width", c_uint32), ("height", c_uint32), ("stride", c_uint32), ("pts", c_double),
                ("seq", c_uint64), ("skipped", c_uint64), ("flags", c_uint32), ("reserved", c_uint32)]


FRAME_PREVIEW = 1  # rp_frame.flags: a seek's keyframe, shown on the way to the seek's own frame


@dataclass(frozen=True)
class FrameInfo:
    """A frame for the host (rp_frame): BGRA, rows top down, `width * 4` octets each; its time, its number (1, 2,
    3, ... as drawn), the frames replaced before the host took them so far, whether it was copied (False: the
    buffer was too small; the frame is still waiting, take it again into one of `width * height * 4` octets), and
    whether it is a preview: a seek's keyframe, shown while the seek decodes on to its own frame (which follows,
    unless a newer seek replaces it)."""
    width: int
    height: int
    pts: float
    seq: int
    skipped: int
    copied: bool = True
    preview: bool = False

    @property
    def nbytes(self) -> int:
        return self.width * self.height * 4


@dataclass(frozen=True)
class Picture:
    """A timeline picture (strip): BGRA, rows top down, `width * 4` octets each, and the frame's time."""
    pts: float
    width: int
    height: int
    bgra: bytes


_STRIP_CB = ctypes.CFUNCTYPE(c_int32, c_void_p, c_uint32, c_double, POINTER(c_uint8), c_size_t, c_uint32, c_uint32)


class ReelportError(RuntimeError):
    def __init__(self, code: int, message: str) -> None:
        super().__init__(f"{message} ({Code(code).name if code in Code._value2member_map_ else code})")
        self.code = code
        self.message = message


def dll_path() -> Path:
    """Where reelport.dll is loaded from: REELPORT_DLL, next to this package, or the repository's build."""
    env = os.environ.get("REELPORT_DLL")
    if env:
        return Path(env)
    here = Path(__file__).resolve().parent
    if (here / "reelport.dll").exists():
        return here / "reelport.dll"
    return here.parents[1] / "target" / "release" / "reelport.dll"


_lib: ctypes.CDLL | None = None
_lib_lock = threading.Lock()

_SIGS: dict[str, tuple[Any, list[Any]]] = {
    "rp_api_version": (c_int32, []),
    "rp_open": (c_void_p, [c_wchar_p, POINTER(_Options)]),
    "rp_load": (c_int32, [c_void_p, c_wchar_p, c_double, c_uint32]),
    "rp_close": (c_int32, [c_void_p]),
    "rp_handover": (c_int32, [c_wchar_p, c_uint32]),
    "rp_play": (c_int32, [c_void_p]),
    "rp_pause": (c_int32, [c_void_p]),
    "rp_stop": (c_int32, [c_void_p]),
    "rp_seek": (c_int32, [c_void_p, c_double]),
    "rp_seek_fast": (c_int32, [c_void_p, c_double]),
    "rp_frame_step": (c_int32, [c_void_p, c_int32]),
    "rp_state": (c_int32, [c_void_p]),
    "rp_get_times": (c_int32, [c_void_p, POINTER(c_double), POINTER(c_double)]),
    "rp_stats": (c_size_t, [c_void_p, c_void_p, c_size_t]),
    "rp_mark": (None, [c_void_p, c_char_p]),
    "rp_trace": (c_size_t, [c_void_p, c_void_p, c_size_t]),
    "rp_set_volume": (c_int32, [c_void_p, c_double]),
    "rp_set_mute": (c_int32, [c_void_p, c_int32]),
    "rp_get_volume": (c_int32, [c_void_p, POINTER(c_double), POINTER(c_int32)]),
    "rp_set_speed": (c_int32, [c_void_p, c_double]),
    "rp_get_speed": (c_int32, [c_void_p, POINTER(c_double)]),
    "rp_eq_set": (c_int32, [c_void_p, c_int32, c_double, POINTER(c_double)]),
    "rp_eq_get": (c_int32, [c_void_p, POINTER(c_int32), POINTER(c_double), POINTER(c_double)]),
    "rp_eq_bands": (c_int32, [POINTER(c_double)]),
    "rp_eq_preset_count": (c_int32, []),
    "rp_eq_preset": (c_int32, [c_int32, c_void_p, c_size_t, POINTER(c_double), POINTER(c_double)]),
    "rp_devices_json": (c_size_t, [c_void_p, c_size_t]),
    "rp_set_device": (c_int32, [c_void_p, c_char_p]),
    "rp_device": (c_size_t, [c_void_p, c_void_p, c_size_t]),
    "rp_media_json": (c_size_t, [c_void_p, c_void_p, c_size_t]),
    "rp_tracks_json": (c_size_t, [c_void_p, c_void_p, c_size_t]),
    "rp_select_track": (c_int32, [c_void_p, c_int32, c_int64]),
    "rp_chapter_count": (c_int32, [c_void_p]),
    "rp_chapter_get": (c_int32, [c_void_p, c_int32, POINTER(c_double), POINTER(c_double), c_void_p, c_size_t]),
    "rp_snapshot": (c_int32, [c_void_p, c_void_p, c_size_t, POINTER(c_uint32), POINTER(c_uint32)]),
    "rp_next_event": (c_int32, [c_void_p, POINTER(_Event), c_uint32]),
    "rp_window": (c_void_p, [c_void_p]),
    "rp_is_open": (c_int32, [c_void_p]),
    "rp_wait": (c_int32, [c_void_p, c_uint32]),
    "rp_set_rect": (c_int32, [c_void_p, c_int32, c_int32, c_int32, c_int32]),
    "rp_set_fullscreen": (c_int32, [c_void_p, c_int32]),
    "rp_fullscreen": (c_int32, [c_void_p]),
    "rp_set_overlay": (c_int32, [c_void_p, c_int32, c_int32, c_int32, c_int32]),
    "rp_overlay_window": (c_void_p, [c_void_p]),
    "rp_visual_attach": (c_int32, [c_void_p, c_void_p, c_uint32]),
    "rp_visual_style": (c_int32, [c_void_p, c_int32]),
    "rp_visual_colours": (c_int32, [c_void_p, POINTER(_VisualColours), POINTER(_VisualColours), c_int32]),
    "rp_visual_stats": (c_size_t, [c_void_p, c_void_p, c_size_t]),
    "rp_visual_log": (c_size_t, [c_void_p, c_void_p, c_size_t]),
    "rp_visual_snapshot": (c_int32, [c_void_p, c_void_p, c_size_t, POINTER(c_uint32), POINTER(c_uint32)]),
    "rp_frame_take": (c_int32, [c_void_p, c_void_p, c_size_t, POINTER(_Frame)]),
    "rp_frames_size": (c_int32, [c_void_p, c_uint32, c_uint32]),
    "rp_frames_event": (c_void_p, [c_void_p]),
    "rp_frames_counts": (c_int32, [c_void_p, POINTER(c_uint64), POINTER(c_uint64)]),
    "rp_pause_at": (c_int32, [c_void_p, c_double]),
    "rp_probe_json": (c_size_t, [c_wchar_p, c_void_p, c_size_t]),
    "rp_strip": (c_int32, [c_wchar_p, c_uint32, c_uint32, c_uint32, _STRIP_CB, c_void_p]),
    "rp_warm": (c_int32, [c_uint32]),
    "rp_last_error": (c_size_t, [c_void_p, c_size_t]),
    "rp_debug_live": (c_int32, [POINTER(c_int64)]),
    "rp_debug_commands": (c_int32, [c_void_p, POINTER(c_uint64), POINTER(c_uint64), POINTER(c_uint64)]),
}


def lib() -> ctypes.CDLL:
    """The loaded DLL, with every function's argument and result types set."""
    global _lib
    with _lib_lock:
        if _lib is None:
            d = ctypes.CDLL(str(dll_path()))
            missing = [name for name in _SIGS if not hasattr(d, name)]
            if missing:
                raise ReelportError(Code.UNSUPPORTED, f"{dll_path()} is an older reelport without {', '.join(missing[:3])}")
            for name, (res, args) in _SIGS.items():
                f = getattr(d, name)
                f.restype = res
                f.argtypes = args
            if d.rp_api_version() < API_VERSION:
                raise ReelportError(Code.UNSUPPORTED, f"{dll_path()} is interface version {d.rp_api_version()}, {API_VERSION} is needed")
            _lib = d
        return _lib


def _text(f: Callable[[Any, int], int]) -> str:
    """A string from a call that copies into a buffer and returns the full length (asked again with a larger
    buffer when the text grew between the calls)."""
    n = f(None, 0)
    while n > 0:
        cap = n + 256
        buf = ctypes.create_string_buffer(cap)
        m = f(buf, cap)
        if m < cap:
            return buf.raw[:m].decode("utf-8", "replace")
        n = m
    return ""


def _last_error() -> str:
    return _text(lambda b, n: lib().rp_last_error(b, n))


def _check(code: int) -> int:
    if code < 0:
        raise ReelportError(code, _last_error())
    return code


def api_version() -> int:
    return int(lib().rp_api_version())


def debug_live() -> dict[str, int]:
    """Live sessions, playbacks, threads and windows in this process (leak checks)."""
    out = (c_int64 * 4)()
    lib().rp_debug_live(out)
    return {"sessions": out[0], "playbacks": out[1], "threads": out[2], "windows": out[3]}


def devices() -> list[dict[str, Any]]:
    """The sound outputs: [{"id", "name", "default"}]."""
    t = _text(lambda b, n: lib().rp_devices_json(b, n))
    if not t:
        raise ReelportError(Code.DEVICE, _last_error())
    return list(json.loads(t))


def eq_bands() -> list[float]:
    out = (c_double * 10)()
    lib().rp_eq_bands(out)
    return list(out)


def eq_presets() -> dict[str, tuple[float, list[float]]]:
    """The named presets: name -> (preamp, ten band levels in dB)."""
    out: dict[str, tuple[float, list[float]]] = {}
    for i in range(lib().rp_eq_preset_count()):
        name = ctypes.create_string_buffer(64)
        pre = c_double()
        bands = (c_double * 10)()
        _check(lib().rp_eq_preset(i, name, 64, byref(pre), bands))
        out[name.value.decode()] = (pre.value, list(bands))
    return out


def handover(path: str | os.PathLike[str], timeout_ms: int = 2000) -> bool:
    """Hands `path` to a running session opened with accept_handover; True when one took it."""
    code = lib().rp_handover(os.fspath(path), timeout_ms)
    if code == Code.NOT_FOUND:
        return False
    _check(code)
    return True


def probe(path: str | os.PathLike[str]) -> dict[str, Any]:
    """What a file holds, read by reelport without a session or a graphics device (rp_probe_json): container,
    duration, title, tags, chapters, tracks (codec, width and height as stored, fps, rotation, rate, channels,
    playable and why not; for video also pix_fmt and color_space, named as FFmpeg's ffprobe names them, empty when
    reelport doesn't read that codec's headers). ReelportError (IO) when reelport can't read it."""
    cap = 64 << 10
    for _ in range(4):
        buf = ctypes.create_string_buffer(cap)
        n = lib().rp_probe_json(os.fspath(path), buf, cap)
        if n == 0:
            raise ReelportError(Code.IO, _last_error())
        if n < cap:
            return dict(json.loads(buf.raw[:n].decode("utf-8", "replace")))
        cap = n + 256
    raise ReelportError(Code.BUFFER, "the media info kept growing")


def strip(path: str | os.PathLike[str], count: int = 24, height: int = 48, flags: int = 0) -> list[Picture]:
    """`count` pictures spread along a video, `height` pixels tall, for a timeline (rp_strip): picture i is the
    frame nearest the middle of the i-th share of the length (over 60 s: the keyframe nearest it). Decoded and
    scaled on the graphics card, no window. ReelportError (IO) when reelport can't read or decode the file."""
    out: list[Picture] = []

    def each(_ctx: Any, _i: int, pts: float, data: Any, n: int, w: int, h: int) -> int:
        out.append(Picture(pts, w, h, ctypes.string_at(data, n)))
        return 0
    cb = _STRIP_CB(each)
    _check(lib().rp_strip(os.fspath(path), count, height, flags, cb, None))
    return out


def warm(flags: int = 0) -> bool:
    """Makes the graphics device that players opened with `flags` will use, ahead of time, and keeps it for the
    next one (rp_warm): the first player of a process then shows its first frame about 200 ms sooner, and one
    opened while this runs waits for it and takes it. Blocks while the device is made (the GIL is released): call
    it from a thread of your own. True when a device was made, False when one was kept already."""
    return bool(_check(lib().rp_warm(flags)))


_open_players: weakref.WeakSet[Player] = weakref.WeakSet()


@atexit.register
def _close_all() -> None:
    # players still open at exit are closed in order (their event threads end before the interpreter's)
    for p in list(_open_players):
        with contextlib.suppress(Exception):
            p.close()


@final
class Player:
    """One reelport session: a window (of its own, or a child of `parent`) playing a file."""

    def __init__(
        self,
        path: str | os.PathLike[str] | None = None,
        *,
        parent: int = 0,
        rect: tuple[int, int, int, int] | None = None,
        start: float = 0.0,
        video_track: int = 0,
        sound_track: int = 0,
        volume: float = 1.0,
        speed: float = 1.0,
        hidden: bool = False,
        paused: bool = False,
        muted: bool = False,
        accept_handover: bool = False,
        host_input: bool = False,
        host_frames: bool = False,
        frames_box: tuple[int, int] | None = None,
        flags: int = 0,
    ) -> None:
        """`host_frames`: no window; the pictures come to the host (take_frame_into), scaled to fit `frames_box`
        (width, height; None: the video's own size)."""
        d = lib()
        flags |= (Flag.HIDDEN if hidden else 0) | (Flag.START_PAUSED if paused else 0) | (Flag.START_MUTED if muted else 0)
        flags |= (Flag.ACCEPT_HANDOVER if accept_handover else 0) | (Flag.HOST_INPUT if host_input else 0)
        flags |= Flag.HOST_FRAMES if host_frames else 0
        o = _Options(size=ctypes.sizeof(_Options), flags=flags, parent=parent or None, start=start, video_track=video_track,
                     sound_track=sound_track, volume=volume, speed=speed)
        if rect:
            o.x, o.y, o.width, o.height = rect
        if host_frames and frames_box:
            o.width, o.height = frames_box
        h = d.rp_open(None if path is None else os.fspath(path), byref(o))
        if not h:
            raise ReelportError(Code.IO, _last_error())
        self._h: int | None = h
        self._lock = threading.Lock()
        self._pump: threading.Thread | None = None
        self._handler: Callable[[Event], None] | None = None
        _open_players.add(self)

    @classmethod
    def adopt(cls, handle: int) -> Player:
        """Takes over a session made by a direct call into the DLL (rp_quickstart or rp_open, say from the first
        line of a program, before this package was imported). It must be a live handle of the same DLL."""
        d = lib()
        if not handle or d.rp_state(handle) == Code.HANDLE:
            raise ReelportError(Code.HANDLE, "not a live handle")
        self = cls.__new__(cls)
        self._h = handle
        self._lock = threading.Lock()
        self._pump = None
        self._handler = None
        _open_players.add(self)
        return self

    # ---- life ----
    @property
    def handle(self) -> int:
        if self._h is None:
            raise ReelportError(Code.HANDLE, "the player is closed")
        return self._h

    @property
    def closed(self) -> bool:
        return self._h is None

    def close(self) -> None:
        """Closes the window and ends the threads (the event thread too). Safe to call twice, and from on_event."""
        with self._lock:
            h, self._h = self._h, None
        if h is None:
            return
        lib().rp_close(h)
        pump = self._pump
        if pump is not None and pump is not threading.current_thread():
            pump.join(timeout=10)

    def __enter__(self) -> Player:
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()

    def __del__(self) -> None:
        with contextlib.suppress(Exception):
            if getattr(self, "_h", None) is not None:
                self.close()

    def load(self, path: str | os.PathLike[str], start: float = 0.0, *, paused: bool = False, muted: bool = False) -> None:
        flags = (Flag.START_PAUSED if paused else 0) | (Flag.START_MUTED if muted else 0)
        _check(lib().rp_load(self.handle, os.fspath(path), start, flags))

    # ---- playback ----
    def play(self) -> None:
        _check(lib().rp_play(self.handle))

    def pause(self) -> None:
        _check(lib().rp_pause(self.handle))

    def stop(self) -> None:
        _check(lib().rp_stop(self.handle))

    def seek(self, seconds: float, exact: bool = True) -> None:
        """To the frame for `seconds` (exact: the keyframe before it is shown first, as a preview), or to that keyframe
        only. A newer seek (or stop) replaces one still on its way, and from the moment it returns no frame drawn for
        an earlier position is handed over (host_frames)."""
        _check((lib().rp_seek if exact else lib().rp_seek_fast)(self.handle, seconds))

    def frame_step(self, n: int = 1) -> None:
        _check(lib().rp_frame_step(self.handle, n))

    @property
    def state(self) -> State:
        return State(_check(lib().rp_state(self.handle)))

    def times(self) -> tuple[float, float]:
        pos, dur = c_double(), c_double()
        _check(lib().rp_get_times(self.handle, byref(pos), byref(dur)))
        return pos.value, dur.value

    @property
    def position(self) -> float:
        return self.times()[0]

    @property
    def duration(self) -> float:
        return self.times()[1]

    def stats(self) -> dict[str, Any]:
        t = _text(lambda b, n: lib().rp_stats(self.handle, b, n))
        return dict(json.loads(t)) if t else {}

    def trace(self) -> str:
        return _text(lambda b, n: lib().rp_trace(self.handle, b, n))

    def mark(self, name: str) -> None:
        lib().rp_mark(self.handle, name.encode())

    # ---- sound ----
    @property
    def volume(self) -> float:
        v, m = c_double(), c_int32()
        _check(lib().rp_get_volume(self.handle, byref(v), byref(m)))
        return v.value

    @volume.setter
    def volume(self, v: float) -> None:
        _check(lib().rp_set_volume(self.handle, v))

    @property
    def muted(self) -> bool:
        v, m = c_double(), c_int32()
        _check(lib().rp_get_volume(self.handle, byref(v), byref(m)))
        return bool(m.value)

    @muted.setter
    def muted(self, on: bool) -> None:
        _check(lib().rp_set_mute(self.handle, int(on)))

    @property
    def speed(self) -> float:
        s = c_double()
        _check(lib().rp_get_speed(self.handle, byref(s)))
        return s.value

    @speed.setter
    def speed(self, s: float) -> None:
        _check(lib().rp_set_speed(self.handle, s))

    def eq_set(self, enabled: bool, preamp: float = 0.0, bands: Sequence[float] = (0.0,) * 10) -> None:
        if len(bands) != 10:
            raise ValueError("the equalizer has 10 bands")
        _check(lib().rp_eq_set(self.handle, int(enabled), preamp, (c_double * 10)(*bands)))

    def eq_preset(self, name: str) -> None:
        pre, bands = eq_presets()[name]
        self.eq_set(True, pre, bands)

    def eq_get(self) -> tuple[bool, float, list[float]]:
        e, p, b = c_int32(), c_double(), (c_double * 10)()
        _check(lib().rp_eq_get(self.handle, byref(e), byref(p), b))
        return bool(e.value), p.value, list(b)

    @property
    def device(self) -> str:
        """The sound output asked for ("" for the default)."""
        return _text(lambda b, n: lib().rp_device(self.handle, b, n))

    @device.setter
    def device(self, device_id: str) -> None:
        _check(lib().rp_set_device(self.handle, device_id.encode() if device_id else None))

    # ---- tracks, chapters, info ----
    def media_info(self) -> dict[str, Any]:
        """Container, duration, title, tags, chapters, tracks and a note on how the file was read (an AVI whose
        index was rebuilt says so)."""
        t = _text(lambda b, n: lib().rp_media_json(self.handle, b, n))
        if not t:
            raise ReelportError(Code.IO, _last_error())
        return dict(json.loads(t))

    def tracks(self) -> list[Track]:
        t = _text(lambda b, n: lib().rp_tracks_json(self.handle, b, n))
        if not t:
            raise ReelportError(Code.IO, _last_error())
        out = []
        for x in json.loads(t):
            x["kind"] = TrackKind.VIDEO if x["kind"] == "video" else TrackKind.SOUND
            out.append(Track(**x))
        return out

    def select_track(self, kind: TrackKind, track_id: int) -> None:
        _check(lib().rp_select_track(self.handle, int(kind), track_id))

    def chapters(self) -> list[Chapter]:
        n = _check(lib().rp_chapter_count(self.handle))
        out = []
        for i in range(n):
            s, e = c_double(), c_double()
            title = ctypes.create_string_buffer(1024)
            _check(lib().rp_chapter_get(self.handle, i, byref(s), byref(e), title, 1024))
            out.append(Chapter(s.value, e.value, title.value.decode("utf-8", "replace")))
        return out

    def snapshot(self) -> tuple[int, int, bytes]:
        """The picture on screen: (width, height, BGRA octets, rows top down)."""
        w, h = c_uint32(), c_uint32()
        code = lib().rp_snapshot(self.handle, None, 0, byref(w), byref(h))
        if code != Code.BUFFER:
            _check(code)
        buf = (c_uint8 * (w.value * h.value * 4))()
        _check(lib().rp_snapshot(self.handle, buf, len(buf), byref(w), byref(h)))
        return w.value, h.value, bytes(buf)

    # ---- frames for the host (host_frames=True) ----
    def frames_size(self, width: int, height: int) -> None:
        """The box frames are scaled to fit (aspect kept, never above the video's own size; 0: no limit)."""
        _check(lib().rp_frames_size(self.handle, max(0, width), max(0, height)))

    @property
    def frames_event(self) -> int:
        """A Windows auto-reset event set whenever a new frame waits (QWinEventNotifier can watch it); 0 when the
        player was not opened with host_frames. Valid until close()."""
        return int(lib().rp_frames_event(self.handle) or 0)

    def take_frame_into(self, buffer: Any) -> FrameInfo | None:
        """Copies the newest frame not taken yet into `buffer` (anything writable with the buffer interface: a
        QImage's bits(), a bytearray; BGRA rows of width * 4 octets). None when no new frame waits; a FrameInfo
        with copied False when `buffer` is too small (the frame keeps waiting: take it again into a big enough one)."""
        info = _Frame(size=ctypes.sizeof(_Frame))
        if buffer is None:
            code = lib().rp_frame_take(self.handle, None, 0, byref(info))
        else:
            view = memoryview(buffer).cast("B")
            room = len(view)
            ptr = ctypes.addressof((c_char * room).from_buffer(view)) if room else None
            code = lib().rp_frame_take(self.handle, ptr, room, byref(info))
        if code == 0:
            return None
        preview = bool(info.flags & FRAME_PREVIEW)
        if code == Code.BUFFER:
            return FrameInfo(info.width, info.height, info.pts, info.seq, info.skipped, copied=False, preview=preview)
        _check(code)
        return FrameInfo(info.width, info.height, info.pts, info.seq, info.skipped, preview=preview)

    def take_frame(self) -> tuple[FrameInfo, bytes] | None:
        """The newest frame not taken yet as (FrameInfo, BGRA octets), or None."""
        for _ in range(4):
            peek = self.take_frame_into(None)
            if peek is None:
                return None
            buf = bytearray(peek.nbytes)
            got = self.take_frame_into(buf)
            if got is None:
                return None
            if got.copied:
                return got, bytes(buf)
        raise ReelportError(Code.BUFFER, "the frames kept changing size")

    def frames_counts(self) -> tuple[int, int]:
        """Frames drawn for the host so far, and how many were replaced before it took them."""
        d, k = c_uint64(), c_uint64()
        _check(lib().rp_frames_counts(self.handle, byref(d), byref(k)))
        return d.value, k.value

    def pause_at(self, seconds: float | None) -> None:
        """While playing, pause on the first frame at or after `seconds` (None: no such pause). A seek, a step, a
        stop or a pause clears it; so does reaching it."""
        _check(lib().rp_pause_at(self.handle, -1.0 if seconds is None else float(seconds)))

    # ---- events ----
    def next_event(self, timeout: float = 0.0) -> Event | None:
        """The next event, waiting up to `timeout` seconds; None when none came."""
        ev = _Event()
        code = lib().rp_next_event(self.handle, byref(ev), max(0, int(timeout * 1000)))
        if code == Code.TIMEOUT:
            return None
        _check(code)
        return Event(ev.kind, ev.code, ev.a, ev.b, ev.text.decode("utf-8", "replace"))

    def events(self, timeout: float = 5.0) -> Iterator[Event]:
        """Events as they come, until none comes for `timeout` seconds or the player closes."""
        while not self.closed:
            try:
                ev = self.next_event(timeout)
            except ReelportError as e:
                if e.code in (Code.CLOSED, Code.HANDLE):
                    return
                raise
            if ev is None:
                return
            yield ev

    def on_event(self, handler: Callable[[Event], None] | None) -> None:
        """Calls `handler(event)` for every event on a Python thread of this player's (None: stop). The handler
        may call any method, close() included."""
        self._handler = handler
        if handler is None or self._pump is not None:
            return
        h = self.handle

        def pump() -> None:
            ev = _Event()
            while True:
                code = lib().rp_next_event(h, byref(ev), 250)
                if code == Code.TIMEOUT:
                    if self._h is None:
                        return
                    continue
                if code < 0:
                    return
                f = self._handler
                if f is not None:
                    f(Event(ev.kind, ev.code, ev.a, ev.b, ev.text.decode("utf-8", "replace")))

        self._pump = threading.Thread(target=pump, name="reelport-events-py", daemon=True)
        self._pump.start()

    def wait_state(self, *states: State, timeout: float = 10.0) -> State:
        """Polls until the state is one of `states` (or the timeout passes); returns the last state seen."""
        import time

        end = time.monotonic() + timeout
        st = self.state
        while st not in states and time.monotonic() < end:
            time.sleep(0.01)
            st = self.state
        return st

    # ---- window ----
    @property
    def window(self) -> int:
        return int(lib().rp_window(self.handle) or 0)

    @property
    def is_open(self) -> bool:
        return self._h is not None and bool(lib().rp_is_open(self._h))

    def wait(self, seconds: float) -> bool:
        """Waits for the window to close; True once it has."""
        return bool(lib().rp_wait(self.handle, int(seconds * 1000)))

    def set_rect(self, x: int, y: int, width: int, height: int) -> None:
        _check(lib().rp_set_rect(self.handle, x, y, width, height))

    @property
    def fullscreen(self) -> bool:
        return bool(_check(lib().rp_fullscreen(self.handle)))

    @fullscreen.setter
    def fullscreen(self, on: bool) -> None:
        _check(lib().rp_set_fullscreen(self.handle, int(on)))

    def set_overlay(self, x: int, y: int, width: int, height: int) -> None:
        _check(lib().rp_set_overlay(self.handle, x, y, width, height))

    @property
    def overlay_window(self) -> int:
        return int(lib().rp_overlay_window(self.handle) or 0)

    # ---- the visualizer ----
    def visual_attach(self, hwnd: int, log: bool = False) -> None:
        """Draws the visualizer into window `hwnd` (the host's own; 0 stops it). `log` keeps a frame log."""
        _check(lib().rp_visual_attach(self.handle, hwnd or None, VISUAL_LOG if log else 0))

    def visual_style(self, style: Visual) -> None:
        _check(lib().rp_visual_style(self.handle, int(style)))

    def visual_colours(self, light: VisualColours | None, dark: VisualColours | None, theme: Theme = Theme.SYSTEM) -> None:
        """The palettes (None: Latheport's own) and which to use."""
        def make(c: VisualColours | None) -> Any:
            if c is None:
                return None
            return byref(_VisualColours(c.background, c.surface, c.border, c.bar, c.bar_low, c.peak, c.hot))
        _check(lib().rp_visual_colours(self.handle, make(light), make(dark), int(theme)))

    def visual_stats(self) -> dict[str, Any]:
        """The visualizer's state: frames drawn, redraws while paused, bands and levels of the last frame, ..."""
        text = _text(lambda b, n: lib().rp_visual_stats(self.handle, b, n))
        return json.loads(text) if text else {}

    def visual_log(self) -> list[dict[str, Any]]:
        """Frames drawn since the last call (opened with log=True); each leaves the log."""
        cap = 8 << 20
        buf = ctypes.create_string_buffer(cap)
        n = lib().rp_visual_log(self.handle, buf, cap)
        text = buf.raw[:min(n, cap - 1)].decode("utf-8", "replace")
        return [json.loads(line) for line in text.splitlines() if line.strip()]

    def visual_snapshot(self) -> tuple[int, int, bytes]:
        """The next frame the visualizer draws: (width, height, BGRA)."""
        w, h = c_uint32(), c_uint32()
        code = lib().rp_visual_snapshot(self.handle, None, 0, byref(w), byref(h))
        if code != Code.BUFFER:
            _check(code)
        for _ in range(3):
            size = w.value * h.value * 4
            buf = (c_uint8 * max(size, 1))()
            code = lib().rp_visual_snapshot(self.handle, buf, size, byref(w), byref(h))
            if code == Code.OK:
                return w.value, h.value, bytes(buf)[:size]
            if code != Code.BUFFER:
                _check(code)
        raise ReelportError(Code.BUFFER, "the visualizer's window kept changing size")

    def command_counts(self) -> tuple[int, int, int]:
        """Storm-test aid: commands queued, taken and waiting."""
        q, t, w = c_uint64(), c_uint64(), c_uint64()
        _check(lib().rp_debug_commands(self.handle, byref(q), byref(t), byref(w)))
        return q.value, t.value, w.value
