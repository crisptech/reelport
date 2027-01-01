"""DASH (interface version 9): the fixtures in reelport/fixtures/dash (tools/dash_fixtures.py) and fixtures/hls/f with
MPDs written here, read over HTTP from a server on 127.0.0.1 in this process (never anything else), against the same
files read from disk. Each check has a control that must fail."""
from __future__ import annotations

import contextlib
import hashlib
import http.server
import itertools
import threading
import time
from pathlib import Path
from typing import ClassVar

import pytest

import reelport as rp

ROOT = Path(__file__).resolve().parents[2]
FIX = ROOT / "reelport" / "fixtures"
HOST = "127.0.0.1"


def _mpd(attrs: str, body: str) -> str:
    return (f'<?xml version="1.0"?>\n<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" '
            f'profiles="urn:mpeg:dash:profile:isoff-live:2011" {attrs}>\n{body}\n</MPD>\n')


def _period(pid: str, extra: str = "") -> str:
    """hls/f/ (64x48 H.264 with AAC, three 1 s fMP4 segments) by $Number$."""
    return (f'<Period id="{pid}" duration="PT3S"><AdaptationSet mimeType="video/mp4">{extra}'
            '<Representation id="f" bandwidth="200000" width="64" height="48"><BaseURL>hls/f/</BaseURL>'
            '<SegmentTemplate timescale="1000" duration="1000" startNumber="0" initialization="init.mp4" '
            'media="seg$Number$.m4s"/></Representation></AdaptationSet></Period>')


WIDEVINE = '<ContentProtection schemeIdUri="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"/>'
EXTRA = {
    "f.mpd": _mpd('type="static" mediaPresentationDuration="PT3S"', _period("p")),
    "two.mpd": _mpd('type="static" mediaPresentationDuration="PT6S"', _period("one") + _period("two")),
    "drm.mpd": _mpd('type="static" mediaPresentationDuration="PT3S"', _period("p", WIDEVINE)),
}


class _Handler(http.server.BaseHTTPRequestHandler):
    """The fixtures' files (with byte ranges) and the MPDs in EXTRA; a 404 for the rest."""
    protocol_version = "HTTP/1.1"
    extra: ClassVar[dict[str, bytes]] = {}

    def log_message(self, *a) -> None:
        pass

    def do_GET(self) -> None:
        name = self.path.lstrip("/").split("?")[0]
        f = FIX / name
        if name in self.extra:
            data = self.extra[name]
        elif name and FIX in f.resolve().parents and f.is_file():
            data = f.read_bytes()
        else:
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        rng = self.headers.get("Range", "")
        if rng.startswith("bytes="):
            a, _, b = rng[6:].partition("-")
            a, b = int(a), min(int(b) if b else len(data) - 1, len(data) - 1)
            body = data[a:b + 1]
            self.send_response(206)
            self.send_header("Content-Range", f"bytes {a}-{b}/{len(data)}")
        else:
            body = data
            self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        with contextlib.suppress(OSError):
            self.wfile.write(body)


@contextlib.contextmanager
def serve():
    _Handler.extra = {k: v.encode() for k, v in EXTRA.items()}
    srv = http.server.ThreadingHTTPServer((HOST, 0), _Handler)
    srv.daemon_threads = True
    t = threading.Thread(target=srv.serve_forever, kwargs={"poll_interval": 0.1}, daemon=True)
    t.start()
    try:
        yield f"http://{HOST}:{srv.server_address[1]}"
    finally:
        srv.shutdown()
        srv.server_close()
        t.join(5)


@pytest.fixture(autouse=True)
def nothing_left_alive():
    yield
    end = time.monotonic() + 8  # a finished address's fetch lingers 5 s for the next reader, then ends
    while time.monotonic() < end and rp.debug_live() != {"sessions": 0, "playbacks": 0, "threads": 0, "windows": 0}:
        time.sleep(0.05)
    assert rp.debug_live() == {"sessions": 0, "playbacks": 0, "threads": 0, "windows": 0}, rp.debug_live()


def frames(source: str, seek: float | None = None, timeout: float = 15.0) -> tuple[float, str, float, str, dict]:
    """(pts, md5) of the first frame that isn't a preview, then of the frame after a seek; and the stats."""
    out: list = []
    with rp.Player(source, host_frames=True, paused=True, muted=True) as p:
        for want in (None, seek):
            if want is not None:
                p.seek(want)
            end = time.monotonic() + timeout
            got = None
            while time.monotonic() < end:
                f = p.take_frame()
                if f is None:
                    time.sleep(0.005)
                    continue
                if not f[0].preview and (want is None or abs(f[0].pts - want) < 0.04):
                    got = f
                    break
            assert got is not None, (source, want)
            out += [round(got[0].pts, 4), hashlib.md5(got[1]).hexdigest()]
        return (*out, p.stats())


def test_an_mpd_address_shows_the_frames_of_its_local_mpd_and_says_dash():
    local_mpd = FIX / "dash" / "s" / "manifest.mpd"
    with serve() as base:
        local = frames(str(local_mpd), 1.5)
        web = frames(f"{base}/dash/s/manifest.mpd", 1.5)
        assert web[:4] == local[:4]
        assert local[1] != local[3]  # the control: the frame after the seek is another frame
        d = web[4]["dash"]
        assert d["protocol"] == "DASH" and d["segments"] >= 2 and d["live"] is False and d["failures"] == 0
        assert d["window_end"] == pytest.approx(3.0) and "hls" not in web[4]
        assert local[4]["dash"]["segments"] >= 2  # an MPD on disk is read by the same reader
        m = rp.probe(f"{base}/dash/s/manifest.mpd")
        assert m["container"] == "DASH" and m["duration"] == pytest.approx(3.0) and m["note"] == "DASH: 1 representation"
        kinds = [(t["kind"], t["id"], t["codec"]) for t in m["tracks"]]
        assert kinds == [("video", 1, "H.264"), ("sound", 101, "AAC")]  # the sound in a set of its own
    # the control: a file has no DASH part
    with rp.Player(str(FIX / "hls" / "a" / "seg0.ts"), hidden=True, muted=True) as p:
        assert p.wait_state(rp.State.PLAYING, timeout=15) == rp.State.PLAYING
        assert "dash" not in p.stats() and "hls" not in p.stats()


def test_a_seek_shows_the_frame_on_show_at_its_time_as_the_joined_segments_do(tmp_path):
    joined = tmp_path / "f.mp4"
    joined.write_bytes(b"".join((FIX / "hls" / "f" / n).read_bytes() for n in ("init.mp4", "seg0.m4s", "seg1.m4s",
                                                                              "seg2.m4s")))
    # the stream's time line starts at its first picture; the file's at its first sound, 21 ms before (f/'s
    # segments hold both): a time t in the stream is t + shift in the file
    shift = frames(str(joined), 1.0)[0]
    assert 0.015 < shift < 0.03, shift
    with serve() as base:
        for t in (1.0, 2.0, 1.5, 0.51, 2.99):  # segment starts, a frame, between frames
            web = frames(f"{base}/f.mpd", t)
            assert web[0] == 0.0
            file = frames(str(joined), t + shift)
            assert web[3] == file[3] and web[2] + shift == pytest.approx(file[2], abs=0.0005), (t, web[2], file[2])
        # the control: the frames at the two segment starts differ
        assert frames(str(joined), 1.0 + shift)[3] != frames(str(joined), 2.0 + shift)[3]


def test_drm_is_refused_by_name_and_never_played():
    with serve() as base:
        with pytest.raises(rp.ReelportError) as e:
            rp.probe(f"{base}/drm.mpd")
        assert "Widevine" in e.value.message and "DRM" in e.value.message
        with rp.Player(f"{base}/drm.mpd", host_frames=True, muted=True) as p:
            end = time.monotonic() + 15
            state = None
            while time.monotonic() < end and state != rp.State.ERROR:
                ev = p.next_event(0.05)
                if ev is not None and ev.kind == rp.EventKind.STATE:
                    state = ev.code
                assert p.take_frame() is None  # never a picture
            assert state == rp.State.ERROR
        # the control: the same MPD in the clear plays
        with rp.Player(f"{base}/f.mpd", hidden=True, muted=True) as p:
            assert p.wait_state(rp.State.PLAYING, timeout=15) == rp.State.PLAYING


def test_frame_steps_go_on_across_a_period_boundary():
    """Stepping frame by frame (paused) crosses from one Period to the next, as playing does."""
    with serve() as base:
        got: list = []
        with rp.Player(f"{base}/two.mpd", host_frames=True, paused=True, muted=True) as p:
            while len(got) < 200:
                if got:
                    p.frame_step(1)
                end, f = time.monotonic() + 5, None
                while time.monotonic() < end:
                    f = p.take_frame()
                    if f is not None and not f[0].preview:
                        break
                    f = None
                    time.sleep(0.003)
                if f is None:
                    break
                got.append((f[0].pts, hashlib.md5(f[1]).hexdigest()))
        assert len(got) == 180, (len(got), got[-1])  # two Periods of 90 frames
        assert all(a[0] < b[0] for a, b in itertools.pairwise(got))
        # each Period shows f/ from its start: the second Period's frames are the first's, 3 s later
        assert [h for _, h in got[90:]] == [h for _, h in got[:90]]
        assert got[90][0] - got[0][0] == pytest.approx(3.0, abs=0.002)
        # the control: within a Period the frames differ
        assert got[0][1] != got[30][1]


def test_a_seek_within_half_a_frame_of_a_period_start_shows_that_periods_first_frame():
    """The player shows the first frame from half a frame before the time asked, within a Period and across a
    Period's start alike: a seek just before the second Period's start shows its first frame, not the last of the
    Period before. The control: a seek further back than half a frame stays in the Period before."""
    def take(p):
        end = time.monotonic() + 5
        while time.monotonic() < end:
            f = p.take_frame()
            if f is not None and not f[0].preview:
                return f[0].pts, hashlib.md5(f[1]).hexdigest()
            time.sleep(0.003)
        return None

    with serve() as base, rp.Player(f"{base}/two.mpd", host_frames=True, paused=True, muted=True) as p:
        first = take(p)
        b = first[0] + 3.0  # the second Period's first frame (its frames are the first Period's, 3 s later)
        got = {}
        for dt in (0.01, 0.002, 0.02):
            p.seek(b - dt)
            got[dt] = take(p)
    for dt in (0.01, 0.002):
        assert got[dt][0] == pytest.approx(b, abs=0.002), (dt, got[dt][0], b)
        assert got[dt][1] == first[1]
    assert got[0.02][0] == pytest.approx(b - 1 / 30, abs=0.002), got[0.02][0]
    assert got[0.02][1] != first[1]
