"""The video editor's picture: layers of video, stills and plain colours laid over each other on the graphics card, shown in
a window or read back."""
from __future__ import annotations

import ctypes
import os
import weakref
from collections.abc import Sequence
from ctypes import Structure, c_double, c_float, c_int32, c_int64, c_size_t, c_uint32, c_void_p
from dataclasses import dataclass
from typing import Any, NamedTuple, final

from . import Code, ReelportError, _check, _last_error, _whole, _wide, lib

BLENDS = ("normal", "dissolve", "darken", "multiply", "color-burn", "linear-burn", "darker-color", "lighten", "screen",
          "color-dodge", "linear-dodge", "lighter-color", "overlay", "soft-light", "hard-light", "vivid-light", "linear-light",
          "pin-light", "hard-mix", "difference", "exclusion", "subtract", "divide", "hue", "saturation", "color", "luminosity")
"""How a layer can be laid over what is below it, by the photo editor's names."""
CHANGES = ("", "dissolve", "wipe", "push", "slide", "black", "white", "circle", "clock", "doors")
"""How one picture can change into a second."""
WHOLE = (0.0, 0.0, 1.0, 1.0)
HDR = 4096  # rp_stage_open's flag
ITSELF = 0xFFFFFFFF
"""The stage's own picture, as a layer of one that is drawn into a canvas."""


class _Layer(Structure):
    _fields_ = [("what", c_uint32), ("blend", c_uint32), ("time", c_double), ("place", c_float * 9), ("mask_place", c_float * 9),
                ("crop", c_float * 4), ("colour", c_float * 4), ("opacity", c_float), ("soft", c_float), ("key", c_float * 4),
                ("spill", c_float), ("table", c_uint32), ("mask", c_uint32), ("mask_turned", c_uint32),
                ("second", c_uint32), ("change_kind", c_uint32), ("change", c_float * 3), ("clean", c_float), ("key_light", c_float)]


_SIGS: dict[str, tuple[Any, list[Any]]] = {
    "rp_stage_open": (c_void_p, [c_uint32, c_uint32, c_uint32]),
    "rp_stage_close": (c_int32, [c_void_p]),
    "rp_stage_size": (c_int32, [c_void_p, c_uint32, c_uint32]),
    "rp_stage_clip": (c_int64, [c_void_p, _wide]),
    "rp_stage_clip_info": (c_int32, [c_void_p, c_uint32, c_void_p]),
    "rp_stage_cue": (c_int32, [c_void_p, c_uint32, c_double, c_uint32]),
    "rp_stage_still": (c_int64, [c_void_p, c_uint32, c_uint32, c_uint32, c_uint32, c_void_p, c_size_t]),
    "rp_stage_canvas": (c_int64, [c_void_p, c_uint32, c_uint32, c_uint32]),
    "rp_stage_table": (c_int64, [c_void_p, c_uint32, c_uint32, c_void_p]),
    "rp_stage_drop": (c_int32, [c_void_p, c_uint32]),
    "rp_stage_draw": (c_int32, [c_void_p, c_uint32, c_void_p, c_uint32, c_void_p]),
    "rp_stage_read": (c_int32, [c_void_p, c_uint32, c_void_p, c_size_t]),
    "rp_stage_attach": (c_int32, [c_void_p, c_int64]),
    "rp_stage_show": (c_int32, [c_void_p, c_uint32, c_uint32, c_void_p, c_uint32]),
}
_ready = False


def _lib() -> ctypes.CDLL:
    global _ready
    d = lib()
    if not _ready:
        for name, (res, args) in _SIGS.items():
            if not hasattr(d, name):
                raise ReelportError(Code.UNSUPPORTED, f"this reelport is older: it has no {name}")
            f = getattr(d, name)
            f.restype, f.argtypes = res, args
        _ready = True
    return d


@dataclass(slots=True)
class Layer:
    """One layer of a picture. `what` is a clip's or still's number (0: the plain `colour`); `place` takes the stage's pixels
    (x, y, 1) to the picture's 0 to 1, by rows, so any move, turn, scale or perspective is one matrix."""
    what: int = 0
    time: float = 0.0
    place: Sequence[float] = (1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0)
    opacity: float = 1.0
    blend: str = "normal"
    crop: Sequence[float] = WHOLE
    soft: float = 0.0
    """How far the edges are softened, in the stage's pixels."""
    colour: Sequence[float] = (0.0, 0.0, 0.0, 1.0)
    table: int = 0
    """A colour table's number (0: none)."""
    key: Sequence[float] | None = None
    """What is taken out (a green screen): its Cb and Cr, nearer than this is clear, farther than this stays."""
    spill: float = 0.0
    """How much of that colour's light is taken off what stays, 0 to 1."""
    mask: int = 0
    """A still whose alpha says where the layer shows (0: none); `mask_turned`: where it doesn't."""
    mask_place: Sequence[float] = (1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0)
    mask_turned: bool = False
    second: int = 0
    """A still or canvas of the same size as `what`, which changes into it: one of CHANGES, how far (0 to 1), how soft the edge
    is (0 to 1) and its angle in radians."""
    change: str = ""
    far: float = 0.0
    change_soft: float = 0.0
    angle: float = 0.0
    clean: float = 0.0
    """How much noise is taken out: its spread (the standard deviation of a colour from 0 to 1), 0 for none."""
    key_light: float = 0.0
    """The brightness (Y, 0 to 1) of the key's colour: with it, what is half clear loses that colour's share too (0: only the
    alpha changes)."""

    def _c(self) -> _Layer:
        if self.change not in CHANGES:
            raise ValueError(f"change is one of {', '.join(CHANGES)}, not {self.change!r}")
        try:
            blend = BLENDS.index(self.blend)
        except ValueError:
            raise ValueError(f"blend: {self.blend!r} is none of reelport.stage.BLENDS") from None
        return _Layer(self.what, blend, self.time, tuple(self.place), tuple(self.mask_place), tuple(self.crop), tuple(self.colour),
                      self.opacity, self.soft, tuple(self.key or (0.0, 0.0, 0.0, 0.0)), self.spill, self.table, self.mask,
                      self.mask_turned, self.second, CHANGES.index(self.change), (self.far, self.change_soft, self.angle), self.clean, self.key_light)


class ClipInfo(NamedTuple):
    width: int
    height: int
    rotation: int
    """Degrees it is turned for showing, counter-clockwise."""
    pixel: float
    """A pixel's width by its height."""
    duration: float
    frame: float
    """Seconds a frame (0: not known)."""
    hardware: bool
    """The graphics card decodes it."""
    restarts: int
    """Times it started again at a keyframe."""
    shown: float
    """The time of the picture drawn last (-1: none yet)."""
    decoded: int


@final
class Stage:
    """A picture of `width` x `height` pixels that layers are drawn on. One thread at a time (calls wait for each other);
    every call lets go of the interpreter while it works."""

    def __init__(self, width: int, height: int, flags: int = 0, hdr: bool = False) -> None:
        self.size = _whole(width, 1, 16384, "width"), _whole(height, 1, 16384, "height")
        h = _lib().rp_stage_open(*self.size, flags | (HDR if hdr else 0))
        if not h:
            raise ReelportError(_lib().rp_last_code(), _last_error())
        self._h: int | None = h
        self._end = weakref.finalize(self, _lib().rp_stage_close, h)

    @property
    def handle(self) -> int:
        if self._h is None:
            raise ReelportError(Code.HANDLE, "the stage is closed")
        return self._h

    def close(self) -> None:
        self._h = None
        self._end()

    def __enter__(self) -> Stage:
        return self

    def __exit__(self, *_: object) -> None:
        self.close()

    def resize(self, width: int, height: int) -> None:
        size = _whole(width, 1, 16384, "width"), _whole(height, 1, 16384, "height")
        _check(_lib().rp_stage_size(self.handle, *size))
        self.size = size

    def clip(self, path: str | os.PathLike[str]) -> int:
        """Opens a video and gives its number. One number shows one time in a picture: open the file again for a second."""
        return _check(_lib().rp_stage_clip(self.handle, os.fspath(path)))

    def info(self, clip: int) -> ClipInfo:
        v = (c_double * 10)()
        _check(_lib().rp_stage_clip_info(self.handle, clip, ctypes.addressof(v)))
        return ClipInfo(int(v[0]), int(v[1]), int(v[2]), v[3], v[4], v[5], bool(v[6]), int(v[7]), v[8], int(v[9]))

    def cue(self, clip: int, time: float, most: int = 2) -> bool:
        """Gets a clip that isn't on show nearer to its picture at `time`, decoding at most `most` pictures, and says whether it
        is there. Drawing it at that time then takes no longer than any other picture."""
        return _check(_lib().rp_stage_cue(self.handle, clip, time, most)) == 1

    def still(self, pixels: Any, number: int = 0) -> int:
        """Puts a picture on the stage (or other pixels in place of still `number`): a C-contiguous array, height x width x 4,
        uint8 (blue first) or float32 (red first), colours multiplied by the alpha."""
        m = memoryview(pixels)
        if m.ndim != 3 or m.shape[2] != 4 or not m.c_contiguous or m.format not in ("B", "f"):
            raise TypeError("pixels: a C-contiguous array, height x width x 4, uint8 or float32")
        height, width = m.shape[:2]
        at = pixels.ctypes.data if hasattr(pixels, "ctypes") else ctypes.addressof((ctypes.c_char * m.nbytes).from_buffer(pixels))
        return _check(_lib().rp_stage_still(self.handle, number, width, height, int(m.format == "f"), at, m.strides[0]))

    def canvas(self, width: int, height: int, number: int = 0) -> int:
        """A still that `draw` can draw into, empty at first (or in place of still `number`)."""
        return _check(_lib().rp_stage_canvas(self.handle, number, _whole(width, 1, 16384, "width"), _whole(height, 1, 16384, "height")))

    def table(self, entries: Any, number: int = 0) -> int:
        """Puts a colour table on the stage: a float32 array, side x side x side x 4 by blue, green, red; the fourth number of
        an entry isn't used."""
        m = memoryview(entries)
        if m.format != "f" or m.ndim != 4 or not m.c_contiguous or m.shape != (m.shape[0],) * 3 + (4,):
            raise TypeError("entries: a C-contiguous float32 array, side x side x side x 4")
        return _check(_lib().rp_stage_table(self.handle, number, m.shape[0], entries.ctypes.data))

    def drop(self, number: int) -> None:
        """Takes a clip, still or table off the stage."""
        _check(_lib().rp_stage_drop(self.handle, number))

    def draw(self, layers: Sequence[Layer], back: Sequence[float] | None = (0.0, 0.0, 0.0, 1.0), into: int = 0) -> None:
        """Draws the layers, the first at the bottom, over the colour `back` (None: over what is there already); `into` a canvas
        instead of the stage."""
        a = (_Layer * len(layers))(*(x._c() for x in layers))
        _check(_lib().rp_stage_draw(self.handle, into, ctypes.addressof(a) if layers else None, len(layers),
                                    None if back is None else ctypes.addressof((c_float * 4)(*back))))

    def read(self, halves: bool = False) -> bytearray:
        """The picture's rows: 8-bit pixels, blue first (dithered), or with `halves` four 16-bit floats, red first. Colours are
        multiplied by the alpha."""
        out = bytearray(self.size[0] * self.size[1] * (8 if halves else 4))
        _check(_lib().rp_stage_read(self.handle, int(halves), ctypes.addressof((ctypes.c_char * len(out)).from_buffer(out)), len(out)))
        return out

    def planes(self, deep: bool = False, into: bytearray | None = None) -> bytearray:
        """The picture as a video encoder takes it, in the narrow range: NV12 (8 bits, BT.709, dithered), or P010 with `deep` (ten
        bits; BT.2020's colours from an HDR stage, which has no NV12). The width and height must be even. `into`: a buffer of
        that size to use again."""
        out = bytearray(self.size[0] * self.size[1] * 3 // (1 if deep else 2)) if into is None else into
        _check(_lib().rp_stage_read(self.handle, 3 if deep else 2, ctypes.addressof((ctypes.c_char * len(out)).from_buffer(out)), len(out)))
        return out

    def attach(self, window: int) -> None:
        """Shows the picture in this window (a handle; 0: in none) from now on."""
        _check(_lib().rp_stage_attach(self.handle, window))

    def show(self, width: int, height: int, back: Sequence[float] = (0.0, 0.0, 0.0, 1.0), wait: int = 0) -> None:
        """Puts the picture in the window, as large as fits into its width x height; wait 1: at the screen's next refresh."""
        _check(_lib().rp_stage_show(self.handle, width, height, ctypes.addressof((c_float * 4)(*back)), wait))
