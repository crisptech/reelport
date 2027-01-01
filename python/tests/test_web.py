"""Web addresses (interface version 9): the small test files read over HTTP from a server on 127.0.0.1 in this
process (never anything else), against the same files read from disk. Each check has a control that must fail."""
from __future__ import annotations

import contextlib
import hashlib
import http.server
import os
import shutil
import ssl
import subprocess
import threading
import time
from pathlib import Path
from typing import ClassVar

import pytest

import reelport as rp

ROOT = Path(__file__).resolve().parents[2]
FX = ROOT / "reelport" / "fixtures"
T64 = FX / "t64.mkv"
B64 = FX / "b64.mp4"
SOUND = FX / "s64.flac"
HOST = "127.0.0.1"
FFMPEG = os.environ.get("REELPORT_FFMPEG") or shutil.which("ffmpeg") or ""


class _Handler(http.server.BaseHTTPRequestHandler):
    """Files from FX with single ranges (206, 416), HEAD, a 404, and the user agent of each request kept."""
    protocol_version = "HTTP/1.1"
    agents: ClassVar[list[str]] = []

    def log_message(self, *a) -> None:
        pass

    def do_HEAD(self) -> None:
        self._answer(head=True)

    def do_GET(self) -> None:
        self._answer(head=False)

    def _answer(self, head: bool) -> None:
        type(self).agents.append(self.headers.get("User-Agent", ""))
        f = FX / self.path.lstrip("/").split("?")[0]
        if not self.path.lstrip("/") or FX not in f.resolve().parents or not f.is_file():
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        data = f.read_bytes()
        start, end, status = 0, len(data) - 1, 200
        rng = self.headers.get("Range", "")
        if rng.startswith("bytes="):
            a, _, b = rng[6:].partition("-")
            start = int(a) if a else max(0, len(data) - int(b))
            end = min(int(b), len(data) - 1) if a and b else len(data) - 1
            if start >= len(data):
                self.send_response(416)
                self.send_header("Content-Range", f"bytes */{len(data)}")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            status = 206
        self.send_response(status)
        self.send_header("Accept-Ranges", "bytes")
        self.send_header("Content-Length", str(end - start + 1))
        if status == 206:
            self.send_header("Content-Range", f"bytes {start}-{end}/{len(data)}")
        self.end_headers()
        if not head:
            with contextlib.suppress(OSError):
                self.wfile.write(data[start:end + 1])


@contextlib.contextmanager
def serve(tls: tuple[Path, Path] | None = None):
    srv = http.server.ThreadingHTTPServer((HOST, 0), _Handler)
    srv.daemon_threads = True
    if tls:
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        ctx.load_cert_chain(str(tls[0]), str(tls[1]))
        srv.socket = ctx.wrap_socket(srv.socket, server_side=True)
    t = threading.Thread(target=srv.serve_forever, kwargs={"poll_interval": 0.1}, daemon=True)
    t.start()
    try:
        yield f"{'https' if tls else 'http'}://{HOST}:{srv.server_address[1]}"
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


def first_frame(source: str, seek: float | None = None, timeout: float = 15.0) -> tuple[float, str, dict]:
    """(pts, md5 of the BGRA, stats) of the first frame that isn't a preview; after a seek, of the frame there."""
    with rp.Player(source, host_frames=True, paused=True, muted=True) as p:
        for want in (None, seek) if seek is not None else (None,):
            if want is not None:
                p.seek(want)
            end = time.monotonic() + timeout
            got = None
            while time.monotonic() < end:
                f = p.take_frame()
                if f is None:
                    time.sleep(0.005)
                    continue
                if not f[0].preview and (want is None or abs(f[0].pts - want) < 0.02):
                    got = f
                    break
            assert got is not None, (source, want)
        return got[0].pts, hashlib.md5(got[1]).hexdigest(), p.stats()


def test_a_web_file_shows_the_same_frames_as_the_file():
    with serve() as base:
        for f, at in ((T64, 1.0), (B64, 0.5)):
            pts, local, local_stats = first_frame(str(f))
            assert (pts, local) == first_frame(f"{base}/{f.name}")[:2]
            spts, sl, _ = first_frame(str(f), at)
            wpts, wl, web_stats = first_frame(f"{base}/{f.name}", at)
            assert (spts, sl) == (wpts, wl)
            assert local != sl  # the control: the frame after the seek is another frame
            assert web_stats["network"] is True and web_stats["bytes_read"] > 0 and web_stats["seekable"] is True
            assert web_stats["length"] == f.stat().st_size and web_stats["reconnects"] == 0
            assert not local_stats.get("network")  # the control: a file isn't a web address


def test_probe_reads_an_address_as_it_reads_the_file():
    with serve() as base:
        for f in (T64, B64, SOUND):
            local, web = rp.probe(f), rp.probe(f"{base}/{f.name}")
            assert web["duration"] == pytest.approx(local["duration"]) and web["tracks"] == local["tracks"]
            assert web["container"] == local["container"] and web["chapters"] == local["chapters"]
        # a 404: NOT_FOUND, said in a line; the control: the file beside it is there
        with pytest.raises(rp.ReelportError) as e:
            rp.probe(f"{base}/no-such-file.mkv")
        assert e.value.code == rp.Code.NOT_FOUND and "no file at this address" in e.value.message


def test_a_404_and_a_server_that_isnt_there_end_in_error_not_a_hang():
    import socket
    s = socket.socket()
    s.bind((HOST, 0))
    port = s.getsockname()[1]
    s.close()
    with serve() as base:
        for url, code in ((f"{base}/no-such-file.mkv", rp.Code.NOT_FOUND), (f"http://{HOST}:{port}/a.mkv", rp.Code.NETWORK)):
            with rp.Player(url, hidden=True, muted=True) as p:
                got = None
                end = time.monotonic() + 15
                while time.monotonic() < end:
                    ev = p.next_event(0.05)
                    if ev is not None and ev.kind == rp.EventKind.ERROR:
                        got = ev.code
                    if ev is not None and ev.kind == rp.EventKind.STATE and ev.code == rp.State.ERROR:
                        break
                assert got == code, (url, got)
        # the control: the file that is there plays
        with rp.Player(f"{base}/{T64.name}", hidden=True, muted=True) as p:
            assert p.wait_state(rp.State.PLAYING, timeout=15) == rp.State.PLAYING


def test_the_reason_is_there_as_soon_as_the_state_says_error(tmp_path):
    """A program that polls the state reads the reason next: it can't come later (one that opened a list's first entry
    found no reason on a busy PC, and left it to be opened half a second later)."""
    (tmp_path / "words.mp4").write_text("not a film")
    with serve() as base:
        for source, said in [(f"{base}/none.mp4", "no file at this address"), (str(tmp_path / "words.mp4"), "")] * 10:
            with rp.Player(source, hidden=True, muted=True) as p:
                until = time.monotonic() + 15
                while p.state != rp.State.ERROR and time.monotonic() < until:
                    pass
                why = p.stats()["error"]
                assert why and said in why, (source, why)
        with rp.Player(f"{base}/{T64.name}", hidden=True, muted=True) as p:
            assert p.wait_state(rp.State.PLAYING, timeout=15) == rp.State.PLAYING and p.stats()["error"] is None


def test_requests_say_the_user_agent_given():
    _Handler.agents.clear()
    with serve() as base:
        rp.set_user_agent("Tester/1.0")
        try:
            rp.probe(f"{base}/{T64.name}")
            assert _Handler.agents and set(_Handler.agents) == {"Tester/1.0"}
            for bad in ("bad\nagent", "é", "x" * 129):
                with pytest.raises(rp.ReelportError) as e:
                    rp.set_user_agent(bad)
                assert e.value.code == rp.Code.ARG
        finally:
            rp.set_user_agent(None)
        _Handler.agents.clear()
        rp.probe(f"{base}/{T64.name}?again")  # another address (the last one's reading lingers 5 s and is reused)
        # the control: back to reelport's own name
        assert _Handler.agents and all(a.startswith("reelport/") for a in _Handler.agents)


def _openssl() -> str | None:
    found = shutil.which("openssl")
    if found:
        return found
    for base in (os.environ.get("ProgramFiles", ""), os.environ.get("ProgramFiles(x86)", "")):
        p = Path(base) / "Git" / "usr" / "bin" / "openssl.exe"
        if p.is_file():
            return str(p)
    return None


def test_a_certificate_windows_doesnt_trust_is_refused(tmp_path):
    """A self-signed certificate made here (files in tmp_path, never installed): the address is refused with
    CERTIFICATE, and nothing can turn that off. The control: the same file over plain HTTP plays."""
    openssl = _openssl()
    if openssl is None:
        pytest.skip("no openssl to make a self-signed certificate")
    cert, key = tmp_path / "cert.pem", tmp_path / "key.pem"
    subprocess.run([openssl, "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", str(key), "-out", str(cert),
                    "-days", "1", "-subj", "/CN=127.0.0.1", "-addext", "subjectAltName=IP:127.0.0.1"],
                   check=True, capture_output=True, timeout=60)
    with serve((cert, key)) as base:
        with pytest.raises(rp.ReelportError) as e:
            rp.probe(f"{base}/{T64.name}")
        assert e.value.code == rp.Code.CERTIFICATE and "isn't trusted by" in e.value.message
        with rp.Player(f"{base}/{T64.name}", hidden=True, muted=True) as p:
            got = None
            end = time.monotonic() + 15
            while time.monotonic() < end:
                ev = p.next_event(0.05)
                if ev is not None and ev.kind == rp.EventKind.ERROR:
                    got = ev.code
                if ev is not None and ev.kind == rp.EventKind.STATE and ev.code in (rp.State.ERROR, rp.State.PLAYING):
                    break
            assert got == rp.Code.CERTIFICATE
    with serve() as base:
        assert rp.probe(f"{base}/{T64.name}")["duration"] > 0


class _Slow(_Handler):
    """Every first answer for a path comes after `wait` seconds; the paths asked for are kept."""
    wait = 1.5
    asked: ClassVar[list[str]] = []

    def _answer(self, head: bool) -> None:
        first = self.path not in self.asked
        type(self).asked.append(self.path)
        if first:
            time.sleep(self.wait)
        if self.path == "/channels.m3u8":
            body = b"#EXTM3U\n#EXTINF:-1,One\nhttp://127.0.0.1:9/one.ts\n"
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        super()._answer(head)


@contextlib.contextmanager
def _slow():
    _Slow.asked = []
    srv = http.server.ThreadingHTTPServer((HOST, 0), _Slow)
    srv.daemon_threads = True
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    try:
        yield f"http://{HOST}:{srv.server_address[1]}"
    finally:
        srv.shutdown()
        srv.server_close()


@pytest.mark.parametrize("name,sound", [("b64.mp4", False), ("t64.mkv", False), pytest.param("s64.flac", True, marks=pytest.mark.sound_output)])
def test_opening_never_waits_for_the_servers_answer(name, sound):
    with _slow() as base:
        t0 = time.perf_counter()
        with rp.Player(f"{base}/{name}", hidden=True, muted=True) as p:
            opened = time.perf_counter() - t0
            assert p.wait_state(rp.State.PLAYING, timeout=20) == rp.State.PLAYING, p.stats()["error"]
            assert time.perf_counter() - t0 >= _Slow.wait  # the control: the server did keep it waiting
            if sound:
                with pytest.raises(rp.ReelportError):
                    p.frame_step(1)  # what it is, was found out all the same
        assert opened < _Slow.wait / 3, opened


@pytest.mark.parametrize("name", ["b64.mp4", "m64.ts", "live", "s64.flac"])
def test_what_a_window_asks_and_tells_the_player_never_waits_for_the_server(name):
    """A window asks for the state and the numbers many times a second. Which of the player's own threads has already asked
    the server by then is chance, so each is asked at the first moment of a playback of its own."""
    calls = {"stats": lambda p: p.stats(), "state": lambda p: p.state, "times": lambda p: p.times(), "trace": lambda p: p.trace(),
             "pause": lambda p: p.pause(), "play": lambda p: p.play(), "speed": lambda p: setattr(p, "speed", 1.5),
             "volume": lambda p: setattr(p, "volume", 0.5), "seek": lambda p: p.seek(0.5), "load": lambda p: p.load(str(T64))}
    for what, call in calls.items():
        with _slow() as base, rp.Player(f"{base}/{name}", hidden=True, muted=True) as p:
            worst = 0.0
            for _ in range(1 if what == "load" else 5):
                t0 = time.perf_counter()
                with contextlib.suppress(rp.ReelportError):  # nothing to seek in yet
                    call(p)
                worst = max(worst, time.perf_counter() - t0)
                time.sleep(0.01)
        assert worst < _Slow.wait / 4, (what, worst)


def test_closing_before_the_server_answers_doesnt_wait_for_it():
    with _slow() as base:
        p = rp.Player(f"{base}/b64.mp4", hidden=True, muted=True)
        while not _Slow.asked:
            time.sleep(0.01)
        t0 = time.perf_counter()
        p.close()
        assert time.perf_counter() - t0 < _Slow.wait / 2


def test_a_list_of_channels_is_asked_for_once_to_open_and_read_it():
    with _slow() as base:
        with rp.Player(f"{base}/channels.m3u8", hidden=True, muted=True) as p:
            assert p.wait_state(rp.State.ERROR, timeout=20) == rp.State.ERROR
            assert p.stats()["error"]
        assert [e["url"] for e in rp.read_list(f"{base}/channels.m3u8")["entries"]] == ["http://127.0.0.1:9/one.ts"]
        assert _Slow.asked == ["/channels.m3u8"]
        rp.read_list(f"{base}/channels.m3u8")  # read again: asked for again
        assert len(_Slow.asked) == 2


def test_asking_about_a_slow_address_holds_up_nobody_who_asks_about_the_next():
    with _slow() as base, rp.Player(f"{base}/b64.mp4", hidden=True, muted=True) as p:
        said = []

        def ask():
            try:
                said.append(p.media_info())
            except rp.ReelportError as exc:
                said.append(exc)
        asking = threading.Thread(target=ask)
        asking.start()
        time.sleep(0.3)
        assert not said
        t0 = time.perf_counter()
        p.load(str(T64))
        assert "Matroska" in str(p.media_info())
        assert time.perf_counter() - t0 < _Slow.wait / 3
        asking.join(1)
        assert isinstance(said[0], rp.ReelportError)
        assert "Matroska" in str(p.media_info())  # still the file that plays


class _Odd(_Handler):
    """A file reelport can't read; whoever asks for it a second time (FFmpeg) waits."""
    asked = 0

    def _answer(self, head: bool) -> None:
        type(self).asked += 1
        if self.asked > 1:
            time.sleep(8)
        self.send_response(200)
        self.send_header("Content-Length", "100000")
        self.end_headers()
        self.wfile.write(b"no film " * 12500)


@pytest.mark.skipif(not FFMPEG, reason="FFmpeg isn't installed")
def test_closing_ends_ffmpegs_wait_for_a_server():
    _Odd.asked = 0
    srv = http.server.ThreadingHTTPServer((HOST, 0), _Odd)
    srv.daemon_threads = True
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    rp.set_ffmpeg(FFMPEG)
    try:
        p = rp.Player(f"http://{HOST}:{srv.server_address[1]}/odd.wmv", hidden=True, muted=True)
        until = time.monotonic() + 10
        while _Odd.asked < 2 and time.monotonic() < until:
            time.sleep(0.01)
        t0 = time.perf_counter()
        p.close()
        assert _Odd.asked >= 2 and time.perf_counter() - t0 < 1
    finally:
        rp.set_ffmpeg(None)
        srv.shutdown()
        srv.server_close()
