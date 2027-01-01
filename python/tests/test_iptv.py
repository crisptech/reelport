"""IPTV lists and live MPEG-TS (interface version 10): an extended M3U read with its attributes and groups from a
server of the test's own on 127.0.0.1 (never anything else), gzip and the HLS content types included, logos and
guides never fetched, a web list's local entries left out; a live transport stream joined mid-packet plays over HTTP
and over UDP sent on 127.0.0.1; multicast and broken streams refused by name. Every player is muted. Each check has a
control that must fail."""
from __future__ import annotations

import contextlib
import gzip
import http.server
import itertools
import os
import socket
import subprocess
import sys
import threading
import time
from pathlib import Path
from urllib.parse import parse_qs, urlparse

import pytest

import reelport as rp

ROOT = Path(__file__).resolve().parents[2]
TS = ROOT / "reelport" / "fixtures" / "t64-live.ts"
HOST = "127.0.0.1"
RATE = TS.stat().st_size / 6.0  # octets a second (the fixture is 6 s)

LIST = """#EXTM3U x-tvg-url="{BASE}/guide.xml.gz" tvg-shift=1
#EXTINF:-1 tvg-id="one.test" tvg-name="One HD" tvg-logo="{BASE}/logos/one.png" tvg-chno="7" group-title="News, World" catchup="default",One HD, London
#EXTVLCOPT:http-user-agent=Other/1.0
{BASE}/live/one.ts
#EXTGRP:Sport
#EXTINF:-1 tvg-logo="{BASE}/logos/two.png",Two
{BASE}/live/two.ts
#EXTINF:-1,On a drive
C:\\tv\\local.ts
#EXTINF:-1,On a share
\\\\127.0.0.1\\tv\\share.ts
#EXTINF:-1 group-title="Radio",UDP
udp://@127.0.0.1:5004
"""


def _sound_later(ts: bytes, seconds: float) -> bytes:
    """The fixture (6 s) with each sound packet `seconds` later among the others."""
    packets = [ts[i:i + 188] for i in range(0, len(ts), 188)]
    later = round(len(packets) * seconds / 6)
    out, held = [], []
    for i, p in enumerate(packets):
        if (p[1] & 31) << 8 | p[2] == 0x101:
            held.append((i + later, p))
        else:
            out.append(p)
        while held and held[0][0] <= i:
            out.append(held.pop(0)[1])
    assert held  # or this is not the sound's PID
    return b"".join(out + [p for _, p in held])


class Server(threading.Thread):
    """/list.m3u8 (the IPTV list, gzip when asked: ?gz=1), /live/*.ts (the fixture on a loop, on the clock after a 1 s
    burst, no length: a live channel; ?at=N starts that many octets in, ?rate=R sends at R times the clock's speed,
    ?burst=S after a burst of S seconds, ?nosync=1 sends every sync octet as 0; `sent` is how many seconds of the
    stream have been), and a log of every path asked for
    (`asked`: when first)."""

    def __init__(self) -> None:
        super().__init__(daemon=True)
        self.log: list[str] = []
        self.asked: dict[str, float] = {}
        self.sent = 0.0
        self.gzipped = 0
        outer = self
        ts = TS.read_bytes()

        class H(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *a) -> None:
                pass

            def do_GET(self) -> None:
                u = urlparse(self.path)
                q = parse_qs(u.query)
                outer.log.append(u.path)
                outer.asked.setdefault(u.path, time.time())
                if u.path in ("/list.m3u8", "/big.m3u8"):
                    text = LIST if u.path == "/list.m3u8" else outer.big
                    body = text.replace("{BASE}", outer.url).encode("utf-8")
                    self.send_response(200)
                    self.send_header("Content-Type", q.get("ct", ["application/vnd.apple.mpegurl"])[0])
                    if q.get("gz") and "gzip" in self.headers.get("Accept-Encoding", ""):
                        body = gzip.compress(body)
                        outer.gzipped += 1
                        self.send_header("Content-Encoding", "gzip")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return
                if u.path.startswith("/live/") and u.path.endswith(".ts"):
                    data = ts if not q.get("nosync") else bytes(0 if i % 188 == 0 else b for i, b in enumerate(ts))
                    if q.get("late"):
                        data = _sound_later(ts, float(q["late"][0]))
                    at = int(q.get("at", ["0"])[0]) % len(data)
                    self.send_response(200)
                    self.send_header("Content-Type", "video/mp2t")
                    self.send_header("Connection", "close")
                    self.end_headers()
                    rate, burst = float(q.get("rate", ["1"])[0]), float(q.get("burst", ["1"])[0])
                    t0, sent = time.monotonic(), 0
                    with contextlib.suppress(OSError):
                        while not outer.stop:
                            outer.sent = sent / RATE
                            due = RATE * ((time.monotonic() - t0) * rate + burst)
                            if sent >= due:
                                time.sleep(0.01)
                                continue
                            n = min(int(due - sent) + 1, 16384, len(data) - at)
                            self.wfile.write(data[at:at + n])
                            sent += n
                            at = (at + n) % len(data)
                    self.close_connection = True
                    return
                self.send_response(404)
                self.send_header("Content-Length", "0")
                self.end_headers()

        self.stop = False
        self.big = ""
        self.srv = http.server.ThreadingHTTPServer((HOST, 0), H)
        self.srv.daemon_threads = True
        self.url = f"http://{HOST}:{self.srv.server_address[1]}"

    def run(self) -> None:
        self.srv.serve_forever(poll_interval=0.1)

    def close(self) -> None:
        self.stop = True
        self.srv.shutdown()
        self.srv.server_close()


@pytest.fixture
def server():
    s = Server()
    s.start()
    yield s
    s.close()


@pytest.fixture(autouse=True)
def nothing_left_alive():
    yield
    end = time.monotonic() + 10
    while time.monotonic() < end and rp.debug_live() != {"sessions": 0, "playbacks": 0, "threads": 0, "windows": 0}:
        time.sleep(0.05)
    assert rp.debug_live() == {"sessions": 0, "playbacks": 0, "threads": 0, "windows": 0}, rp.debug_live()


def test_an_iptv_list_is_read_with_its_attributes_and_nothing_it_names_is_fetched(server):
    got = rp.read_list(f"{server.url}/list.m3u8?gz=1")
    b = server.url
    assert got["kind"] == "M3U"
    assert [e["title"] for e in got["entries"]] == ["One HD, London", "Two", "UDP"]
    assert [e["url"] for e in got["entries"]] == [f"{b}/live/one.ts", f"{b}/live/two.ts", "udp://@127.0.0.1:5004"]
    one, two, udp = got["entries"]
    assert (one["tvg_id"], one["tvg_name"], one["logo"], one["chno"], one["group"]) == ("one.test", "One HD", f"{b}/logos/one.png", "7", "News, World")
    assert (two["group"], two["logo"], "tvg_id" in two) == ("Sport", f"{b}/logos/two.png", False)
    assert udp["group"] == "Radio"
    assert got["attributes"] == [["x-tvg-url", f"{b}/guide.xml.gz"], ["tvg-shift", "1"]]
    assert (got["options_ignored"], got["local_left_out"], got["skipped"]) == (1, 2, 2)
    # nothing but the list was asked for, once (a list shorter than the 4,096 octets first asked for is not asked
    # for again): no logo, no guide, no channel. The control: the list's own path is there
    assert server.log == ["/list.m3u8"], server.log
    # opened as a stream, the list address says what it is
    with pytest.raises(rp.ReelportError) as e:
        rp.probe(f"{server.url}/list.m3u8")
    assert e.value.code == rp.Code.PLAYLIST


def test_the_same_list_on_disk_keeps_its_local_entries(tmp_path):
    p = tmp_path / "list.m3u"
    p.write_text(LIST.replace("{BASE}", "http://127.0.0.1:9"), encoding="utf-8")
    got = rp.read_list(p)
    assert [e["title"] for e in got["entries"]] == ["One HD, London", "Two", "On a drive", "On a share", "UDP"]
    if sys.platform == "win32":  # (paths of Windows' own)
        assert got["entries"][2]["url"] == "C:\\tv\\local.ts" and got["entries"][3]["url"] == "\\\\127.0.0.1\\tv\\share.ts"
    assert "local_left_out" not in got


def test_a_list_of_50000_channels_is_read_whole(server):
    server.big = "#EXTM3U\n" + "".join(f'#EXTINF:-1 tvg-id="c{i}" group-title="G{i % 40}",Channel {i}\n{{BASE}}/live/{i}.ts\n' for i in range(50_000))
    t0 = time.perf_counter()
    got = rp.read_list(f"{server.url}/big.m3u8?gz=1")
    took = time.perf_counter() - t0
    assert len(got["entries"]) == 50_000 and got["entries"][-1]["title"] == "Channel 49999"
    assert len({e["group"] for e in got["entries"]}) == 40
    # one request: a .m3u8 is read whole at once (no 4,096-octet look first), gzip asked for and read; the JSON
    # outgrew the first buffer and the second call took what the first kept (no second request)
    assert server.log == ["/big.m3u8"] and server.gzipped == 1, (server.log, server.gzipped)
    assert took < 3.0, took


def _play(url: str, seconds: float) -> tuple[int, dict, rp.State, list[str]]:
    frames, errors = 0, []
    with rp.Player(url, host_frames=True, frames_box=(64, 48), muted=True) as p:
        assert p.muted
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            if p.take_frame() is None:
                time.sleep(0.005)
            else:
                frames += 1
            if p.state == rp.State.ERROR:
                break
        st = p.stats()
        state = p.state
        errors = [ev.text for ev in p.events(0.1) if ev.kind == rp.EventKind.ERROR]
    return frames, st, state, errors


@pytest.mark.parametrize("at", [0, 1, 4919, 50_001])
def test_a_live_transport_stream_joined_anywhere_plays_over_http(server, at):
    frames, st, state, errors = _play(f"{server.url}/live/ch.ts?at={at}", 4.0)
    assert state == rp.State.PLAYING, (state, errors)
    assert st["live"] is True and st["hls"]["live"] is True  # a live stream: Latheport shows Live, no seek bar
    assert frames >= 40, frames  # 30 pictures a second, from the first keyframe after the join
    h = st["hls"]
    assert h["protocol"] == "MPEG-TS" and h["ts_skipped"] == (188 - at % 188) % 188


def test_a_live_channel_shows_its_first_keyframe_before_the_start_buffer_has_come(server):
    # sent at an eighth of its speed, from a keyframe on: the picture is up with a few tenths of a second of the stream
    # sent, over one connection, and the next only with the buffer playing starts with
    with rp.Player(f"{server.url}/live/slow.ts?at=0&rate=0.125&burst=0", host_frames=True, frames_box=(64, 48), muted=True) as p:
        sent = []
        end = time.monotonic() + 15
        while len(sent) < 2 and time.monotonic() < end:
            if p.take_frame() is None:
                time.sleep(0.002)
            else:
                sent.append(server.sent)
        assert len(sent) == 2, (sent, p.state)
    print(f"first picture with {sent[0]:.2f} s of the stream sent, the second with {sent[1]:.2f} s")
    assert sent[0] < 0.4, sent
    assert server.log.count("/live/slow.ts") == 1, server.log
    # the control: what playing starts with had not come by then (it shows the first picture alone)
    assert sent[1] > sent[0] + 0.1, sent


def test_a_list_s_first_channel_is_asked_for_while_the_graphics_device_is_still_being_made(server):
    # in a process of its own, so the device is new (0.2 s): the list's address fails at once, and the load of its
    # first entry asks for it then, not once the failed playback's threads have ended; over one connection
    code = f"""
import time, reelport as rp
rp.lib()
p = rp.Player({server.url + "/list.m3u8"!r}, hidden=True, muted=True)
while "is a playlist" not in str(p.stats().get("sound")) and p.state == rp.State.OPENING:
    time.sleep(0.001)
t = time.time()
p.load({server.url + "/live/first.ts?at=0"!r}, muted=True)
took = time.time() - t
end = time.monotonic() + 10
while p.state != rp.State.PLAYING and time.monotonic() < end:
    time.sleep(0.01)
print(t, took, p.state.name)
p.close()
"""
    env = {**os.environ, "PYTHONPATH": str(Path(rp.__file__).parents[1])}
    out = subprocess.run([sys.executable, "-c", code], capture_output=True, text=True, timeout=60, env=env, check=False)
    assert out.returncode == 0, out.stderr[-800:]
    asked, took, state = out.stdout.split()
    assert state == "PLAYING" and server.log.count("/live/first.ts") == 1, (out.stdout, server.log)
    waited = server.asked["/live/first.ts"] - float(asked)
    print(f"asked for {waited * 1000:.0f} ms after the load began, which took {float(took) * 1000:.0f} ms")
    # (a device made at once leaves nothing to measure)
    assert waited < 0.1 or waited < float(took) / 2, (waited, took)


@pytest.mark.parametrize("late", [0, 0.35])
def test_no_picture_is_lost_or_moved_where_the_time_stamps_jump_back(server, late):
    # the channel starts over every 6 s with its first time stamps: the pictures go on, one step apart, whichever of
    # the sound and the pictures reaches the new run first (the sound is read ahead, and `late`: sent this many
    # seconds after its pictures, as many muxers do, so a run's first sound is in a later segment than its first picture)
    at, away, replaced, before = [], [], 0, (time.monotonic(), 0)
    with rp.Player(f"{server.url}/live/jump.ts?at=0{f'&late={late}' if late else ''}", host_frames=True, frames_box=(64, 48), muted=True) as p:
        end = time.monotonic() + 14
        while time.monotonic() < end:
            f = p.take_frame()
            now = time.monotonic()
            if f is None:
                time.sleep(0.002)
            else:
                # this loop held up by a busy PC for as long as a picture stays, and a picture replaced meanwhile: not the player's
                if now - before[0] > 0.03 and f[0].skipped > before[1]:
                    away.append(f[0].pts)
                else:
                    replaced += f[0].skipped - before[1]  # shown for less than a picture's time, so this loop never saw it
                at.append(f[0].pts)
            before = (now, f[0].skipped if f else before[1])
        st = p.stats()
    assert st["hls"]["ts_runs"] >= 3, st["hls"]  # two jumps, or nothing was tested
    steps = [b - a for a, b in itertools.pairwise(at)]
    step = sorted(steps)[len(steps) // 2]
    odd = [(round(a, 3), round(b - a, 3)) for a, b in itertools.pairwise(at) if abs(b - a - step) > 0.002 and b not in away]
    # a picture the player itself counts as late, over a second from a jump (one every 6 s): a busy PC, not the jump
    busy = [(a, d) for a, d in odd if 1 < a % 6 < 5 or a < 5]
    late_ones = sum(round(d / step) - 1 for _, d in busy)
    print(f"{len(at)} pictures {step * 1000:.1f} ms apart to {at[-1]:.2f} s; other steps: {odd}; this test late for {len(away)}, {replaced} replaced unseen, {st['dropped']} dropped late, {st['skipped']} not decoded")
    assert at[-1] > 12.2 and odd == busy and late_ones <= 2 and len(away) < 5, (odd, away)
    # the player says of every picture missing where it went
    assert (st["dropped"] + replaced, st["skipped"]) == (late_ones, 0), st


def test_a_live_channel_come_back_to_is_asked_for_anew_not_replayed_from_its_old_start(server):
    # switched away for 2 s and back: a new request. A channel left is let go after 1 s (a provider may allow one
    # connection at a time), and a connection left alone is seconds behind the channel (a reader starts at its start)
    back = f"{server.url}/live/back.ts?at=0"
    _play(back, 2.5)
    first = server.log.count("/live/back.ts")
    time.sleep(2.0)
    frames, _, state, errors = _play(back, 2.5)
    assert state == rp.State.PLAYING and frames >= 20, (state, frames, errors)
    assert server.log.count("/live/back.ts") == first + 1, server.log
    # the control: opened again at once (as the player after the probe), the connection is gone on with
    quick = f"{server.url}/live/quick.ts?at=0"
    _play(quick, 2.5)
    first = server.log.count("/live/quick.ts")
    frames, _, state, errors = _play(quick, 2.5)
    assert state == rp.State.PLAYING and frames >= 20, (state, frames, errors)
    assert server.log.count("/live/quick.ts") == first, server.log


def test_a_stream_with_no_packet_sync_is_refused_by_name(server):
    frames, _, state, errors = _play(f"{server.url}/live/broken.ts?nosync=1", 30.0)
    assert state == rp.State.ERROR and frames == 0
    assert any("not an MPEG transport stream" in e for e in errors), errors


def test_a_live_transport_stream_sent_over_udp_on_127_0_0_1_plays():
    data = TS.read_bytes()
    probe = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    probe.bind((HOST, 0))
    port = probe.getsockname()[1]
    probe.close()
    stop = threading.Event()

    def send() -> None:
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
            s.bind((HOST, 0))
            t0, sent, at = time.monotonic(), 0, 777
            while not stop.is_set():
                if sent >= RATE * (time.monotonic() - t0 + 1.0):
                    time.sleep(0.005)
                    continue
                n = min(1316, len(data) - at)
                s.sendto(data[at:at + n], (HOST, port))
                sent += n
                at = (at + n) % len(data)

    t = threading.Thread(target=send, daemon=True)
    t.start()
    try:
        frames, st, state, errors = _play(f"udp://@{HOST}:{port}", 4.0)
    finally:
        stop.set()
        t.join()
    assert state == rp.State.PLAYING, (state, errors)
    assert st["hls"]["live"] is True and st["hls"]["protocol"] == "MPEG-TS" and frames >= 40, frames
    # the controls: a multicast group and every interface are refused by name, nothing bound
    for url, why in ((f"udp://@239.255.13.1:{port}", "multicast addresses are not supported yet"), (f"udp://@:{port}", "every network interface")):
        with pytest.raises(rp.ReelportError) as e:
            rp.probe(url)
        assert why in e.value.message, e.value.message


def test_a_playing_channel_keeps_little_and_a_paused_one_goes_on_where_it_stopped(server):
    def window(p) -> float:
        h = p.stats()["hls"]
        return h["window_end"] - h["window_start"]

    def show(p, seconds: float) -> None:
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            if p.take_frame() is None:
                time.sleep(0.005)

    with rp.Player(f"{server.url}/live/ch.ts?at=0", host_frames=True, frames_box=(64, 48), muted=True) as p:
        show(p, 14)
        playing = window(p)
        p.pause()
        show(p, 0.5)
        at, before = p.position, window(p)
        show(p, 5)
        paused = window(p)
        assert p.position == at
        p.play()
        show(p, 2)
        on = p.position - at
        assert p.state == rp.State.PLAYING
    print(f"kept: {playing:.1f} s after 14 s of playing, {before:.1f} to {paused:.1f} s over a pause of 5 s; {on:.2f} s played in the 2 s after it")
    assert playing < 10, playing  # 15 s had come; nothing can go back to them
    assert paused > before + 4, (before, paused)  # what comes while it is paused waits for it
    assert 1.5 < on < 2.5, on  # on from there, not from the newest
