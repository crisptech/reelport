"""Host A, the PyInstaller host of the M1 start-up spike: starts reelport before anything heavy is imported,
then loads PySide6 and lays a small translucent Qt bar (the stand-in for the player's controls) over the
bottom of reelport's window.

    hostA.exe [--flags N] [--raw FRAME] [--busy MS] VIDEO

--busy MS keeps the main thread busy for MS ms right after rp_quickstart (tests that the video window stays
responsive while the host is stuck). Trace moments added here: "Qt attached" (QApplication made, reelport's window found) and "controls shown"
(the bar's first paint has been put on screen)."""

import ctypes
import os
import sys

_here = getattr(sys, "_MEIPASS", os.path.dirname(os.path.abspath(__file__)))
rp = ctypes.CDLL(os.path.join(_here, "reelport.dll"))
rp.rp_quickstart.restype = ctypes.c_void_p
rp.rp_quickstart.argtypes = [ctypes.c_wchar_p, ctypes.c_wchar_p, ctypes.c_uint32]
rp.rp_mark.argtypes = [ctypes.c_void_p, ctypes.c_char_p]
_args, _flags, _raw, _video, _busy = sys.argv[1:], 0, None, None, 0
while _args:
    _a = _args.pop(0)
    if _a == "--flags" and _args:
        _flags = int(_args.pop(0))
    elif _a == "--raw" and _args:
        _raw = _args.pop(0)
    elif _a == "--busy" and _args:
        _busy = int(_args.pop(0))
    else:
        _video = _a
if not _video:
    sys.exit(2)
handle = rp.rp_quickstart(_video, _raw, _flags)
if not handle:
    sys.exit(1)
if _busy:
    # test aid: keep this thread (and the GIL) busy, as a slower Python start-up would
    import time
    rp.rp_mark(handle, b"busy start")
    _end = time.perf_counter() + _busy / 1000
    while time.perf_counter() < _end:
        pass
    rp.rp_mark(handle, b"busy end")

# ---- only now the heavy part ------------------------------------------------------------------------------------
from ctypes import wintypes  # noqa: E402

from PySide6.QtCore import QPoint, QRect, Qt, QTimer  # noqa: E402
from PySide6.QtGui import QColor, QFont, QPainter, QPolygon  # noqa: E402
from PySide6.QtWidgets import QApplication, QWidget  # noqa: E402

for name, res, argt in (("rp_window", ctypes.c_ssize_t, [ctypes.c_void_p]),
                        ("rp_is_open", ctypes.c_int, [ctypes.c_void_p]),
                        ("rp_mark", None, [ctypes.c_void_p, ctypes.c_char_p]),
                        ("rp_close", None, [ctypes.c_void_p])):
    getattr(rp, name).restype = res
    getattr(rp, name).argtypes = argt
user32 = ctypes.WinDLL("user32")
user32.GetClientRect.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.RECT)]
user32.ClientToScreen.argtypes = [wintypes.HWND, ctypes.POINTER(wintypes.POINT)]
user32.IsIconic.argtypes = [wintypes.HWND]

BAR = 48


class Controls(QWidget):
    def __init__(self, video_hwnd: int):
        super().__init__(None, Qt.FramelessWindowHint | Qt.Tool | Qt.WindowStaysOnTopHint)
        self.setAttribute(Qt.WA_TranslucentBackground)
        self.setAttribute(Qt.WA_ShowWithoutActivating)
        self.setWindowTitle("reelport controls")
        self.video = video_hwnd
        self.painted = False
        self.follow()

    def follow(self) -> None:
        r, pt = wintypes.RECT(), wintypes.POINT(0, 0)
        if not user32.GetClientRect(self.video, ctypes.byref(r)) or not user32.ClientToScreen(self.video, ctypes.byref(pt)):
            return
        ratio = self.devicePixelRatioF() or 1.0
        want = QRect(int(pt.x / ratio), int((pt.y + r.bottom - BAR) / ratio), int(r.right / ratio), int(BAR / ratio))
        if want != self.geometry():
            self.setGeometry(want)
        if user32.IsIconic(self.video) and self.isVisible():
            self.hide()
        elif not user32.IsIconic(self.video) and not self.isVisible():
            self.show()

    def paintEvent(self, event) -> None:
        p = QPainter(self)
        p.setRenderHint(QPainter.Antialiasing)
        p.fillRect(self.rect(), QColor(0, 0, 0, 150))
        h = self.height()
        p.setBrush(QColor(255, 255, 255, 230))
        p.setPen(Qt.NoPen)
        p.drawPolygon(QPolygon([QPoint(16, h // 4), QPoint(16, h * 3 // 4), QPoint(16 + h // 2, h // 2)]))
        p.setPen(QColor(255, 255, 255, 230))
        p.setFont(QFont("Segoe UI", 10))
        p.drawText(QRect(24 + h // 2, 0, self.width() - 40, h), Qt.AlignVCenter, "0:00 / 1:00   (start-up spike)")
        p.end()
        if not self.painted:
            self.painted = True
            QTimer.singleShot(0, lambda: rp.rp_mark(handle, b"controls shown"))


def main() -> None:
    app = QApplication(sys.argv[:1])
    video = rp.rp_window(handle)
    rp.rp_mark(handle, b"Qt attached")
    if not video:
        rp.rp_close(handle)
        sys.exit(1)
    bar = Controls(video)
    bar.show()
    timer = QTimer()

    def tick() -> None:
        if not rp.rp_is_open(handle):
            app.quit()
            return
        bar.follow()
    timer.timeout.connect(tick)
    timer.start(30)
    app.exec()
    rp.rp_close(handle)


main()
