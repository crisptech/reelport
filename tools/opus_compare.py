"""opus_compare: the Opus conformance metric of RFC 6716 section 6 (the opus_compare tool of its appendix A),
in Python with NumPy.

    python tools/opus_compare.py [-s] [-r RATE] REFERENCE.sw DECODED.sw

Both files are raw 16-bit little-endian PCM. As in the RFC's tool, REFERENCE is always read as stereo (and
averaged to mono without -s); DECODED is mono, or stereo with -s, at RATE (48000 unless given). Prints the
quality figure; exit code 0 when the vector passes (quality at least 0), 1 when it fails, 2 on bad input.

`compare(x, y, stereo, rate)` takes NumPy arrays of samples on the 16-bit scale for use from other scripts.
"""
import math
import sys

import numpy as np

NBANDS = 21
NFREQS = 240
BANDS = [0, 2, 4, 6, 8, 10, 12, 14, 16, 20, 24, 28, 32, 40, 48, 56, 68, 80, 96, 120, 156, 200]
WIN = 480
STEP = 120


def _band_energy(x, nch, nframes, win, step, downsample, nbands):
    """Power spectrum per frame and bin (plus the 100000 floor), and the mean power per band."""
    ps_sz = win // 2
    w = (0.5 - 0.5 * np.cos((2 * np.pi / (win - 1)) * np.arange(win))).astype(np.float64)
    idx = np.arange(nframes)[:, None] * step + np.arange(win)[None, :]
    ps = np.empty((nframes, ps_sz, nch))
    for c in range(nch):
        frames = x[:, c][idx] * w[None, :]
        spec = np.fft.fft(frames, axis=1)[:, :ps_sz] * downsample
        ps[:, :, c] = spec.real ** 2 + spec.imag ** 2 + 100000.0
    out = np.zeros((nframes, nbands, nch))
    for b in range(nbands):
        out[:, b, :] = ps[:, BANDS[b]:BANDS[b + 1], :].sum(axis=1) / (BANDS[b + 1] - BANDS[b])
    return ps, out


def compare(x, y, stereo=False, rate=48000):
    """x: reference samples (n, 2) on the 16-bit scale; y: decoded samples (n / downsample, 1 or 2).
    Returns (quality, internal weighted error); the vector passes when quality >= 0."""
    x = np.asarray(x, dtype=np.float64)
    y = np.asarray(y, dtype=np.float64)
    nch = 2 if stereo else 1
    if x.ndim != 2 or x.shape[1] != 2:
        raise ValueError("the reference is read as stereo")
    if not stereo:
        x = (0.5 * (x[:, 0] + x[:, 1]))[:, None]
    y = y.reshape(-1, nch)
    downsample = 48000 // rate
    ybands = {8000: 13, 12000: 15, 16000: 17, 24000: 19}.get(rate, NBANDS)
    yfreqs = NFREQS // downsample
    if len(x) != len(y) * downsample:
        raise ValueError(f"sample counts do not match ({len(x)} != {len(y) * downsample})")
    if len(x) < WIN:
        raise ValueError(f"insufficient sample data ({len(x)} < {WIN})")
    nframes = (len(x) - WIN + STEP) // STEP
    X, xb = _band_energy(x, nch, nframes, WIN, STEP, 1, NBANDS)
    Y, _ = _band_energy(y, nch, nframes, WIN // downsample, STEP // downsample, downsample, ybands)
    for i in range(nframes):
        # frequency masking, low to high (10 dB/Bark) then high to low (15 dB/Bark)
        for b in range(1, NBANDS):
            xb[i, b] += 0.1 * xb[i, b - 1]
        for b in range(NBANDS - 2, -1, -1):
            xb[i, b] += 0.03 * xb[i, b + 1]
        # temporal masking: -3 dB per 2.5 ms
        if i > 0:
            xb[i] += 0.5 * xb[i - 1]
        # some cross-talk
        if nch == 2:
            l, r = xb[i, :, 0].copy(), xb[i, :, 1].copy()
            xb[i, :, 0] += 0.01 * r
            xb[i, :, 1] += 0.01 * l
        for b in range(ybands):
            X[i, BANDS[b]:BANDS[b + 1]] += 0.1 * xb[i, b]
            Y[i, BANDS[b]:BANDS[b + 1]] += 0.1 * xb[i, b]
    # each frame plus the one before it (as the original values), to be slightly less sensitive
    top = BANDS[ybands]
    X[1:, :top] += X[:-1, :top].copy()
    Y[1:, :top] += Y[:-1, :top].copy()
    if rate == 48000:
        max_compare = BANDS[NBANDS]
    elif rate == 12000:
        max_compare = BANDS[ybands]
    else:
        max_compare = BANDS[ybands] - 3
    err = 0.0
    weight = np.ones(NFREQS)
    weight[79:82] *= 0.1
    weight[80] *= 0.1
    for i in range(nframes):
        ef = 0.0
        for b in range(ybands):
            hi = min(BANDS[b + 1], max_compare)
            if hi <= BANDS[b]:
                eb = 0.0
            else:
                re = Y[i, BANDS[b]:hi] / X[i, BANDS[b]:hi]
                im = (re - np.log(re) - 1) * weight[BANDS[b]:hi, None]
                eb = im.sum()
            eb /= (BANDS[b + 1] - BANDS[b]) * nch
            ef += eb * eb
        ef /= NBANDS
        ef *= ef
        err += ef * ef
    err = (err / nframes) ** (1.0 / 16)
    q = 100 * (1 - 0.5 * math.log(1 + err) / math.log(1.13))
    return q, err


def to_pcm16(v):
    """Floats in [-1, 1) to the 16-bit scale, rounded and clipped as a 16-bit output would be."""
    return np.clip(np.round(np.asarray(v, dtype=np.float64) * 32768.0), -32768, 32767)


def main(argv):
    stereo = False
    rate = 48000
    a = list(argv)
    if a and a[0] == "-s":
        stereo = True
        a = a[1:]
    if len(a) >= 2 and a[0] == "-r":
        rate = int(a[1])
        if rate not in (8000, 12000, 16000, 24000, 48000):
            print("Sampling rate must be 8000, 12000, 16000, 24000, or 48000", file=sys.stderr)
            return 2
        a = a[2:]
    if len(a) != 2:
        print(__doc__.strip().splitlines()[2].strip(), file=sys.stderr)
        return 2
    x = np.fromfile(a[0], dtype="<i2").astype(np.float64)
    y = np.fromfile(a[1], dtype="<i2").astype(np.float64)
    try:
        q, err = compare(x[: len(x) // 2 * 2].reshape(-1, 2), y, stereo, rate)
    except ValueError as e:
        print(e, file=sys.stderr)
        return 2
    if q < 0:
        print(f"Test vector FAILS\nInternal weighted error is {err:f}")
        return 1
    print(f"Test vector PASSES\nOpus quality metric: {q:.1f} % (internal weighted error is {err:f})")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
