"""An H.264 RTSP camera for test_rtsp_warm.py, run in a process of its own (a camera thread in the test's process
would share its interpreter lock and add jitter of its own): `python rtsp_h264_camera.py STREAM.h264 PTS.txt`.

It listens on 127.0.0.1 only and prints its port. Each client gets OPTIONS, DESCRIBE, SETUP (TCP interleaved), PLAY
and then the stream at real time from the access unit the camera's clock is on (a join mid-GOP), packetized here
(RFC 6184: single NAL units, FU-A over 1,200 octets, SPS and PPS as STAP-A), looping. It ends after 60 s.

`python rtsp_h264_camera.py STREAM.h264 PTS.txt lossy`: a lossy network on the way, the same for every client: the
second keyframe sent loses the RTP packet after its parameter sets (its first slice, or that slice's first fragment)
and the access unit 30 pictures after it loses its first packet. The packets' sequence numbers still count the lost ones (the client sees the gaps)."""
from __future__ import annotations

import os
import random
import re
import socket
import sys
import threading
import time
from pathlib import Path


def access_units(es: bytes) -> list[list[bytes]]:
    starts = [m.start() for m in re.finditer(b"\x00\x00\x01", es)]
    nals = []
    for i, s in enumerate(starts):
        n = es[s + 3:starts[i + 1] if i + 1 < len(starts) else len(es)].rstrip(b"\x00")
        if n:
            nals.append(n)
    aus: list[list[bytes]] = []
    cur: list[bytes] = []
    for n in nals:
        if n[0] & 0x1F == 9 and cur:
            aus.append(cur)
            cur = []
        if n[0] & 0x1F != 9:
            cur.append(n)
    aus.append(cur)
    return [a for a in aus if a]


def payloads(nals: list[bytes], mtu: int = 1200) -> list[bytes]:
    out = []
    ps = [n for n in nals if n[0] & 0x1F in (7, 8)]
    if ps:
        out.append(bytes([0x18 | (ps[0][0] & 0x60)]) + b"".join(len(n).to_bytes(2, "big") + n for n in ps))
    for n in (n for n in nals if n[0] & 0x1F not in (7, 8)):
        if len(n) <= mtu:
            out.append(n)
            continue
        body = n[1:]
        for i in range(0, len(body), mtu):
            flags = (0x80 if i == 0 else 0) | (0x40 if i + mtu >= len(body) else 0)
            out.append(bytes([(n[0] & 0xE0) | 28, flags | (n[0] & 0x1F)]) + body[i:i + mtu])
    return out


def serve(aus: list[list[bytes]], pts: list[int], lossy: bool = False) -> None:
    sock = socket.socket()
    sock.bind(("127.0.0.1", 0))
    sock.listen(4)
    print(sock.getsockname()[1], flush=True)
    t0 = time.perf_counter()
    loop = pts[-1] - pts[0] + (pts[1] - pts[0] if len(pts) > 1 else 3600)

    def client(c: socket.socket) -> None:
        lock = threading.Lock()
        alive = [True]
        buf = b""

        def media() -> None:
            k = int((time.perf_counter() - t0) * 25) % len(aus)
            seq, ssrc, n, loops, start = random.getrandbits(16), random.getrandbits(32), 0, 0, time.perf_counter()
            keys, lose_at = 0, -1          # lossy: keyframes sent; the access unit (n) that loses its first packet
            while alive[0]:
                due = start + n / 25.0
                if due > time.perf_counter():
                    time.sleep(due - time.perf_counter())
                ts = (pts[k] - pts[0] + loops * loop) & 0xFFFFFFFF
                pl = payloads(aus[k])
                lost = -1
                if lossy:
                    if any(x[0] & 0x1F == 5 for x in aus[k]):
                        keys += 1
                        if keys == 2:
                            lost, lose_at = 1, n + 30  # 0: the parameter sets; 1: the first slice's first packet
                    if n == lose_at:
                        lost = 0
                for i, p in enumerate(pl):
                    pkt = bytes([0x80, (0x80 if i == len(pl) - 1 else 0) | 96]) + seq.to_bytes(2, "big") + \
                        ts.to_bytes(4, "big") + ssrc.to_bytes(4, "big") + p
                    seq = (seq + 1) & 0xFFFF
                    if i == lost:
                        continue
                    try:
                        with lock:
                            c.sendall(b"$\x00" + len(pkt).to_bytes(2, "big") + pkt)
                    except OSError:
                        alive[0] = False
                        return
                n, k = n + 1, k + 1
                if k == len(aus):
                    k, loops = 0, loops + 1

        try:
            while alive[0]:
                d = c.recv(65536)
                if not d:
                    break
                buf += d
                while True:
                    if buf[:1] == b"$":
                        if len(buf) < 4 or len(buf) < 4 + int.from_bytes(buf[2:4], "big"):
                            break
                        buf = buf[4 + int.from_bytes(buf[2:4], "big"):]
                        continue
                    i = buf.find(b"\r\n\r\n")
                    if i < 0:
                        break
                    head = buf[:i].decode("latin-1").split("\r\n")
                    buf = buf[i + 4:]
                    method = head[0].split(" ")[0]
                    cseq = next((h.split(":", 1)[1].strip() for h in head if h.lower().startswith("cseq:")), "0")
                    extra, body = "", ""
                    if method == "OPTIONS":
                        extra = "Public: OPTIONS, DESCRIBE, SETUP, PLAY, GET_PARAMETER, TEARDOWN\r\n"
                    elif method == "DESCRIBE":
                        body = ("v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=test\r\nc=IN IP4 127.0.0.1\r\nt=0 0\r\n"
                                "m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\na=fmtp:96 packetization-mode=1\r\n"
                                "a=control:track1\r\n")
                        extra = "Content-Type: application/sdp\r\n"
                    elif method == "SETUP":
                        extra = "Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\nSession: 5150;timeout=30\r\n"
                    elif method == "PLAY":
                        extra = "Session: 5150\r\n"
                    elif method == "TEARDOWN":
                        alive[0] = False
                    msg = f"RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n{extra}"
                    msg += f"Content-Length: {len(body)}\r\n\r\n{body}" if body else "\r\n"
                    with lock:
                        c.sendall(msg.encode())
                    if method == "PLAY":
                        threading.Thread(target=media, daemon=True).start()
        except OSError:
            pass
        alive[0] = False
        c.close()

    sock.settimeout(1.0)
    while time.perf_counter() - t0 < 60:
        try:
            c, _ = sock.accept()
        except TimeoutError:
            continue
        threading.Thread(target=client, args=(c,), daemon=True).start()


if __name__ == "__main__":
    es = Path(sys.argv[1]).read_bytes()
    pts = [int(x) for x in Path(sys.argv[2]).read_text().split()]
    aus = access_units(es)
    assert len(aus) == len(pts), (len(aus), len(pts))
    serve(aus, pts, lossy=sys.argv[3:4] == ["lossy"])
    os._exit(0)
