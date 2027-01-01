"""reelport: plays sound and video without FFmpeg. A thin ctypes wrapper around reelport.dll, libreelport.so or libreelport.dylib (see reelport.h).

Every call is safe from any thread. Events come through `Player.next_event`, `Player.events` or
`Player.on_event`, which read them on a Python thread (reelport never calls into Python from its own threads).
"""
from __future__ import annotations

import atexit
import contextlib
import ctypes
import json
import os
import sys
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
    sizeof,
)
from dataclasses import dataclass
from enum import IntEnum
from pathlib import Path
from typing import Any, NamedTuple, final

__all__ = [
    "PATTERN",
    "SECTOR",
    "TONE",
    "Camera",
    "Chapter",
    "Cue",
    "Disc",
    "DvdKey",
    "Event",
    "EventKind",
    "Flag",
    "FrameInfo",
    "Input",
    "Mic",
    "Picture",
    "Player",
    "Recording",
    "ReelportError",
    "SoundFeed",
    "SoundReader",
    "State",
    "Stretcher",
    "Subtitles",
    "Theme",
    "Track",
    "TrackKind",
    "Visual",
    "VisualColours",
    "api_version",
    "camera_formats",
    "cameras",
    "clock",
    "debug_capture",
    "debug_live",
    "debug_recordings",
    "devices",
    "discs_open",
    "dll_path",
    "eq_bands",
    "eq_presets",
    "ffmpeg",
    "flac_frames",
    "handover",
    "mics",
    "pattern_frame",
    "playlist_path",
    "probe",
    "rack_biquads",
    "rack_compress",
    "rack_gate",
    "rack_limit",
    "read_list",
    "read_subtitle_track",
    "read_subtitles",
    "set_ffmpeg",
    "set_user_agent",
    "stretch",
    "strip",
    "title_path",
    "warm",
]

API_VERSION = 19
SECTOR = 2048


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
    NEEDS_FFMPEG = -11
    NETWORK = -12
    CERTIFICATE = -13
    PLAYLIST = -14
    AUTH = -15
    PROTECTED = -16
    BUSY = -17
    DENIED = -18
    GONE = -19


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
    METADATA = 9


class Input(IntEnum):
    """What an INPUT event is (its code): see reelport.h."""
    KEY = 1
    DOUBLE_CLICK = 2
    MOUSE_MOVE = 3
    WHEEL = 4
    DROP = 5
    FULLSCREEN = 6
    MENU = 7


class DvdKey(IntEnum):
    """A remote's keys for a DVD played as a whole (Player.dvd_key)."""
    UP = 1
    DOWN = 2
    LEFT = 3
    RIGHT = 4
    ACTIVATE = 5
    TITLE_MENU = 6
    ROOT_MENU = 7
    RESUME = 8


class TrackKind(IntEnum):
    VIDEO = 1
    SOUND = 2
    SUBTITLE = 3


_KINDS = {"video": TrackKind.VIDEO, "sound": TrackKind.SOUND, "subtitle": TrackKind.SUBTITLE}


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


VISUAL_LOG, VISUAL_HOST = 1, 2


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
    forced: bool = False
    ffmpeg: bool = False
    display_width: int = 0
    display_height: int = 0
    sar: str = "1:1"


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
_SECTORS_CB = ctypes.CFUNCTYPE(c_int32, c_void_p, c_uint64, c_uint32, POINTER(c_uint8))
_CLOSE_CB = ctypes.CFUNCTYPE(None, c_void_p)


class _BlockSource(Structure):
    _fields_ = [("size", c_uint32), ("reserved", c_uint32), ("ctx", c_void_p), ("sectors", c_uint64),
                ("read", _SECTORS_CB), ("close", _CLOSE_CB), ("name", c_char_p)]


class ReelportError(RuntimeError):
    def __init__(self, code: int, message: str) -> None:
        super().__init__(f"{message} ({Code(code).name if code in Code._value2member_map_ else code})")
        self.code = code
        self.message = message


def dll_path() -> Path:
    """Where the library is loaded from: REELPORT_DLL, next to this package, or the repository's build."""
    env = os.environ.get("REELPORT_DLL")
    if env:
        return Path(env)
    here = Path(__file__).resolve().parent
    name = {"win32": "reelport.dll", "darwin": "libreelport.dylib"}.get(sys.platform, "libreelport.so")
    if (here / name).exists():
        return here / name
    return here.parents[1] / "target" / "release" / name


_lib: ctypes.CDLL | None = None
_lib_lock = threading.Lock()

class _Utf16:
    """Text handed over as UTF-16, as the library takes it: off Windows, wchar_t is four octets wide."""

    @classmethod
    def from_param(cls, text: str | None) -> c_char_p | None:
        return None if text is None else c_char_p((text + "\0").encode("utf-16-le", "surrogatepass"))


_wide: Any = c_wchar_p if sys.platform == "win32" else _Utf16


_SIGS: dict[str, tuple[Any, list[Any]]] = {
    "rp_api_version": (c_int32, []),
    "rp_open": (c_void_p, [_wide, POINTER(_Options)]),
    "rp_load": (c_int32, [c_void_p, _wide, c_double, c_uint32]),
    "rp_close": (c_int32, [c_void_p]),
    "rp_handover": (c_int32, [_wide, c_uint32]),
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
    "rp_subs_load": (c_int32, [c_void_p, _wide, c_uint32]),
    "rp_subs_delay": (c_int32, [c_void_p, c_double]),
    "rp_subs_lift": (c_int32, [c_void_p, c_uint32]),
    "rp_chapter_count": (c_int32, [c_void_p]),
    "rp_chapter_get": (c_int32, [c_void_p, c_int32, POINTER(c_double), POINTER(c_double), c_void_p, c_size_t]),
    "rp_chapter": (c_int32, [c_void_p, c_int32]),
    "rp_chapter_next": (c_int32, [c_void_p]),
    "rp_chapter_prev": (c_int32, [c_void_p]),
    "rp_title": (c_int32, [c_void_p, c_int32]),
    "rp_playlist": (c_int32, [c_void_p, c_int32]),
    "rp_titles_json": (c_size_t, [c_void_p, c_void_p, c_size_t]),
    "rp_dvd_key": (c_int32, [c_void_p, c_int32]),
    "rp_dvd_point": (c_int32, [c_void_p, c_int32, c_int32, c_int32]),
    "rp_dvd_menu": (c_int32, [c_void_p, c_int32]),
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
    "rp_visual_size": (c_int32, [c_void_p, c_uint32, c_uint32, ctypes.c_float]),
    "rp_visual_colours": (c_int32, [c_void_p, POINTER(_VisualColours), POINTER(_VisualColours), c_int32]),
    "rp_visual_stats": (c_size_t, [c_void_p, c_void_p, c_size_t]),
    "rp_visual_log": (c_size_t, [c_void_p, c_void_p, c_size_t]),
    "rp_visual_snapshot": (c_int32, [c_void_p, c_void_p, c_size_t, POINTER(c_uint32), POINTER(c_uint32)]),
    "rp_frame_take": (c_int32, [c_void_p, c_void_p, c_size_t, POINTER(_Frame)]),
    "rp_frames_size": (c_int32, [c_void_p, c_uint32, c_uint32]),
    "rp_frames_event": (c_void_p, [c_void_p]),
    "rp_frames_counts": (c_int32, [c_void_p, POINTER(c_uint64), POINTER(c_uint64)]),
    "rp_pause_at": (c_int32, [c_void_p, c_double]),
    "rp_probe_json": (c_size_t, [_wide, c_void_p, c_size_t]),
    "rp_read_list": (c_size_t, [_wide, c_void_p, c_size_t]),
    "rp_strip": (c_int32, [_wide, c_uint32, c_uint32, c_uint32, _STRIP_CB, c_void_p]),
    "rp_warm": (c_int32, [c_uint32]),
    "rp_set_ffmpeg": (c_int32, [_wide]),
    "rp_set_user_agent": (c_int32, [_wide]),
    "rp_set_credentials": (c_int32, [c_void_p, _wide, _wide, c_uint32]),
    "rp_last_code": (c_int32, []),
    "rp_ffmpeg": (c_size_t, [c_void_p, c_size_t]),
    "rp_subs_read": (c_void_p, [c_char_p, c_size_t, c_uint32, c_double, c_double, POINTER(c_size_t)]),
    "rp_subs_track": (c_void_p, [_wide, c_uint64, POINTER(c_size_t)]),
    "rp_subs_free": (None, [c_void_p, c_size_t]),
    "rp_last_error": (c_size_t, [c_void_p, c_size_t]),
    "rp_debug_live": (c_int32, [POINTER(c_int64)]),
    "rp_debug_commands": (c_int32, [c_void_p, POINTER(c_uint64), POINTER(c_uint64), POINTER(c_uint64)]),
    "rp_debug_discs": (c_int32, []),
    "rp_disc_open": (c_void_p, [_wide, c_uint32]),
    "rp_disc_open_source": (c_void_p, [POINTER(_BlockSource), c_uint32]),
    "rp_disc_close": (c_int32, [c_void_p]),
    "rp_disc_json": (c_size_t, [c_void_p, c_void_p, c_size_t]),
    "rp_disc_titles_json": (c_size_t, [c_void_p, c_void_p, c_size_t]),
    "rp_disc_read": (c_int32, [c_void_p, c_char_p, c_uint64, c_void_p, c_size_t, POINTER(c_size_t)]),
    "rp_disc_sectors": (c_int32, [c_void_p, c_uint64, c_uint32, c_void_p]),
    "rp_clock": (c_double, []),
    "rp_cameras_json": (c_size_t, [c_void_p, c_size_t]),
    "rp_camera_formats_json": (c_size_t, [c_char_p, c_void_p, c_size_t]),
    "rp_camera_open": (c_void_p, [c_char_p, c_void_p]),
    "rp_camera_close": (c_int32, [c_void_p]),
    "rp_camera_state": (c_int32, [c_void_p]),
    "rp_camera_stats": (c_size_t, [c_void_p, c_void_p, c_size_t]),
    "rp_camera_log": (c_size_t, [c_void_p, c_void_p, c_size_t]),
    "rp_camera_frame": (c_int32, [c_void_p, c_uint32, c_uint32, c_void_p, c_size_t, POINTER(c_uint32), POINTER(c_uint32)]),
    "rp_camera_snapshot": (c_int32, [c_void_p, c_void_p, c_size_t, POINTER(c_uint32), POINTER(c_uint32)]),
    "rp_mics_json": (c_size_t, [c_void_p, c_size_t]),
    "rp_mic_open": (c_void_p, [c_char_p, c_uint32]),
    "rp_mic_close": (c_int32, [c_void_p]),
    "rp_mic_level": (c_int32, [c_void_p, POINTER(c_double), POINTER(c_double)]),
    "rp_mic_read": (c_size_t, [c_void_p, c_void_p, c_size_t, POINTER(c_double)]),
    "rp_mic_stats": (c_size_t, [c_void_p, c_void_p, c_size_t]),
    "rp_debug_capture": (c_int32, [POINTER(c_int64)]),
    "rp_record_start": (c_void_p, [c_void_p, c_void_p, _wide, c_void_p]),
    "rp_record_stats": (c_size_t, [c_void_p, c_void_p, c_size_t]),
    "rp_record_stop": (c_size_t, [c_void_p, c_void_p, c_size_t]),
    "rp_debug_recordings": (c_int32, []),
    "rp_camera_snapshot_png": (c_int32, [c_void_p, _wide]),
    "rp_pattern_frame": (c_int32, [c_uint32, c_uint32, c_uint32, c_uint32, c_void_p, c_size_t]),
    "rp_sound_open": (c_void_p, [_wide, c_int64]),
    "rp_sound_info": (c_size_t, [c_void_p, c_void_p, c_size_t]),
    "rp_sound_read": (c_int64, [c_void_p, c_void_p, c_size_t]),
    "rp_sound_close": (c_int32, [c_void_p]),
    "rp_sound_seek": (c_int32, [c_void_p, c_uint64]),
    "rp_feed_open": (c_void_p, [c_uint32, c_uint32]),
    "rp_feed_info": (c_size_t, [c_void_p, c_void_p, c_size_t]),
    "rp_feed_push": (c_int64, [c_void_p, c_void_p, c_uint64]),
    "rp_feed_queued": (c_int64, [c_void_p]),
    "rp_feed_play": (c_int32, [c_void_p, c_double]),
    "rp_feed_stop": (c_int32, [c_void_p, c_double]),
    "rp_feed_pause": (c_int32, [c_void_p, c_int32]),
    "rp_feed_now": (c_double, [c_void_p]),
    "rp_feed_close": (c_int32, [c_void_p]),
    "rp_rack_biquads": (c_int32, [c_void_p, c_uint64, c_uint32, c_void_p, c_uint32, c_void_p, c_size_t]),
    "rp_rack_compress": (c_int32, [c_void_p, c_uint64, c_uint32, c_void_p, c_void_p, c_size_t]),
    "rp_rack_limit": (c_int32, [c_void_p, c_uint64, c_uint32, c_double, c_double, c_uint32, c_void_p, c_size_t]),
    "rp_rack_gate": (c_int32, [c_void_p, c_uint64, c_uint32, c_void_p, c_void_p, c_size_t, c_void_p]),
    "rp_stretch_new": (c_void_p, [c_uint32, c_uint32, c_double]),
    "rp_stretch_new_fine": (c_void_p, [c_uint32, c_uint32, c_double, c_int32]),
    "rp_stretch_push": (c_int32, [c_void_p, c_void_p, c_uint64]),
    "rp_stretch_finish": (c_int32, [c_void_p]),
    "rp_stretch_wanted": (c_int64, [c_void_p]),
    "rp_stretch_pull": (c_int64, [c_void_p, c_void_p, c_uint64, c_void_p]),
    "rp_stretch_close": (c_int32, [c_void_p]),
    "rp_flac_frames": (c_int64, [c_void_p, c_uint64, c_uint32, c_uint32, c_uint32, c_uint64, c_uint32, c_uint32, c_void_p,
                                 c_size_t, c_void_p, c_size_t, c_void_p, c_size_t]),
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


def _doubles(a: Any, ndim: int, what: str) -> Any:
    """Checks that `a` is a writable C-contiguous float64 array of `ndim` dimensions (anything else would be read
    or written as the wrong memory)."""
    m = memoryview(a)
    if m.format != "d" or not m.c_contiguous or m.readonly or m.ndim != ndim:
        raise TypeError(f"{what}: a writable C-contiguous float64 array of {ndim} dimension{'s' if ndim > 1 else ''}")
    return a.ctypes.data


def rack_biquads(x: Any, coef: Any, state: Any) -> None:
    """Runs biquads in series over `x` (numpy float64, frames x channels), in place. `coef`: bands x 5 (b0, b1, b2,
    a1, a2, with a0 = 1). `state`: 2 x channels x bands float64 numbers, zeros to start; keep it between calls."""
    _check(lib().rp_rack_biquads(_doubles(x, 2, "x"), x.shape[0], x.shape[1], _doubles(coef, 2, "coef"),
                                 coef.size // 5, _doubles(state, 1, "state"), state.size))


def rack_compress(x: Any, settings: Any, state: Any) -> None:
    """Runs a compressor over `x` (numpy float64, frames x channels), in place. `settings`: 8 float64 numbers:
    threshold (dB), 1 / ratio, knee (dB), attack and release factors (exp(-1 / (seconds x rate))), make-up (dB),
    link (0 to 1), detector (0 decoupled, 1 branching). `state`: 2 x channels numbers, zeros to start."""
    if settings.size != 8:
        raise ValueError("8 settings")
    _check(lib().rp_rack_compress(_doubles(x, 2, "x"), x.shape[0], x.shape[1], _doubles(settings, 1, "settings"),
                                  _doubles(state, 1, "state"), state.size))


def rack_limit(x: Any, ceiling: float, release: float, lookahead: int, state: Any) -> None:
    """Limits `x` (numpy float64, frames x channels) to `ceiling` dB, in place; it comes out `lookahead` frames late.
    `release`: exp(-1 / (seconds x rate)). `state`: 1 + lookahead x (2 + channels) numbers, zeros to start."""
    _check(lib().rp_rack_limit(_doubles(x, 2, "x"), x.shape[0], x.shape[1], ceiling, release, lookahead,
                               _doubles(state, 1, "state"), state.size))


def rack_gate(x: Any, settings: Any, state: Any, mask: Any = None) -> None:
    """Gates `x` (numpy float64, frames x channels), in place. `settings`: 7 float64 numbers (open and close levels, linear;
    hold in frames; the follower's decay, the gain's attack and release factors; closed gain, linear). `state`: 4
    float64 numbers (follower, open, frames below the close level, gain), kept between calls; the gain starts at the
    closed gain. `mask`: None, or a writable C-contiguous uint8 or bool array of `frames` that gets 1 where the gate is
    open (see rp_rack_gate)."""
    ptr = None
    if mask is not None:
        m = memoryview(mask)
        if m.format not in ("B", "?") or not m.c_contiguous or m.readonly or m.ndim != 1 or m.shape[0] != x.shape[0]:
            raise TypeError("mask: a writable C-contiguous uint8 or bool array of 1 dimension, one for each frame")
        ptr = mask.ctypes.data if x.shape[0] else None
    _check(lib().rp_rack_gate(_doubles(x, 2, "x"), x.shape[0], x.shape[1], _doubles(settings, 1, "settings"),
                              _doubles(state, 1, "state"), state.size, ptr))


class FlacFrames(NamedTuple):
    """What `flac_frames` made: the frames' bytes one after another, each frame's size, and the counts of the stereo
    modes (left/right, left/side, side/right, mid/side, independent channels) and of the subframe kinds (constant,
    verbatim, fixed, LPC)."""
    data: bytes
    sizes: list[int]
    modes: tuple[int, ...]
    kinds: tuple[int, ...]


def _whole(v: Any, low: int, high: int, what: str) -> int:
    """`v` as a whole number in low..high (a bool or a fraction is a mistake here, and ctypes would not notice)."""
    if isinstance(v, bool) or not hasattr(v, "__index__"):
        raise TypeError(f"{what}: a whole number")
    v = v.__index__()
    if not low <= v <= high:
        raise ValueError(f"{what}: {low} to {high}")
    return int(v)


def flac_frames(samples: Any, rate: int, bits: int, first_frame: int = 0, block: int = 4096, level: int = 5) -> FlacFrames:
    """Codes `samples` (a C-contiguous int32 numpy array, frames x channels, 1 to 8 channels, every value within `bits`
    bits, `bits` 4 to 24) as FLAC frames of `block` samples (the last shorter if the samples end inside one), numbered
    from `first_frame`, at `level` 0 to 8, for a stream of `rate` Hz (see rp_flac_frames). The bytes are those of
    latheport's numpy coder (sound/flac.py). Safe from several threads at once: the call lets go of the interpreter."""
    m = memoryview(samples)
    if m.format not in ("i", "l") or m.itemsize != 4 or not m.c_contiguous or m.ndim != 2:
        raise TypeError("samples: a C-contiguous int32 array of 2 dimensions (frames x channels)")
    frames, channels = m.shape
    if not 1 <= channels <= 8:
        raise ValueError("samples: 1 to 8 channels")
    rate = _whole(rate, 1, 655350, "rate")
    bits = _whole(bits, 4, 24, "bits")
    first_frame = _whole(first_frame, 0, (1 << 31) - 1, "first_frame")
    block = _whole(block, 1, 65535, "block")
    level = _whole(level, 0, 8, "level")
    blocks = -(-frames // block)
    cap = frames * channels * 4 + blocks * (24 + 8 * channels)  # a frame is never bigger than its samples verbatim
    out = bytearray(cap)
    sizes = (c_uint32 * blocks)()
    stats = (c_uint64 * 9)()
    n = _check(lib().rp_flac_frames(samples.ctypes.data if frames else None, frames, channels, bits, rate, first_frame, block,
                                    level, ctypes.addressof((ctypes.c_char * cap).from_buffer(out)) if cap else None, cap,
                                    ctypes.addressof(sizes) if blocks else None, blocks, ctypes.addressof(stats), 9))
    return FlacFrames(bytes(memoryview(out)[:n]), list(sizes), tuple(stats[:5]), tuple(stats[5:]))


def _floats32(a: Any, what: str, writable: bool = False) -> Any:
    """Checks that `a` is a C-contiguous float32 array of 2 dimensions (frames x channels), writable if asked."""
    try:
        m = memoryview(a)
    except TypeError:
        raise TypeError(f"{what}: a C-contiguous float32 numpy array (frames x channels)") from None
    if m.format != "f" or not m.c_contiguous or m.ndim != 2 or (writable and m.readonly):
        raise TypeError(f"{what}: a C-contiguous float32 array of 2 dimensions (frames x channels)")
    return m


@final
class Stretcher:
    """Changes the speed of sound without changing its pitch, offline: the engine that plays at 0.25x to 4x, run over a
    whole piece. `Stretcher(rate, channels, speed)`, then `push` float32 arrays (frames x channels) as they come and
    `pull` the result; `finish()` says there is no more input. `speed` is 0.25 to 4 (any value; 1.0 gives the input back
    bit for bit); `rate` 8000 to 384000 Hz; `channels` 1 to 8.

    The output starts with the input's first frame (no latency, nothing put in front of it) and n input frames come out
    as round(n / speed) frames, to within one frame. How the input is cut into pushes and the output into pulls changes
    nothing in the result. `pull` makes only the output it is asked for, so push a whole piece or what `wanted` says;
    pushing without pulling holds the input in memory. Every call lets go of the interpreter while it works. One
    stretcher is for one thread at a time (calls wait for each other); several stretchers run side by side.

    `sound` says how it is done: "live" as the player does it, "music" slower and better (held notes and hits are taken
    apart, and each hit is laid down once at its place), "voice" for one voice alone (speech, a solo)."""

    def __init__(self, rate: int, channels: int, speed: float, sound: str = "live") -> None:
        rate = _whole(rate, 8000, 384000, "rate")
        channels = _whole(channels, 1, 8, "channels")
        if isinstance(speed, (bool, str, bytes)) or not hasattr(speed, "__float__"):
            raise TypeError("speed: a number")
        speed = float(speed)
        if not 0.25 <= speed <= 4.0:  # also false for NaN
            raise ValueError("speed: 0.25 to 4")
        if sound not in ("live", "music", "voice"):
            raise ValueError('sound: "live", "music" or "voice"')
        h = lib().rp_stretch_new(rate, channels, speed) if sound == "live" else \
            lib().rp_stretch_new_fine(rate, channels, speed, int(sound == "voice"))
        if not h:
            raise ReelportError(lib().rp_last_code(), _last_error())
        self._h: int | None = h
        self.rate: int = rate
        self.channels: int = channels
        self.speed: float = speed
        self.ended: bool = False
        """True once `finish()` was called and a pull has returned everything: nothing more will come."""

    @property
    def handle(self) -> int:
        if self._h is None:
            raise ReelportError(Code.HANDLE, "the stretcher is closed")
        return self._h

    def push(self, samples: Any) -> None:
        """Appends `samples`: a C-contiguous float32 array of 2 dimensions, frames x channels, finite values."""
        m = _floats32(samples, "samples")
        if m.shape[1] != self.channels:
            raise ValueError(f"samples: {self.channels} channels, not {m.shape[1]}")
        frames = m.shape[0]
        _check(lib().rp_stretch_push(self.handle, samples.ctypes.data if frames else None, frames))

    def finish(self) -> None:
        """Says there is no more input: the rest is pulled and then `ended` is True."""
        _check(lib().rp_stretch_finish(self.handle))

    @property
    def wanted(self) -> int:
        """Input frames the next output still needs (0: it can be made, or the stretcher is finished)."""
        return int(_check(lib().rp_stretch_wanted(self.handle)))

    def pull(self, max_frames: int) -> Any:
        """Returns up to `max_frames` frames of the stretched sound (a float32 array, frames x channels). An array
        shorter than asked for means what there is now: empty when more input is needed, or when `ended` (read it
        after the call: it says which of the two)."""
        import numpy as np

        max_frames = _whole(max_frames, 0, 1 << 28, "max_frames")
        out = np.empty((max_frames, self.channels), np.float32)
        status = c_int32(-1)
        n = _check(lib().rp_stretch_pull(self.handle, out.ctypes.data if max_frames else None, max_frames,
                                         ctypes.addressof(status)))
        self.ended = status.value == 2
        return out if n == max_frames else out[:n].copy()

    def close(self) -> None:
        if self._h is not None:
            h, self._h = self._h, None
            lib().rp_stretch_close(h)

    def __enter__(self) -> Stretcher:
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()

    def __del__(self) -> None:
        with contextlib.suppress(Exception):
            self.close()


def stretch(samples: Any, rate: int, speed: float) -> Any:
    """`samples` (float32, frames x channels) at `speed` (0.25 to 4) with the pitch kept, as one array of
    round(frames / speed) frames (see Stretcher)."""
    import numpy as np

    m = _floats32(samples, "samples")
    frames, channels = m.shape
    parts = []
    with Stretcher(rate, channels, speed) as s:
        step = 1 << 20
        for i in range(0, frames, step):
            s.push(samples[i:i + step])
            while True:
                part = s.pull(1 << 18)
                parts.append(part)
                if len(part) < 1 << 18:
                    break
        s.finish()
        while not s.ended:
            part = s.pull(1 << 18)
            if not len(part) and not s.ended:  # finished, yet nothing comes and it has not ended: never wait for ever
                raise ReelportError(Code.STATE, "the stretcher gave nothing after finish")
            parts.append(part)
    return np.concatenate(parts) if parts else np.empty((0, channels), np.float32)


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
    reelport doesn't read that codec's headers). `path` may be an http:// or https:// address. ReelportError (IO)
    when reelport can't read it; for an address that can't be read NETWORK, NOT_FOUND (a 404) or CERTIFICATE."""
    cap = 64 << 10
    for _ in range(4):
        buf = ctypes.create_string_buffer(cap)
        n = lib().rp_probe_json(os.fspath(path), buf, cap)
        if n == 0:
            raise ReelportError(_last_code(), _last_error())
        if n < cap:
            return dict(json.loads(buf.raw[:n].decode("utf-8", "replace")))
        cap = n + 256
    raise ReelportError(Code.BUFFER, "the media info kept growing")


def _last_code() -> int:
    """The code of a failed probe: a web address's own (NETWORK, CERTIFICATE, NOT_FOUND, PLAYLIST), else IO as
    always."""
    code = lib().rp_last_code()
    return code if code in (Code.NETWORK, Code.CERTIFICATE, Code.NOT_FOUND, Code.PLAYLIST, Code.PROTECTED) else Code.IO


def title_path(disc: str | os.PathLike[str], title: int) -> str:
    """The path naming title `title` of the DVD at `disc` (a folder holding VIDEO_TS, the VIDEO_TS folder, an image
    file, a drive): the disc's path, "|title=" and the number. Wherever a path is taken it plays that title."""
    base = os.fspath(disc)
    if "|title=" in base:
        base = base[:base.rindex("|title=")]
    return f"{base}|title={int(title)}"


def playlist_path(disc: str | os.PathLike[str], playlist: int) -> str:
    """The path naming playlist `playlist` (its file's number: 00003.mpls is 3) of the Blu-ray or AVCHD disc at `disc`
    (a folder holding BDMV, the BDMV folder, its index.bdmv, an image file, a drive): the disc's path, "|playlist="
    and the number. Wherever a path is taken it plays that playlist."""
    base = os.fspath(disc)
    if "|playlist=" in base:
        base = base[:base.rindex("|playlist=")]
    return f"{base}|playlist={int(playlist)}"


def read_list(path: str | os.PathLike[str]) -> dict[str, Any]:
    """The entries of a playlist file or address (rp_read_list): PLS, ASX (its XML, the [Reference] form and an
    .asx of bare addresses), XSPF, or an M3U of addresses or of IPTV channels; lists inside it read in their place,
    8 deep at most. {"kind", "title", "entries": [{"url", "title", "creator", "length"}], "skipped",
    "depth_limited"} (length -1: not given). An IPTV list's entries also have "tvg_id", "tvg_name", "logo", "chno"
    and "group" when given, and the list "attributes" ([[name, value], ...] of its #EXTM3U line), "options_ignored"
    and "local_left_out" when there are any (a list from the web keeps network entries only). ReelportError (IO)
    when it can't be read or holds nothing reelport plays, with why; for an address NETWORK, NOT_FOUND or
    CERTIFICATE."""
    cap = 64 << 10
    for _ in range(4):
        buf = ctypes.create_string_buffer(cap)
        n = lib().rp_read_list(os.fspath(path), buf, cap)
        if n == 0:
            raise ReelportError(_last_code(), _last_error())
        if n < cap:
            return dict(json.loads(buf.raw[:n].decode("utf-8", "replace")))
        cap = n + 256
    raise ReelportError(Code.BUFFER, "the list kept growing")


def set_user_agent(agent: str | None) -> None:
    """The user agent sent with every web request from now on (rp_set_user_agent): printable ASCII, 1 to 128
    characters; None for "reelport/<version>". ReelportError (ARG) for anything else."""
    _check(lib().rp_set_user_agent(agent or None))


def set_ffmpeg(path: str | os.PathLike[str] | None) -> None:
    """Where ffmpeg.exe is (rp_set_ffmpeg; ffprobe.exe beside it says what files hold): files, video tracks and sound
    tracks reelport can't read or decode itself are decoded by it from now on. None turns that off (such a file then
    fails with Code.NEEDS_FFMPEG). ReelportError (NOT_FOUND) when there is no file at `path`."""
    _check(lib().rp_set_ffmpeg(os.fspath(path) if path else None))


def ffmpeg() -> str:
    """The FFmpeg path set ("" when none)."""
    return _text(lambda b, n: lib().rp_ffmpeg(b, n))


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


class Cue(NamedTuple):
    """One timed piece of subtitle text: times in milliseconds, `text` without markup (lines joined by \\n),
    `raw` as written, `settings` the placement written beside the times (WebVTT cue settings, SubRip's box,
    TTML's region)."""

    start_ms: float
    end_ms: float
    text: str
    raw: str
    settings: str


@dataclass(frozen=True)
class Subtitles:
    """A read subtitle file. `format` is one of Srt, WebVtt, Ass, Ssa, Sami, Ttml, Sbv, SubViewer, MicroDvd, Mpl2,
    Lrc; `code_page` the Windows code page the text was read as (65001 UTF-8, 1200/1201 UTF-16); `fps` the frame
    rate frame-counted times used (`fps_assumed`: the 23.976 default). For ASS and SSA, `script` has the info,
    the styles and per cue its event fields (see reelport.h, rp_subs_read)."""

    format: str
    code_page: int
    fps: float | None
    fps_assumed: bool
    cues: list[Cue]
    script: dict[str, Any] | None


def read_subtitles(source: str | os.PathLike[str] | bytes, code_page: int | None = None, fps: float | None = None,
                   duration_ms: float | None = None) -> Subtitles:
    """Reads a subtitle file (a path, or its bytes) with reelport's readers (rp_subs_read): SubRip, WebVTT, ASS,
    SSA, SAMI, TTML/DFXP, SBV, SubViewer 2, MicroDVD, MPL2 and LRC, in any Unicode encoding or a legacy Windows
    code page (`code_page`, else guessed). `fps`: the video's frame rate, for MicroDVD files that give none;
    `duration_ms`: where lyrics' last line ends. ReelportError (IO) when it isn't subtitles reelport reads."""
    data = source if isinstance(source, bytes) else Path(source).read_bytes()
    n = c_size_t(0)
    d = lib()
    p = d.rp_subs_read(data, len(data), code_page or 0, fps or 0.0, duration_ms or 0.0, ctypes.byref(n))
    return _subtitles(p, n)


def read_subtitle_track(path: str | os.PathLike[str], track_id: int) -> Subtitles:
    """The cues of a text subtitle track inside a Matroska, WebM, MP4 or QuickTime file (rp_subs_track), by its id
    in `probe(path)["tracks"]`. ReelportError (IO) when it is not a text subtitle track reelport reads."""
    n = c_size_t(0)
    return _subtitles(lib().rp_subs_track(os.fspath(path), track_id, ctypes.byref(n)), n)


def _subtitles(p: int | None, n: c_size_t) -> Subtitles:
    d = lib()
    if not p:
        raise ReelportError(Code.IO, _last_error())
    try:
        j = json.loads(ctypes.string_at(p, n.value).decode("utf-8"))
    finally:
        d.rp_subs_free(p, n.value)
    # raw comes as null when it is the same as text
    rows, cues = j["cues"], []
    rows.reverse()
    while rows:  # each row freed as its cue is made: a long file isn't held twice
        s, e, t, r, st = rows.pop()
        cues.append(Cue(s, e, t, t if r is None else r, st))
    return Subtitles(j["format"], j["code_page"], j["fps"], j["fps_assumed"], cues, j["script"])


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
    _visual_octets = 0  # the visualizer's last frame, or the size asked for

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
        credentials: tuple[str, str] | tuple[str, str, bool] | None = None,
    ) -> None:
        """`host_frames`: no window; the pictures come to the host (take_frame_into), scaled to fit `frames_box`
        (width, height; None: the video's own size). `credentials`: (user, password) or (user, password,
        allow_basic) for an rtsp:// camera that asks for them (see set_credentials)."""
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
        h = d.rp_open(None if path is None or credentials else os.fspath(path), byref(o))
        if not h:
            code = d.rp_last_code()
            raise ReelportError(code if code < 0 else Code.IO, _last_error())
        self._h: int | None = h
        self._lock = threading.Lock()
        self._pump: threading.Thread | None = None
        self._handler: Callable[[Event], None] | None = None
        _open_players.add(self)
        if credentials:
            # opened empty, the credentials set, then the address loaded: they reach its first connection
            self.set_credentials(*credentials)
            if path is not None:
                try:
                    self.load(path, start, paused=paused, muted=muted)
                except BaseException:
                    self.close()
                    raise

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

    def set_credentials(self, user: str | None, password: str = "", allow_basic: bool = False) -> None:
        """The user name and password an rtsp:// camera is asked with by the loads that follow (rp_set_credentials):
        kept in memory only, never in an error, a title or the statistics. Digest is used whenever the camera
        offers it; Basic, which sends the password readable on the network, only with `allow_basic` (the user
        agreed). A camera that refuses them fails the load with Code.AUTH. None or "" forgets them."""
        _check(lib().rp_set_credentials(self.handle, user or None, password, 1 if allow_basic else 0))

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
        """The playback's numbers, and `error`: why it failed (None: it hasn't), there as soon as `state` is ERROR."""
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
            x["kind"] = _KINDS.get(x["kind"], TrackKind.SOUND)
            out.append(Track(**x))
        return out

    def select_track(self, kind: TrackKind, track_id: int) -> None:
        """Plays track `track_id` of `kind`. A subtitle track (text or pictures) is read on a thread of its own and
        shown once read; 0 turns subtitles off."""
        _check(lib().rp_select_track(self.handle, int(kind), track_id))

    def load_subtitles(self, path: str | os.PathLike[str] | None, code_page: int | None = None) -> None:
        """Shows the subtitle file at `path` over the video from now on (None: none): ASS and SSA as written, the
        other text formats in reelport's own look, a Blu-ray .sup or a VobSub .idx (or .sub) as its pictures. Read
        before this returns; ReelportError when it can't be."""
        _check(lib().rp_subs_load(self.handle, None if path is None else os.fspath(path), code_page or 0))

    def set_subtitle_delay(self, ms: float) -> None:
        """Shows every subtitle `ms` later than its time (negative: sooner), whatever is shown now or later in this
        playback; 0 puts them back. Each file opened starts at 0."""
        _check(lib().rp_subs_delay(self.handle, float(ms)))

    def set_subtitle_lift(self, px: int) -> None:
        """Keeps subtitles above the bottom `px` pixels of the window while the host's controls cover them there
        (0: where they are); a paused picture is drawn again with them moved."""
        _check(lib().rp_subs_lift(self.handle, max(0, int(px))))

    def chapters(self) -> list[Chapter]:
        n = _check(lib().rp_chapter_count(self.handle))
        out = []
        for i in range(n):
            s, e = c_double(), c_double()
            title = ctypes.create_string_buffer(1024)
            _check(lib().rp_chapter_get(self.handle, i, byref(s), byref(e), title, 1024))
            out.append(Chapter(s.value, e.value, title.value.decode("utf-8", "replace")))
        return out

    def chapter(self, index: int) -> None:
        """Goes to chapter `index` (0-based, as chapters() lists them): the exact frame of its start."""
        _check(lib().rp_chapter(self.handle, int(index)))

    def chapter_next(self) -> None:
        """The next chapter (ReelportError NOT_FOUND in the last one)."""
        _check(lib().rp_chapter_next(self.handle))

    def chapter_prev(self) -> None:
        """The chapter before when within 1 s of this chapter's start, else this chapter's start."""
        _check(lib().rp_chapter_prev(self.handle))

    def titles(self) -> dict[str, Any]:
        """The disc playing: Disc.titles()'s dict with "playing", the title (DVD) or playlist (Blu-ray) playing."""
        return dict(json.loads(_text(lambda b, n: _check_text(lib().rp_titles_json(self.handle, b, n)))))

    def title(self, number: int) -> None:
        """Plays title `number` (1-based) of the disc playing, from its start (a Blu-ray: the playlist its HDMV
        commands play; ReelportError UNSUPPORTED for a BD-J title)."""
        _check(lib().rp_title(self.handle, int(number)))

    def playlist(self, number: int) -> None:
        """Plays playlist `number` (00003.mpls is 3) of the Blu-ray playing, from its start."""
        _check(lib().rp_playlist(self.handle, int(number)))

    def dvd_key(self, key: DvdKey | str) -> None:
        """A remote's key for a DVD played as a whole (opened by the disc's own path): "up", "down", "left",
        "right", "activate", "title_menu", "root_menu" or "resume" (ReelportError NOT_FOUND: nothing for it here)."""
        k = DvdKey[key.upper()] if isinstance(key, str) else DvdKey(key)
        _check(lib().rp_dvd_key(self.handle, int(k)))

    def dvd_point(self, x: int, y: int, activate: bool = False) -> int:
        """Selects (and with `activate` activates) the button at (x, y) of the DVD's picture in its stored pixels;
        the button's number, 0 when none is there."""
        code = lib().rp_dvd_point(self.handle, int(x), int(y), 1 if activate else 0)
        if code < 0:
            _check(code)
        return int(code)

    def dvd_menu(self, menu: int) -> None:
        """Goes to a menu of the DVD played as a whole: 2 title, 3 root, 4 subpicture, 5 audio, 6 angle, 7 chapter."""
        _check(lib().rp_dvd_menu(self.handle, int(menu)))

    def dvd_state(self) -> dict[str, Any]:
        """The DVD's navigation as rp_stats gives it ("disc" -> "nav"): domain, title, chapter, button, buttons,
        registers ("gprm", "sprm"), still, resume, stopped, error; {} when no disc plays as a whole."""
        disc = self.stats().get("disc") or {}
        return dict(disc.get("nav") or {})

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
        """A Windows auto-reset event set whenever a new frame waits (QWinEventNotifier can watch it); on Mac and Linux a
        file descriptor readable while one waits (QSocketNotifier, select); 0 when the player was not opened with
        host_frames. Valid until close()."""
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
    def visual_attach(self, hwnd: int, log: bool = False, host: bool = False) -> None:
        """Draws the visualizer into window `hwnd` (the host's own; 0 stops it). `log` keeps a frame log. With `host`
        (and `hwnd` 0) there is no window: give the size with `visual_size` and take the frames with
        `visual_snapshot`, one after another. That is the only way off Windows."""
        _check(lib().rp_visual_attach(self.handle, hwnd or None, (VISUAL_LOG if log else 0) | (VISUAL_HOST if host else 0)))

    def visual_size(self, width: int, height: int, scale: float = 1.0) -> None:
        """With `visual_attach(0, host=True)`: the frames' size in pixels, and the screen's scale (1 at 96 DPI)."""
        _check(lib().rp_visual_size(self.handle, width, height, scale))
        self._visual_octets = max(self._visual_octets, width * height * 4)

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
        for _ in range(4):
            size = self._visual_octets
            buf = (c_uint8 * max(size, 1))()
            code = lib().rp_visual_snapshot(self.handle, buf, size, byref(w), byref(h))
            if code == Code.OK:
                return w.value, h.value, ctypes.string_at(buf, w.value * h.value * 4)
            if code != Code.BUFFER:
                _check(code)
            self._visual_octets = w.value * h.value * 4
        raise ReelportError(Code.BUFFER, "the visualizer's window kept changing size")

    def command_counts(self) -> tuple[int, int, int]:
        """Storm-test aid: commands queued, taken and waiting."""
        q, t, w = c_uint64(), c_uint64(), c_uint64()
        _check(lib().rp_debug_commands(self.handle, byref(q), byref(t), byref(w)))
        return q.value, t.value, w.value


@final
class Disc:
    """A DVD or Blu-ray disc as a tree of files (rp_disc_open): an image file, a disc folder (VIDEO_TS or BDMV laid out
    as files), or a drive or volume read as raw sectors (a device path, as reelport.h's DISCS says, with no trailing
    backslash). UDF (1.02 to 2.60) or ISO 9660 with Joliet names is read from the sectors, UDF first.

    `Disc.from_source(read, sectors)` reads a disc whose sectors the caller supplies: `read(sector, count)` returns
    count * 2048 bytes (fewer is a short read, an error; raising is an error too); `close()`, if given, is called
    once when the disc is closed."""

    ISO9660 = 1
    NO_JOLIET = 2
    TEST_WRONG_EXTENT = 0x80000000

    def __init__(self, path: str | os.PathLike[str] | None = None, flags: int = 0, *, _handle: int | None = None) -> None:
        self._keep: tuple[Any, ...] = ()
        if _handle is not None:
            h = _handle
        else:
            if path is None:
                raise ReelportError(Code.ARG, "no path")
            h = lib().rp_disc_open(os.fspath(path), flags)
            if not h:
                raise ReelportError(_disc_code(), _last_error())
        self._h: int | None = h
        self._info: dict[str, Any] | None = None

    @classmethod
    def from_source(cls, read: Callable[[int, int], bytes], sectors: int, close: Callable[[], None] | None = None,
                    name: str = "a Python source", flags: int = 0) -> Disc:
        def on_read(_ctx: Any, sector: int, count: int, buf: Any) -> int:
            try:
                data = read(sector, count)
            except Exception:  # noqa: BLE001 (nothing may unwind into reelport: any failure is a read error)
                return -1
            n = min(len(data), count * SECTOR) // SECTOR
            ctypes.memmove(buf, data, n * SECTOR)
            return n

        def on_close(_ctx: Any) -> None:
            if close is not None:
                with contextlib.suppress(Exception):
                    close()

        rd, cl = _SECTORS_CB(on_read), _CLOSE_CB(on_close)
        nm = name.encode("utf-8")
        src = _BlockSource(size=ctypes.sizeof(_BlockSource), ctx=None, sectors=sectors, read=rd, close=cl, name=nm)
        h = lib().rp_disc_open_source(byref(src), flags)
        if not h:
            raise ReelportError(_disc_code(), _last_error())
        d = cls(_handle=h)
        d._keep = (rd, cl, nm)   # the callbacks live as long as the disc
        return d

    @property
    def handle(self) -> int:
        if self._h is None:
            raise ReelportError(Code.HANDLE, "the disc is closed")
        return self._h

    def close(self) -> None:
        if self._h is not None:
            lib().rp_disc_close(self._h)
            self._h = None

    def __enter__(self) -> Disc:
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()

    def __del__(self) -> None:
        with contextlib.suppress(Exception):
            self.close()

    def info(self) -> dict[str, Any]:
        """rp_disc_json: source, name, sectors, file_system, label, layout, notes, files [{path, size, sector}],
        folders."""
        if self._info is None:
            self._info = dict(json.loads(_text(lambda b, n: lib().rp_disc_json(self.handle, b, n))))
        return self._info

    @property
    def files(self) -> list[dict[str, Any]]:
        return list(self.info()["files"])

    def read(self, path: str, offset: int = 0, size: int = -1) -> bytes:
        """`size` bytes (all to the end when negative) from `offset` of the file at `path`."""
        if size < 0:
            entry = next((f for f in self.files if f["path"].lower() == path.replace("\\", "/").strip("/").lower()), None)
            if entry is None:
                raise ReelportError(Code.NOT_FOUND, f"no file {path} on the disc")
            size = max(0, entry["size"] - offset)
        buf = ctypes.create_string_buffer(max(size, 1))
        got = c_size_t()
        _check(lib().rp_disc_read(self.handle, path.encode("utf-8"), offset, buf, size, byref(got)))
        return buf.raw[:got.value]

    def read_into(self, path: str, offset: int, buffer: Any) -> int:
        """Reads into a writable buffer (a bytearray, memoryview, ctypes array); returns the bytes read."""
        n = len(memoryview(buffer).cast("B"))
        arr = (c_uint8 * n).from_buffer(buffer)
        got = c_size_t()
        _check(lib().rp_disc_read(self.handle, path.encode("utf-8"), offset, arr, n, byref(got)))
        return got.value

    def sectors(self, sector: int, count: int = 1) -> bytes:
        """`count` sectors from the block source as they are."""
        buf = ctypes.create_string_buffer(count * SECTOR)
        _check(lib().rp_disc_sectors(self.handle, sector, count, buf))
        return buf.raw

    def titles(self) -> dict[str, Any]:
        """A DVD's titles (rp_disc_titles_json): layout, source, name, file_system, label, provider, region_mask,
        first_play_title, default_title, notes, titles [{title, titleset, title_in_set, length, chapters [{start,
        length}], angles, cells, sectors, video {format, aspect, width, height, mpeg2, letterboxed, pan_scan,
        letterbox, film}, audio [{stream, format, language, channels, rate, bits, extension, stream_id, name}],
        subpictures [{stream, language, extension, stream_id, name}]}].
        A Blu-ray or AVCHD disc: layout "bluray", names ("bdmv" or "avchd"), source, file_system, label, navigation
        ("hdmv" or "bd-j"), menus, first_play (the playlist the disc's path alone plays), main (the main feature),
        titles [{number, object, bdj, interactive}], playlists [{number, seconds, chapters [start s], items, clips,
        audio [{pid, codec, language, name}], subtitles [...], menu, folded (null, "short" or "same as N")}], list
        (the title list: playlists longest first, folded ones left out), notes.
        ReelportError UNSUPPORTED for a disc with neither, PROTECTED for one that is refused."""
        return dict(json.loads(_text(lambda b, n: _check_text(lib().rp_disc_titles_json(self.handle, b, n)))))


def _check_text(n: int) -> int:
    """A text call's length; 0 is a failure (rp_last_code says which)."""
    if n == 0:
        code = lib().rp_last_code()
        raise ReelportError(code if code < 0 else Code.IO, _last_error())
    return n


def _disc_code() -> int:
    code = lib().rp_last_code()
    return code if code in (Code.NOT_FOUND, Code.ARG) else Code.IO


def discs_open() -> int:
    """Discs open now (a test aid)."""
    return int(lib().rp_debug_discs())


# ---- cameras and microphones (interface version 16) -----------------------------------------------------------------
class _CameraOptions(Structure):
    _fields_ = [("size", c_uint32), ("flags", c_uint32), ("hwnd", c_void_p), ("width", c_uint32), ("height", c_uint32),
                ("fps", c_double), ("subtype", c_char * 8)]


def clock() -> float:
    """The performance counter in seconds: the clock camera frame times and microphone times are on (the same as
    time.perf_counter)."""
    return float(lib().rp_clock())


def cameras() -> list[dict[str, Any]]:
    """The cameras and capture cards the system lists: [{"id", "name"}] ("id" is what Camera takes)."""
    t = _text(lambda b, n: lib().rp_cameras_json(b, n))
    if not t:
        code = lib().rp_last_code()
        if code < 0:
            raise ReelportError(code, _last_error())
        return []
    return list(json.loads(t))


def camera_formats(camera_id: str) -> list[dict[str, Any]]:
    """A camera's formats: [{"index", "width", "height", "fps", "fps_num", "fps_den", "subtype", "path"}] ("path":
    "direct" for NV12, "repacked" for YUY2, "decoded" for MJPEG and the rest)."""
    t = _text(lambda b, n: _check_text(lib().rp_camera_formats_json(camera_id.encode(), b, n)))
    return list(json.loads(t))


def debug_capture() -> dict[str, int]:
    """Cameras and microphones open now and their threads (leak checks: all 0 once every one is closed)."""
    out = (c_int64 * 4)()
    lib().rp_debug_capture(out)
    return {"cameras": out[0], "camera_threads": out[1], "mics": out[2], "mic_threads": out[3]}


@final
class Camera:
    """A camera or capture card shown through reelport's renderer: in `hwnd` (the host's window, drawn into whole) or,
    for 0, in a window of its own. `width`, `height`, `fps` and `subtype` pick the format (0 or "" for any: the
    largest up to 1920x1080, then the fastest, then NV12, YUY2, MJPEG). Opening fails with ReelportError NOT_FOUND,
    BUSY (another app has it), DENIED (Windows' privacy settings or another refusal), UNSUPPORTED (the format) or
    DEVICE, the message in plain words. Off Windows there is no window (`hwnd` is refused): take its pictures with
    snapshot()."""

    HIDDEN = 4096
    TEST_NO_REPACK = 1 << 30
    TEST_NO_PRESENT = 1 << 29

    def __init__(self, camera_id: str, *, hwnd: int = 0, width: int = 0, height: int = 0, fps: float = 0.0,
                 subtype: str = "", flags: int = 0) -> None:
        o = _CameraOptions(sizeof(_CameraOptions), flags, hwnd or None, width, height, fps, subtype.encode()[:7])
        h = lib().rp_camera_open(camera_id.encode(), byref(o))
        if not h:
            raise ReelportError(lib().rp_last_code(), _last_error())
        self._h: int | None = h

    @property
    def handle(self) -> int:
        if self._h is None:
            raise ReelportError(Code.HANDLE, "the camera is closed")
        return self._h

    def close(self) -> None:
        if self._h is not None:
            lib().rp_camera_close(self._h)
            self._h = None

    def __enter__(self) -> Camera:
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()

    def __del__(self) -> None:
        with contextlib.suppress(Exception):
            self.close()

    def state(self) -> State:
        """OPENING until the first frame is shown, PLAYING, ERROR (stats()["error"] says why), CLOSED (its window was
        closed)."""
        return State(_check(lib().rp_camera_state(self.handle)))

    def stats(self) -> dict[str, Any]:
        """width, height, fps, subtype, path, output, frames, shown, gaps, type_changes, first_frame_ms, first_shown_ms
        (from the open), last_time, last_arrived, last_shown (performance-counter seconds), hwnd, error, code."""
        return dict(json.loads(_text(lambda b, n: lib().rp_camera_stats(self.handle, b, n))))

    def log(self) -> list[tuple[float, float, float]]:
        """The frames since the last call: (the frame's own time, when reelport got it, when it was presented)."""
        return [tuple(x) for x in json.loads(_text(lambda b, n: lib().rp_camera_log(self.handle, b, n)))]

    def frame(self, max_width: int, max_height: int) -> tuple[int, int, memoryview]:
        """The next frame, made smaller to fit (never larger): (width, height, BGRA). For a host that shows the camera
        itself, the only way off Windows. A call made before the next frame comes gets that one."""
        w, h = c_uint32(), c_uint32()
        size = lib().rp_camera_frame
        size(self.handle, max(1, max_width), max(1, max_height), None, 0, byref(w), byref(h))
        buf = (c_uint8 * max(1, w.value * h.value * 4))()
        _check(size(self.handle, max(1, max_width), max(1, max_height), buf, len(buf), byref(w), byref(h)))
        return w.value, h.value, memoryview(buf).cast("B")

    def snapshot(self) -> Picture:
        """The next frame the camera sends, as BGRA at its stored size."""
        w, h = c_uint32(), c_uint32()
        lib().rp_camera_snapshot(self.handle, None, 0, byref(w), byref(h))
        buf = ctypes.create_string_buffer(w.value * h.value * 4)
        _check(lib().rp_camera_snapshot(self.handle, buf, len(buf), byref(w), byref(h)))
        return Picture(0.0, w.value, h.value, buf.raw)

    def snapshot_png(self, path: str | os.PathLike[str]) -> None:
        """The next frame the camera sends, written to `path` as PNG (interface version 17). A file already there is
        refused (UNSUPPORTED), never written over."""
        _check(lib().rp_camera_snapshot_png(self.handle, os.fspath(path)))


def mics() -> list[dict[str, Any]]:
    """The microphones and line inputs: [{"id", "name", "default"}]."""
    t = _text(lambda b, n: lib().rp_mics_json(b, n))
    if not t:
        code = lib().rp_last_code()
        if code < 0:
            raise ReelportError(code, _last_error())
        return []
    return list(json.loads(t))


@final
class Mic:
    """A microphone captured in its own format (`mic_id` from mics(); None: the default one). `loopback=True`
    captures what the default sound output plays instead (a test aid)."""

    LOOPBACK = 1

    def __init__(self, mic_id: str | None = None, *, loopback: bool = False) -> None:
        h = lib().rp_mic_open(mic_id.encode() if mic_id else None, self.LOOPBACK if loopback else 0)
        if not h:
            raise ReelportError(lib().rp_last_code(), _last_error())
        self._h: int | None = h
        s = self.stats()
        self.rate: int = s["rate"]
        self.channels: int = s["channels"]

    @property
    def handle(self) -> int:
        if self._h is None:
            raise ReelportError(Code.HANDLE, "the microphone is closed")
        return self._h

    def close(self) -> None:
        if self._h is not None:
            lib().rp_mic_close(self._h)
            self._h = None

    def __enter__(self) -> Mic:
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()

    def __del__(self) -> None:
        with contextlib.suppress(Exception):
            self.close()

    def level(self) -> tuple[float, float]:
        """Peak and RMS over the last 50 ms (0 to 1)."""
        p, r = c_double(), c_double()
        _check(lib().rp_mic_level(self.handle, byref(p), byref(r)))
        return p.value, r.value

    def read(self, frames: int = 48000) -> tuple[list[float], float]:
        """Up to `frames` frames not yet read (interleaved floats) and the performance-counter time of the first."""
        buf = (ctypes.c_float * (frames * self.channels))()
        t = c_double()
        n = lib().rp_mic_read(self.handle, buf, frames, byref(t))
        return list(buf[: n * self.channels]), t.value

    def stats(self) -> dict[str, Any]:
        """rate, channels, bits, float, loopback, frames, queued, glitches, overrun, first_time, last_time, error,
        code."""
        return dict(json.loads(_text(lambda b, n: lib().rp_mic_stats(self.handle, b, n))))


# ---- recording (interface version 17) -------------------------------------------------------------------------------
PATTERN = "reelport:pattern"
"""The test pattern's camera id: numbered frames (pattern_frame draws them) at 1280x720 30 fps and 1920x1080 30 and
60 fps, NV12 or YUY2, frame n at n / fps seconds of the performance counter. Never in cameras()."""
TONE = "reelport:tone"
"""The test tone's microphone id: 48 kHz stereo, 440 Hz at -20 dBFS, a click (5 ms of 1 kHz at 0.8) at every whole
second of the performance counter. Never in mics()."""


class _RecordOptions(Structure):
    _fields_ = [("size", c_uint32), ("flags", c_uint32), ("video_bitrate", c_uint32), ("reserved", c_uint32)]


def debug_recordings() -> int:
    """Recordings writing now (a leak check: 0 once every one has stopped)."""
    return int(lib().rp_debug_recordings())


def pattern_frame(width: int, height: int, n: int, us: int) -> bytes:
    """The test pattern's frame `n` (sent at `us` microseconds, low 32 bits) as NV12, width x height x 3 / 2 octets."""
    buf = ctypes.create_string_buffer(width * height * 3 // 2)
    _check(lib().rp_pattern_frame(width, height, n & 0xFFFFFFFF, us & 0xFFFFFFFF, buf, len(buf)))
    return buf.raw


@final
class Recording:
    """A camera (and a microphone, or none) recorded into `path`, an .mp4 that isn't there yet: H.264 on the graphics
    card's encoder when it has one (Windows' software encoder with `software=True` or when it has none) and AAC, in a
    fragmented MP4 that stays playable up to its last second if the app is cut off. `bitrate`: the picture's bits a
    second (0: 0.12 bits a pixel). stop() finishes the file and gives the numbers at the end."""

    SOFTWARE = 1
    TEST_PLAIN_MP4 = 1 << 30

    def __init__(self, camera: Camera, path: str | os.PathLike[str], mic: Mic | None = None, *, bitrate: int = 0,
                 software: bool = False, flags: int = 0) -> None:
        o = _RecordOptions(sizeof(_RecordOptions), flags | (self.SOFTWARE if software else 0), bitrate, 0)
        h = lib().rp_record_start(camera.handle, mic.handle if mic is not None else None, os.fspath(path), byref(o))
        if not h:
            raise ReelportError(lib().rp_last_code(), _last_error())
        self._h: int | None = h
        self.path = os.fspath(path)
        self.result: dict[str, Any] | None = None

    @property
    def handle(self) -> int:
        if self._h is None:
            raise ReelportError(Code.HANDLE, "the recording has stopped")
        return self._h

    def stats(self) -> dict[str, Any]:
        """path, width, height, fps, sound, encoder, hardware, fragmented, frames, dropped, audio_frames,
        silence_added, audio_trimmed, seconds (the newest frame's time in the file), bytes, finished, error, code."""
        return dict(json.loads(_text(lambda b, n: lib().rp_record_stats(self.handle, b, n))))

    def stop(self) -> dict[str, Any]:
        """Stops and finishes the file (returns once it is written): the numbers at the end."""
        if self._h is None:
            return self.result or {}
        buf = ctypes.create_string_buffer(8192 + 4 * len(self.path))
        n = lib().rp_record_stop(self._h, buf, len(buf))
        self._h = None
        self.result = dict(json.loads(buf.raw[:min(n, len(buf) - 1)].decode("utf-8", "replace"))) if n else {}
        return self.result

    def __enter__(self) -> Recording:
        return self

    def __exit__(self, *exc: object) -> None:
        self.stop()

    def __del__(self) -> None:
        with contextlib.suppress(Exception):
            self.stop()


# ---- whole-file sound (for editors) ---------------------------------------------------------------------------------
@final
class SoundReader:
    """A file's sound read from start to end as 32-bit floats, channels interleaved, at its own rate (`track`: a
    track id from probe(), or None for the first sound track). Frame n of what read_into gives is the track's
    frame n: samples before the start are dropped and gaps filled with silence."""

    def __init__(self, path: str | os.PathLike[str], track: int | None = None) -> None:
        h = lib().rp_sound_open(os.fspath(path), -1 if track is None else track)
        if not h:
            raise ReelportError(lib().rp_last_code(), _last_error())
        self._h: int | None = h
        self.info: dict[str, Any] = dict(json.loads(_text(lambda b, n: lib().rp_sound_info(h, b, n))))
        self.rate: int = self.info["rate"]
        self.channels: int = self.info["channels"]

    @property
    def handle(self) -> int:
        if self._h is None:
            raise ReelportError(Code.HANDLE, "the sound reader is closed")
        return self._h

    def read_into(self, buf: Any, frames: int) -> int:
        """Fills `buf` (anything with a writable buffer of at least frames x channels float32, such as a numpy
        array) and returns the frames written; 0 at the end."""
        ptr = buf.ctypes.data if hasattr(buf, "ctypes") else ctypes.addressof(buf)
        n = lib().rp_sound_read(self.handle, ptr, frames)
        if n < 0:
            raise ReelportError(int(n), _last_error())
        return int(n)

    def seek(self, frame: int) -> None:
        """Moves to frame `frame`: the next read_into starts exactly there."""
        _check(lib().rp_sound_seek(self.handle, frame))

    def close(self) -> None:
        if self._h is not None:
            lib().rp_sound_close(self._h)
            self._h = None

    def __enter__(self) -> SoundReader:
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()

    def __del__(self) -> None:
        with contextlib.suppress(Exception):
            self.close()


@final
class SoundFeed:
    """The default sound output, fed as it goes: push interleaved 32-bit floats at `rate` frames a second and
    `channels` channels, and they play (resampled and mixed to the device's own format). play(t) empties the
    queue and plays what is pushed next as starting at t seconds; now() is the time of what the speakers play.
    A push takes only what fits in a quarter-second queue, so push the rest a little later."""

    def __init__(self, rate: int, channels: int) -> None:
        h = lib().rp_feed_open(rate, channels)
        if not h:
            raise ReelportError(lib().rp_last_code(), _last_error())
        self._h: int | None = h
        self.info: dict[str, Any] = dict(json.loads(_text(lambda b, n: lib().rp_feed_info(h, b, n))))
        self.rate: int = rate
        self.channels: int = channels

    @property
    def handle(self) -> int:
        if self._h is None:
            raise ReelportError(Code.HANDLE, "the sound feed is closed")
        return self._h

    def push(self, buf: Any, frames: int | None = None) -> int:
        """Queues frames of `buf` (a C-contiguous float32 numpy array, frames x channels, or anything with
        such a buffer); returns how many were taken."""
        if frames is None:
            frames = len(buf)
        if frames <= 0:
            return 0
        ptr = buf.ctypes.data if hasattr(buf, "ctypes") else ctypes.addressof(buf)
        n = lib().rp_feed_push(self.handle, ptr, frames)
        if n < 0:
            raise ReelportError(int(n), _last_error())
        return int(n)

    def queued(self) -> int:
        """Frames pushed but not yet handed to the device."""
        return max(0, int(lib().rp_feed_queued(self.handle)))

    def play(self, seconds: float) -> None:
        _check(lib().rp_feed_play(self.handle, seconds))

    def stop(self, seconds: float) -> None:
        """Empties the queue and stops, paused at `seconds`."""
        _check(lib().rp_feed_stop(self.handle, seconds))

    def pause(self, pause: bool = True) -> None:
        _check(lib().rp_feed_pause(self.handle, 1 if pause else 0))

    def now(self) -> float:
        return float(lib().rp_feed_now(self.handle))

    def close(self) -> None:
        if self._h is not None:
            lib().rp_feed_close(self._h)
            self._h = None

    def __enter__(self) -> SoundFeed:
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()

    def __del__(self) -> None:
        with contextlib.suppress(Exception):
            self.close()
