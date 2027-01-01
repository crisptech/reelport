"""SoundReader: a file's sound read whole as floats (interface version 18)."""

from __future__ import annotations

import struct
from pathlib import Path

import pytest

import reelport as rp

np = pytest.importorskip("numpy")
FIXTURES = Path(__file__).resolve().parents[2] / "reelport" / "fixtures"


def read_all(r: rp.SoundReader, chunk: int = 1000) -> np.ndarray:
    buf = np.empty(chunk * r.channels, np.float32)
    out = []
    while n := r.read_into(buf, chunk):
        out.append(buf[: n * r.channels].copy())
    return np.concatenate(out).reshape(-1, r.channels)


def chunk(tag: bytes, body: bytes) -> bytes:
    return tag + struct.pack(">I", len(body)) + body + bytes(len(body) % 2)


@pytest.mark.parametrize("channels", [1, 2])
@pytest.mark.parametrize("bits", [8, 12, 16, 20, 24, 32])
@pytest.mark.parametrize("code", [None, b"NONE", b"sowt"])
def test_aiff_probe_read_and_seek(tmp_path: Path, channels: int, bits: int, code: bytes | None) -> None:
    # Left and right differ. In particular zero is silence even at 8 bits.
    full = 1 << (bits - 1)
    values = [-full, full - 1, 0, -1, full // 2, -full // 2]
    width = (bits + 7) // 8
    order = "little" if code == b"sowt" else "big"
    data = b"".join((x << (8 * width - bits)).to_bytes(width, order, signed=True) for x in values)
    frames = len(values) // channels
    comm = struct.pack(">hIh", channels, frames, bits) + bytes.fromhex("400bfa00000000000000")  # 8000 Hz
    body = b"AIFF"
    if code:
        body = b"AIFC" + chunk(b"FVER", bytes.fromhex("a2805140"))
        comm += code + b"\x03PCM"
    # A chunk to skip, an odd length with padding, and a non-zero SSND offset.
    body += chunk(b"NAME", b"Title") + chunk(b"COMM", comm) + chunk(b"SSND", struct.pack(">II", 1, 0) + b"!" + data)
    path = tmp_path / "sound.bin"
    path.write_bytes(chunk(b"FORM", body))
    info = rp.probe(path)
    assert info["container"] == ("AIFF-C" if code else "AIFF")
    assert info["duration"] == pytest.approx(frames / 8000, abs=1e-6)
    track, = info["tracks"]
    assert track["playable"] and (track["codec"], track["rate"], track["channels"]) == ("PCM", 8000, channels)
    expected = (np.array(values) / full).astype(np.float32).reshape(-1, channels)
    with rp.SoundReader(path) as r:
        assert r.info["bits"] == bits
        np.testing.assert_array_equal(read_all(r, 2), expected)
        r.seek(1)
        np.testing.assert_array_equal(read_all(r, 2), expected[1:])


@pytest.mark.parametrize(("code", "fmt", "bits"), [(b"fl32", "f", 32), (b"fl64", "d", 64)])
def test_aifc_floating_point_samples(tmp_path: Path, code: bytes, fmt: str, bits: int) -> None:
    comm = struct.pack(">hIh", 1, 3, bits) + bytes.fromhex("400eac44000000000000") + code + b"\0\0"
    samples = [-0.5, 0.0, 0.25]
    body = b"AIFC" + chunk(b"FVER", bytes.fromhex("a2805140")) + chunk(b"COMM", comm)
    body += chunk(b"SSND", bytes(8) + struct.pack(">3" + fmt, *samples))
    path = tmp_path / "float.aifc"
    path.write_bytes(chunk(b"FORM", body))
    assert rp.probe(path)["tracks"][0]["codec"] == "PCM float"
    with rp.SoundReader(path) as r:
        assert r.rate == 44100 and r.info["bits"] == bits and r.info["float"]
        np.testing.assert_array_equal(read_all(r)[:, 0], samples)


@pytest.mark.parametrize("name", ["s64-6ch.opus", "s64-8k.mp3",
                                  "s64-aac.m4a", "s64-he.aac", "s64-he2.aac"])


def test_a_reader_started_anywhere_gives_the_same_samples_as_one_read_from_the_start(name: str) -> None:
    with rp.SoundReader(FIXTURES / name) as r:
        assert r.rate > 0 and r.channels == r.info["channels"] > 0
        whole = read_all(r)
        assert abs(len(whole) / r.rate - r.info["duration"]) < 0.05
        for at in (len(whole) // 3, len(whole) - 777):
            r.seek(at)
            rest = read_all(r, 333)
            assert rest.shape == whole[at:].shape
            assert np.abs(rest - whole[at:]).max() < 1e-4


def test_a_closed_reader_and_a_missing_file_raise() -> None:
    r = rp.SoundReader(FIXTURES / "s64-8k.mp3")
    r.close()
    with pytest.raises(rp.ReelportError):
        r.read_into(np.empty(16, np.float32), 8)
    with pytest.raises(rp.ReelportError):
        rp.SoundReader(FIXTURES / "no-such-file.wav")
