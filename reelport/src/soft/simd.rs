//! Dispatch for the hot sample loops: SSE2 versions on x86-64 (part of that architecture's baseline, so
//! always there), AVX2 versions of the 16-sample-wide luma interpolation where the processor has it
//! (checked once at run time), and the scalar reference versions in `recon` elsewhere or when forced
//! (tests and measuring compare them). The vector code works on 16-bit lanes and gives exactly the scalar
//! results for every input a conforming stream can produce.

use super::recon;
use std::sync::atomic::{AtomicU8, Ordering};

/// 0 not decided yet, 1 scalar, 2 SSE2, 3 SSE2 and AVX2.
static LEVEL: AtomicU8 = AtomicU8::new(0);

/// Forces the scalar versions (tests and measuring).
pub fn force_scalar(on: bool) {
    LEVEL.store(if on { 1 } else { 0 }, Ordering::Relaxed);
}

fn detect() -> u8 {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            3
        } else {
            2
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        1
    }
}

/// Caps the level at SSE2 (tests and measuring).
pub fn force_sse2() {
    LEVEL.store(detect().min(2), Ordering::Relaxed);
}

#[inline]
pub fn current() -> u8 {
    match LEVEL.load(Ordering::Relaxed) {
        0 => {
            let l = detect();
            LEVEL.store(l, Ordering::Relaxed);
            l
        }
        l => l,
    }
}

pub fn level() -> &'static str {
    match current() {
        3 => "avx2",
        2 => "sse2",
        _ => "scalar",
    }
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use std::arch::x86_64::*;

    #[inline]
    #[target_feature(enable = "sse2")]
    fn ld4(s: &[u8], o: usize) -> __m128i {
        _mm_cvtsi32_si128(i32::from_le_bytes([s[o], s[o + 1], s[o + 2], s[o + 3]]))
    }

    #[inline]
    #[target_feature(enable = "sse2")]
    fn ld8(s: &[u8], o: usize) -> __m128i {
        let b = &s[o..o + 8];
        _mm_cvtsi64_si128(i64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
    }

    #[inline]
    #[target_feature(enable = "sse2")]
    fn ld16(s: &[u8], o: usize) -> __m128i {
        let b = &s[o..o + 16];
        // SAFETY: `b` is 16 readable bytes and the load is unaligned.
        unsafe { _mm_loadu_si128(b.as_ptr() as *const __m128i) }
    }

    #[inline]
    #[target_feature(enable = "sse2")]
    fn st4(d: &mut [u8], o: usize, v: __m128i) {
        d[o..o + 4].copy_from_slice(&_mm_cvtsi128_si32(v).to_le_bytes());
    }

    #[inline]
    #[target_feature(enable = "sse2")]
    fn st8(d: &mut [u8], o: usize, v: __m128i) {
        d[o..o + 8].copy_from_slice(&_mm_cvtsi128_si64(v).to_le_bytes());
    }

    #[inline]
    #[target_feature(enable = "sse2")]
    fn st16(d: &mut [u8], o: usize, v: __m128i) {
        let b = &mut d[o..o + 16];
        // SAFETY: `b` is 16 writable bytes and the store is unaligned.
        unsafe { _mm_storeu_si128(b.as_mut_ptr() as *mut __m128i, v) }
    }

    /// Eight samples widened to 16 bits.
    #[inline]
    #[target_feature(enable = "sse2")]
    fn w8(s: &[u8], o: usize) -> __m128i {
        _mm_unpacklo_epi8(ld8(s, o), _mm_setzero_si128())
    }

    /// Stores the low `w` (4 or 8) bytes.
    #[inline]
    #[target_feature(enable = "sse2")]
    fn st(d: &mut [u8], o: usize, v: __m128i, w: usize) {
        if w >= 8 {
            st8(d, o, v);
        } else {
            st4(d, o, v);
        }
    }

    /// a + f - 5 (b + e) + 20 (c + d) on 16-bit lanes (fits: -2550..=10710 for samples).
    #[inline]
    #[target_feature(enable = "sse2")]
    fn tap6(a: __m128i, b: __m128i, c: __m128i, d: __m128i, e: __m128i, f: __m128i) -> __m128i {
        let af = _mm_add_epi16(a, f);
        let be = _mm_add_epi16(b, e);
        let cd = _mm_add_epi16(c, d);
        let t = _mm_sub_epi16(_mm_slli_epi16(cd, 2), be);
        _mm_add_epi16(af, _mm_add_epi16(_mm_slli_epi16(t, 2), t))
    }

    /// The unrounded horizontal half samples of eight positions (`o` is two samples left of the first).
    #[inline]
    #[target_feature(enable = "sse2")]
    fn h8(s: &[u8], o: usize) -> __m128i {
        tap6(w8(s, o), w8(s, o + 1), w8(s, o + 2), w8(s, o + 3), w8(s, o + 4), w8(s, o + 5))
    }

    /// Clip1((v + 16) >> 5) as bytes in the low half.
    #[inline]
    #[target_feature(enable = "sse2")]
    fn round5(v: __m128i) -> __m128i {
        _mm_packus_epi16(_mm_srai_epi16(_mm_add_epi16(v, _mm_set1_epi16(16)), 5), _mm_setzero_si128())
    }

    /// The six-tap filter down a column of unrounded horizontal half samples, rounded: the centre sample j.
    #[inline]
    #[target_feature(enable = "sse2")]
    fn vtap32(a: __m128i, b: __m128i, c: __m128i, d: __m128i, e: __m128i, f: __m128i) -> __m128i {
        let af = _mm_add_epi16(a, f);
        let be = _mm_add_epi16(b, e);
        let cd = _mm_add_epi16(c, d);
        let k1 = _mm_set1_epi32((-5i32 << 16) | 1);
        let k2 = _mm_set1_epi32(20);
        let z = _mm_setzero_si128();
        let r = _mm_set1_epi32(512);
        let lo = _mm_add_epi32(_mm_madd_epi16(_mm_unpacklo_epi16(af, be), k1), _mm_madd_epi16(_mm_unpacklo_epi16(cd, z), k2));
        let hi = _mm_add_epi32(_mm_madd_epi16(_mm_unpackhi_epi16(af, be), k1), _mm_madd_epi16(_mm_unpackhi_epi16(cd, z), k2));
        let lo = _mm_srai_epi32(_mm_add_epi32(lo, r), 10);
        let hi = _mm_srai_epi32(_mm_add_epi32(hi, r), 10);
        _mm_packus_epi16(_mm_packs_epi32(lo, hi), z)
    }

    /// Horizontal half samples b: `src` starts two samples left of the block's first sample.
    #[target_feature(enable = "sse2")]
    fn hfilt(src: &[u8], ss: usize, w: usize, h: usize, dst: &mut [u8], ds: usize) {
        for y in 0..h {
            let (so, d) = (y * ss, y * ds);
            st(dst, d, round5(h8(src, so)), w);
            if w == 16 {
                st8(dst, d + 8, round5(h8(src, so + 8)));
            }
        }
    }

    /// Vertical half samples h: `src` starts two rows above the block's first sample.
    #[target_feature(enable = "sse2")]
    fn vfilt(src: &[u8], ss: usize, w: usize, h: usize, dst: &mut [u8], ds: usize) {
        for cx in (0..w).step_by(8) {
            let mut r = [w8(src, cx), w8(src, ss + cx), w8(src, 2 * ss + cx), w8(src, 3 * ss + cx), w8(src, 4 * ss + cx), _mm_setzero_si128()];
            for y in 0..h {
                r[5] = w8(src, (y + 5) * ss + cx);
                st(dst, y * ds + cx, round5(tap6(r[0], r[1], r[2], r[3], r[4], r[5])), w);
                r.copy_within(1..6, 0);
            }
        }
    }

    /// Centre samples j: `src` starts two rows above and two samples left of the block's first sample.
    #[target_feature(enable = "sse2")]
    fn hvfilt(src: &[u8], ss: usize, w: usize, h: usize, dst: &mut [u8], ds: usize) {
        for cx in (0..w).step_by(8) {
            let mut r = [h8(src, cx), h8(src, ss + cx), h8(src, 2 * ss + cx), h8(src, 3 * ss + cx), h8(src, 4 * ss + cx), _mm_setzero_si128()];
            for y in 0..h {
                r[5] = h8(src, (y + 5) * ss + cx);
                st(dst, y * ds + cx, vtap32(r[0], r[1], r[2], r[3], r[4], r[5]), w);
                r.copy_within(1..6, 0);
            }
        }
    }

    /// dst = a[0], b[0], a[1], b[1], ... (the two chroma planes as NV12's interleaved rows).
    #[target_feature(enable = "sse2")]
    pub fn interleave(dst: &mut [u8], a: &[u8], b: &[u8]) {
        let n = a.len().min(b.len()).min(dst.len() / 2);
        let mut i = 0;
        while i + 16 <= n {
            let (x, y) = (ld16(a, i), ld16(b, i));
            st16(dst, 2 * i, _mm_unpacklo_epi8(x, y));
            st16(dst, 2 * i + 16, _mm_unpackhi_epi8(x, y));
            i += 16;
        }
        while i < n {
            dst[2 * i] = a[i];
            dst[2 * i + 1] = b[i];
            i += 1;
        }
    }

    /// The 16-bit little-endian samples of `a` and `b` interleaved, each shifted up 6 bits (10-bit planes to
    /// P010's chroma rows); with `b` empty, `a` alone shifted (P010's luma rows).
    #[target_feature(enable = "sse2")]
    pub fn shift6(dst: &mut [u8], a: &[u8], b: &[u8]) {
        if b.is_empty() {
            let n = a.len().min(dst.len()) / 2;
            let mut i = 0;
            while i + 8 <= n {
                st16(dst, 2 * i, _mm_slli_epi16(ld16(a, 2 * i), 6));
                i += 8;
            }
            while i < n {
                let v = u16::from_le_bytes([a[2 * i], a[2 * i + 1]]) << 6;
                dst[2 * i..2 * i + 2].copy_from_slice(&v.to_le_bytes());
                i += 1;
            }
            return;
        }
        let n = a.len().min(b.len()).min(dst.len() / 2) / 2;
        let mut i = 0;
        while i + 8 <= n {
            let (x, y) = (_mm_slli_epi16(ld16(a, 2 * i), 6), _mm_slli_epi16(ld16(b, 2 * i), 6));
            st16(dst, 4 * i, _mm_unpacklo_epi16(x, y));
            st16(dst, 4 * i + 16, _mm_unpackhi_epi16(x, y));
            i += 8;
        }
        while i < n {
            let x = u16::from_le_bytes([a[2 * i], a[2 * i + 1]]) << 6;
            let y = u16::from_le_bytes([b[2 * i], b[2 * i + 1]]) << 6;
            dst[4 * i..4 * i + 2].copy_from_slice(&x.to_le_bytes());
            dst[4 * i + 2..4 * i + 4].copy_from_slice(&y.to_le_bytes());
            i += 1;
        }
    }

    /// dst = (a + b + 1) >> 1 (two sources with the same stride).
    #[target_feature(enable = "sse2")]
    pub fn avg2(dst: &mut [u8], ds: usize, a: &[u8], b: &[u8], ss: usize, w: usize, h: usize) {
        for y in 0..h {
            let (d, s) = (y * ds, y * ss);
            match w {
                16 => st16(dst, d, _mm_avg_epu8(ld16(a, s), ld16(b, s))),
                8 => st8(dst, d, _mm_avg_epu8(ld8(a, s), ld8(b, s))),
                4 => st4(dst, d, _mm_avg_epu8(ld4(a, s), ld4(b, s))),
                _ => {
                    for x in 0..w {
                        dst[d + x] = ((a[s + x] as u32 + b[s + x] as u32 + 1) >> 1) as u8;
                    }
                }
            }
        }
    }

    /// dst = (dst + b + 1) >> 1.
    #[target_feature(enable = "sse2")]
    pub fn avg(dst: &mut [u8], ds: usize, b: &[u8], bs: usize, w: usize, h: usize) {
        for y in 0..h {
            let (d, s) = (y * ds, y * bs);
            match w {
                16 => st16(dst, d, _mm_avg_epu8(ld16(dst, d), ld16(b, s))),
                8 => st8(dst, d, _mm_avg_epu8(ld8(dst, d), ld8(b, s))),
                4 => st4(dst, d, _mm_avg_epu8(ld4(dst, d), ld4(b, s))),
                _ => {
                    for x in 0..w {
                        dst[d + x] = ((dst[d + x] as u32 + b[s + x] as u32 + 1) >> 1) as u8;
                    }
                }
            }
        }
    }

    #[target_feature(enable = "sse2")]
    pub fn copy(src: &[u8], ss: usize, w: usize, h: usize, dst: &mut [u8], ds: usize) {
        // fixed-size moves: a general copy of so few bytes costs more than the bytes
        match w {
            16 => {
                for y in 0..h {
                    st16(dst, y * ds, ld16(src, y * ss));
                }
            }
            8 => {
                for y in 0..h {
                    st8(dst, y * ds, ld8(src, y * ss));
                }
            }
            4 => {
                for y in 0..h {
                    st4(dst, y * ds, ld4(src, y * ss));
                }
            }
            _ => {
                for y in 0..h {
                    dst[y * ds..y * ds + w].copy_from_slice(&src[y * ss..y * ss + w]);
                }
            }
        }
    }

    /// 8.4.2.2.1 for w in {4, 8, 16}; see `recon::luma_mc` for the layout of `src`.
    #[allow(clippy::too_many_arguments)]
    #[target_feature(enable = "sse2")]
    pub fn luma_mc(wide: bool, src: &[u8], ss: usize, fx: u32, fy: u32, w: usize, h: usize, dst: &mut [u8], ds: usize) {
        if (fx | fy) == 0 {
            return copy(&src[2 * ss + 2..], ss, w, h, dst, ds);
        }
        let wide = wide && w == 16;
        // SAFETY: `wide` is only set when AVX2 was detected.
        let hfilt = |src: &[u8], dst: &mut [u8], ds: usize| if wide { unsafe { super::avx2::hfilt16(src, ss, h, dst, ds) } } else { hfilt(src, ss, w, h, dst, ds) };
        // SAFETY: `wide` is only set when AVX2 was detected.
        let vfilt = |src: &[u8], dst: &mut [u8], ds: usize| if wide { unsafe { super::avx2::vfilt16(src, ss, h, dst, ds) } } else { vfilt(src, ss, w, h, dst, ds) };
        // SAFETY: `wide` is only set when AVX2 was detected.
        let hvfilt = |src: &[u8], dst: &mut [u8], ds: usize| if wide { unsafe { super::avx2::hvfilt16(src, ss, h, dst, ds) } } else { hvfilt(src, ss, w, h, dst, ds) };
        let mut tmp = [0u8; 256];
        // the full sample G at (dx, dy) from the block's first sample
        let g = |dx: usize, dy: usize| &src[(2 + dy) * ss + 2 + dx..];
        match (fx, fy) {
            (_, 0) => {
                hfilt(&src[2 * ss..], dst, ds);
                if fx != 2 {
                    avg(dst, ds, g((fx == 3) as usize, 0), ss, w, h);
                }
            }
            (0, _) => {
                vfilt(&src[2..], dst, ds);
                if fy != 2 {
                    avg(dst, ds, g(0, (fy == 3) as usize), ss, w, h);
                }
            }
            (2, 2) => hvfilt(src, dst, ds),
            (2, _) => {
                hvfilt(src, dst, ds);
                hfilt(&src[(2 + (fy == 3) as usize) * ss..], &mut tmp, 16);
                avg(dst, ds, &tmp, 16, w, h);
            }
            (_, 2) => {
                hvfilt(src, dst, ds);
                vfilt(&src[2 + (fx == 3) as usize..], &mut tmp, 16);
                avg(dst, ds, &tmp, 16, w, h);
            }
            _ => {
                hfilt(&src[(2 + (fy == 3) as usize) * ss..], dst, ds);
                vfilt(&src[2 + (fx == 3) as usize..], &mut tmp, 16);
                avg(dst, ds, &tmp, 16, w, h);
            }
        }
    }

    /// 8.4.2.2.2 for w in {4, 8} and a non-zero fraction; reads one row and one column past the block.
    #[allow(clippy::too_many_arguments)]
    #[target_feature(enable = "sse2")]
    pub fn chroma_mc(src: &[u8], ss: usize, fx: u32, fy: u32, w: usize, h: usize, dst: &mut [u8], ds: usize) {
        let (fx, fy) = (fx as i16, fy as i16);
        let ka = _mm_set1_epi16((8 - fx) * (8 - fy));
        let kb = _mm_set1_epi16(fx * (8 - fy));
        let kc = _mm_set1_epi16((8 - fx) * fy);
        let kd = _mm_set1_epi16(fx * fy);
        let r = _mm_set1_epi16(32);
        let mut top = (w8(src, 0), w8(src, 1));
        for y in 0..h {
            let o = (y + 1) * ss;
            let bot = (w8(src, o), w8(src, o + 1));
            let s = _mm_add_epi16(
                _mm_add_epi16(_mm_mullo_epi16(top.0, ka), _mm_mullo_epi16(top.1, kb)),
                _mm_add_epi16(_mm_mullo_epi16(bot.0, kc), _mm_mullo_epi16(bot.1, kd)),
            );
            let v = _mm_packus_epi16(_mm_srli_epi16(_mm_add_epi16(s, r), 6), _mm_setzero_si128());
            st(dst, y * ds, v, w);
            top = bot;
        }
    }

    /// The 1-D 4x4 inverse transform of 8.5.12.2 on four vectors (one per coefficient index).
    #[inline]
    #[target_feature(enable = "sse2")]
    fn idct4_1d(c0: __m128i, c1: __m128i, c2: __m128i, c3: __m128i) -> [__m128i; 4] {
        let e0 = _mm_add_epi16(c0, c2);
        let e1 = _mm_sub_epi16(c0, c2);
        let e2 = _mm_sub_epi16(_mm_srai_epi16(c1, 1), c3);
        let e3 = _mm_add_epi16(c1, _mm_srai_epi16(c3, 1));
        [_mm_add_epi16(e0, e3), _mm_add_epi16(e1, e2), _mm_sub_epi16(e1, e2), _mm_sub_epi16(e0, e3)]
    }

    #[target_feature(enable = "sse2")]
    pub fn idct4_add(d: &mut [i16; 16], out: &mut [u8], stride: usize) {
        let a = _mm_set_epi16(d[7], d[6], d[5], d[4], d[3], d[2], d[1], d[0]);
        let b = _mm_set_epi16(d[15], d[14], d[13], d[12], d[11], d[10], d[9], d[8]);
        // columns of the block as vectors (the row transform combines columns)
        let t0 = _mm_unpacklo_epi16(a, b);
        let t1 = _mm_unpackhi_epi16(a, b);
        let x = _mm_unpacklo_epi16(t0, t1);
        let y = _mm_unpackhi_epi16(t0, t1);
        let f = idct4_1d(x, _mm_unpackhi_epi64(x, x), y, _mm_unpackhi_epi64(y, y));
        // back to rows for the column transform
        let t0 = _mm_unpacklo_epi16(f[0], f[2]);
        let t1 = _mm_unpacklo_epi16(f[1], f[3]);
        let u0 = _mm_unpacklo_epi16(t0, t1);
        let u1 = _mm_unpackhi_epi16(t0, t1);
        let g = idct4_1d(u0, _mm_unpackhi_epi64(u0, u0), u1, _mm_unpackhi_epi64(u1, u1));
        let r = _mm_set1_epi16(32);
        let z = _mm_setzero_si128();
        for (i, row) in g.iter().enumerate() {
            let o = i * stride;
            let res = _mm_srai_epi16(_mm_add_epi16(*row, r), 6);
            let p = _mm_unpacklo_epi8(ld4(out, o), z);
            st4(out, o, _mm_packus_epi16(_mm_add_epi16(p, res), z));
        }
        *d = [0; 16];
    }

    /// The 1-D 8x8 inverse transform of 8.5.13.2 on eight vectors.
    #[inline]
    #[target_feature(enable = "sse2")]
    fn idct8_1d(s: [__m128i; 8]) -> [__m128i; 8] {
        let add = |a, b| _mm_add_epi16(a, b);
        let sub = |a, b| _mm_sub_epi16(a, b);
        let sr = |a, n: i32| _mm_sra_epi16(a, _mm_cvtsi32_si128(n));
        let e0 = add(s[0], s[4]);
        let e1 = sub(sub(sub(s[5], s[3]), s[7]), sr(s[7], 1));
        let e2 = sub(s[0], s[4]);
        let e3 = sub(sub(add(s[1], s[7]), s[3]), sr(s[3], 1));
        let e4 = sub(sr(s[2], 1), s[6]);
        let e5 = add(add(sub(s[7], s[1]), s[5]), sr(s[5], 1));
        let e6 = add(s[2], sr(s[6], 1));
        let e7 = add(add(add(s[3], s[5]), s[1]), sr(s[1], 1));
        let f0 = add(e0, e6);
        let f1 = add(e1, sr(e7, 2));
        let f2 = add(e2, e4);
        let f3 = add(e3, sr(e5, 2));
        let f4 = sub(e2, e4);
        let f5 = sub(sr(e3, 2), e5);
        let f6 = sub(e0, e6);
        let f7 = sub(e7, sr(e1, 2));
        [add(f0, f7), add(f2, f5), add(f4, f3), add(f6, f1), sub(f6, f1), sub(f4, f3), sub(f2, f5), sub(f0, f7)]
    }

    #[inline]
    #[target_feature(enable = "sse2")]
    fn transpose8(r: [__m128i; 8]) -> [__m128i; 8] {
        let a0 = _mm_unpacklo_epi16(r[0], r[1]);
        let a1 = _mm_unpackhi_epi16(r[0], r[1]);
        let a2 = _mm_unpacklo_epi16(r[2], r[3]);
        let a3 = _mm_unpackhi_epi16(r[2], r[3]);
        let a4 = _mm_unpacklo_epi16(r[4], r[5]);
        let a5 = _mm_unpackhi_epi16(r[4], r[5]);
        let a6 = _mm_unpacklo_epi16(r[6], r[7]);
        let a7 = _mm_unpackhi_epi16(r[6], r[7]);
        let b0 = _mm_unpacklo_epi32(a0, a2);
        let b1 = _mm_unpackhi_epi32(a0, a2);
        let b2 = _mm_unpacklo_epi32(a1, a3);
        let b3 = _mm_unpackhi_epi32(a1, a3);
        let b4 = _mm_unpacklo_epi32(a4, a6);
        let b5 = _mm_unpackhi_epi32(a4, a6);
        let b6 = _mm_unpacklo_epi32(a5, a7);
        let b7 = _mm_unpackhi_epi32(a5, a7);
        [
            _mm_unpacklo_epi64(b0, b4),
            _mm_unpackhi_epi64(b0, b4),
            _mm_unpacklo_epi64(b1, b5),
            _mm_unpackhi_epi64(b1, b5),
            _mm_unpacklo_epi64(b2, b6),
            _mm_unpackhi_epi64(b2, b6),
            _mm_unpacklo_epi64(b3, b7),
            _mm_unpackhi_epi64(b3, b7),
        ]
    }

    #[target_feature(enable = "sse2")]
    pub fn idct8_add(d: &mut [i16; 64], out: &mut [u8], stride: usize) {
        let mut r = [_mm_setzero_si128(); 8];
        for (i, v) in r.iter_mut().enumerate() {
            let s = &d[i * 8..i * 8 + 8];
            *v = _mm_set_epi16(s[7], s[6], s[5], s[4], s[3], s[2], s[1], s[0]);
        }
        let g = idct8_1d(transpose8(idct8_1d(transpose8(r))));
        let rnd = _mm_set1_epi16(32);
        let z = _mm_setzero_si128();
        for (i, row) in g.iter().enumerate() {
            let o = i * stride;
            let res = _mm_srai_epi16(_mm_add_epi16(*row, rnd), 6);
            let p = _mm_unpacklo_epi8(ld8(out, o), z);
            st8(out, o, _mm_packus_epi16(_mm_add_epi16(p, res), z));
        }
        *d = [0; 64];
    }

    #[target_feature(enable = "sse2")]
    pub fn dc_add(dc: i32, n: usize, out: &mut [u8], stride: usize) {
        let v = (dc + 32) >> 6;
        let up = _mm_set1_epi8(v.clamp(0, 255) as u8 as i8);
        let down = _mm_set1_epi8((-v).clamp(0, 255) as u8 as i8);
        for y in 0..n {
            let o = y * stride;
            if n == 8 {
                st8(out, o, _mm_subs_epu8(_mm_adds_epu8(ld8(out, o), up), down));
            } else {
                st4(out, o, _mm_subs_epu8(_mm_adds_epu8(ld4(out, o), up), down));
            }
        }
    }
    // ---- deblocking: eight lines at a time, the samples across the edge as [p3, p2, p1, p0, q0, q1, q2, q3]
    /// |a - b| on 16-bit lanes.
    #[target_feature(enable = "sse2")]
    #[inline]
    fn absd(a: __m128i, b: __m128i) -> __m128i {
        _mm_max_epi16(_mm_sub_epi16(a, b), _mm_sub_epi16(b, a))
    }

    /// a where the mask is set, b elsewhere.
    #[target_feature(enable = "sse2")]
    #[inline]
    fn sel(m: __m128i, a: __m128i, b: __m128i) -> __m128i {
        _mm_or_si128(_mm_and_si128(m, a), _mm_andnot_si128(m, b))
    }

    /// filterSamplesFlag of 8.7.2.2 (without the bS test).
    #[target_feature(enable = "sse2")]
    #[inline]
    fn filter_mask(p1: __m128i, p0: __m128i, q0: __m128i, q1: __m128i, alpha: i32, beta: i32) -> __m128i {
        let (al, be) = (_mm_set1_epi16(alpha as i16), _mm_set1_epi16(beta as i16));
        _mm_and_si128(_mm_cmpgt_epi16(al, absd(p0, q0)), _mm_and_si128(_mm_cmpgt_epi16(be, absd(p1, p0)), _mm_cmpgt_epi16(be, absd(q1, q0))))
    }

    /// 8.7.2.3 for luma (bS below 4): `tc0` per lane, `on` the lanes whose bS is not 0.
    #[target_feature(enable = "sse2")]
    #[inline]
    fn luma_weak(px: &mut [__m128i; 8], alpha: i32, beta: i32, tc0: __m128i, on: __m128i) {
        let (p2, p1, p0, q0, q1, q2) = (px[1], px[2], px[3], px[4], px[5], px[6]);
        let z = _mm_setzero_si128();
        let be = _mm_set1_epi16(beta as i16);
        let m = _mm_and_si128(filter_mask(p1, p0, q0, q1, alpha, beta), on);
        let ap = _mm_cmpgt_epi16(be, absd(p2, p0));
        let aq = _mm_cmpgt_epi16(be, absd(q2, q0));
        let tc = _mm_sub_epi16(_mm_sub_epi16(tc0, ap), aq);
        let d = _mm_srai_epi16(_mm_add_epi16(_mm_add_epi16(_mm_slli_epi16(_mm_sub_epi16(q0, p0), 2), _mm_sub_epi16(p1, q1)), _mm_set1_epi16(4)), 3);
        let d = _mm_and_si128(_mm_max_epi16(_mm_min_epi16(d, tc), _mm_sub_epi16(z, tc)), m);
        px[3] = _mm_add_epi16(p0, d);
        px[4] = _mm_sub_epi16(q0, d);
        let mid = _mm_avg_epu16(p0, q0);
        let ntc0 = _mm_sub_epi16(z, tc0);
        let dp = _mm_srai_epi16(_mm_sub_epi16(_mm_add_epi16(p2, mid), _mm_slli_epi16(p1, 1)), 1);
        let dp = _mm_and_si128(_mm_max_epi16(_mm_min_epi16(dp, tc0), ntc0), _mm_and_si128(m, ap));
        px[2] = _mm_add_epi16(p1, dp);
        let dq = _mm_srai_epi16(_mm_sub_epi16(_mm_add_epi16(q2, mid), _mm_slli_epi16(q1, 1)), 1);
        let dq = _mm_and_si128(_mm_max_epi16(_mm_min_epi16(dq, tc0), ntc0), _mm_and_si128(m, aq));
        px[5] = _mm_add_epi16(q1, dq);
    }

    /// 8.7.2.4 for luma (bS 4 on every lane).
    #[target_feature(enable = "sse2")]
    #[inline]
    fn luma_strong(px: &mut [__m128i; 8], alpha: i32, beta: i32) {
        let (p3, p2, p1, p0, q0, q1, q2, q3) = (px[0], px[1], px[2], px[3], px[4], px[5], px[6], px[7]);
        let be = _mm_set1_epi16(beta as i16);
        let m = filter_mask(p1, p0, q0, q1, alpha, beta);
        let small = _mm_and_si128(m, _mm_cmpgt_epi16(_mm_set1_epi16(((alpha >> 2) + 2) as i16), absd(p0, q0)));
        let sp = _mm_and_si128(small, _mm_cmpgt_epi16(be, absd(p2, p0)));
        let sq = _mm_and_si128(small, _mm_cmpgt_epi16(be, absd(q2, q0)));
        let (two, four) = (_mm_set1_epi16(2), _mm_set1_epi16(4));
        let add = |a, b| _mm_add_epi16(a, b);
        let x2 = |a| _mm_slli_epi16(a, 1);
        let pq = add(p0, q0);
        // p side
        let p0s = _mm_srli_epi16(add(add(add(p2, x2(add(p1, pq))), q1), four), 3);
        let p1s = _mm_srli_epi16(add(add(add(p2, p1), pq), two), 2);
        let p2s = _mm_srli_epi16(add(add(add(x2(p3), add(x2(p2), p2)), add(p1, pq)), four), 3);
        let p0w = _mm_srli_epi16(add(add(add(x2(p1), p0), q1), two), 2);
        px[3] = sel(sp, p0s, sel(m, p0w, p0));
        px[2] = sel(sp, p1s, p1);
        px[1] = sel(sp, p2s, p2);
        // q side
        let q0s = _mm_srli_epi16(add(add(add(q2, x2(add(q1, pq))), p1), four), 3);
        let q1s = _mm_srli_epi16(add(add(add(q2, q1), pq), two), 2);
        let q2s = _mm_srli_epi16(add(add(add(x2(q3), add(x2(q2), q2)), add(q1, pq)), four), 3);
        let q0w = _mm_srli_epi16(add(add(add(x2(q1), q0), p1), two), 2);
        px[4] = sel(sq, q0s, sel(m, q0w, q0));
        px[5] = sel(sq, q1s, q1);
        px[6] = sel(sq, q2s, q2);
    }

    /// Eight rows of eight bytes turned into eight columns (and back: the operation is its own inverse).
    #[target_feature(enable = "sse2")]
    #[inline]
    fn transpose_bytes(r: [__m128i; 8]) -> [__m128i; 8] {
        let t0 = _mm_unpacklo_epi8(r[0], r[1]);
        let t1 = _mm_unpacklo_epi8(r[2], r[3]);
        let t2 = _mm_unpacklo_epi8(r[4], r[5]);
        let t3 = _mm_unpacklo_epi8(r[6], r[7]);
        let u0 = _mm_unpacklo_epi16(t0, t1);
        let u1 = _mm_unpackhi_epi16(t0, t1);
        let u2 = _mm_unpacklo_epi16(t2, t3);
        let u3 = _mm_unpackhi_epi16(t2, t3);
        let v0 = _mm_unpacklo_epi32(u0, u2);
        let v1 = _mm_unpackhi_epi32(u0, u2);
        let v2 = _mm_unpacklo_epi32(u1, u3);
        let v3 = _mm_unpackhi_epi32(u1, u3);
        [v0, _mm_unpackhi_epi64(v0, v0), v1, _mm_unpackhi_epi64(v1, v1), v2, _mm_unpackhi_epi64(v2, v2), v3, _mm_unpackhi_epi64(v3, v3)]
    }

    /// The samples of eight lines across an edge as bytes: `o` indexes q0 of the first line.
    #[target_feature(enable = "sse2")]
    #[inline]
    fn load_edge(pix: &[u8], o: usize, step: usize, line: usize) -> [__m128i; 8] {
        let mut r = [_mm_setzero_si128(); 8];
        if step == 1 {
            for (i, v) in r.iter_mut().enumerate() {
                *v = ld8(pix, o + i * line - 4);
            }
            transpose_bytes(r)
        } else {
            for (i, v) in r.iter_mut().enumerate() {
                *v = ld8(pix, o + i * step - 4 * step);
            }
            r
        }
    }

    #[target_feature(enable = "sse2")]
    #[inline]
    fn store_edge(pix: &mut [u8], o: usize, step: usize, line: usize, px: [__m128i; 8]) {
        if step == 1 {
            let rows = transpose_bytes(px);
            for (i, v) in rows.iter().enumerate() {
                st8(pix, o + i * line - 4, *v);
            }
        } else {
            for (i, v) in px.iter().enumerate().take(7).skip(1) {
                st8(pix, o + i * step - 4 * step, *v);
            }
        }
    }

    /// Per-lane values for two groups of four lines.
    #[target_feature(enable = "sse2")]
    #[inline]
    fn lanes2(a: i32, b: i32) -> __m128i {
        let (a, b) = (a as i16, b as i16);
        _mm_set_epi16(b, b, b, b, a, a, a, a)
    }

    #[allow(clippy::too_many_arguments)]
    #[target_feature(enable = "sse2")]
    pub fn deblock_luma(pix: &mut [u8], o: usize, step: usize, line: usize, bs: [u8; 4], alpha: i32, beta: i32, tc0: [i32; 4]) {
        let z = _mm_setzero_si128();
        for half in 0..2 {
            let (b0, b1) = (bs[half * 2], bs[half * 2 + 1]);
            if b0 | b1 == 0 {
                continue;
            }
            let base = o + half * 8 * line;
            if (b0 == 4) != (b1 == 4) {
                // a mix of the strong and the normal filter on one edge: line by line
                for i in 0..8 {
                    let k = half * 2 + (i >> 2);
                    if bs[k] != 0 {
                        super::super::recon::deblock_luma_line(pix, base + i * line, step, bs[k], alpha, beta, tc0[k]);
                    }
                }
                continue;
            }
            let mut px = load_edge(pix, base, step, line).map(|v| _mm_unpacklo_epi8(v, z));
            if b0 == 4 {
                luma_strong(&mut px, alpha, beta);
            } else {
                let on = lanes2(-((b0 != 0) as i32), -((b1 != 0) as i32));
                luma_weak(&mut px, alpha, beta, lanes2(tc0[half * 2], tc0[half * 2 + 1]), on);
            }
            store_edge(pix, base, step, line, px.map(|v| _mm_packus_epi16(v, v)));
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[target_feature(enable = "sse2")]
    pub fn deblock_chroma(pix: &mut [u8], o: usize, step: usize, line: usize, bs: [u8; 4], alpha: i32, beta: i32, tc0: [i32; 4]) {
        let strong = bs.iter().filter(|&&b| b == 4).count();
        if strong != 0 && strong != 4 {
            for i in 0..8 {
                if bs[i >> 1] != 0 {
                    super::super::recon::deblock_chroma_line(pix, o + i * line, step, bs[i >> 1], alpha, beta, tc0[i >> 1]);
                }
            }
            return;
        }
        let z = _mm_setzero_si128();
        let raw = load_edge(pix, o, step, line);
        let (p1, p0, q0, q1) = (_mm_unpacklo_epi8(raw[2], z), _mm_unpacklo_epi8(raw[3], z), _mm_unpacklo_epi8(raw[4], z), _mm_unpacklo_epi8(raw[5], z));
        let lanes = |v: [i32; 4]| _mm_set_epi16(v[3] as i16, v[3] as i16, v[2] as i16, v[2] as i16, v[1] as i16, v[1] as i16, v[0] as i16, v[0] as i16);
        let on = lanes([-((bs[0] != 0) as i32), -((bs[1] != 0) as i32), -((bs[2] != 0) as i32), -((bs[3] != 0) as i32)]);
        let m = _mm_and_si128(filter_mask(p1, p0, q0, q1, alpha, beta), on);
        let (np0, nq0) = if strong == 4 {
            let two = _mm_set1_epi16(2);
            let a = _mm_srli_epi16(_mm_add_epi16(_mm_add_epi16(_mm_slli_epi16(p1, 1), p0), _mm_add_epi16(q1, two)), 2);
            let b = _mm_srli_epi16(_mm_add_epi16(_mm_add_epi16(_mm_slli_epi16(q1, 1), q0), _mm_add_epi16(p1, two)), 2);
            (sel(m, a, p0), sel(m, b, q0))
        } else {
            let tc = lanes([tc0[0] + 1, tc0[1] + 1, tc0[2] + 1, tc0[3] + 1]);
            let d = _mm_srai_epi16(_mm_add_epi16(_mm_add_epi16(_mm_slli_epi16(_mm_sub_epi16(q0, p0), 2), _mm_sub_epi16(p1, q1)), _mm_set1_epi16(4)), 3);
            let d = _mm_and_si128(_mm_max_epi16(_mm_min_epi16(d, tc), _mm_sub_epi16(z, tc)), m);
            (_mm_add_epi16(p0, d), _mm_sub_epi16(q0, d))
        };
        let mut out = raw;
        out[3] = _mm_packus_epi16(np0, np0);
        out[4] = _mm_packus_epi16(nq0, nq0);
        if step == 1 {
            store_edge(pix, o, step, line, out);
        } else {
            st8(pix, o - step, out[3]);
            st8(pix, o, out[4]);
        }
    }
    /// Explicit weighting of one prediction in place (8-270, 8-271), for widths 4, 8 and 16.
    #[target_feature(enable = "sse2")]
    pub fn weight1(dst: &mut [u8], ds: usize, w: usize, h: usize, wt: i32, o: i32, log_wd: u32) {
        let kw = _mm_set1_epi16(wt as i16);
        let ko = _mm_set1_epi16(o as i16);
        let round = _mm_set1_epi16(if log_wd >= 1 { 1 << (log_wd - 1) } else { 0 });
        let sh = _mm_cvtsi32_si128(log_wd as i32);
        let z = _mm_setzero_si128();
        for y in 0..h {
            for x in (0..w).step_by(8) {
                let i = y * ds + x;
                let p = if w >= 8 { w8(dst, i) } else { _mm_unpacklo_epi8(ld4(dst, i), z) };
                let v = _mm_adds_epi16(_mm_sra_epi16(_mm_add_epi16(_mm_mullo_epi16(p, kw), round), sh), ko);
                st(dst, i, _mm_packus_epi16(v, z), w);
            }
        }
    }

    /// Weighted bi-prediction (8-272): `dst` holds the first prediction, `b` the second; widths 4, 8, 16.
    #[allow(clippy::too_many_arguments)]
    #[target_feature(enable = "sse2")]
    pub fn weight2(dst: &mut [u8], ds: usize, b: &[u8], bs: usize, w: usize, h: usize, w0: i32, w1: i32, o: i32, log_wd: u32) {
        let kw = _mm_set1_epi32(((w1 & 0xffff) << 16) | (w0 & 0xffff));
        let ko = _mm_set1_epi32(o);
        let round = _mm_set1_epi32(1 << log_wd);
        let sh = _mm_cvtsi32_si128(log_wd as i32 + 1);
        let z = _mm_setzero_si128();
        for y in 0..h {
            for x in (0..w).step_by(8) {
                let (i, j) = (y * ds + x, y * bs + x);
                let (p, q) = if w >= 8 { (w8(dst, i), w8(b, j)) } else { (_mm_unpacklo_epi8(ld4(dst, i), z), _mm_unpacklo_epi8(ld4(b, j), z)) };
                let lo = _mm_madd_epi16(_mm_unpacklo_epi16(p, q), kw);
                let hi = _mm_madd_epi16(_mm_unpackhi_epi16(p, q), kw);
                let lo = _mm_add_epi32(_mm_sra_epi32(_mm_add_epi32(lo, round), sh), ko);
                let hi = _mm_add_epi32(_mm_sra_epi32(_mm_add_epi32(hi, round), sh), ko);
                st(dst, i, _mm_packus_epi16(_mm_packs_epi32(lo, hi), z), w);
            }
        }
    }
}

/// 16 samples at a time for the luma interpolation of 16-wide blocks.
#[cfg(target_arch = "x86_64")]
mod avx2 {
    use std::arch::x86_64::*;

    /// Sixteen samples widened to 16 bits.
    #[target_feature(enable = "avx2")]
    #[inline]
    fn w16(s: &[u8], o: usize) -> __m256i {
        let b = &s[o..o + 16];
        // SAFETY: `b` is 16 readable bytes and the load is unaligned.
        _mm256_cvtepu8_epi16(unsafe { _mm_loadu_si128(b.as_ptr() as *const __m128i) })
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    fn st16(d: &mut [u8], o: usize, v: __m128i) {
        let b = &mut d[o..o + 16];
        // SAFETY: `b` is 16 writable bytes and the store is unaligned.
        unsafe { _mm_storeu_si128(b.as_mut_ptr() as *mut __m128i, v) }
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    fn tap6(a: __m256i, b: __m256i, c: __m256i, d: __m256i, e: __m256i, f: __m256i) -> __m256i {
        let af = _mm256_add_epi16(a, f);
        let be = _mm256_add_epi16(b, e);
        let cd = _mm256_add_epi16(c, d);
        let t = _mm256_sub_epi16(_mm256_slli_epi16(cd, 2), be);
        _mm256_add_epi16(af, _mm256_add_epi16(_mm256_slli_epi16(t, 2), t))
    }

    /// The unrounded horizontal half samples of sixteen positions from a row window of 21 samples.
    #[target_feature(enable = "avx2")]
    #[inline]
    fn h16(s: &[u8], o: usize) -> __m256i {
        let r = &s[o..o + 21];
        tap6(w16(r, 0), w16(r, 1), w16(r, 2), w16(r, 3), w16(r, 4), w16(r, 5))
    }

    /// Sixteen 16-bit lanes to bytes with unsigned saturation.
    #[target_feature(enable = "avx2")]
    #[inline]
    fn pack16(v: __m256i) -> __m128i {
        _mm256_castsi256_si128(_mm256_permute4x64_epi64(_mm256_packus_epi16(v, v), 0b1000))
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    fn round5(v: __m256i) -> __m128i {
        pack16(_mm256_srai_epi16(_mm256_add_epi16(v, _mm256_set1_epi16(16)), 5))
    }

    #[target_feature(enable = "avx2")]
    #[inline]
    fn vtap32(a: __m256i, b: __m256i, c: __m256i, d: __m256i, e: __m256i, f: __m256i) -> __m128i {
        let af = _mm256_add_epi16(a, f);
        let be = _mm256_add_epi16(b, e);
        let cd = _mm256_add_epi16(c, d);
        let k1 = _mm256_set1_epi32((-5i32 << 16) | 1);
        let k2 = _mm256_set1_epi32(20);
        let z = _mm256_setzero_si256();
        let r = _mm256_set1_epi32(512);
        let lo = _mm256_add_epi32(_mm256_madd_epi16(_mm256_unpacklo_epi16(af, be), k1), _mm256_madd_epi16(_mm256_unpacklo_epi16(cd, z), k2));
        let hi = _mm256_add_epi32(_mm256_madd_epi16(_mm256_unpackhi_epi16(af, be), k1), _mm256_madd_epi16(_mm256_unpackhi_epi16(cd, z), k2));
        let lo = _mm256_srai_epi32(_mm256_add_epi32(lo, r), 10);
        let hi = _mm256_srai_epi32(_mm256_add_epi32(hi, r), 10);
        pack16(_mm256_packs_epi32(lo, hi))
    }

    #[target_feature(enable = "avx2")]
    pub fn hfilt16(src: &[u8], ss: usize, h: usize, dst: &mut [u8], ds: usize) {
        for y in 0..h {
            st16(dst, y * ds, round5(h16(src, y * ss)));
        }
    }

    #[target_feature(enable = "avx2")]
    pub fn vfilt16(src: &[u8], ss: usize, h: usize, dst: &mut [u8], ds: usize) {
        let mut r = [w16(src, 0), w16(src, ss), w16(src, 2 * ss), w16(src, 3 * ss), w16(src, 4 * ss), _mm256_setzero_si256()];
        for y in 0..h {
            r[5] = w16(src, (y + 5) * ss);
            st16(dst, y * ds, round5(tap6(r[0], r[1], r[2], r[3], r[4], r[5])));
            r.copy_within(1..6, 0);
        }
    }

    #[target_feature(enable = "avx2")]
    pub fn hvfilt16(src: &[u8], ss: usize, h: usize, dst: &mut [u8], ds: usize) {
        let mut r = [h16(src, 0), h16(src, ss), h16(src, 2 * ss), h16(src, 3 * ss), h16(src, 4 * ss), _mm256_setzero_si256()];
        for y in 0..h {
            r[5] = h16(src, (y + 5) * ss);
            st16(dst, y * ds, vtap32(r[0], r[1], r[2], r[3], r[4], r[5]));
            r.copy_within(1..6, 0);
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[inline]
pub fn luma_mc(src: &[u8], ss: usize, fx: u32, fy: u32, w: usize, h: usize, dst: &mut [u8], ds: usize) {
    #[cfg(target_arch = "x86_64")]
    let level = current();
    #[cfg(target_arch = "x86_64")]
    if level >= 2 {
        // SAFETY: SSE2 is part of the x86-64 baseline; the AVX2 kernels run only at level 3 (detected).
        return unsafe { x86::luma_mc(level >= 3, src, ss, fx, fy, w, h, dst, ds) };
    }
    recon::luma_mc(src, ss, fx, fy, w, h, dst, ds)
}

#[allow(clippy::too_many_arguments)]
#[inline]
pub fn chroma_mc(src: &[u8], ss: usize, fx: u32, fy: u32, w: usize, h: usize, dst: &mut [u8], ds: usize) {
    #[cfg(target_arch = "x86_64")]
    if w >= 4 && current() >= 2 {
        // SAFETY: SSE2 is part of the x86-64 baseline.
        return unsafe {
            if (fx | fy) != 0 {
                x86::chroma_mc(src, ss, fx, fy, w, h, dst, ds)
            } else {
                x86::copy(src, ss, w, h, dst, ds)
            }
        };
    }
    recon::chroma_mc(src, ss, fx, fy, w, h, dst, ds)
}

#[inline]
pub fn avg(dst: &mut [u8], ds: usize, b: &[u8], bs: usize, w: usize, h: usize) {
    #[cfg(target_arch = "x86_64")]
    if current() >= 2 {
        // SAFETY: SSE2 is part of the x86-64 baseline.
        return unsafe { x86::avg(dst, ds, b, bs, w, h) };
    }
    recon::avg(dst, ds, b, bs, w, h)
}

/// Interleaves two rows of samples (Cb and Cr into NV12's chroma row); `dst` holds twice their length.
#[inline]
pub fn interleave(dst: &mut [u8], a: &[u8], b: &[u8]) {
    #[cfg(target_arch = "x86_64")]
    if current() >= 2 {
        // SAFETY: SSE2 is part of the x86-64 baseline.
        return unsafe { x86::interleave(dst, a, b) };
    }
    for i in 0..a.len().min(b.len()).min(dst.len() / 2) {
        dst[2 * i] = a[i];
        dst[2 * i + 1] = b[i];
    }
}

/// 10-bit samples (16-bit little-endian words, as FFmpeg's yuv420p10le has them) to P010's (shifted up 6 bits):
/// a luma row when `b` is empty, else the rows of Cb (`a`) and Cr (`b`) interleaved; `dst` holds as many octets
/// as `a` (luma) or `a` and `b` together.
#[inline]
pub fn shift6(dst: &mut [u8], a: &[u8], b: &[u8]) {
    #[cfg(target_arch = "x86_64")]
    if current() >= 2 {
        // SAFETY: SSE2 is part of the x86-64 baseline.
        return unsafe { x86::shift6(dst, a, b) };
    }
    shift6_scalar(dst, a, b)
}

fn shift6_scalar(dst: &mut [u8], a: &[u8], b: &[u8]) {
    let word = |s: &[u8], i: usize| (u16::from_le_bytes([s[2 * i], s[2 * i + 1]]) << 6).to_le_bytes();
    if b.is_empty() {
        for i in 0..a.len().min(dst.len()) / 2 {
            dst[2 * i..2 * i + 2].copy_from_slice(&word(a, i));
        }
        return;
    }
    for i in 0..a.len().min(b.len()).min(dst.len() / 2) / 2 {
        dst[4 * i..4 * i + 2].copy_from_slice(&word(a, i));
        dst[4 * i + 2..4 * i + 4].copy_from_slice(&word(b, i));
    }
}

/// Default bi-prediction from two whole-sample references in one pass.
#[inline]
pub fn avg2(dst: &mut [u8], ds: usize, a: &[u8], b: &[u8], ss: usize, w: usize, h: usize) {
    #[cfg(target_arch = "x86_64")]
    if current() >= 2 {
        // SAFETY: SSE2 is part of the x86-64 baseline.
        return unsafe { x86::avg2(dst, ds, a, b, ss, w, h) };
    }
    for y in 0..h {
        for x in 0..w {
            dst[y * ds + x] = ((a[y * ss + x] as u32 + b[y * ss + x] as u32 + 1) >> 1) as u8;
        }
    }
}

#[inline]
pub fn weight1(dst: &mut [u8], ds: usize, w: usize, h: usize, wt: i32, o: i32, log_wd: u32) {
    #[cfg(target_arch = "x86_64")]
    if w >= 4 && current() >= 2 {
        // SAFETY: SSE2 is part of the x86-64 baseline.
        return unsafe { x86::weight1(dst, ds, w, h, wt, o, log_wd) };
    }
    recon::weight1(dst, ds, w, h, wt, o, log_wd)
}

#[allow(clippy::too_many_arguments)]
#[inline]
pub fn weight2(dst: &mut [u8], ds: usize, b: &[u8], bs: usize, w: usize, h: usize, w0: i32, w1: i32, o: i32, log_wd: u32) {
    #[cfg(target_arch = "x86_64")]
    if w >= 4 && current() >= 2 {
        // SAFETY: SSE2 is part of the x86-64 baseline.
        return unsafe { x86::weight2(dst, ds, b, bs, w, h, w0, w1, o, log_wd) };
    }
    recon::weight2(dst, ds, b, bs, w, h, w0, w1, o, log_wd)
}

#[inline]
pub fn idct4_add(d: &mut [i16; 16], out: &mut [u8], stride: usize) {
    #[cfg(target_arch = "x86_64")]
    if current() >= 2 {
        // SAFETY: SSE2 is part of the x86-64 baseline.
        return unsafe { x86::idct4_add(d, out, stride) };
    }
    recon::idct4_add(d, out, stride)
}

#[inline]
pub fn idct8_add(d: &mut [i16; 64], out: &mut [u8], stride: usize) {
    #[cfg(target_arch = "x86_64")]
    if current() >= 2 {
        // SAFETY: SSE2 is part of the x86-64 baseline.
        return unsafe { x86::idct8_add(d, out, stride) };
    }
    recon::idct8_add(d, out, stride)
}

#[inline]
pub fn dc_add(dc: i32, n: usize, out: &mut [u8], stride: usize) {
    #[cfg(target_arch = "x86_64")]
    if current() >= 2 {
        // SAFETY: SSE2 is part of the x86-64 baseline.
        return unsafe { x86::dc_add(dc, n, out, stride) };
    }
    recon::dc_add(dc, n, out, stride)
}

/// Filters a 16-sample luma edge: `o` indexes q0 of the first line, `step` separates the samples across
/// the edge and `line` the 16 lines along it; `bs` and `tc0` are per group of four lines.
#[allow(clippy::too_many_arguments)]
#[inline]
pub fn deblock_luma(pix: &mut [u8], o: usize, step: usize, line: usize, bs: [u8; 4], alpha: i32, beta: i32, tc0: [i32; 4]) {
    #[cfg(target_arch = "x86_64")]
    if current() >= 2 {
        // SAFETY: SSE2 is part of the x86-64 baseline.
        return unsafe { x86::deblock_luma(pix, o, step, line, bs, alpha, beta, tc0) };
    }
    deblock_luma_scalar(pix, o, step, line, bs, alpha, beta, tc0)
}

#[allow(clippy::too_many_arguments)]
fn deblock_luma_scalar(pix: &mut [u8], o: usize, step: usize, line: usize, bs: [u8; 4], alpha: i32, beta: i32, tc0: [i32; 4]) {
    for i in 0..16 {
        let b = bs[i >> 2];
        if b != 0 {
            recon::deblock_luma_line(pix, o + i * line, step, b, alpha, beta, tc0[i >> 2]);
        }
    }
}

/// The same for an 8-sample chroma edge (`bs` and `tc0` per pair of lines).
#[allow(clippy::too_many_arguments)]
#[inline]
pub fn deblock_chroma(pix: &mut [u8], o: usize, step: usize, line: usize, bs: [u8; 4], alpha: i32, beta: i32, tc0: [i32; 4]) {
    #[cfg(target_arch = "x86_64")]
    if current() >= 2 {
        // SAFETY: SSE2 is part of the x86-64 baseline.
        return unsafe { x86::deblock_chroma(pix, o, step, line, bs, alpha, beta, tc0) };
    }
    deblock_chroma_scalar(pix, o, step, line, bs, alpha, beta, tc0)
}

#[allow(clippy::too_many_arguments)]
fn deblock_chroma_scalar(pix: &mut [u8], o: usize, step: usize, line: usize, bs: [u8; 4], alpha: i32, beta: i32, tc0: [i32; 4]) {
    for i in 0..8 {
        let b = bs[i >> 1];
        if b != 0 {
            recon::deblock_chroma_line(pix, o + i * line, step, b, alpha, beta, tc0[i >> 1]);
        }
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::*;

    struct Rng(u32);
    impl Rng {
        fn next(&mut self) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 17;
            self.0 ^= self.0 << 5;
            self.0
        }
    }

    #[test]
    fn luma_and_chroma_prediction_match_the_scalar_versions() {
        let mut rng = Rng(0x1234_5679);
        let ss = 40;
        let mut cases = 0;
        for round in 0..6 {
            // noise, and noise with flat runs so the clipping paths run
            let src: Vec<u8> = (0..ss * 30 + 64).map(|i| if round % 2 == 1 && (i / 7) % 3 == 0 { 255 * ((i / 21) % 2) as u8 } else { rng.next() as u8 }).collect();
            for (w, h) in [(16, 16), (16, 8), (8, 16), (8, 8), (8, 4), (4, 8), (4, 4)] {
                for fy in 0..4 {
                    for fx in 0..4 {
                        let mut a = vec![7u8; 16 * 16 + 16];
                        let mut b = a.clone();
                        recon::luma_mc(&src, ss, fx, fy, w, h, &mut a, 16);
                        // SAFETY: SSE2 is part of the x86-64 baseline.
                        unsafe { x86::luma_mc(false, &src, ss, fx, fy, w, h, &mut b, 16) };
                        assert_eq!(a, b, "luma {w}x{h} at ({fx}, {fy})");
                        if detect() >= 3 {
                            let mut c = vec![7u8; 16 * 16 + 16];
                            // SAFETY: AVX2 was detected.
                            unsafe { x86::luma_mc(true, &src, ss, fx, fy, w, h, &mut c, 16) };
                            assert_eq!(a, c, "luma {w}x{h} at ({fx}, {fy}) with AVX2");
                        }
                        cases += 1;
                    }
                }
            }
            for (w, h) in [(8, 8), (8, 4), (4, 8), (4, 4), (4, 2)] {
                for fy in 0..8 {
                    for fx in 0..8 {
                        if fx | fy == 0 {
                            continue;
                        }
                        let mut a = vec![7u8; 8 * 8 + 8];
                        let mut b = a.clone();
                        recon::chroma_mc(&src, ss, fx, fy, w, h, &mut a, 8);
                        // SAFETY: SSE2 is part of the x86-64 baseline.
                        unsafe { x86::chroma_mc(&src, ss, fx, fy, w, h, &mut b, 8) };
                        assert_eq!(a, b, "chroma {w}x{h} at ({fx}, {fy})");
                        cases += 1;
                    }
                }
            }
        }
        assert!(cases > 2000);
    }

    #[test]
    fn transforms_match_the_scalar_versions() {
        let mut rng = Rng(0x0bad_5eed);
        for round in 0..3000 {
            // coefficients as scaling leaves them: mostly small, a few large, within what a stream may hold
            let amp = [8, 64, 600, 2000][round % 4];
            let mut c4 = [0i16; 16];
            for v in c4.iter_mut() {
                if rng.next().is_multiple_of(3) {
                    *v = (rng.next() % (2 * amp + 1)) as i16 - amp as i16;
                }
            }
            let px: Vec<u8> = (0..8 * 12).map(|_| rng.next() as u8).collect();
            let (mut a, mut b) = (px.clone(), px.clone());
            let (mut ca, mut cb) = (c4, c4);
            recon::idct4_add(&mut ca, &mut a, 12);
            // SAFETY: SSE2 is part of the x86-64 baseline.
            unsafe { x86::idct4_add(&mut cb, &mut b, 12) };
            assert_eq!(a, b, "4x4 round {round}");
            assert_eq!(cb, [0; 16]);
            let mut c8 = [0i16; 64];
            for v in c8.iter_mut() {
                if rng.next().is_multiple_of(4) {
                    *v = (rng.next() % (2 * amp + 1)) as i16 - amp as i16;
                }
            }
            let (mut a, mut b) = (px.clone(), px.clone());
            let (mut ca, mut cb) = (c8, c8);
            recon::idct8_add(&mut ca, &mut a, 12);
            // SAFETY: SSE2 is part of the x86-64 baseline.
            unsafe { x86::idct8_add(&mut cb, &mut b, 12) };
            assert_eq!(a, b, "8x8 round {round}");
            let dc = (rng.next() % 40001) as i32 - 20000;
            for n in [4, 8] {
                let (mut a, mut b) = (px.clone(), px.clone());
                recon::dc_add(dc, n, &mut a, 12);
                // SAFETY: SSE2 is part of the x86-64 baseline.
                unsafe { x86::dc_add(dc, n, &mut b, 12) };
                assert_eq!(a, b, "dc {dc} on {n}x{n}");
            }
        }
    }

    #[test]
    fn interleaving_matches_the_scalar_version() {
        let mut rng = Rng(99);
        for n in [0, 1, 7, 8, 16, 17, 31, 64, 960] {
            let a: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
            let b: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
            let want: Vec<u8> = a.iter().zip(&b).flat_map(|(x, y)| [*x, *y]).collect();
            let mut got = vec![0u8; 2 * n];
            // SAFETY: SSE2 is part of the x86-64 baseline.
            unsafe { x86::interleave(&mut got, &a, &b) };
            assert_eq!(got, want, "length {n}");
        }
    }

    #[test]
    fn ten_bit_shifting_matches_the_scalar_version() {
        let mut rng = Rng(98);
        for n in [0, 1, 7, 8, 9, 16, 17, 31, 64, 960] {
            // 10-bit samples, as FFmpeg's yuv420p10le has them
            let words = |rng: &mut Rng| -> Vec<u8> { (0..n).flat_map(|_| ((rng.next() as u16) & 1023).to_le_bytes()).collect() };
            let (a, b) = (words(&mut rng), words(&mut rng));
            let p010 = |s: &[u8], i: usize| u16::from_le_bytes([s[2 * i], s[2 * i + 1]]) << 6;
            let want_luma: Vec<u8> = (0..n).flat_map(|i| p010(&a, i).to_le_bytes()).collect();
            let want_chroma: Vec<u8> = (0..n).flat_map(|i| [p010(&a, i).to_le_bytes(), p010(&b, i).to_le_bytes()].concat()).collect();
            let (mut l, mut c) = (vec![0u8; 2 * n], vec![0u8; 4 * n]);
            // SAFETY: SSE2 is part of the x86-64 baseline.
            unsafe { x86::shift6(&mut l, &a, &[]) };
            // SAFETY: as above
            unsafe { x86::shift6(&mut c, &a, &b) };
            assert_eq!((&l, &c), (&want_luma, &want_chroma), "length {n}");
            let (mut l, mut c) = (vec![0u8; 2 * n], vec![0u8; 4 * n]);
            shift6_scalar(&mut l, &a, &[]);
            shift6_scalar(&mut c, &a, &b);
            assert_eq!((&l, &c), (&want_luma, &want_chroma), "scalar, length {n}");
        }
    }

    #[test]
    fn averaging_matches_the_scalar_version() {
        let mut rng = Rng(77);
        for w in [16, 8, 4, 2] {
            let a0: Vec<u8> = (0..20 * 16).map(|_| rng.next() as u8).collect();
            let b0: Vec<u8> = (0..16 * 16).map(|_| rng.next() as u8).collect();
            let (mut a, mut b) = (a0.clone(), a0.clone());
            recon::avg(&mut a, 20, &b0, 16, w, 16);
            // SAFETY: SSE2 is part of the x86-64 baseline.
            unsafe { x86::avg(&mut b, 20, &b0, 16, w, 16) };
            assert_eq!(a, b, "width {w}");
            assert_ne!(a, a0);
        }
    }
    #[test]
    fn deblocking_matches_the_scalar_version() {
        let mut rng = Rng(0x00c0_ffee);
        let stride = 24;
        let mut filtered = 0;
        for round in 0..4000 {
            // smooth-ish samples so the filters switch on, with steps at the edge
            let base = (rng.next() % 200) as i32 + 20;
            let spread = [2, 6, 20, 60][round % 4];
            let px: Vec<u8> = (0..stride * 24).map(|_| (base + (rng.next() % (2 * spread + 1)) as i32 - spread as i32).clamp(0, 255) as u8).collect();
            let alpha = (rng.next() % 256) as i32;
            let beta = (rng.next() % 19) as i32;
            let kind = rng.next() % 4;
            let bs: [u8; 4] = match kind {
                0 => [4; 4],
                1 => [(rng.next() % 4) as u8, (rng.next() % 4) as u8, (rng.next() % 4) as u8, (rng.next() % 4) as u8],
                2 => [(rng.next() % 5) as u8, (rng.next() % 5) as u8, (rng.next() % 5) as u8, (rng.next() % 5) as u8],
                _ => [3, 3, 3, 3],
            };
            let tc0 = bs.map(|b| if (1..4).contains(&b) { (rng.next() % 26) as i32 } else { 0 });
            for (step, line) in [(1, stride), (stride, 1)] {
                let o = 4 * stride + 4;
                let (mut a, mut b) = (px.clone(), px.clone());
                deblock_luma_scalar(&mut a, o, step, line, bs, alpha, beta, tc0);
                // SAFETY: SSE2 is part of the x86-64 baseline.
                unsafe { x86::deblock_luma(&mut b, o, step, line, bs, alpha, beta, tc0) };
                assert_eq!(a, b, "luma round {round} step {step} bs {bs:?} alpha {alpha} beta {beta} tc0 {tc0:?}");
                filtered += (a != px) as u32;
                let (mut a, mut b) = (px.clone(), px.clone());
                deblock_chroma_scalar(&mut a, o, step, line, bs, alpha, beta, tc0);
                // SAFETY: SSE2 is part of the x86-64 baseline.
                unsafe { x86::deblock_chroma(&mut b, o, step, line, bs, alpha, beta, tc0) };
                assert_eq!(a, b, "chroma round {round} step {step} bs {bs:?} alpha {alpha} beta {beta} tc0 {tc0:?}");
            }
        }
        assert!(filtered > 1000, "only {filtered} cases filtered anything");
    }
    #[test]
    fn weighting_matches_the_scalar_version() {
        let mut rng = Rng(4242);
        for round in 0..3000usize {
            let a0: Vec<u8> = (0..20 * 16 + 8).map(|_| if round.is_multiple_of(5) { 255 } else { rng.next() as u8 }).collect();
            let b0: Vec<u8> = (0..16 * 16 + 8).map(|_| if round.is_multiple_of(7) { 255 } else { rng.next() as u8 }).collect();
            let w = [16, 8, 4][round % 3];
            let h = [16, 8, 4, 2][round % 4];
            let log_wd = rng.next() % 8;
            let (w0, w1) = ((rng.next() % 256) as i32 - 128, (rng.next() % 256) as i32 - 128);
            let o = (rng.next() % 256) as i32 - 128;
            let (mut a, mut b) = (a0.clone(), a0.clone());
            recon::weight1(&mut a, 20, w, h, w0, o, log_wd);
            // SAFETY: SSE2 is part of the x86-64 baseline.
            unsafe { x86::weight1(&mut b, 20, w, h, w0, o, log_wd) };
            assert_eq!(a, b, "one list: {w}x{h} weight {w0} offset {o} logWD {log_wd}");
            let (mut a, mut b) = (a0.clone(), a0.clone());
            recon::weight2(&mut a, 20, &b0, 16, w, h, w0, w1, o, log_wd);
            // SAFETY: SSE2 is part of the x86-64 baseline.
            unsafe { x86::weight2(&mut b, 20, &b0, 16, w, h, w0, w1, o, log_wd) };
            assert_eq!(a, b, "two lists: {w}x{h} weights {w0} {w1} offset {o} logWD {log_wd}");
            // the implicit weights: they sum to 64 with logWD 5
            let iw = (rng.next() % 193) as i32 - 64;
            let (mut a, mut b) = (a0.clone(), a0.clone());
            recon::weight2(&mut a, 20, &b0, 16, w, h, 64 - iw, iw, 0, 5);
            // SAFETY: SSE2 is part of the x86-64 baseline.
            unsafe { x86::weight2(&mut b, 20, &b0, 16, w, h, 64 - iw, iw, 0, 5) };
            assert_eq!(a, b, "implicit: {w}x{h} weights {} {iw}", 64 - iw);
        }
    }
}
