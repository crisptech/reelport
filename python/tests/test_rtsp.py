"""RTSP cameras (interface version 11): a G.711 camera of the test's own on 127.0.0.1 (never anything else) plays
over TCP, and over UDP when TCP is refused; a camera that asks for a password fails with Code.AUTH until
set_credentials (or Player's credentials) gives the right one, by Digest; Basic only when allowed; the password is
never in an error, an event or the statistics; rtsps:// is refused by name. Every player is muted. Each check has a
control that must fail."""
from __future__ import annotations

import base64
import hashlib
import math
import os
import re
import socket
import struct
import threading
import time

import pytest

import reelport as rp

HOST = "127.0.0.1"
USER, PASSWORD, REALM = "cam", "pY-rtsp-13g-w0rd", "test camera"


def ulaw(x: int) -> int:
    """A 16-bit sample as G.711 mu-law (ITU-T G.711)."""
    sign = 0x80 if x < 0 else 0
    x = min(abs(x), 32635) + 0x84
    exp = max(0, x.bit_length() - 8)
    return ~(sign | (exp << 4) | ((x >> (exp + 3)) & 0x0F)) & 0xFF


TONE = bytes(ulaw(int(8000 * math.sin(2 * math.pi * 440 * i / 8000))) for i in range(8000))


class Camera(threading.Thread):
    """An RTSP camera on 127.0.0.1: one G.711 mu-law track, 20 ms packets on the clock, a sender report each second.
    `auth`: None, "digest" (Digest and Basic offered) or "basic" (Basic only); `udp_only`: TCP refused with 461.
    `log`: every request's method and its Authorization scheme; `heads`: every request's text."""

    def __init__(self, auth: str | None = None, udp_only: bool = False) -> None:
        super().__init__(daemon=True)
        self.auth, self.udp_only = auth, udp_only
        self.sock = socket.socket()
        self.sock.bind((HOST, 0))
        self.sock.listen(8)
        self.sock.settimeout(0.2)
        self.port = self.sock.getsockname()[1]
        self.url = f"rtsp://{HOST}:{self.port}/cam"
        self.stop = False
        self.log: list[tuple[str, str]] = []
        self.heads: list[str] = []
        self.transports: list[str] = []

    def run(self) -> None:
        while not self.stop:
            try:
                c, _ = self.sock.accept()
            except OSError:
                continue
            threading.Thread(target=self.serve, args=(c,), daemon=True).start()

    def close(self) -> None:
        self.stop = True
        self.sock.close()

    def ok(self, method: str, h: dict[str, str], nonce: str) -> bool:
        a = h.get("authorization", "")
        if self.auth is None:
            return True
        if self.auth == "basic":
            return a == "Basic " + base64.b64encode(f"{USER}:{PASSWORD}".encode()).decode()
        p = dict(re.findall(r'(\w+)="?([^",]*)"?', a[7:])) if a.startswith("Digest ") else {}
        def md5(s: str) -> str:
            return hashlib.md5(s.encode()).hexdigest()
        ha2 = md5(method + ":" + p.get("uri", ""))
        want = md5(f"{md5(f'{USER}:{REALM}:{PASSWORD}')}:{nonce}:{ha2}")
        return p.get("username") == USER and p.get("nonce") == nonce and p.get("response") == want

    def serve(self, c: socket.socket) -> None:
        nonce = os.urandom(8).hex()
        buf = b""
        dest: list = []  # per track: ("tcp", channel) or ("udp", (host, port))
        playing = threading.Event()
        c.settimeout(0.1)
        sender = None
        try:
            while not self.stop:
                try:
                    d = c.recv(4096)
                    if not d:
                        break
                    buf += d
                except TimeoutError:
                    continue
                while True:
                    if buf[:1] == b"$":
                        if len(buf) < 4 or len(buf) < 4 + struct.unpack(">H", buf[2:4])[0]:
                            break
                        buf = buf[4 + struct.unpack(">H", buf[2:4])[0]:]
                        continue
                    end = buf.find(b"\r\n\r\n")
                    if end < 0:
                        break
                    head, buf = buf[:end].decode("latin-1"), buf[end + 4:]
                    self.heads.append(head)
                    lines = head.split("\r\n")
                    method = lines[0].split(" ")[0]
                    h = {k.strip().lower(): v.strip() for k, _, v in (ln.partition(":") for ln in lines[1:])}
                    self.log.append((method, h.get("authorization", "").split(" ")[0]))
                    cseq = h.get("cseq", "0")

                    def reply(status: str, extra: str = "", body: str = "", cseq: str = cseq) -> None:
                        length = f"Content-Length: {len(body)}\r\n" if body else ""
                        c.sendall(f"RTSP/1.0 {status}\r\nCSeq: {cseq}\r\n{extra}{length}\r\n{body}".encode())

                    if method == "OPTIONS":
                        reply("200 OK", "Public: OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN, GET_PARAMETER\r\n")
                    elif method == "TEARDOWN":
                        reply("200 OK")
                        return
                    elif not self.ok(method, h, nonce):
                        offers = f'WWW-Authenticate: Basic realm="{REALM}"\r\n'
                        if self.auth == "digest":
                            offers = f'WWW-Authenticate: Digest realm="{REALM}", nonce="{nonce}"\r\n' + offers
                        reply("401 Unauthorized", offers)
                    elif method == "DESCRIBE":
                        sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=cam\r\nt=0 0\r\nm=audio 0 RTP/AVP 0\r\na=control:track1\r\n"
                        reply("200 OK", f"Content-Type: application/sdp\r\nContent-Base: {self.url}/\r\n", sdp)
                    elif method == "SETUP":
                        t = h.get("transport", "")
                        self.transports.append(t)
                        if "TCP" in t:
                            if self.udp_only:
                                reply("461 Unsupported Transport")
                                continue
                            ch = int(re.search(r"interleaved=(\d+)", t).group(1))
                            dest.append(("tcp", ch))
                            reply("200 OK", f"Transport: RTP/AVP/TCP;unicast;interleaved={ch}-{ch + 1}\r\nSession: 7;timeout=60\r\n")
                        else:
                            cp = int(re.search(r"client_port=(\d+)", t).group(1))
                            u = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
                            u.bind((HOST, 0))
                            dest.append(("udp", (HOST, cp), u))
                            sp = u.getsockname()[1]
                            reply("200 OK", f"Transport: RTP/AVP;unicast;client_port={cp}-{cp + 1};server_port={sp}-{sp + 1}\r\nSession: 7;timeout=60\r\n")
                    elif method == "PLAY":
                        reply("200 OK", "Session: 7\r\nRange: npt=now-\r\n")
                        if sender is None:
                            sender = threading.Thread(target=self.send, args=(c, dest, playing), daemon=True)
                            sender.start()
                    else:
                        reply("200 OK", "Session: 7\r\n")
        except OSError:
            pass
        finally:
            playing.set()
            for d in dest:
                if d[0] == "udp":
                    d[2].close()
            c.close()

    def send(self, c: socket.socket, dest: list, done: threading.Event) -> None:
        seq, ts, t0, k = 1000, 123456, time.monotonic(), 0
        while not done.is_set() and not self.stop:
            if k % 50 == 0:
                ntp = time.time() + 2_208_988_800
                sr = struct.pack(">BBHIIII", 0x80, 200, 6, 0xCA, int(ntp), int((ntp % 1) * 2**32), ts) + bytes(8)
                self.out(c, dest, sr, True)
            payload = TONE[(k * 160) % 8000:(k * 160) % 8000 + 160]
            pkt = struct.pack(">BBHII", 0x80, 0x80 if k == 0 else 0, seq & 0xFFFF, ts & 0xFFFFFFFF, 0xCA) + payload
            self.out(c, dest, pkt, False)
            seq, ts, k = seq + 1, ts + 160, k + 1
            time.sleep(max(0.0, t0 + k * 0.02 - time.monotonic()))

    def out(self, c: socket.socket, dest: list, data: bytes, rtcp: bool) -> None:
        try:
            d = dest[0]
            if d[0] == "tcp":
                c.sendall(struct.pack(">cBH", b"$", d[1] + int(rtcp), len(data)) + data)
            else:
                d[2].sendto(data, (d[1][0], d[1][1] + int(rtcp)))
        except (OSError, IndexError):
            pass


@pytest.fixture
def camera(request):
    cams: list[Camera] = []

    def make(**kw) -> Camera:
        c = Camera(**kw)
        c.start()
        cams.append(c)
        return c

    yield make
    for c in cams:
        c.close()


@pytest.fixture(autouse=True)
def nothing_left_alive():
    yield
    end = time.monotonic() + 10
    while time.monotonic() < end and rp.debug_live() != {"sessions": 0, "playbacks": 0, "threads": 0, "windows": 0}:
        time.sleep(0.05)
    assert rp.debug_live() == {"sessions": 0, "playbacks": 0, "threads": 0, "windows": 0}, rp.debug_live()


def run(p: rp.Player, seconds: float) -> tuple[rp.State, dict, list[rp.Event]]:
    """Plays for `seconds` (or until an error): the state, the statistics, every event."""
    evs: list[rp.Event] = []
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        evs += list(p.events(0.1))
        if p.state == rp.State.ERROR:
            break
    return p.state, p.stats(), evs


def errors(evs: list[rp.Event]) -> list[tuple[int, str]]:
    return [(e.code, e.text) for e in evs if e.kind == rp.EventKind.ERROR]


@pytest.mark.parametrize("udp", [False, True])
@pytest.mark.sound_output
def test_a_g711_camera_plays_live_over_tcp_and_over_udp_when_tcp_is_refused(camera, udp):
    cam = camera(udp_only=udp)
    with rp.Player(cam.url, muted=True, hidden=True) as p:
        state, st, evs = run(p, 3.0)
    assert state == rp.State.PLAYING, errors(evs)
    r = st["hls"]["rtsp"]
    assert st["hls"]["live"] is True and st["hls"]["protocol"] == "RTSP"
    assert (r["transport"], r["sound"], r["state"], r["lost"]) == ("udp" if udp else "tcp", "G.711 mu-law", "playing", 0), r
    assert r["packets"] >= 100, r  # 50 a second
    assert st["position"] > 1.0, st["position"]
    # the control: the camera saw a TCP SETUP refused before the UDP one (or only TCP)
    kinds = ["TCP" in t for t in cam.transports]
    assert kinds == ([True, False] if udp else [True]), cam.transports


@pytest.mark.sound_output
def test_a_camera_that_asks_for_a_password_says_so_and_plays_with_the_right_one_by_digest(camera):
    cam = camera(auth="digest")
    with rp.Player(cam.url, muted=True, hidden=True) as p:
        state, st, evs = run(p, 3.0)
    assert state == rp.State.ERROR
    assert errors(evs) and errors(evs)[0][0] == rp.Code.AUTH and "asks for a user name and password" in errors(evs)[0][1], errors(evs)
    # a wrong one: refused by name, the password nowhere
    with rp.Player(muted=True, hidden=True) as p:
        p.set_credentials(USER, "not-the-pw-x1")
        p.load(cam.url, muted=True)
        state, st, evs = run(p, 3.0)
        text = repr(errors(evs)) + repr(st) + p.trace()
    assert state == rp.State.ERROR and errors(evs)[0][0] == rp.Code.AUTH and "refused the user name or password" in errors(evs)[0][1], errors(evs)
    assert "not-the-pw-x1" not in text
    # the right one, from Player's credentials
    with rp.Player(cam.url, muted=True, hidden=True, credentials=(USER, PASSWORD)) as p:
        state, st, evs = run(p, 3.0)
        text = repr(evs) + repr(st) + p.trace()
    assert state == rp.State.PLAYING, errors(evs)
    assert st["hls"]["rtsp"]["auth"] == "digest MD5"
    assert PASSWORD not in text and PASSWORD not in "".join(cam.heads), "never sent readable, never shown"
    assert all(scheme in ("", "Digest") for _, scheme in cam.log), cam.log  # Basic was offered too, never used
    # the control: the password in the address works too, and is not shown
    with rp.Player(f"rtsp://{USER}:{PASSWORD}@{HOST}:{cam.port}/cam", muted=True, hidden=True) as p:
        state, st, evs = run(p, 2.0)
        assert state == rp.State.PLAYING and PASSWORD not in repr(st), errors(evs)


@pytest.mark.sound_output
def test_basic_only_with_the_users_consent(camera):
    cam = camera(auth="basic")
    with rp.Player(cam.url, muted=True, hidden=True, credentials=(USER, PASSWORD)) as p:
        state, _, evs = run(p, 3.0)
    assert state == rp.State.ERROR and errors(evs)[0][0] == rp.Code.AUTH and "(Basic)" in errors(evs)[0][1], errors(evs)
    assert not any(scheme for _, scheme in cam.log), "nothing sent before the user agreed"
    with rp.Player(cam.url, muted=True, hidden=True, credentials=(USER, PASSWORD, True)) as p:
        state, st, evs = run(p, 2.0)
    assert state == rp.State.PLAYING and st["hls"]["rtsp"]["auth"] == "basic", errors(evs)


def test_rtsps_is_refused_by_name_at_once():
    with rp.Player(muted=True, hidden=True) as p:
        with pytest.raises(rp.ReelportError) as e:
            p.load(f"rtsps://{HOST}:9/cam")
        assert e.value.code == rp.Code.UNSUPPORTED and "rtsps:// (RTSP over TLS) is not supported yet" in e.value.message, e.value
        # the control: rtsp:// on the same port is taken (and fails later, by connecting)
        p.load(f"rtsp://{HOST}:9/cam", muted=True)
