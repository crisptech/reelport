"""SoundReader: a file's sound read whole as floats (interface version 18)."""

from __future__ import annotations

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
