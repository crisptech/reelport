//! Dispatch for the VP8 sample loops: SSE2 versions of the loop filter, intra prediction and the inverse DCT (part of
//! x86-64's baseline, so always there), SSSE3 versions of the six-tap interpolation and an AVX2 loop filter that takes
//! a luma edge and both chroma edges in one register where the processor has them (checked once at run time), and the scalar reference versions in `recon` and `filter` elsewhere or when forced (tests and measuring
//! compare them). The vector code gives exactly the scalar results for every input a conforming stream can produce
//! (the tests below check that on random input).

use super::filter::{self, Strength};
use super::recon;
use std::sync::atomic::{AtomicU8, Ordering};

/// 0 not decided yet, 1 scalar, 2 SSE2, 3 SSE2 and SSSE3, 4 those and AVX2.
static LEVEL: AtomicU8 = AtomicU8::new(0);

/// Forces the scalar versions (tests and measuring).
pub fn force_scalar(on: bool) {
    LEVEL.store(if on { 1 } else { 0 }, Ordering::Relaxed);
}

/// Caps the level (2 SSE2, 3 SSSE3; tests and measuring).
pub fn force_at_most(level: u8) {
    LEVEL.store(detect().min(level), Ordering::Relaxed);
}

fn detect() -> u8 {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("ssse3") {
            4
        } else if std::arch::is_x86_feature_detected!("ssse3") {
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
        4 => "avx2",
        3 => "ssse3",
        2 => "sse2",
        _ => "scalar",
    }
}

#[allow(clippy::too_many_arguments)]
#[inline]
pub fn predict_inter(dst: &mut [u8], d: usize, ds: usize, src: &[u8], so: usize, ss: usize, w: usize, h: usize, mx: usize, my: usize, bilinear: bool) {
    #[cfg(target_arch = "x86_64")]
    if !bilinear && (mx | my) != 0 && current() >= 3 && w == h && matches!(w, 4 | 8 | 16) {
        // SAFETY: SSSE3 is there (checked at run time)
        unsafe { x86::sixtap(dst, d, ds, src, so, ss, w, mx, my) };
        return;
    }
    recon::predict_inter(dst, d, ds, src, so, ss, w, h, mx, my, bilinear)
}

#[inline]
pub fn idct_add(p: &mut [u8], o: usize, s: usize, c: &[i16; 16]) {
    #[cfg(target_arch = "x86_64")]
    if current() >= 2 {
        // SAFETY: SSE2 is part of x86-64
        unsafe { x86::idct_add(p, o, s, c) };
        return;
    }
    recon::idct_add(p, o, s, c)
}

#[inline]
pub fn dc_add(p: &mut [u8], o: usize, s: usize, dc: i16) {
    recon::dc_add(p, o, s, dc)
}

/// Whole-block intra prediction (16 luma, 8 chroma), as recon::predict_block.
#[inline]
pub fn predict_block(p: &mut [u8], o: usize, s: usize, n: usize, mode: u8, above: bool, left: bool) {
    #[cfg(target_arch = "x86_64")]
    if current() >= 2 {
        // SAFETY: SSE2 is part of x86-64
        unsafe {
            if n == 16 {
                x86::predict_block::<16>(p, o, s, mode, above, left)
            } else {
                x86::predict_block::<8>(p, o, s, mode, above, left)
            }
        };
        return;
    }
    recon::predict_block(p, o, s, n, mode, above, left)
}

/// The inverse DCT of two side-by-side blocks (`a` at o, `b` at o + 4) added to the prediction.
#[inline]
pub fn idct_add2(p: &mut [u8], o: usize, s: usize, a: &[i16; 16], b: &[i16; 16]) {
    #[cfg(target_arch = "x86_64")]
    if current() >= 2 {
        // SAFETY: SSE2 is part of x86-64
        unsafe { x86::idct_add2(p, o, s, a, b) };
        return;
    }
    recon::idct_add(p, o, s, a);
    recon::idct_add(p, o + 4, s, b);
}

/// The DCs alone of two side-by-side blocks.
#[inline]
pub fn dc_add2(p: &mut [u8], o: usize, s: usize, a: i16, b: i16) {
    #[cfg(target_arch = "x86_64")]
    if current() >= 2 {
        // SAFETY: SSE2 is part of x86-64
        unsafe { x86::dc_add2(p, o, s, a, b) };
        return;
    }
    recon::dc_add(p, o, s, a);
    recon::dc_add(p, o + 4, s, b);
}

/// The edge kinds of the loop filter.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Edge {
    /// Normal filter, macroblock edge.
    Mb,
    /// Normal filter, edge between subblocks.
    Sub,
    /// Simple filter (the limit given).
    Simple(u8),
}

/// One edge of 16 luma samples: horizontal (`vertical` false: the edge runs along a row at `o`, p above) or vertical
/// (the edge runs down a column at `o`, p to the left).
#[inline]
pub fn edge16(p: &mut [u8], o: usize, stride: usize, vertical: bool, e: Edge, s: Strength) {
    #[cfg(target_arch = "x86_64")]
    if current() >= 2 {
        // SAFETY: SSE2 is part of x86-64
        unsafe {
            if vertical {
                x86::edge_v16(p, o, stride, e, s)
            } else {
                x86::edge_h16(p, o, stride, e, s)
            }
        };
        return;
    }
    let (across, along) = if vertical { (1, stride) } else { (stride, 1) };
    scalar_edge(p, o, across, along, 16, e, s);
}

/// The same edge in both chroma planes (8 samples each, the same offset and stride).
#[inline]
pub fn edge8x2(u: &mut [u8], v: &mut [u8], o: usize, stride: usize, vertical: bool, e: Edge, s: Strength) {
    #[cfg(target_arch = "x86_64")]
    if current() >= 2 {
        // SAFETY: SSE2 is part of x86-64
        unsafe {
            if vertical {
                x86::edge_v8x2(u, v, o, stride, e, s)
            } else {
                x86::edge_h8x2(u, v, o, stride, e, s)
            }
        };
        return;
    }
    let (across, along) = if vertical { (1, stride) } else { (stride, 1) };
    scalar_edge(u, o, across, along, 8, e, s);
    scalar_edge(v, o, across, along, 8, e, s);
}

/// The same edge in luma (16 samples at `yo`) and both chroma planes (8 samples each at `co`).
#[allow(clippy::too_many_arguments)]
#[inline]
pub fn edge_yuv(y: &mut [u8], u: &mut [u8], v: &mut [u8], yo: usize, ys: usize, co: usize, cs: usize, vertical: bool, e: Edge, s: Strength) {
    #[cfg(target_arch = "x86_64")]
    if current() >= 4 {
        // SAFETY: AVX2 is there (checked at run time)
        unsafe {
            if vertical {
                x86::edge_v_yuv(y, u, v, yo, ys, co, cs, e, s)
            } else {
                x86::edge_h_yuv(y, u, v, yo, ys, co, cs, e, s)
            }
        };
        return;
    }
    edge16(y, yo, ys, vertical, e, s);
    edge8x2(u, v, co, cs, vertical, e, s);
}

fn scalar_edge(p: &mut [u8], o: usize, across: usize, along: usize, n: usize, e: Edge, s: Strength) {
    match e {
        Edge::Mb => filter::mb_edge(p, o, across, along, n, s),
        Edge::Sub => filter::sub_edge(p, o, across, along, n, s),
        Edge::Simple(l) => filter::simple(p, o, across, along, n, l),
    }
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::{Edge, Strength};
    use std::arch::x86_64::*;

    #[inline]
    #[target_feature(enable = "sse2")]
    fn ld16(s: &[u8], o: usize) -> __m128i {
        let b = &s[o..o + 16];
        // SAFETY: `b` is 16 readable bytes and the load is unaligned
        unsafe { _mm_loadu_si128(b.as_ptr() as *const __m128i) }
    }

    #[inline]
    #[target_feature(enable = "sse2")]
    fn st16(s: &mut [u8], o: usize, v: __m128i) {
        let b = &mut s[o..o + 16];
        // SAFETY: `b` is 16 writable bytes and the store is unaligned
        unsafe { _mm_storeu_si128(b.as_mut_ptr() as *mut __m128i, v) }
    }

    #[inline]
    #[target_feature(enable = "sse2")]
    fn ld8(s: &[u8], o: usize) -> __m128i {
        let b = &s[o..o + 8];
        // SAFETY: `b` is 8 readable bytes
        unsafe { _mm_loadl_epi64(b.as_ptr() as *const __m128i) }
    }

    #[inline]
    #[target_feature(enable = "sse2")]
    fn st8(s: &mut [u8], o: usize, v: __m128i) {
        let b = &mut s[o..o + 8];
        // SAFETY: `b` is 8 writable bytes
        unsafe { _mm_storel_epi64(b.as_mut_ptr() as *mut __m128i, v) }
    }

    #[inline]
    #[target_feature(enable = "sse2")]
    fn ld4(s: &[u8], o: usize) -> __m128i {
        _mm_cvtsi32_si128(i32::from_le_bytes([s[o], s[o + 1], s[o + 2], s[o + 3]]))
    }

    #[inline]
    #[target_feature(enable = "sse2")]
    fn st4(s: &mut [u8], o: usize, v: __m128i) {
        s[o..o + 4].copy_from_slice(&_mm_cvtsi128_si32(v).to_le_bytes());
    }

    #[inline]
    #[target_feature(enable = "sse2")]
    fn absd(a: __m128i, b: __m128i) -> __m128i {
        _mm_or_si128(_mm_subs_epu8(a, b), _mm_subs_epu8(b, a))
    }

    /// Signed bytes shifted right arithmetically by 3 and by 1.
    #[inline]
    #[target_feature(enable = "sse2")]
    fn sra3(x: __m128i) -> __m128i {
        _mm_packs_epi16(_mm_srai_epi16::<11>(_mm_unpacklo_epi8(x, x)), _mm_srai_epi16::<11>(_mm_unpackhi_epi8(x, x)))
    }

    #[inline]
    #[target_feature(enable = "sse2")]
    fn sra1(x: __m128i) -> __m128i {
        _mm_packs_epi16(_mm_srai_epi16::<9>(_mm_unpacklo_epi8(x, x)), _mm_srai_epi16::<9>(_mm_unpackhi_epi8(x, x)))
    }

    /// (k * w + 63) >> 7 on signed bytes, through 16 bits.
    #[inline]
    #[target_feature(enable = "sse2")]
    fn taps(w: __m128i, k: i16) -> __m128i {
        let z = _mm_setzero_si128();
        let lo = _mm_srai_epi16::<8>(_mm_unpacklo_epi8(z, w));
        let hi = _mm_srai_epi16::<8>(_mm_unpackhi_epi8(z, w));
        let (kk, r) = (_mm_set1_epi16(k), _mm_set1_epi16(63));
        let lo = _mm_srai_epi16::<7>(_mm_add_epi16(_mm_mullo_epi16(lo, kk), r));
        let hi = _mm_srai_epi16::<7>(_mm_add_epi16(_mm_mullo_epi16(hi, kk), r));
        _mm_packs_epi16(lo, hi)
    }

    /// The loop filter on 16 positions at once: `v` is p3, p2, p1, p0, q0, q1, q2, q3 (section 15). The signed forms
    /// are the samples less 128 (x ^ 0x80), with the saturating byte arithmetic doing the clamps.
    #[inline]
    #[target_feature(enable = "sse2")]
    fn filter(v: &mut [__m128i; 8], e: Edge, s: Strength) {
        let [p3, p2, p1, p0, q0, q1, q2, q3] = *v;
        let z = _mm_setzero_si128();
        let d0 = absd(p0, q0);
        let edge = _mm_adds_epu8(_mm_adds_epu8(d0, d0), _mm_and_si128(_mm_srli_epi16::<1>(absd(p1, q1)), _mm_set1_epi8(0x7f)));
        let limit = match e {
            Edge::Mb => s.mb_limit,
            Edge::Sub => s.sub_limit,
            Edge::Simple(l) => l,
        };
        let mut mask = _mm_cmpeq_epi8(_mm_subs_epu8(edge, _mm_set1_epi8(limit as i8)), z);
        let all = _mm_set1_epi8(-1);
        let hev = if let Edge::Simple(_) = e {
            all
        } else {
            let (a, b) = (absd(p1, p0), absd(q1, q0));
            let m = _mm_max_epu8(_mm_max_epu8(_mm_max_epu8(absd(p3, p2), absd(p2, p1)), _mm_max_epu8(a, b)), _mm_max_epu8(absd(q2, q1), absd(q3, q2)));
            mask = _mm_and_si128(mask, _mm_cmpeq_epi8(_mm_subs_epu8(m, _mm_set1_epi8(s.interior as i8)), z));
            _mm_xor_si128(_mm_cmpeq_epi8(_mm_subs_epu8(_mm_max_epu8(a, b), _mm_set1_epi8(s.hev as i8)), z), all)
        };
        if _mm_movemask_epi8(mask) == 0 {
            return;
        }
        let k80 = _mm_set1_epi8(-128);
        let (mut ps1, mut ps0, mut qs0, mut qs1) = (_mm_xor_si128(p1, k80), _mm_xor_si128(p0, k80), _mm_xor_si128(q0, k80), _mm_xor_si128(q1, k80));
        let d = _mm_subs_epi8(qs0, ps0);
        let outer = _mm_subs_epi8(ps1, qs1);
        let three = |t: __m128i| _mm_adds_epi8(_mm_adds_epi8(_mm_adds_epi8(t, d), d), d);
        let (four, three_k) = (_mm_set1_epi8(4), _mm_set1_epi8(3));
        match e {
            Edge::Simple(_) | Edge::Sub => {
                let o = if e == Edge::Sub { _mm_and_si128(outer, hev) } else { outer };
                let a = _mm_and_si128(three(o), mask);
                let f1 = sra3(_mm_adds_epi8(a, four));
                let f2 = sra3(_mm_adds_epi8(a, three_k));
                qs0 = _mm_subs_epi8(qs0, f1);
                ps0 = _mm_adds_epi8(ps0, f2);
                if e == Edge::Sub {
                    let a2 = _mm_andnot_si128(hev, sra1(_mm_adds_epi8(f1, _mm_set1_epi8(1))));
                    qs1 = _mm_subs_epi8(qs1, a2);
                    ps1 = _mm_adds_epi8(ps1, a2);
                }
                v[2] = _mm_xor_si128(ps1, k80);
                v[3] = _mm_xor_si128(ps0, k80);
                v[4] = _mm_xor_si128(qs0, k80);
                v[5] = _mm_xor_si128(qs1, k80);
            }
            Edge::Mb => {
                let w = _mm_and_si128(three(outer), mask);
                let wh = _mm_and_si128(w, hev);
                let f1 = sra3(_mm_adds_epi8(wh, four));
                let f2 = sra3(_mm_adds_epi8(wh, three_k));
                qs0 = _mm_subs_epi8(qs0, f1);
                ps0 = _mm_adds_epi8(ps0, f2);
                let wn = _mm_andnot_si128(hev, w);
                let (a27, a18, a9) = (taps(wn, 27), taps(wn, 18), taps(wn, 9));
                qs0 = _mm_subs_epi8(qs0, a27);
                ps0 = _mm_adds_epi8(ps0, a27);
                qs1 = _mm_subs_epi8(qs1, a18);
                ps1 = _mm_adds_epi8(ps1, a18);
                let qs2 = _mm_subs_epi8(_mm_xor_si128(q2, k80), a9);
                let ps2 = _mm_adds_epi8(_mm_xor_si128(p2, k80), a9);
                v[1] = _mm_xor_si128(ps2, k80);
                v[2] = _mm_xor_si128(ps1, k80);
                v[3] = _mm_xor_si128(ps0, k80);
                v[4] = _mm_xor_si128(qs0, k80);
                v[5] = _mm_xor_si128(qs1, k80);
                v[6] = _mm_xor_si128(qs2, k80);
            }
        }
    }

    /// 16 rows of 8 samples (each in the low half of a register) to 8 columns of 16.
    #[inline]
    #[target_feature(enable = "sse2")]
    fn transpose_in(r: &[__m128i; 16]) -> [__m128i; 8] {
        let a: [__m128i; 8] = std::array::from_fn(|k| _mm_unpacklo_epi8(r[2 * k], r[2 * k + 1]));
        let b = [
            _mm_unpacklo_epi16(a[0], a[1]),
            _mm_unpackhi_epi16(a[0], a[1]),
            _mm_unpacklo_epi16(a[2], a[3]),
            _mm_unpackhi_epi16(a[2], a[3]),
            _mm_unpacklo_epi16(a[4], a[5]),
            _mm_unpackhi_epi16(a[4], a[5]),
            _mm_unpacklo_epi16(a[6], a[7]),
            _mm_unpackhi_epi16(a[6], a[7]),
        ];
        let c = [
            _mm_unpacklo_epi32(b[0], b[2]),
            _mm_unpackhi_epi32(b[0], b[2]),
            _mm_unpacklo_epi32(b[1], b[3]),
            _mm_unpackhi_epi32(b[1], b[3]),
            _mm_unpacklo_epi32(b[4], b[6]),
            _mm_unpackhi_epi32(b[4], b[6]),
            _mm_unpacklo_epi32(b[5], b[7]),
            _mm_unpackhi_epi32(b[5], b[7]),
        ];
        [
            _mm_unpacklo_epi64(c[0], c[4]),
            _mm_unpackhi_epi64(c[0], c[4]),
            _mm_unpacklo_epi64(c[1], c[5]),
            _mm_unpackhi_epi64(c[1], c[5]),
            _mm_unpacklo_epi64(c[2], c[6]),
            _mm_unpackhi_epi64(c[2], c[6]),
            _mm_unpacklo_epi64(c[3], c[7]),
            _mm_unpackhi_epi64(c[3], c[7]),
        ]
    }

    /// 8 columns of 16 back to 16 rows of 8 (row 2k in the low half of out[k], row 2k + 1 in its high half).
    #[inline]
    #[target_feature(enable = "sse2")]
    fn transpose_out(c: &[__m128i; 8]) -> [__m128i; 8] {
        let a = [
            _mm_unpacklo_epi8(c[0], c[1]),
            _mm_unpackhi_epi8(c[0], c[1]),
            _mm_unpacklo_epi8(c[2], c[3]),
            _mm_unpackhi_epi8(c[2], c[3]),
            _mm_unpacklo_epi8(c[4], c[5]),
            _mm_unpackhi_epi8(c[4], c[5]),
            _mm_unpacklo_epi8(c[6], c[7]),
            _mm_unpackhi_epi8(c[6], c[7]),
        ];
        let b = [
            _mm_unpacklo_epi16(a[0], a[2]),
            _mm_unpackhi_epi16(a[0], a[2]),
            _mm_unpacklo_epi16(a[1], a[3]),
            _mm_unpackhi_epi16(a[1], a[3]),
            _mm_unpacklo_epi16(a[4], a[6]),
            _mm_unpackhi_epi16(a[4], a[6]),
            _mm_unpacklo_epi16(a[5], a[7]),
            _mm_unpackhi_epi16(a[5], a[7]),
        ];
        [
            _mm_unpacklo_epi32(b[0], b[4]),
            _mm_unpackhi_epi32(b[0], b[4]),
            _mm_unpacklo_epi32(b[1], b[5]),
            _mm_unpackhi_epi32(b[1], b[5]),
            _mm_unpacklo_epi32(b[2], b[6]),
            _mm_unpackhi_epi32(b[2], b[6]),
            _mm_unpacklo_epi32(b[3], b[7]),
            _mm_unpackhi_epi32(b[3], b[7]),
        ]
    }

    #[target_feature(enable = "sse2")]
    pub fn edge_h16(p: &mut [u8], o: usize, s: usize, e: Edge, st: Strength) {
        let mut v: [__m128i; 8] = std::array::from_fn(|k| ld16(p, o + k * s - 4 * s));
        filter(&mut v, e, st);
        for (k, &x) in v.iter().enumerate().take(7).skip(1) {
            st16(p, o + k * s - 4 * s, x);
        }
    }

    #[target_feature(enable = "sse2")]
    pub fn edge_h8x2(u: &mut [u8], w: &mut [u8], o: usize, s: usize, e: Edge, st: Strength) {
        let mut v: [__m128i; 8] = std::array::from_fn(|k| _mm_unpacklo_epi64(ld8(u, o + k * s - 4 * s), ld8(w, o + k * s - 4 * s)));
        filter(&mut v, e, st);
        for (k, &x) in v.iter().enumerate().take(7).skip(1) {
            st8(u, o + k * s - 4 * s, x);
            st8(w, o + k * s - 4 * s, _mm_unpackhi_epi64(x, x));
        }
    }

    #[target_feature(enable = "sse2")]
    pub fn edge_v16(p: &mut [u8], o: usize, s: usize, e: Edge, st: Strength) {
        let rows: [__m128i; 16] = std::array::from_fn(|r| ld8(p, o + r * s - 4));
        let mut v = transpose_in(&rows);
        filter(&mut v, e, st);
        let out = transpose_out(&v);
        for (k, &x) in out.iter().enumerate() {
            st8(p, o + 2 * k * s - 4, x);
            st8(p, o + (2 * k + 1) * s - 4, _mm_unpackhi_epi64(x, x));
        }
    }

    #[target_feature(enable = "sse2")]
    pub fn edge_v8x2(u: &mut [u8], w: &mut [u8], o: usize, s: usize, e: Edge, st: Strength) {
        let rows: [__m128i; 16] = std::array::from_fn(|r| if r < 8 { ld8(u, o + r * s - 4) } else { ld8(w, o + (r - 8) * s - 4) });
        let mut v = transpose_in(&rows);
        filter(&mut v, e, st);
        let out = transpose_out(&v);
        for (k, &x) in out.iter().enumerate() {
            let (plane, base) = if k < 4 { (&mut *u, 2 * k) } else { (&mut *w, 2 * k - 8) };
            st8(plane, o + base * s - 4, x);
            st8(plane, o + (base + 1) * s - 4, _mm_unpackhi_epi64(x, x));
        }
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn absd2(a: __m256i, b: __m256i) -> __m256i {
        _mm256_or_si256(_mm256_subs_epu8(a, b), _mm256_subs_epu8(b, a))
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn sra3_2(x: __m256i) -> __m256i {
        _mm256_packs_epi16(_mm256_srai_epi16::<11>(_mm256_unpacklo_epi8(x, x)), _mm256_srai_epi16::<11>(_mm256_unpackhi_epi8(x, x)))
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn sra1_2(x: __m256i) -> __m256i {
        _mm256_packs_epi16(_mm256_srai_epi16::<9>(_mm256_unpacklo_epi8(x, x)), _mm256_srai_epi16::<9>(_mm256_unpackhi_epi8(x, x)))
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn taps2(w: __m256i, k: i16) -> __m256i {
        let z = _mm256_setzero_si256();
        let lo = _mm256_srai_epi16::<8>(_mm256_unpacklo_epi8(z, w));
        let hi = _mm256_srai_epi16::<8>(_mm256_unpackhi_epi8(z, w));
        let (kk, r) = (_mm256_set1_epi16(k), _mm256_set1_epi16(63));
        let lo = _mm256_srai_epi16::<7>(_mm256_add_epi16(_mm256_mullo_epi16(lo, kk), r));
        let hi = _mm256_srai_epi16::<7>(_mm256_add_epi16(_mm256_mullo_epi16(hi, kk), r));
        _mm256_packs_epi16(lo, hi)
    }

    /// `filter` on 32 positions: the luma edge in the low 16 lanes, both chroma edges in the high 16.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn filter2(v: &mut [__m256i; 8], e: Edge, s: Strength) {
        let [p3, p2, p1, p0, q0, q1, q2, q3] = *v;
        let z = _mm256_setzero_si256();
        let d0 = absd2(p0, q0);
        let edge = _mm256_adds_epu8(_mm256_adds_epu8(d0, d0), _mm256_and_si256(_mm256_srli_epi16::<1>(absd2(p1, q1)), _mm256_set1_epi8(0x7f)));
        let limit = match e {
            Edge::Mb => s.mb_limit,
            Edge::Sub => s.sub_limit,
            Edge::Simple(l) => l,
        };
        let mut mask = _mm256_cmpeq_epi8(_mm256_subs_epu8(edge, _mm256_set1_epi8(limit as i8)), z);
        let all = _mm256_set1_epi8(-1);
        let hev = if let Edge::Simple(_) = e {
            all
        } else {
            let (a, b) = (absd2(p1, p0), absd2(q1, q0));
            let m = _mm256_max_epu8(
                _mm256_max_epu8(_mm256_max_epu8(absd2(p3, p2), absd2(p2, p1)), _mm256_max_epu8(a, b)),
                _mm256_max_epu8(absd2(q2, q1), absd2(q3, q2)),
            );
            mask = _mm256_and_si256(mask, _mm256_cmpeq_epi8(_mm256_subs_epu8(m, _mm256_set1_epi8(s.interior as i8)), z));
            _mm256_xor_si256(_mm256_cmpeq_epi8(_mm256_subs_epu8(_mm256_max_epu8(a, b), _mm256_set1_epi8(s.hev as i8)), z), all)
        };
        if _mm256_movemask_epi8(mask) == 0 {
            return;
        }
        let k80 = _mm256_set1_epi8(-128);
        let (mut ps1, mut ps0, mut qs0, mut qs1) = (_mm256_xor_si256(p1, k80), _mm256_xor_si256(p0, k80), _mm256_xor_si256(q0, k80), _mm256_xor_si256(q1, k80));
        let d = _mm256_subs_epi8(qs0, ps0);
        let outer = _mm256_subs_epi8(ps1, qs1);
        let three = |t: __m256i| _mm256_adds_epi8(_mm256_adds_epi8(_mm256_adds_epi8(t, d), d), d);
        let (four, three_k) = (_mm256_set1_epi8(4), _mm256_set1_epi8(3));
        match e {
            Edge::Simple(_) | Edge::Sub => {
                let o = if e == Edge::Sub { _mm256_and_si256(outer, hev) } else { outer };
                let a = _mm256_and_si256(three(o), mask);
                let f1 = sra3_2(_mm256_adds_epi8(a, four));
                let f2 = sra3_2(_mm256_adds_epi8(a, three_k));
                qs0 = _mm256_subs_epi8(qs0, f1);
                ps0 = _mm256_adds_epi8(ps0, f2);
                if e == Edge::Sub {
                    let a2 = _mm256_andnot_si256(hev, sra1_2(_mm256_adds_epi8(f1, _mm256_set1_epi8(1))));
                    qs1 = _mm256_subs_epi8(qs1, a2);
                    ps1 = _mm256_adds_epi8(ps1, a2);
                }
                v[2] = _mm256_xor_si256(ps1, k80);
                v[3] = _mm256_xor_si256(ps0, k80);
                v[4] = _mm256_xor_si256(qs0, k80);
                v[5] = _mm256_xor_si256(qs1, k80);
            }
            Edge::Mb => {
                let w = _mm256_and_si256(three(outer), mask);
                let wh = _mm256_and_si256(w, hev);
                let f1 = sra3_2(_mm256_adds_epi8(wh, four));
                let f2 = sra3_2(_mm256_adds_epi8(wh, three_k));
                qs0 = _mm256_subs_epi8(qs0, f1);
                ps0 = _mm256_adds_epi8(ps0, f2);
                let wn = _mm256_andnot_si256(hev, w);
                let (a27, a18, a9) = (taps2(wn, 27), taps2(wn, 18), taps2(wn, 9));
                qs0 = _mm256_subs_epi8(qs0, a27);
                ps0 = _mm256_adds_epi8(ps0, a27);
                qs1 = _mm256_subs_epi8(qs1, a18);
                ps1 = _mm256_adds_epi8(ps1, a18);
                let qs2 = _mm256_subs_epi8(_mm256_xor_si256(q2, k80), a9);
                let ps2 = _mm256_adds_epi8(_mm256_xor_si256(p2, k80), a9);
                v[1] = _mm256_xor_si256(ps2, k80);
                v[2] = _mm256_xor_si256(ps1, k80);
                v[3] = _mm256_xor_si256(ps0, k80);
                v[4] = _mm256_xor_si256(qs0, k80);
                v[5] = _mm256_xor_si256(qs1, k80);
                v[6] = _mm256_xor_si256(qs2, k80);
            }
        }
    }

    #[inline]
    #[target_feature(enable = "avx2")]
    fn join(lo: __m128i, hi: __m128i) -> __m256i {
        _mm256_inserti128_si256::<1>(_mm256_castsi128_si256(lo), hi)
    }

    /// The same edge in luma (16 samples at yo) and both chroma planes (8 each at co), one register for all three.
    #[allow(clippy::too_many_arguments)]
    #[target_feature(enable = "avx2")]
    pub fn edge_h_yuv(y: &mut [u8], u: &mut [u8], w: &mut [u8], yo: usize, ys: usize, co: usize, cs: usize, e: Edge, st: Strength) {
        let mut v: [__m256i; 8] = std::array::from_fn(|k| {
            let c = co + k * cs - 4 * cs;
            join(ld16(y, yo + k * ys - 4 * ys), _mm_unpacklo_epi64(ld8(u, c), ld8(w, c)))
        });
        filter2(&mut v, e, st);
        for (k, &x) in v.iter().enumerate().take(7).skip(1) {
            let c = co + k * cs - 4 * cs;
            let hi = _mm256_extracti128_si256::<1>(x);
            st16(y, yo + k * ys - 4 * ys, _mm256_castsi256_si128(x));
            st8(u, c, hi);
            st8(w, c, _mm_unpackhi_epi64(hi, hi));
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[target_feature(enable = "avx2")]
    pub fn edge_v_yuv(y: &mut [u8], u: &mut [u8], w: &mut [u8], yo: usize, ys: usize, co: usize, cs: usize, e: Edge, st: Strength) {
        let rows: [__m256i; 16] = std::array::from_fn(|r| {
            let c = if r < 8 { ld8(u, co + r * cs - 4) } else { ld8(w, co + (r - 8) * cs - 4) };
            join(ld8(y, yo + r * ys - 4), c)
        });
        // the steps of transpose_in, in both halves at once
        let a: [__m256i; 8] = std::array::from_fn(|k| _mm256_unpacklo_epi8(rows[2 * k], rows[2 * k + 1]));
        let b = [
            _mm256_unpacklo_epi16(a[0], a[1]),
            _mm256_unpackhi_epi16(a[0], a[1]),
            _mm256_unpacklo_epi16(a[2], a[3]),
            _mm256_unpackhi_epi16(a[2], a[3]),
            _mm256_unpacklo_epi16(a[4], a[5]),
            _mm256_unpackhi_epi16(a[4], a[5]),
            _mm256_unpacklo_epi16(a[6], a[7]),
            _mm256_unpackhi_epi16(a[6], a[7]),
        ];
        let c = [
            _mm256_unpacklo_epi32(b[0], b[2]),
            _mm256_unpackhi_epi32(b[0], b[2]),
            _mm256_unpacklo_epi32(b[1], b[3]),
            _mm256_unpackhi_epi32(b[1], b[3]),
            _mm256_unpacklo_epi32(b[4], b[6]),
            _mm256_unpackhi_epi32(b[4], b[6]),
            _mm256_unpacklo_epi32(b[5], b[7]),
            _mm256_unpackhi_epi32(b[5], b[7]),
        ];
        let mut v = [
            _mm256_unpacklo_epi64(c[0], c[4]),
            _mm256_unpackhi_epi64(c[0], c[4]),
            _mm256_unpacklo_epi64(c[1], c[5]),
            _mm256_unpackhi_epi64(c[1], c[5]),
            _mm256_unpacklo_epi64(c[2], c[6]),
            _mm256_unpackhi_epi64(c[2], c[6]),
            _mm256_unpacklo_epi64(c[3], c[7]),
            _mm256_unpackhi_epi64(c[3], c[7]),
        ];
        filter2(&mut v, e, st);
        // the steps of transpose_out
        let a = [
            _mm256_unpacklo_epi8(v[0], v[1]),
            _mm256_unpackhi_epi8(v[0], v[1]),
            _mm256_unpacklo_epi8(v[2], v[3]),
            _mm256_unpackhi_epi8(v[2], v[3]),
            _mm256_unpacklo_epi8(v[4], v[5]),
            _mm256_unpackhi_epi8(v[4], v[5]),
            _mm256_unpacklo_epi8(v[6], v[7]),
            _mm256_unpackhi_epi8(v[6], v[7]),
        ];
        let b = [
            _mm256_unpacklo_epi16(a[0], a[2]),
            _mm256_unpackhi_epi16(a[0], a[2]),
            _mm256_unpacklo_epi16(a[1], a[3]),
            _mm256_unpackhi_epi16(a[1], a[3]),
            _mm256_unpacklo_epi16(a[4], a[6]),
            _mm256_unpackhi_epi16(a[4], a[6]),
            _mm256_unpacklo_epi16(a[5], a[7]),
            _mm256_unpackhi_epi16(a[5], a[7]),
        ];
        let out = [
            _mm256_unpacklo_epi32(b[0], b[4]),
            _mm256_unpackhi_epi32(b[0], b[4]),
            _mm256_unpacklo_epi32(b[1], b[5]),
            _mm256_unpackhi_epi32(b[1], b[5]),
            _mm256_unpacklo_epi32(b[2], b[6]),
            _mm256_unpackhi_epi32(b[2], b[6]),
            _mm256_unpacklo_epi32(b[3], b[7]),
            _mm256_unpackhi_epi32(b[3], b[7]),
        ];
        for (k, &x) in out.iter().enumerate() {
            let (lo, hi) = (_mm256_castsi256_si128(x), _mm256_extracti128_si256::<1>(x));
            st8(y, yo + 2 * k * ys - 4, lo);
            st8(y, yo + (2 * k + 1) * ys - 4, _mm_unpackhi_epi64(lo, lo));
            let (plane, base) = if k < 4 { (&mut *u, 2 * k) } else { (&mut *w, 2 * k - 8) };
            st8(plane, co + base * cs - 4, hi);
            st8(plane, co + (base + 1) * cs - 4, _mm_unpackhi_epi64(hi, hi));
        }
    }

    /// x * 35468 >> 16 and x * 20091 >> 16 on 16-bit lanes (35468 is past i16, so x * (35468 - 65536) >> 16 + x).
    #[inline]
    #[target_feature(enable = "sse2")]
    fn mul_s(x: __m128i) -> __m128i {
        _mm_add_epi16(_mm_mulhi_epi16(x, _mm_set1_epi16((35468 - 65536) as i16)), x)
    }

    #[inline]
    #[target_feature(enable = "sse2")]
    fn mul_c(x: __m128i) -> __m128i {
        _mm_mulhi_epi16(x, _mm_set1_epi16(20091))
    }

    /// One pass of the inverse DCT on four 4-lane vectors (the low halves).
    #[inline]
    #[target_feature(enable = "sse2")]
    fn idct_pass(i0: __m128i, i1: __m128i, i2: __m128i, i3: __m128i) -> [__m128i; 4] {
        let a1 = _mm_add_epi16(i0, i2);
        let b1 = _mm_sub_epi16(i0, i2);
        let c1 = _mm_sub_epi16(mul_s(i1), _mm_add_epi16(i3, mul_c(i3)));
        let d1 = _mm_add_epi16(_mm_add_epi16(i1, mul_c(i1)), mul_s(i3));
        [_mm_add_epi16(a1, d1), _mm_add_epi16(b1, c1), _mm_sub_epi16(b1, c1), _mm_sub_epi16(a1, d1)]
    }

    /// 4x4 transpose of 16-bit lanes in the low halves of four registers.
    #[inline]
    #[target_feature(enable = "sse2")]
    fn transpose4(t: [__m128i; 4]) -> [__m128i; 4] {
        let u01 = _mm_unpacklo_epi16(t[0], t[1]);
        let u23 = _mm_unpacklo_epi16(t[2], t[3]);
        let v0 = _mm_unpacklo_epi32(u01, u23);
        let v1 = _mm_unpackhi_epi32(u01, u23);
        [v0, _mm_unpackhi_epi64(v0, v0), v1, _mm_unpackhi_epi64(v1, v1)]
    }

    #[target_feature(enable = "sse2")]
    pub fn idct_add(p: &mut [u8], o: usize, s: usize, c: &[i16; 16]) {
        // SAFETY: c holds 16 i16 (32 bytes); each load reads 8 of them... 4 of them (8 bytes)
        let row = |k: usize| unsafe { _mm_loadl_epi64(c[4 * k..4 * k + 4].as_ptr() as *const __m128i) };
        let t = idct_pass(row(0), row(1), row(2), row(3));
        let e = transpose4(t);
        let r = idct_pass(e[0], e[1], e[2], e[3]);
        // r[k]: column k down the four rows; round, then back to rows
        let four = _mm_set1_epi16(4);
        let r: [__m128i; 4] = std::array::from_fn(|k| _mm_srai_epi16::<3>(_mm_add_epi16(r[k], four)));
        let rows = transpose4(r);
        let r01 = _mm_unpacklo_epi64(rows[0], rows[1]);
        let r23 = _mm_unpacklo_epi64(rows[2], rows[3]);
        let z = _mm_setzero_si128();
        let p01 = _mm_unpacklo_epi8(_mm_unpacklo_epi32(ld4(p, o), ld4(p, o + s)), z);
        let p23 = _mm_unpacklo_epi8(_mm_unpacklo_epi32(ld4(p, o + 2 * s), ld4(p, o + 3 * s)), z);
        let out = _mm_packus_epi16(_mm_add_epi16(p01, r01), _mm_add_epi16(p23, r23));
        st4(p, o, out);
        st4(p, o + s, _mm_srli_si128::<4>(out));
        st4(p, o + 2 * s, _mm_srli_si128::<8>(out));
        st4(p, o + 3 * s, _mm_srli_si128::<12>(out));
    }

    #[inline]
    #[target_feature(enable = "sse2")]
    fn ld_n<const N: usize>(s: &[u8], o: usize) -> __m128i {
        if N == 16 {
            ld16(s, o)
        } else {
            ld8(s, o)
        }
    }

    #[inline]
    #[target_feature(enable = "sse2")]
    fn st_n<const N: usize>(s: &mut [u8], o: usize, v: __m128i) {
        if N == 16 {
            st16(s, o, v)
        } else {
            st8(s, o, v)
        }
    }

    #[target_feature(enable = "sse2")]
    pub fn predict_block<const N: usize>(p: &mut [u8], o: usize, s: usize, mode: u8, above: bool, left: bool) {
        use super::recon::{H_PRED, TM_PRED, V_PRED};
        // the rows of the block and the one above, and the column to the left, lie in the plane
        let _ = &p[o - s - 1..o + (N - 1) * s + N];
        let z = _mm_setzero_si128();
        match mode {
            V_PRED => {
                let a = ld_n::<N>(p, o - s);
                for i in 0..N {
                    st_n::<N>(p, o + i * s, a);
                }
            }
            H_PRED => {
                for i in 0..N {
                    let q = o + i * s;
                    st_n::<N>(p, q, _mm_set1_epi8(p[q - 1] as i8));
                }
            }
            TM_PRED => {
                let corner = p[o - s - 1] as i16;
                let a = ld_n::<N>(p, o - s);
                let (alo, ahi) = (_mm_unpacklo_epi8(a, z), _mm_unpackhi_epi8(a, z));
                for i in 0..N {
                    let q = o + i * s;
                    let l = _mm_set1_epi16(p[q - 1] as i16 - corner);
                    let hi = if N == 16 { _mm_add_epi16(ahi, l) } else { z };
                    st_n::<N>(p, q, _mm_packus_epi16(_mm_add_epi16(alo, l), hi));
                }
            }
            _ => {
                let shift = if N == 16 { 4 } else { 3 };
                let mut sum = 0u32;
                let mut count = 0;
                if above {
                    let t = _mm_sad_epu8(ld_n::<N>(p, o - s), z);
                    sum += (_mm_cvtsi128_si32(t) + _mm_extract_epi16::<4>(t)) as u32;
                    count += 1;
                }
                if left {
                    sum += (0..N).map(|i| p[o + i * s - 1] as u32).sum::<u32>();
                    count += 1;
                }
                let dc = match count {
                    0 => 128,
                    1 => (sum + (1 << (shift - 1))) >> shift,
                    _ => (sum + (1 << shift)) >> (shift + 1),
                } as u8;
                let v = _mm_set1_epi8(dc as i8);
                for i in 0..N {
                    st_n::<N>(p, o + i * s, v);
                }
            }
        }
    }

    /// Two 4x4 transposes at once: lanes 0..4 of each register belong to one block, lanes 4..8 to the other.
    #[inline]
    #[target_feature(enable = "sse2")]
    fn transpose2(t: [__m128i; 4]) -> [__m128i; 4] {
        let (a01, b01) = (_mm_unpacklo_epi16(t[0], t[1]), _mm_unpackhi_epi16(t[0], t[1]));
        let (a23, b23) = (_mm_unpacklo_epi16(t[2], t[3]), _mm_unpackhi_epi16(t[2], t[3]));
        let (a0, a1) = (_mm_unpacklo_epi32(a01, a23), _mm_unpackhi_epi32(a01, a23));
        let (b0, b1) = (_mm_unpacklo_epi32(b01, b23), _mm_unpackhi_epi32(b01, b23));
        [_mm_unpacklo_epi64(a0, b0), _mm_unpackhi_epi64(a0, b0), _mm_unpacklo_epi64(a1, b1), _mm_unpackhi_epi64(a1, b1)]
    }

    #[target_feature(enable = "sse2")]
    pub fn idct_add2(p: &mut [u8], o: usize, s: usize, a: &[i16; 16], b: &[i16; 16]) {
        // SAFETY: each load reads 4 of the 16 i16 in a block (8 bytes)
        let row = |k: usize| unsafe {
            _mm_unpacklo_epi64(_mm_loadl_epi64(a[4 * k..].as_ptr() as *const __m128i), _mm_loadl_epi64(b[4 * k..].as_ptr() as *const __m128i))
        };
        let t = idct_pass(row(0), row(1), row(2), row(3));
        let e = transpose2(t);
        let r = idct_pass(e[0], e[1], e[2], e[3]);
        let four = _mm_set1_epi16(4);
        let r = transpose2(std::array::from_fn(|k| _mm_srai_epi16::<3>(_mm_add_epi16(r[k], four))));
        let z = _mm_setzero_si128();
        for (k, &x) in r.iter().enumerate() {
            let q = o + k * s;
            st8(p, q, _mm_packus_epi16(_mm_add_epi16(_mm_unpacklo_epi8(ld8(p, q), z), x), z));
        }
    }

    #[target_feature(enable = "sse2")]
    pub fn dc_add2(p: &mut [u8], o: usize, s: usize, a: i16, b: i16) {
        let (da, db) = ((a as i32 + 4) >> 3, (b as i32 + 4) >> 3);
        let d = _mm_unpacklo_epi64(_mm_set1_epi16(da as i16), _mm_set1_epi16(db as i16));
        let z = _mm_setzero_si128();
        for k in 0..4 {
            let q = o + k * s;
            st8(p, q, _mm_packus_epi16(_mm_add_epi16(_mm_unpacklo_epi8(ld8(p, q), z), d), z));
        }
    }

    /// Byte pairs for the three tap pairs (t0, t5), (t1, t2), (t3, t4) of outputs 0..8 from a load at x - 2.
    const PAIR_A: [i8; 16] = [0, 5, 1, 6, 2, 7, 3, 8, 4, 9, 5, 10, 6, 11, 7, 12];
    const PAIR_B: [i8; 16] = [1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9];
    const PAIR_C: [i8; 16] = [3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11];

    #[inline]
    #[target_feature(enable = "ssse3")]
    fn pair_taps(f: &[i32; 6]) -> [__m128i; 3] {
        let pair = |a: i32, b: i32| _mm_set1_epi16(((b as i16) << 8) | (a as i16 & 0xff));
        [pair(f[0], f[5]), pair(f[1], f[2]), pair(f[3], f[4])]
    }

    /// The rounded, shifted 16-bit sums of the three pair products (the sums saturate only where the true value
    /// clamps to 255 anyway: (t1, t2) and (t3, t4) each stay under 32768, (t0, t5) are never negative).
    #[inline]
    #[target_feature(enable = "ssse3")]
    fn sum3(a: __m128i, b: __m128i, c: __m128i, t: &[__m128i; 3]) -> __m128i {
        let s = _mm_adds_epi16(_mm_adds_epi16(_mm_maddubs_epi16(b, t[1]), _mm_maddubs_epi16(c, t[2])), _mm_maddubs_epi16(a, t[0]));
        _mm_srai_epi16::<7>(_mm_adds_epi16(s, _mm_set1_epi16(64)))
    }

    /// Eight horizontally filtered samples from `src` at `o` (reading from o - 2), as 16-bit lanes.
    #[inline]
    #[target_feature(enable = "ssse3")]
    fn h8(src: &[u8], o: usize, t: &[__m128i; 3]) -> __m128i {
        let v = ld16(src, o - 2);
        // SAFETY: the shuffle tables are 16 bytes each
        let (ka, kb, kc) = unsafe {
            (_mm_loadu_si128(PAIR_A.as_ptr() as *const __m128i), _mm_loadu_si128(PAIR_B.as_ptr() as *const __m128i), _mm_loadu_si128(PAIR_C.as_ptr() as *const __m128i))
        };
        sum3(_mm_shuffle_epi8(v, ka), _mm_shuffle_epi8(v, kb), _mm_shuffle_epi8(v, kc), t)
    }

    /// One row of w (4, 8 or 16) horizontally filtered samples, packed to bytes in the low lanes.
    #[inline]
    #[target_feature(enable = "ssse3")]
    fn h_row(src: &[u8], o: usize, w: usize, t: &[__m128i; 3]) -> __m128i {
        let lo = h8(src, o, t);
        let hi = if w == 16 { h8(src, o + 8, t) } else { _mm_setzero_si128() };
        _mm_packus_epi16(lo, hi)
    }

    #[inline]
    #[target_feature(enable = "ssse3")]
    fn store_row(dst: &mut [u8], d: usize, w: usize, v: __m128i) {
        match w {
            16 => st16(dst, d, v),
            8 => st8(dst, d, v),
            _ => st4(dst, d, v),
        }
    }

    #[inline]
    #[target_feature(enable = "ssse3")]
    fn load_row(src: &[u8], o: usize, w: usize) -> __m128i {
        match w {
            16 => ld16(src, o),
            8 => ld8(src, o),
            _ => ld4(src, o),
        }
    }

    /// Vertical six-tap filter over rows r[0..6] (y - 2 to y + 3) of w samples, packed to bytes.
    #[inline]
    #[target_feature(enable = "ssse3")]
    fn v_row(r: &[__m128i; 6], w: usize, t: &[__m128i; 3]) -> __m128i {
        let lo = sum3(_mm_unpacklo_epi8(r[0], r[5]), _mm_unpacklo_epi8(r[1], r[2]), _mm_unpacklo_epi8(r[3], r[4]), t);
        let hi = if w == 16 { sum3(_mm_unpackhi_epi8(r[0], r[5]), _mm_unpackhi_epi8(r[1], r[2]), _mm_unpackhi_epi8(r[3], r[4]), t) } else { _mm_setzero_si128() };
        _mm_packus_epi16(lo, hi)
    }

    /// Six-tap prediction of a w x w block (w 4, 8 or 16), as recon::predict_inter.
    #[allow(clippy::too_many_arguments)]
    #[target_feature(enable = "ssse3")]
    pub fn sixtap(dst: &mut [u8], d: usize, ds: usize, src: &[u8], so: usize, ss: usize, w: usize, mx: usize, my: usize) {
        let fx = pair_taps(&super::recon::SIXTAP[mx]);
        let fy = pair_taps(&super::recon::SIXTAP[my]);
        if my == 0 {
            for r in 0..w {
                store_row(dst, d + r * ds, w, h_row(src, so + r * ss, w, &fx));
            }
            return;
        }
        // rows y - 2 .. y + w + 3: straight from the source, or filtered horizontally first
        let mut rows = [_mm_setzero_si128(); 21];
        for (k, row) in rows.iter_mut().enumerate().take(w + 5) {
            let o = so + k * ss - 2 * ss;
            *row = if mx == 0 { load_row(src, o, w) } else { h_row(src, o, w, &fx) };
        }
        for r in 0..w {
            let win = [rows[r], rows[r + 1], rows[r + 2], rows[r + 3], rows[r + 4], rows[r + 5]];
            store_row(dst, d + r * ds, w, v_row(&win, w, &fy));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rng(seed: &mut u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed
    }

    /// Samples around an edge: a step plus noise, so that every branch of the filters is taken somewhere.
    fn edge_samples(seed: &mut u64, n: usize) -> Vec<u8> {
        let base = (rng(seed) % 256) as i32;
        let step = (rng(seed) % 80) as i32 - 40;
        let noise = 1 + (rng(seed) % 12) as i32;
        (0..n).map(|i| (base + if i % 8 >= 4 { step } else { 0 } + (rng(seed) % noise as u64) as i32 - noise / 2).clamp(0, 255) as u8).collect()
    }

    #[test]
    fn the_vector_loop_filter_matches_the_scalar_one() {
        if current() < 2 {
            return;
        }
        let mut seed = 0x1234_5678_9abc_def1u64;
        let stride = 40;
        let mut cases = 0;
        let mut changed = 0;
        for round in 0..3000 {
            let level = (rng(&mut seed) % 64) as i32;
            let st = Strength::new(level, (rng(&mut seed) % 8) as u32, round % 2 == 0);
            let e = match round % 4 {
                0 => Edge::Mb,
                1 => Edge::Sub,
                2 => Edge::Simple(st.mb_limit),
                _ => Edge::Simple(st.sub_limit),
            };
            let vertical = round % 3 == 0;
            // a 24 x 24 area with the edge in the middle (rows or columns 4..8 cross it)
            let mut img = vec![0u8; stride * 26];
            for r in 0..26 {
                let row = edge_samples(&mut seed, stride);
                img[r * stride..(r + 1) * stride].copy_from_slice(&row);
            }
            if !vertical {
                // make the step run across rows instead
                let t = img.clone();
                for r in 0..26 {
                    for c in 0..stride.min(26) {
                        img[r * stride + c] = t[c * stride + r];
                    }
                }
            }
            let o = 8 * stride + 8;
            let mut a = img.clone();
            let mut b = img.clone();
            force_scalar(true);
            edge16(&mut a, o, stride, vertical, e, st);
            force_scalar(false);
            edge16(&mut b, o, stride, vertical, e, st);
            assert_eq!(a, b, "luma, round {round}, {e:?}, vertical {vertical}, {st:?}");
            changed += (a != img) as u32;
            let (mut u1, mut v1, mut u2, mut v2) = (img.clone(), img.clone(), img.clone(), img.clone());
            v1.reverse();
            v2.reverse();
            force_scalar(true);
            edge8x2(&mut u1, &mut v1, o, stride, vertical, e, st);
            force_scalar(false);
            edge8x2(&mut u2, &mut v2, o, stride, vertical, e, st);
            assert_eq!((u1, v1), (u2, v2), "chroma, round {round}, {e:?}");
            cases += 1;
        }
        // the inputs must make the filter act (else the comparison proves nothing)
        assert!(changed > cases / 3, "{changed} of {cases} changed");
    }

    #[test]
    fn the_luma_and_chroma_edges_together_match_the_scalar_filter() {
        if current() < 4 {
            return;
        }
        let mut seed = 0x2468_ace0_1357_9bdfu64;
        let stride = 40;
        let mut changed = 0;
        for round in 0..3000 {
            let level = (rng(&mut seed) % 64) as i32;
            let st = Strength::new(level, (rng(&mut seed) % 8) as u32, round % 2 == 0);
            let e = [Edge::Mb, Edge::Sub][round % 2];
            let vertical = round % 3 != 0;
            let plane = |seed: &mut u64| -> Vec<u8> {
                let mut img = vec![0u8; stride * 26];
                for r in 0..26 {
                    img[r * stride..(r + 1) * stride].copy_from_slice(&edge_samples(seed, stride));
                }
                if !vertical {
                    let t = img.clone();
                    for r in 0..26 {
                        for c in 0..26 {
                            img[r * stride + c] = t[c * stride + r];
                        }
                    }
                }
                img
            };
            let (y, u, v) = (plane(&mut seed), plane(&mut seed), plane(&mut seed));
            let o = 8 * stride + 8;
            let (mut y1, mut u1, mut v1) = (y.clone(), u.clone(), v.clone());
            let (mut y2, mut u2, mut v2) = (y.clone(), u.clone(), v.clone());
            force_scalar(true);
            edge_yuv(&mut y1, &mut u1, &mut v1, o, stride, o, stride, vertical, e, st);
            force_scalar(false);
            edge_yuv(&mut y2, &mut u2, &mut v2, o, stride, o, stride, vertical, e, st);
            assert_eq!((&y1, &u1, &v1), (&y2, &u2, &v2), "round {round}, {e:?}, vertical {vertical}, {st:?}");
            changed += (y1 != y || u1 != u) as u32;
        }
        assert!(changed > 1000, "{changed} of 3000 changed");
    }

    #[test]
    fn the_vector_inverse_dct_matches_the_scalar_one() {
        if current() < 2 {
            return;
        }
        let mut seed = 0xdead_beef_1234_5678u64;
        for round in 0..20000 {
            let mut c = [0i16; 16];
            let n = 1 + rng(&mut seed) % 16;
            let range = [64, 512, 2048][round % 3];
            for _ in 0..n {
                c[(rng(&mut seed) % 16) as usize] = (rng(&mut seed) % (2 * range) as u64) as i16 - range as i16;
            }
            let pred: Vec<u8> = (0..4 * 9).map(|_| (rng(&mut seed) % 256) as u8).collect();
            let (mut a, mut b) = (pred.clone(), pred.clone());
            force_scalar(true);
            idct_add(&mut a, 2, 9, &c);
            force_scalar(false);
            idct_add(&mut b, 2, 9, &c);
            assert_eq!(a, b, "round {round}, {c:?}");
        }
    }

    #[test]
    fn the_vector_intra_prediction_matches_the_scalar_one() {
        if current() < 2 {
            return;
        }
        let mut seed = 0x7777_1111_3333_9999u64;
        let s = 40;
        for round in 0..4000 {
            let img: Vec<u8> = (0..s * 20).map(|_| (rng(&mut seed) % 256) as u8).collect();
            let n = if round % 2 == 0 { 16 } else { 8 };
            let mode = (round / 2 % 4) as u8;
            let (above, left) = (round % 3 != 0, round % 5 != 0);
            let (mut a, mut b) = (img.clone(), img.clone());
            force_scalar(true);
            predict_block(&mut a, s + 1, s, n, mode, above, left);
            force_scalar(false);
            predict_block(&mut b, s + 1, s, n, mode, above, left);
            assert_eq!(a, b, "round {round}, n {n}, mode {mode}");
        }
    }

    #[test]
    fn the_paired_transforms_match_one_block_at_a_time() {
        if current() < 2 {
            return;
        }
        let mut seed = 0x5151_7272_9393_b4b4u64;
        for round in 0..20000 {
            let mut c = [[0i16; 16]; 2];
            let range = [64, 512, 2048][round % 3];
            for blk in c.iter_mut() {
                // a third of the blocks hold a DC alone (the paired transform must give dc_add's result for them)
                let n = if rng(&mut seed).is_multiple_of(3) { 0 } else { 1 + rng(&mut seed) % 16 };
                blk[0] = (rng(&mut seed) % (2 * range) as u64) as i16 - range as i16;
                for _ in 0..n {
                    blk[(rng(&mut seed) % 16) as usize] = (rng(&mut seed) % (2 * range) as u64) as i16 - range as i16;
                }
            }
            let pred: Vec<u8> = (0..4 * 13).map(|_| (rng(&mut seed) % 256) as u8).collect();
            let (mut a, mut b, mut d1, mut d2) = (pred.clone(), pred.clone(), pred.clone(), pred.clone());
            force_scalar(true);
            for (k, blk) in c.iter().enumerate() {
                if blk[1..].iter().all(|&v| v == 0) {
                    recon::dc_add(&mut a, 1 + 4 * k, 13, blk[0]);
                } else {
                    recon::idct_add(&mut a, 1 + 4 * k, 13, blk);
                }
                recon::dc_add(&mut d1, 1 + 4 * k, 13, blk[0]);
            }
            force_scalar(false);
            idct_add2(&mut b, 1, 13, &c[0], &c[1]);
            dc_add2(&mut d2, 1, 13, c[0][0], c[1][0]);
            assert_eq!(a, b, "round {round}, {c:?}");
            assert_eq!(d1, d2, "dc, round {round}");
        }
    }

    #[test]
    fn the_vector_six_tap_filter_matches_the_scalar_one() {
        if current() < 3 {
            return;
        }
        let mut seed = 0x0bad_cafe_f00d_1234u64;
        let s = 48;
        for round in 0..4000 {
            let src: Vec<u8> = (0..s * 48).map(|_| (rng(&mut seed) % 256) as u8).collect();
            let w = [4, 8, 16][round % 3];
            let (mx, my) = ((rng(&mut seed) % 8) as usize, (rng(&mut seed) % 8) as usize);
            if mx | my == 0 {
                continue;
            }
            let so = 8 * s + 8;
            let (mut a, mut b) = (vec![0u8; 16 * 20], vec![0u8; 16 * 20]);
            force_scalar(true);
            predict_inter(&mut a, 17, 18, &src, so, s, w, w, mx, my, false);
            force_scalar(false);
            predict_inter(&mut b, 17, 18, &src, so, s, w, w, mx, my, false);
            assert_eq!(a, b, "round {round}, {w}x{w} at ({mx}, {my})");
        }
    }
}
