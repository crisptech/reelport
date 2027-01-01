"""The sound editor's FLAC frame coder (interface version 18): the Python wrapper refuses arguments that would be read as
the wrong memory, and the frames it makes decode, through reelport's own FLAC reader, to the samples that went in."""

from __future__ import annotations

import threading

import pytest

import reelport as rp

np = pytest.importorskip("numpy")


def smooth(frames: int, channels: int, bits: int, seed: int = 1) -> np.ndarray:
    rng = np.random.default_rng(seed)
    t = np.arange(frames)
    top = (1 << (bits - 1)) - 1
    out = np.zeros((frames, channels))
    for c in range(channels):
        out[:, c] = np.sin(t / (17.0 + 5 * c)) * top * 0.4 + rng.normal(0, top / 3000, frames)
    return np.round(out).astype(np.int32)


def as_file(path, made: rp.FlacFrames, channels: int, bits: int, rate: int, total: int, block: int = 4096) -> None:
    """A whole FLAC file around frames made by flac_frames (STREAMINFO with no MD5, no other metadata)."""
    v = block
    for value, width in ((block, 16), (min(made.sizes), 24), (max(made.sizes), 24), (rate, 20), (channels - 1, 3),
                         (bits - 1, 5), (total, 36)):
        v = (v << width) | value
    info = v.to_bytes(18, "big") + bytes(16)
    path.write_bytes(b"fLaC" + bytes([0x80, 0, 0, 34]) + info + made.data)


def decode(path) -> np.ndarray:
    r = rp.SoundReader(path)
    parts, buf = [], np.empty((1 << 14, r.channels), np.float32)
    try:
        while got := r.read_into(buf, len(buf)):
            parts.append(buf[:got].copy())
    finally:
        r.close()
    return np.concatenate(parts)


@pytest.mark.parametrize("bits", [16, 24])
@pytest.mark.parametrize("channels", [1, 2, 6])
@pytest.mark.parametrize("level", [0, 5, 8])
def test_the_frames_decode_to_the_samples(tmp_path, channels: int, bits: int, level: int) -> None:
    x = smooth(10_000, channels, bits)  # two full frames and a short one
    made = rp.flac_frames(x, 48000, bits, level=level)
    assert len(made.sizes) == 3 and sum(made.sizes) == len(made.data) and made.data[:2] == b"\xff\xf8"
    assert sum(made.modes) == 3 and sum(made.kinds) == 3 * channels
    assert (made.modes[4] == 3) == (channels != 2)  # independent channels unless it is a pair
    as_file(tmp_path / "a.flac", made, channels, bits, 48000, len(x))
    got = decode(tmp_path / "a.flac")
    assert np.array_equal(np.rint(got.astype(np.float64) * 2 ** (bits - 1)).astype(np.int64), x)


def test_a_constant_block_is_eleven_known_bytes() -> None:
    made = rp.flac_frames(np.full((4096, 1), 5, np.int32), 48000, 16)
    assert made.data[:6] == b"\xff\xf8\xca\x08\x00" + bytes([made.data[5]]) and made.data[6:9] == b"\x00\x00\x05"
    assert len(made.data) == 11 and made.sizes == [11] and made.kinds == (1, 0, 0, 0) and made.modes == (0, 0, 0, 0, 1)


def test_frame_numbers_block_sizes_and_rates_are_what_they_say() -> None:
    x = smooth(3000, 1, 16)
    a = rp.flac_frames(x, 44100, 16, first_frame=300, block=1000)
    assert len(a.sizes) == 3 and a.data[:2] == b"\xff\xf8"
    assert a.data[4:6] == b"\xc4\xac"  # frame number 300: a two byte coded number
    b = rp.flac_frames(x, 12345, 16, block=1000)
    assert b.data[2] & 15 == 0  # a rate with no code of its own: STREAMINFO's
    c = rp.flac_frames(x[:1000], 44100, 16, block=1000)
    d = rp.flac_frames(x[:1000], 44100, 16, block=1000, level=8)
    assert len(d.data) <= len(c.data) and c.data[2] >> 4 == 7  # 1000 is no standard size: a 16-bit size field


def test_nothing_in_gives_nothing_out() -> None:
    made = rp.flac_frames(np.zeros((0, 2), np.int32), 48000, 16)
    assert made == rp.FlacFrames(b"", [], (0, 0, 0, 0, 0), (0, 0, 0, 0))


def test_a_read_only_array_and_one_made_by_slicing_are_taken() -> None:
    x = smooth(5000, 2, 16)
    frozen = x.copy()
    frozen.flags.writeable = False
    assert rp.flac_frames(frozen, 48000, 16) == rp.flac_frames(x, 48000, 16)
    assert rp.flac_frames(x[100:4200], 48000, 16) == rp.flac_frames(x[100:4200].copy(), 48000, 16)


def test_arrays_of_the_wrong_kind_are_refused() -> None:
    good = smooth(100, 2, 16)
    rp.flac_frames(good, 48000, 16)
    for bad in (good.astype(np.int64), good.astype(np.int16), good.astype(np.float32), np.asfortranarray(good), good[:, ::-1],
                np.zeros((100, 4), np.int32)[:, ::2], good.ravel(), good[None], good.astype(np.uint32)):
        with pytest.raises(TypeError):
            rp.flac_frames(bad, 48000, 16)
    for shape in ((10, 0), (10, 9)):
        with pytest.raises(ValueError):
            rp.flac_frames(np.zeros(shape, np.int32), 48000, 16)


def test_numbers_out_of_range_or_of_the_wrong_kind_are_refused() -> None:
    x = smooth(100, 2, 16)
    for name, bad in (("rate", 0), ("rate", 655351), ("rate", -1), ("bits", 3), ("bits", 25), ("first_frame", -1),
                      ("first_frame", 1 << 31), ("block", 0), ("block", 65536), ("level", 9), ("level", -1)):
        args = {"rate": 48000, "bits": 16, "first_frame": 0, "block": 4096, "level": 5, name: bad}
        with pytest.raises(ValueError, match=name):
            rp.flac_frames(x, **args)
    for name, bad in (("rate", 48000.0), ("bits", True), ("level", "5"), ("block", None), ("first_frame", 1.5)):
        args = {"rate": 48000, "bits": 16, "first_frame": 0, "block": 4096, "level": 5, name: bad}
        with pytest.raises(TypeError, match=name):
            rp.flac_frames(x, **args)
    rp.flac_frames(x, np.int64(48000), np.uint8(16), np.int32(0), np.int16(4096), np.int8(5))  # numpy whole numbers are fine
    assert rp.flac_frames(np.clip(x, -8, 7), 655350, 4, level=0).data  # the smallest sample size and the biggest rate


def test_a_sample_that_does_not_fit_its_bits_is_an_error_not_junk() -> None:
    x = smooth(100, 1, 16)
    x[40, 0] = 32768
    with pytest.raises(rp.ReelportError) as e:
        rp.flac_frames(x, 48000, 16)
    assert e.value.code == rp.Code.ARG
    x[40, 0] = -32768
    assert rp.flac_frames(x, 48000, 16).data
    with pytest.raises(rp.ReelportError):
        rp.flac_frames(x, 48000, 15)  # 15 bits: -32768 does not fit
    with pytest.raises(rp.ReelportError) as e:
        rp.flac_frames(x, 48000, 16, first_frame=(1 << 31) - 1, block=50)  # frame 2^31 does not exist
    assert e.value.code == rp.Code.ARG


def test_threads_at_once_make_the_same_frames() -> None:
    x = smooth(60_000, 2, 16, seed=3)
    want = rp.flac_frames(x, 48000, 16)
    got: list[rp.FlacFrames] = []

    def work() -> None:
        got.append(rp.flac_frames(x, 48000, 16))

    threads = [threading.Thread(target=work) for _ in range(8)]
    for t in threads:
        t.start()
    for t in threads:
        t.join()
    assert len(got) == 8 and all(g == want for g in got)
