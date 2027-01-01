"""HLS (interface version 9): the fixtures in reelport/fixtures/hls (tools/hls_fixtures.py) read over HTTP from a
server on 127.0.0.1 in this process (never anything else), against the same playlists read from disk. Each check has
a control that must fail."""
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
HLS = ROOT / "reelport" / "fixtures" / "hls"
HOST = "127.0.0.1"

MASTER = """#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=300000,RESOLUTION=96x64,CODECS="avc1.64000a,mp4a.40.2"
b/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=200000,RESOLUTION=64x48,CODECS="avc1.64000a,mp4a.40.2"
a/index.m3u8
"""
DRM = """#EXTM3U
#EXT-X-TARGETDURATION:1
#EXT-X-KEY:METHOD=SAMPLE-AES,URI="skd://key",KEYFORMAT="com.apple.streamingkeydelivery"
#EXTINF:1.0,
a/seg0.ts
#EXT-X-ENDLIST
"""


class _Handler(http.server.BaseHTTPRequestHandler):
    """The fixtures' files and the playlists in `extra`, whole (HLS reads segments whole); a 404 for the rest."""
    protocol_version = "HTTP/1.1"
    extra: ClassVar[dict[str, bytes]] = {}

    def log_message(self, *a) -> None:
        pass

    def do_GET(self) -> None:
        name = self.path.lstrip("/").split("?")[0]
        f = HLS / name
        if name in self.extra:
            data = self.extra[name]
        elif name and HLS in f.resolve().parents and f.is_file():
            data = f.read_bytes()
        else:
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        with contextlib.suppress(OSError):
            self.wfile.write(data)


@contextlib.contextmanager
def serve():
    wrong = (HLS / "e" / "index.m3u8").read_text(encoding="utf-8").replace('URI="key.bin"', 'URI="wrong.bin"')
    _Handler.extra = {"master.m3u8": MASTER.encode(), "drm.m3u8": DRM.encode(), "e/wrong.m3u8": wrong.encode(),
                      "e/wrong.bin": bytes(range(16, 32))}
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
                if not f[0].preview and (want is None or abs(f[0].pts - want) < 0.02):
                    got = f
                    break
            assert got is not None, (source, want)
            out += [round(got[0].pts, 4), hashlib.md5(got[1]).hexdigest()]
        return (*out, p.stats())


def test_an_hls_address_shows_the_frames_of_its_local_playlist():
    with serve() as base:
        local = frames(str(HLS / "a" / "index.m3u8"), 1.5)
        web = frames(f"{base}/a/index.m3u8", 1.5)
        assert web[:4] == local[:4]
        assert local[1] != local[3]  # the control: the frame after the seek is another frame
        # AES-128 (decrypted by Windows): the clear pictures
        assert frames(f"{base}/e/index.m3u8", 1.5)[:4] == local[:4]
        # the control: the other variant's pictures differ
        assert frames(f"{base}/b/index.m3u8", 1.5)[1] != local[1]
        h = web[4]["hls"]
        assert h["segments"] >= 2 and h["live"] is False and h["failures"] == 0 and h["window_end"] == pytest.approx(3.0)
        assert local[4]["hls"]["segments"] >= 2  # a playlist on disk is read by the same HLS reader


def test_probe_names_the_variants_and_the_stats_the_one_playing():
    with serve() as base:
        m = rp.probe(f"{base}/master.m3u8")
        assert m["container"] == "HLS" and m["duration"] == pytest.approx(3.0)
        video = [t for t in m["tracks"] if t["kind"] == "video"]
        assert [(t["id"], t["width"], t["height"], t["codec"]) for t in video] == [(1, 96, 64, "H.264"), (2, 64, 48, "H.264")]
        with rp.Player(f"{base}/master.m3u8", hidden=True, muted=True) as p:
            assert p.wait_state(rp.State.PLAYING, timeout=15) == rp.State.PLAYING
            end = time.monotonic() + 5
            while (h := p.stats()["hls"])["requests"] < 3 and time.monotonic() < end:
                time.sleep(0.01)  # (the pieces after the first may still be on their way)
            assert h["variant"] in (0, 1) and h["variant_label"].endswith("Mbit/s") and h["requests"] >= 3
        # the control: a file has no HLS part
        with rp.Player(str(HLS / "a" / "seg0.ts"), hidden=True, muted=True) as p:
            assert p.wait_state(rp.State.PLAYING, timeout=15) == rp.State.PLAYING
            assert "hls" not in p.stats()


def test_drm_and_a_wrong_key_are_refused_never_played():
    with serve() as base:
        with pytest.raises(rp.ReelportError) as e:
            rp.probe(f"{base}/drm.m3u8")
        assert "FairPlay" in e.value.message and "DRM" in e.value.message
        for url in (f"{base}/drm.m3u8", f"{base}/e/wrong.m3u8"):
            with rp.Player(url, host_frames=True, muted=True) as p:
                end = time.monotonic() + 15
                state = None
                while time.monotonic() < end and state != rp.State.ERROR:
                    ev = p.next_event(0.05)
                    if ev is not None and ev.kind == rp.EventKind.STATE:
                        state = ev.code
                    assert p.take_frame() is None, url  # never a picture
                assert state == rp.State.ERROR, url
        # the control: the right key plays
        with rp.Player(f"{base}/e/index.m3u8", hidden=True, muted=True) as p:
            assert p.wait_state(rp.State.PLAYING, timeout=15) == rp.State.PLAYING


def test_a_seek_shows_the_frame_on_show_at_its_time_as_the_joined_segments_do(tmp_path):
    """A muxed segment starts with its sound, its first picture 21 ms later: the frame on show at a segment's start
    is the last one of the segment before (a seek used to show the segment's first instead, a frame late)."""
    joined = tmp_path / "a.ts"
    joined.write_bytes(b"".join((HLS / "a" / f"seg{i}.ts").read_bytes() for i in range(3)))
    with serve() as base:
        for t in (1.0, 2.0, 1.5):
            web = frames(f"{base}/a/index.m3u8", t)
            assert web[2:4] == frames(str(joined), t)[2:4], t
            assert web[2] < t  # the frame begun before the segment's start
        # the control: the frames at the two segment starts differ
        assert frames(str(joined), 1.0)[3] != frames(str(joined), 2.0)[3]


def test_frame_steps_go_on_across_a_discontinuity():
    """Stepping frame by frame (paused) crosses a discontinuity, as playing does (it used to stop before it)."""
    disc = ("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:1.0,\na/seg0.ts\n"
            "#EXT-X-DISCONTINUITY\n#EXTINF:1.0,\nb/seg1.ts\n#EXT-X-DISCONTINUITY\n#EXTINF:1.0,\na/seg2.ts\n#EXT-X-ENDLIST\n")
    with serve() as base:
        _Handler.extra["disc.m3u8"] = disc.encode()
        got: list = []
        with rp.Player(f"{base}/disc.m3u8", host_frames=True, paused=True, muted=True) as p:
            while len(got) < 120:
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
                got.append((f[0].pts, (f[0].width, f[0].height)))
        assert len(got) == 90, (len(got), got[-1])  # 3 segments of 30 frames
        assert all(a[0] < b[0] for a, b in itertools.pairwise(got))
        # the control: the middle segment is the other variant's, of another size
        assert [s for _, s in got[29:32]] == [(64, 48), (96, 64), (96, 64)]


def test_seeks_go_both_ways_across_a_discontinuity_into_another_picture_size():
    """A seek into another discontinuity run whose pictures are of another size plays on in that size (it used to
    end in an error: "the picture size changes inside the stream"), back and forth; each seek shows the first frame
    from half a frame before the time asked, as frame steps meet them (also the old run's last frame just before the
    new run's segment, and the new run's first just after the old run's last frame). The control: the runs' frames
    differ in size, so a seek that stayed in its run would show the wrong one."""
    disc = ("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:1.0,\na/seg0.ts\n"
            "#EXT-X-DISCONTINUITY\n#EXTINF:1.0,\nb/seg1.ts\n#EXT-X-ENDLIST\n")

    def take(p):
        end = time.monotonic() + 5
        while time.monotonic() < end:
            f = p.take_frame()
            if f is not None and not f[0].preview:
                return f[0].pts, (f[0].width, f[0].height)
            time.sleep(0.003)
        return None

    with serve() as base:
        _Handler.extra["disc2.m3u8"] = disc.encode()
        with rp.Player(f"{base}/disc2.m3u8", host_frames=True, paused=True, muted=True) as p:
            seq = [take(p)]
            while len(seq) < 60:
                p.frame_step(1)
                seq.append(take(p))
            i = next(k for k, f in enumerate(seq) if f[1] == (96, 64))
            last, first = seq[i - 1], seq[i]
            fr = seq[i - 1][0] - seq[i - 2][0]
            assert last[1] == (64, 48)
            times = [0.5, last[0] + 0.6 * fr, last[0] + 0.2 * fr, first[0] + 10 * fr, 0.1]
            got = []
            for t in times:
                p.seek(t)
                got.append((t, take(p)))
            assert p.state != rp.State.ERROR
    for t, g in got:
        want = next(f for f in seq if f[0] >= t - fr / 2 - 1e-6)
        assert g is not None and g[1] == want[1] and g[0] == pytest.approx(want[0], abs=0.002), (t, g, want)
    assert [g[1] for _, g in got] == [(64, 48), (96, 64), (64, 48), (96, 64), (64, 48)]
