"""Internet radio (interface version 10): a station of the test's own on 127.0.0.1 (never anything else) sending the
MP3 fixture without end, ICY titles in it; the lists stations hand out (PLS, ASX, XSPF) read with their titles; an
address that is a list refused as a stream with PLAYLIST. Every player is muted. Each check has a control that must
fail."""
from __future__ import annotations

import contextlib
import math
import socket
import threading
import time
from pathlib import Path
from urllib.parse import quote

import pytest

import reelport as rp

ROOT = Path(__file__).resolve().parents[2]
MP3 = ROOT / "reelport" / "fixtures" / "s64.mp3"
HOST = "127.0.0.1"
METAINT = 4000
TITLES = ["First Song", "Café à l'heure; part 2", "Third"]


def _frames(data: bytes) -> list[bytes]:
    """The MP3 fixture's frames (MPEG-1 layer III: 144 * bitrate / rate + padding octets), the tags left out."""
    rates = (44100, 48000, 32000)
    kbps = (0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320)
    out, i = [], 0
    if data[:3] == b"ID3":
        i = 10 + ((data[6] & 0x7F) << 21 | (data[7] & 0x7F) << 14 | (data[8] & 0x7F) << 7 | (data[9] & 0x7F))
    while i + 4 <= len(data):
        h = data[i:i + 4]
        if h[0] != 0xFF or h[1] & 0xFE != 0xFA or not 0 < h[2] >> 4 < 15 or (h[2] >> 2) & 3 == 3:
            i += 1
            continue
        n = 144000 * kbps[h[2] >> 4] // rates[(h[2] >> 2) & 3] + ((h[2] >> 1) & 1)
        out.append(data[i:i + n])
        i += n
    return out


class Station:
    """Plays the fixture's frames on a loop, 1 s ahead and then on the clock; with Icy-MetaData asked, a block every
    METAINT octets: the title (it changes every `every` seconds of the stream) when it changed on this connection,
    else an empty block. `never`: a title that is never sent (the control). `cut`: each listener's first frame starts
    that many octets in (a listener joins a real station anywhere in a frame); `nosync`: every 0xFF sent as 0xFE (no
    frame can be found: the control)."""

    def __init__(self, every: float = 2.0, never: str = "Never Sent", cut: int = 0, nosync: bool = False):
        frames = _frames(MP3.read_bytes())
        assert len(frames) > 5  # 13 frames of 24 ms, played round and round
        self.frames, self.every, self.never, self.cut, self.nosync = frames, every, never, cut, nosync
        self.frame_s = 1152 / 44100 if frames[0][2] >> 2 & 3 == 0 else 1152 / 48000
        self.sock = socket.create_server((HOST, 0))
        self.port = self.sock.getsockname()[1]
        self.stop = False
        self.sent: list[str] = []
        self.quiet = (0.0, 0.0)  # sends nothing between these times
        threading.Thread(target=self._accept, daemon=True).start()

    @property
    def url(self) -> str:
        return f"http://{HOST}:{self.port}/radio"

    def _accept(self) -> None:
        while not self.stop:
            try:
                c, _ = self.sock.accept()
            except OSError:
                return
            threading.Thread(target=self._listener, args=(c,), daemon=True).start()

    def _listener(self, c: socket.socket) -> None:
        with contextlib.suppress(OSError), c:
            req = b""
            while b"\r\n\r\n" not in req:
                got = c.recv(4096)
                if not got:
                    return
                req += got
            icy = b"icy-metadata: 1" in req.lower()
            head = "HTTP/1.0 200 OK\r\nContent-Type: audio/mpeg\r\nicy-name: Pure Tech Test Station\r\nicy-br: 128\r\n"
            if icy:
                head += f"icy-metaint: {METAINT}\r\n"
            c.sendall((head + "\r\n").encode())
            t0, k, since, last, back = time.monotonic(), 0, 0, None, False
            while not self.stop:
                if self.quiet[0] <= time.monotonic() < self.quiet[1]:  # nothing sent, then on at its own pace
                    while time.monotonic() < self.quiet[1] and not self.stop:
                        time.sleep(0.01)
                    t0, back = time.monotonic() - k * self.frame_s + 1.0, True
                due = t0 + k * self.frame_s - 1.0
                if back:  # (in bundles of 0.1 s)
                    due = math.ceil(due * 10) / 10
                if due > time.monotonic():
                    time.sleep(min(due - time.monotonic(), 0.05))
                    continue
                frame = self.frames[k % len(self.frames)][self.cut if k == 0 else 0:]
                if self.nosync:
                    frame = frame.replace(b"\xff", b"\xfe")
                title = TITLES[int(k * self.frame_s // self.every) % len(TITLES)]
                out = b""
                for b in frame:
                    out += bytes([b])
                    since += 1
                    if icy and since == METAINT:
                        since = 0
                        if title != last:
                            text = f"StreamTitle='{title}';StreamUrl='';".encode()
                            n = -(-len(text) // 16)
                            out += bytes([n]) + text.ljust(n * 16, b"\0")
                            last = title
                            self.sent.append(title)
                        else:
                            out += b"\0"
                c.sendall(out)
                k += 1

    def close(self) -> None:
        self.stop = True
        self.sock.close()


@pytest.fixture
def station():
    s = Station()
    yield s
    s.close()


@pytest.fixture(autouse=True)
def nothing_left_alive():
    yield
    end = time.monotonic() + 10  # a finished address's fetch lingers 5 s for the next reader, then ends
    while time.monotonic() < end and rp.debug_live() != {"sessions": 0, "playbacks": 0, "threads": 0, "windows": 0}:
        time.sleep(0.05)
    assert rp.debug_live() == {"sessions": 0, "playbacks": 0, "threads": 0, "windows": 0}, rp.debug_live()


def test_the_interface_knows_radio():
    assert rp.API_VERSION >= 10 and rp.api_version() >= 10
    assert rp.EventKind.METADATA == 9 and rp.Code.PLAYLIST == -14


@pytest.mark.sound_output
def test_a_radio_address_plays_muted_with_its_titles_in_order(station):
    events: list[rp.Event] = []
    with rp.Player(station.url, muted=True, hidden=True) as p:
        p.on_event(lambda e: events.append(e) if e.kind == rp.EventKind.METADATA else None)
        end = time.monotonic() + 15
        while time.monotonic() < end and len({e.text for e in events}) < 3:
            time.sleep(0.05)
        st = p.stats()
        assert p.state == rp.State.PLAYING and p.muted
        assert st["live"] is True and st["network"] is True and st["seekable"] is False
        r = st["radio"]
        assert (r["station"], r["bitrate"], r["metaint"], r["answer"]) == ("Pure Tech Test Station", 128, METAINT, "HTTP")
        # every title the station sent reaches the host, in order, text exact (UTF-8 too)
        got = [e.text for e in events]
        assert got[:3] == TITLES, got
        assert [e.code for e in events][:3] == [1, 2, 3]
        assert station.sent[:3] == TITLES
        # the control: a title never sent never shows
        assert station.never not in got and station.never not in str(st)
        # live: no length, no seeking (a seek is not taken: the time goes on)
        assert st["duration"] == 0
        before = p.position
        p.seek(0.0)
        time.sleep(0.6)
        assert p.position > before
        assert st["underruns"] == 0, st
        assert st["first_sound_ms"] > 0
    probe = rp.probe(station.url)
    assert probe["live"] is True and probe["radio"]["station"] == "Pure Tech Test Station"
    assert probe["tracks"][0]["codec"] == "MP3" and probe["duration"] == 0
    # the control: a file is not live and has no radio part
    file_probe = rp.probe(MP3)
    assert file_probe["live"] is False and "radio" not in file_probe


@pytest.mark.sound_output
def test_a_stalled_station_come_back_does_not_break_up(station):
    # silent for 2.5 s, then its sound comes at the pace it is played, nothing kept back: a little is waited for before
    # the sound goes on, so it isn't cut up at every packet a few ms late (before: 4 stalls)
    with rp.Player(station.url, muted=True) as p:
        end = time.monotonic() + 15
        while p.stats()["position"] < 2 and time.monotonic() < end:
            time.sleep(0.02)
        assert p.stats()["underruns"] == 0
        now = time.monotonic()
        station.quiet = (now, now + 2.5)
        time.sleep(2.5 + 6)
        st = p.stats()
    print(st["underruns"], "stalls,", st["starved_seconds"], "s silent")
    assert 1 <= st["underruns"] <= 2, st
    assert 1.0 < st["starved_seconds"] < 4.0, st


@pytest.mark.parametrize("cut", [1, 57, 150])
@pytest.mark.sound_output
def test_a_station_joined_in_the_middle_of_a_frame_plays(cut):
    """A real station's listener gets the stream from wherever its buffer is, mostly not at a frame's start: it
    plays from the first whole frame. The control: a stream with no frame in it is refused."""
    s = Station(cut=cut)
    try:
        assert cut < len(s.frames[0]) and s.frames[0][cut:cut + 2] != b"\xff\xfb"  # really mid-frame
        with rp.Player(s.url, muted=True, hidden=True) as p:
            end = time.monotonic() + 8
            while time.monotonic() < end and p.state not in (rp.State.PLAYING, rp.State.ERROR):
                time.sleep(0.05)
            time.sleep(0.5)
            st = p.stats()
            assert p.state == rp.State.PLAYING, p.state
            assert st["live"] is True and st["first_sound_ms"] > 0 and st["position"] > 0, st
    finally:
        s.close()
    s = Station(nosync=True)
    try:
        with rp.Player(s.url, muted=True, hidden=True) as p:
            end = time.monotonic() + 8
            while time.monotonic() < end and p.state != rp.State.ERROR:
                time.sleep(0.05)
            assert p.state == rp.State.ERROR and p.stats()["first_sound_ms"] == 0
    finally:
        s.close()


class _Lists(threading.Thread):
    """Answers /<name>?ct=<type> with the list `name` (its {BASE} the station's address) and that Content-Type."""

    def __init__(self, lists: dict[str, str], base: str):
        super().__init__(daemon=True)
        import http.server
        from urllib.parse import parse_qs, urlparse

        outer = self

        class H(http.server.BaseHTTPRequestHandler):
            def log_message(self, *a) -> None:
                pass

            def do_GET(self) -> None:
                u = urlparse(self.path)
                body = outer.lists.get(u.path.lstrip("/"), "").replace("{BASE}", base).encode("utf-8")
                ct = parse_qs(u.query).get("ct", ["text/plain"])[0]
                self.send_response(200 if body else 404)
                self.send_header("Content-Type", ct)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        self.lists = lists
        self.srv = http.server.ThreadingHTTPServer((HOST, 0), H)
        self.srv.daemon_threads = True
        self.url = f"http://{HOST}:{self.srv.server_address[1]}"

    def run(self) -> None:
        self.srv.serve_forever(poll_interval=0.1)

    def close(self) -> None:
        self.srv.shutdown()
        self.srv.server_close()


LISTS = {
    "s.pls": "[playlist]\nNumberOfEntries=2\nFile1={BASE}/radio\nTitle1=Test Station (MP3)\nLength1=-1\nFile2={BASE}/other\nTitle2=Other\nVersion=2\n",
    "s.asx": '<ASX version="3.0"><Entry><Title>Test &amp; Co</Title><Ref href="{BASE}/radio"/><REF HREF="{BASE}/backup"/></Entry></ASX>',
    "s.xspf": '<?xml version="1.0"?><playlist version="1" xmlns="http://xspf.org/ns/0/"><trackList><track><location>{BASE}/radio</location><title>XSPF One</title></track></trackList></playlist>',
    "noext": "[playlist]\nFile1={BASE}/radio\nTitle1=By Its Content\n",
    "bomb.asx": '<?xml version="1.0"?><!DOCTYPE asx [<!ENTITY a "aaaa"><!ENTITY b "&a;&a;&a;&a;">]><asx><entry><title>&b;</title><ref href="{BASE}/radio"/></entry></asx>',
    "self.pls": "[playlist]\nFile1=self.pls\n",
}


def test_lists_are_read_with_their_titles_and_a_list_address_is_not_a_stream(station):
    srv = _Lists(LISTS, station.url.rsplit("/", 1)[0])
    srv.start()
    try:
        for name, ct, kind, titles in (("s.pls", "audio/x-scpls", "PLS", ["Test Station (MP3)", "Other"]),
                                       ("s.pls", "text/plain", "PLS", ["Test Station (MP3)", "Other"]),
                                       ("s.asx", "video/x-ms-asf", "ASX", ["Test & Co", "Test & Co"]),
                                       ("s.xspf", "application/xspf+xml", "XSPF", ["XSPF One"]),
                                       # a list's name with the wrong type a server gave it
                                       ("s.xspf", "audio/mpeg", "XSPF", ["XSPF One"]),
                                       ("noext", "application/octet-stream", "PLS", ["By Its Content"])):
            got = rp.read_list(f"{srv.url}/{name}?ct={quote(ct, safe='/')}")
            assert got["kind"] == kind and [e["title"] for e in got["entries"]] == titles, (name, ct, got)
            assert got["entries"][0]["url"] == station.url
            # opened as a stream, a list address says what it is
            with pytest.raises(rp.ReelportError) as e:
                rp.probe(f"{srv.url}/{name}?ct={quote(ct, safe='/')}")
            assert e.value.code == rp.Code.PLAYLIST, (name, e.value)
        # refused by name: an XML bomb, and a list that names itself (at the depth limit)
        with pytest.raises(rp.ReelportError) as e:
            rp.read_list(f"{srv.url}/bomb.asx?ct=video/x-ms-asf")
        assert "DOCTYPE" in e.value.message and "ASX" in e.value.message
        with pytest.raises(rp.ReelportError) as e:
            rp.read_list(f"{srv.url}/self.pls")
        assert "8 deep" in e.value.message
        # the control: the stream itself is no list
        with pytest.raises(rp.ReelportError) as e:
            rp.read_list(station.url)
        assert e.value.code != rp.Code.PLAYLIST
    finally:
        srv.close()
