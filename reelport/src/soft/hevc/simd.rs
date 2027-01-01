//! Which vector instructions the hot loops may use, picked once at run time, and the loops themselves.
//!
//! Every kernel has a plain Rust version, the reference (built for the baseline every x86-64 has). The
//! interpolation filters have their own SSE2 and AVX2 versions (multiply-add of sample pairs, 8 or 16 samples at
//! a time); the other loops are the plain version built a second time for AVX2. All of them give the same numbers
//! (the tests below compare them on random blocks). REELPORT_HEVC_SIMD=0 keeps the plain versions, =1 stops at
//! SSE2 (to compare them).

use super::inter::{CHROMA_FILTER, LUMA_FILTER};
use std::sync::OnceLock;

/// 0: plain Rust, 1: SSE2, 2: AVX2.
pub fn level() -> u8 {
    static LEVEL: OnceLock<u8> = OnceLock::new();
    *LEVEL.get_or_init(|| {
        let asked = std::env::var("REELPORT_HEVC_SIMD").ok();
        if asked.as_deref() == Some("0") {
            return 0;
        }
        #[cfg(target_arch = "x86_64")]
        {
            if asked.as_deref() != Some("1") && std::arch::is_x86_feature_detected!("avx2") {
                return 2;
            }
            1
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            0
        }
    })
}

pub fn avx2() -> bool {
    level() >= 2
}

/// The 8-tap luma interpolation of a bw x bh block (8.5.3.3.3.1): `view` holds the reference samples from 3 columns
/// left and 3 rows above the block (stride `vs`); `out` gets predSamplesLX (bw a row), `tmp` holds the horizontal
/// pass of the two-dimensional case. shift1 = BitDepth - 8.
#[allow(clippy::too_many_arguments)]
pub fn filter8(view: &[u16], vs: usize, fx: usize, fy: usize, bw: usize, bh: usize, shift1: u32, out: &mut [i16], tmp: &mut [i16]) {
    interp(view, vs, fx & 3, fy & 3, 3, bw, bh, shift1, out, tmp)
}

/// The 4-tap chroma interpolation (8.5.3.3.3.2), as filter8 with one column and row of margin.
#[allow(clippy::too_many_arguments)]
pub fn filter4(view: &[u16], vs: usize, fx: usize, fy: usize, bw: usize, bh: usize, shift1: u32, out: &mut [i16], tmp: &mut [i16]) {
    interp(view, vs, fx & 7, fy & 7, 1, bw, bh, shift1, out, tmp)
}

#[allow(clippy::too_many_arguments)]
fn interp(view: &[u16], vs: usize, fx: usize, fy: usize, half: usize, bw: usize, bh: usize, shift1: u32, out: &mut [i16], tmp: &mut [i16]) {
    let taps = 2 * half + 2;
    // what the passes read and write, checked once (the vector loops read no further)
    assert!(bw > 0 && bh > 0 && vs >= bw + taps - 1 && view.len() >= (bh + taps - 2) * vs + bw + taps - 1, "an interpolation block outside its samples");
    assert!(out.len() >= bw * bh && tmp.len() >= (bh + taps - 1) * bw, "an interpolation block bigger than its scratch space");
    #[cfg(target_arch = "x86_64")]
    if level() > 0 {
        let (cx, cy) = coefficients(half, fx, fy);
        // SAFETY: the sizes were checked above; SSE2 is always there on x86-64, AVX2 only when level() says so
        unsafe { x86::interp(view.as_ptr() as *const i16, vs, &cx[..taps], &cy[..taps], fx, fy, half, bw, bh, shift1, out.as_mut_ptr(), tmp.as_mut_ptr(), level() >= 2) };
        return;
    }
    if half == 3 {
        filter8_ref(view, vs, fx, fy, bw, bh, shift1, out, tmp)
    } else {
        filter4_ref(view, vs, fx, fy, bw, bh, shift1, out, tmp)
    }
}

#[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
fn coefficients(half: usize, fx: usize, fy: usize) -> ([i32; 8], [i32; 8]) {
    if half == 3 {
        (LUMA_FILTER[fx], LUMA_FILTER[fy])
    } else {
        let pad = |c: [i32; 4]| [c[0], c[1], c[2], c[3], 0, 0, 0, 0];
        (pad(CHROMA_FILTER[fx]), pad(CHROMA_FILTER[fy]))
    }
}

/// filter8 in plain Rust: the reference.
#[allow(clippy::too_many_arguments)]
pub fn filter8_ref(view: &[u16], vs: usize, fx: usize, fy: usize, bw: usize, bh: usize, shift1: u32, out: &mut [i16], tmp: &mut [i16]) {
    let cx = LUMA_FILTER[fx & 3];
    let cy = LUMA_FILTER[fy & 3];
    let shift3 = 6 - shift1;
    match (fx, fy) {
        (0, 0) => {
            for j in 0..bh {
                let r = &view[(j + 3) * vs + 3..(j + 3) * vs + 3 + bw];
                let o = &mut out[j * bw..j * bw + bw];
                for (d, &s) in o.iter_mut().zip(r) {
                    *d = (s << shift3) as i16;
                }
            }
        }
        (_, 0) => {
            for j in 0..bh {
                let r = &view[(j + 3) * vs..(j + 3) * vs + bw + 7];
                let o = &mut out[j * bw..j * bw + bw];
                hpass8(r, &cx, shift1, o);
            }
        }
        (0, _) => {
            for j in 0..bh {
                let o = &mut out[j * bw..j * bw + bw];
                let rows: [&[u16]; 8] = std::array::from_fn(|k| &view[(j + k) * vs + 3..(j + k) * vs + 3 + bw]);
                for i in 0..bw {
                    let mut s = 0i32;
                    for k in 0..8 {
                        s += cy[k] * rows[k][i] as i32;
                    }
                    o[i] = (s >> shift1) as i16;
                }
            }
        }
        _ => {
            let th = bh + 7;
            for j in 0..th {
                let r = &view[j * vs..j * vs + bw + 7];
                hpass8(r, &cx, shift1, &mut tmp[j * bw..j * bw + bw]);
            }
            for j in 0..bh {
                let o = &mut out[j * bw..j * bw + bw];
                let rows: [&[i16]; 8] = std::array::from_fn(|k| &tmp[(j + k) * bw..(j + k) * bw + bw]);
                for i in 0..bw {
                    let mut s = 0i32;
                    for k in 0..8 {
                        s += cy[k] * rows[k][i] as i32;
                    }
                    o[i] = (s >> 6) as i16;
                }
            }
        }
    }
}

fn hpass8(r: &[u16], c: &[i32; 8], shift: u32, o: &mut [i16]) {
    for (i, d) in o.iter_mut().enumerate() {
        let s = &r[i..i + 8];
        let mut v = 0i32;
        for k in 0..8 {
            v += c[k] * s[k] as i32;
        }
        *d = (v >> shift) as i16;
    }
}

/// filter4 in plain Rust: the reference.
#[allow(clippy::too_many_arguments)]
pub fn filter4_ref(view: &[u16], vs: usize, fx: usize, fy: usize, bw: usize, bh: usize, shift1: u32, out: &mut [i16], tmp: &mut [i16]) {
    let cx = CHROMA_FILTER[fx & 7];
    let cy = CHROMA_FILTER[fy & 7];
    let shift3 = 6 - shift1;
    let hpass = |r: &[u16], o: &mut [i16]| {
        for (i, d) in o.iter_mut().enumerate() {
            let s = &r[i..i + 4];
            *d = ((cx[0] * s[0] as i32 + cx[1] * s[1] as i32 + cx[2] * s[2] as i32 + cx[3] * s[3] as i32) >> shift1) as i16;
        }
    };
    match (fx, fy) {
        (0, 0) => {
            for j in 0..bh {
                let r = &view[(j + 1) * vs + 1..(j + 1) * vs + 1 + bw];
                for (d, &s) in out[j * bw..j * bw + bw].iter_mut().zip(r) {
                    *d = (s << shift3) as i16;
                }
            }
        }
        (_, 0) => {
            for j in 0..bh {
                hpass(&view[(j + 1) * vs..(j + 1) * vs + bw + 3], &mut out[j * bw..j * bw + bw]);
            }
        }
        (0, _) => {
            for j in 0..bh {
                let rows: [&[u16]; 4] = std::array::from_fn(|k| &view[(j + k) * vs + 1..(j + k) * vs + 1 + bw]);
                let o = &mut out[j * bw..j * bw + bw];
                for i in 0..bw {
                    let s = cy[0] * rows[0][i] as i32 + cy[1] * rows[1][i] as i32 + cy[2] * rows[2][i] as i32 + cy[3] * rows[3][i] as i32;
                    o[i] = (s >> shift1) as i16;
                }
            }
        }
        _ => {
            for j in 0..bh + 3 {
                hpass(&view[j * vs..j * vs + bw + 3], &mut tmp[j * bw..j * bw + bw]);
            }
            for j in 0..bh {
                let rows: [&[i16]; 4] = std::array::from_fn(|k| &tmp[(j + k) * bw..(j + k) * bw + bw]);
                let o = &mut out[j * bw..j * bw + bw];
                for i in 0..bw {
                    let s = cy[0] * rows[0][i] as i32 + cy[1] * rows[1][i] as i32 + cy[2] * rows[2][i] as i32 + cy[3] * rows[3][i] as i32;
                    o[i] = (s >> 6) as i16;
                }
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use std::arch::x86_64::*;

    /// Two coefficients as the pair a multiply-add of interleaved samples takes.
    fn pair(a: i32, b: i32) -> i32 {
        ((a as u16 as u32) | ((b as u16 as u32) << 16)) as i32
    }

    /// One separable pass: dst[j * ds + i] = (sum of c[k] * src[j * ss + i + k * step]) >> shift, for j < rows and
    /// i < w, 16 samples at a time with AVX2. Samples are below 2^10 and the sums fit 16 bits after the shift, as the
    /// standard's intermediate ranges say (the pack saturates where a plain cast would wrap; neither happens).
    ///
    /// # Safety
    /// AVX2 must be present; every sample named must be readable and the destination writable.
    #[target_feature(enable = "avx2")]
    #[allow(clippy::too_many_arguments)]
    unsafe fn pass_avx2(src: *const i16, ss: usize, step: usize, c: &[i32], shift: i32, rows: usize, w: usize, dst: *mut i16, ds: usize) {
        let np = c.len() / 2;
        let mut c16 = [_mm256_setzero_si256(); 4];
        let mut c8 = [_mm_setzero_si128(); 4];
        for k in 0..np {
            c16[k] = _mm256_set1_epi32(pair(c[2 * k], c[2 * k + 1]));
            c8[k] = _mm_set1_epi32(pair(c[2 * k], c[2 * k + 1]));
        }
        let sh = _mm_cvtsi32_si128(shift);
        for j in 0..rows {
            let s = src.add(j * ss);
            let d = dst.add(j * ds);
            let mut i = 0;
            while i + 16 <= w {
                let mut lo = _mm256_setzero_si256();
                let mut hi = _mm256_setzero_si256();
                for k in 0..np {
                    let a = _mm256_loadu_si256(s.add(i + 2 * k * step) as *const __m256i);
                    let b = _mm256_loadu_si256(s.add(i + (2 * k + 1) * step) as *const __m256i);
                    lo = _mm256_add_epi32(lo, _mm256_madd_epi16(_mm256_unpacklo_epi16(a, b), c16[k]));
                    hi = _mm256_add_epi32(hi, _mm256_madd_epi16(_mm256_unpackhi_epi16(a, b), c16[k]));
                }
                // unpack and pack both work within 128-bit lanes, so the samples come back in order
                _mm256_storeu_si256(d.add(i) as *mut __m256i, _mm256_packs_epi32(_mm256_sra_epi32(lo, sh), _mm256_sra_epi32(hi, sh)));
                i += 16;
            }
            tail(s, step, &c8[..np], c, sh, shift, i, w, d);
        }
    }

    /// pass_avx2 with SSE2 only, 8 samples at a time.
    ///
    /// # Safety
    /// As pass_avx2, without the need for AVX2.
    #[allow(clippy::too_many_arguments)]
    unsafe fn pass_sse2(src: *const i16, ss: usize, step: usize, c: &[i32], shift: i32, rows: usize, w: usize, dst: *mut i16, ds: usize) {
        let np = c.len() / 2;
        let mut c8 = [_mm_setzero_si128(); 4];
        for k in 0..np {
            c8[k] = _mm_set1_epi32(pair(c[2 * k], c[2 * k + 1]));
        }
        let sh = _mm_cvtsi32_si128(shift);
        for j in 0..rows {
            tail(src.add(j * ss), step, &c8[..np], c, sh, shift, 0, w, dst.add(j * ds));
        }
    }

    /// The samples of one row from i on: 8 at a time, then 4, then one by one.
    #[inline(always)]
    #[allow(clippy::too_many_arguments)]
    unsafe fn tail(s: *const i16, step: usize, c8: &[__m128i], c: &[i32], sh: __m128i, shift: i32, mut i: usize, w: usize, d: *mut i16) {
        while i + 8 <= w {
            let mut lo = _mm_setzero_si128();
            let mut hi = _mm_setzero_si128();
            for (k, &cp) in c8.iter().enumerate() {
                let a = _mm_loadu_si128(s.add(i + 2 * k * step) as *const __m128i);
                let b = _mm_loadu_si128(s.add(i + (2 * k + 1) * step) as *const __m128i);
                lo = _mm_add_epi32(lo, _mm_madd_epi16(_mm_unpacklo_epi16(a, b), cp));
                hi = _mm_add_epi32(hi, _mm_madd_epi16(_mm_unpackhi_epi16(a, b), cp));
            }
            _mm_storeu_si128(d.add(i) as *mut __m128i, _mm_packs_epi32(_mm_sra_epi32(lo, sh), _mm_sra_epi32(hi, sh)));
            i += 8;
        }
        while i + 4 <= w {
            let mut lo = _mm_setzero_si128();
            for (k, &cp) in c8.iter().enumerate() {
                let a = _mm_loadl_epi64(s.add(i + 2 * k * step) as *const __m128i);
                let b = _mm_loadl_epi64(s.add(i + (2 * k + 1) * step) as *const __m128i);
                lo = _mm_add_epi32(lo, _mm_madd_epi16(_mm_unpacklo_epi16(a, b), cp));
            }
            let v = _mm_sra_epi32(lo, sh);
            _mm_storel_epi64(d.add(i) as *mut __m128i, _mm_packs_epi32(v, v));
            i += 4;
        }
        while i < w {
            let mut v = 0i32;
            for (k, &ck) in c.iter().enumerate() {
                v += ck * *s.add(i + k * step) as i32;
            }
            *d.add(i) = (v >> shift) as i16;
            i += 1;
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn pass(src: *const i16, ss: usize, step: usize, c: &[i32], shift: i32, rows: usize, w: usize, dst: *mut i16, ds: usize, wide: bool) {
        if wide {
            pass_avx2(src, ss, step, c, shift, rows, w, dst, ds)
        } else {
            pass_sse2(src, ss, step, c, shift, rows, w, dst, ds)
        }
    }

    /// filter8 (half 3) or filter4 (half 1) with vector passes; the arguments as theirs, the samples as i16.
    ///
    /// # Safety
    /// The sizes interp checks; AVX2 present when `wide`.
    #[allow(clippy::too_many_arguments)]
    pub unsafe fn interp(view: *const i16, vs: usize, cx: &[i32], cy: &[i32], fx: usize, fy: usize, half: usize, bw: usize, bh: usize, shift1: u32, out: *mut i16, tmp: *mut i16, wide: bool) {
        let s1 = shift1 as i32;
        match (fx, fy) {
            (0, 0) => {
                let shift3 = 6 - shift1;
                for j in 0..bh {
                    let r = std::slice::from_raw_parts(view.add((j + half) * vs + half) as *const u16, bw);
                    let o = std::slice::from_raw_parts_mut(out.add(j * bw), bw);
                    for (d, &v) in o.iter_mut().zip(r) {
                        *d = (v << shift3) as i16;
                    }
                }
            }
            (_, 0) => pass(view.add(half * vs), vs, 1, cx, s1, bh, bw, out, bw, wide),
            (0, _) => pass(view.add(half), vs, vs, cy, s1, bh, bw, out, bw, wide),
            _ => {
                pass(view, vs, 1, cx, s1, bh + 2 * half + 1, bw, tmp, bw, wide);
                pass(tmp, bw, bw, cy, 6, bh, bw, out, bw, wide);
            }
        }
    }
}

/// Default weighted prediction of one list (8-252): (predSamples + offset1) >> shift1 into the picture.
///
/// # Safety
/// `dst` must be valid for `bh` rows of `bw` samples, `stride` apart.
pub unsafe fn avg_uni(a: &[i16], bw: usize, bh: usize, bd: u32, dst: *mut u16, stride: usize) {
    #[cfg(target_arch = "x86_64")]
    if avx2() {
        return avg_uni_avx2(a, bw, bh, bd, dst, stride);
    }
    avg_uni_ref(a, bw, bh, bd, dst, stride)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn avg_uni_avx2(a: &[i16], bw: usize, bh: usize, bd: u32, dst: *mut u16, stride: usize) {
    avg_uni_ref(a, bw, bh, bd, dst, stride)
}

/// avg_uni in plain Rust: the reference.
///
/// # Safety
/// As avg_uni.
#[inline(always)]
pub unsafe fn avg_uni_ref(a: &[i16], bw: usize, bh: usize, bd: u32, dst: *mut u16, stride: usize) {
    let shift = 14 - bd;
    let off = 1i32 << (shift - 1);
    let maxv = (1i32 << bd) - 1;
    for j in 0..bh {
        let row = std::slice::from_raw_parts_mut(dst.add(j * stride), bw);
        for (d, &v) in row.iter_mut().zip(&a[j * bw..j * bw + bw]) {
            *d = ((v as i32 + off) >> shift).clamp(0, maxv) as u16;
        }
    }
}

/// Default weighted prediction of two lists (8-253): (predSamplesL0 + predSamplesL1 + offset2) >> shift2.
///
/// # Safety
/// As avg_uni.
pub unsafe fn avg_bi(a: &[i16], b: &[i16], bw: usize, bh: usize, bd: u32, dst: *mut u16, stride: usize) {
    #[cfg(target_arch = "x86_64")]
    if avx2() {
        return avg_bi_avx2(a, b, bw, bh, bd, dst, stride);
    }
    avg_bi_ref(a, b, bw, bh, bd, dst, stride)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn avg_bi_avx2(a: &[i16], b: &[i16], bw: usize, bh: usize, bd: u32, dst: *mut u16, stride: usize) {
    avg_bi_ref(a, b, bw, bh, bd, dst, stride)
}

/// avg_bi in plain Rust: the reference.
///
/// # Safety
/// As avg_uni.
#[inline(always)]
pub unsafe fn avg_bi_ref(a: &[i16], b: &[i16], bw: usize, bh: usize, bd: u32, dst: *mut u16, stride: usize) {
    let shift = 15 - bd;
    let off = 1i32 << (shift - 1);
    let maxv = (1i32 << bd) - 1;
    for j in 0..bh {
        let row = std::slice::from_raw_parts_mut(dst.add(j * stride), bw);
        let (ra, rb) = (&a[j * bw..j * bw + bw], &b[j * bw..j * bw + bw]);
        for ((d, &x), &y) in row.iter_mut().zip(ra).zip(rb) {
            *d = ((x as i32 + y as i32 + off) >> shift).clamp(0, maxv) as u16;
        }
    }
}

/// Explicit weighted prediction of one list (8-265): ((predSamples * w + 2^(log2WD - 1)) >> log2WD) + o, or
/// predSamples * w + o when log2WD is 0.
///
/// # Safety
/// As avg_uni.
#[allow(clippy::too_many_arguments)]
pub unsafe fn weighted_uni(a: &[i16], bw: usize, bh: usize, bd: u32, w: i32, o: i32, log2wd: i32, dst: *mut u16, stride: usize) {
    #[cfg(target_arch = "x86_64")]
    if avx2() {
        return weighted_uni_avx2(a, bw, bh, bd, w, o, log2wd, dst, stride);
    }
    weighted_uni_ref(a, bw, bh, bd, w, o, log2wd, dst, stride)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn weighted_uni_avx2(a: &[i16], bw: usize, bh: usize, bd: u32, w: i32, o: i32, log2wd: i32, dst: *mut u16, stride: usize) {
    weighted_uni_ref(a, bw, bh, bd, w, o, log2wd, dst, stride)
}

/// weighted_uni in plain Rust: the reference.
///
/// # Safety
/// As avg_uni.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub unsafe fn weighted_uni_ref(a: &[i16], bw: usize, bh: usize, bd: u32, w: i32, o: i32, log2wd: i32, dst: *mut u16, stride: usize) {
    let maxv = (1i32 << bd) - 1;
    // the rounding term is 0 when log2WD is 0, which makes the two formulas one
    let round = (1i32 << log2wd) >> 1;
    for j in 0..bh {
        let row = std::slice::from_raw_parts_mut(dst.add(j * stride), bw);
        for (d, &v) in row.iter_mut().zip(&a[j * bw..j * bw + bw]) {
            *d = (((v as i32 * w + round) >> log2wd) + o).clamp(0, maxv) as u16;
        }
    }
}

/// Explicit weighted prediction of two lists (8-266): (predSamplesL0 * w0 + predSamplesL1 * w1 +
/// ((o0 + o1 + 1) << log2WD)) >> (log2WD + 1).
///
/// # Safety
/// As avg_uni.
#[allow(clippy::too_many_arguments)]
pub unsafe fn weighted_bi(a: &[i16], b: &[i16], bw: usize, bh: usize, bd: u32, w: [i32; 2], o: [i32; 2], log2wd: i32, dst: *mut u16, stride: usize) {
    #[cfg(target_arch = "x86_64")]
    if avx2() {
        return weighted_bi_avx2(a, b, bw, bh, bd, w, o, log2wd, dst, stride);
    }
    weighted_bi_ref(a, b, bw, bh, bd, w, o, log2wd, dst, stride)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn weighted_bi_avx2(a: &[i16], b: &[i16], bw: usize, bh: usize, bd: u32, w: [i32; 2], o: [i32; 2], log2wd: i32, dst: *mut u16, stride: usize) {
    weighted_bi_ref(a, b, bw, bh, bd, w, o, log2wd, dst, stride)
}

/// weighted_bi in plain Rust: the reference.
///
/// # Safety
/// As avg_uni.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub unsafe fn weighted_bi_ref(a: &[i16], b: &[i16], bw: usize, bh: usize, bd: u32, w: [i32; 2], o: [i32; 2], log2wd: i32, dst: *mut u16, stride: usize) {
    let maxv = (1i32 << bd) - 1;
    let add = (o[0] + o[1] + 1) << log2wd;
    for j in 0..bh {
        let row = std::slice::from_raw_parts_mut(dst.add(j * stride), bw);
        let (ra, rb) = (&a[j * bw..j * bw + bw], &b[j * bw..j * bw + bw]);
        for ((d, &x), &y) in row.iter_mut().zip(ra).zip(rb) {
            *d = ((x as i32 * w[0] + y as i32 * w[1] + add) >> (log2wd + 1)).clamp(0, maxv) as u16;
        }
    }
}

/// SAO edge offset (8.7.3.2) of a run of samples none of whose neighbours is left out: each sample of `s` against
/// its neighbours in `a` and `b` (the same run moved by the class's offsets), the result into `d`. `off` holds
/// SaoOffsetVal for edgeIdx 1 to 4.
pub fn sao_edge_run(s: &[u16], a: &[u16], b: &[u16], d: &mut [u16], off: [i16; 4], maxv: i16) {
    #[cfg(target_arch = "x86_64")]
    if avx2() {
        // SAFETY: AVX2 is present (checked at run time)
        return unsafe { sao_edge_run_avx2(s, a, b, d, off, maxv) };
    }
    sao_edge_run_ref(s, a, b, d, off, maxv)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn sao_edge_run_avx2(s: &[u16], a: &[u16], b: &[u16], d: &mut [u16], off: [i16; 4], maxv: i16) {
    sao_edge_run_ref(s, a, b, d, off, maxv)
}

/// sao_edge_run in plain Rust: the reference. edgeIdx = 2 + Sign(v - a) + Sign(v - b), with 0, 1 and 2 turned into
/// 1, 2 and 0: a sum of the signs of -2, -1, 1 or 2 takes the offset of edgeIdx 1 to 4, a sum of 0 none.
#[inline(always)]
pub fn sao_edge_run_ref(s: &[u16], a: &[u16], b: &[u16], d: &mut [u16], off: [i16; 4], maxv: i16) {
    let n = s.len().min(a.len()).min(b.len()).min(d.len());
    let (s, a, b, d) = (&s[..n], &a[..n], &b[..n], &mut d[..n]);
    for i in 0..n {
        let (v, x, y) = (s[i] as i16, a[i] as i16, b[i] as i16);
        let e = (v > x) as i16 - (v < x) as i16 + (v > y) as i16 - (v < y) as i16;
        let o = if e == -2 {
            off[0]
        } else if e == -1 {
            off[1]
        } else if e == 1 {
            off[2]
        } else if e == 2 {
            off[3]
        } else {
            0
        };
        d[i] = (v + o).clamp(0, maxv) as u16;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A small deterministic generator (xorshift).
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    /// Every width the standard's blocks have, every fraction, 8 and 10 bits: the vector passes (SSE2 and, where
    /// the processor has it, AVX2) give the reference's numbers, on samples at the extremes and random ones.
    #[test]
    fn interpolation_matches_the_reference() {
        let mut r = Rng(0x9e37_79b9_7f4a_7c15);
        let mut checked = 0;
        for &(half, ws) in &[(3usize, &[4usize, 8, 12, 16, 24, 32, 48, 64][..]), (1, &[2, 4, 6, 8, 12, 16, 24, 32][..])] {
            let taps = 2 * half + 2;
            let fracs = if half == 3 { 4 } else { 8 };
            for &bw in ws {
                for &bh in &[2usize, 4, 8, 16, 64] {
                    for bd in [8u32, 10] {
                        let vs = bw + taps - 1 + r.below(5) as usize;
                        let len = (bh + taps - 1) * vs;
                        let extreme = r.below(3) == 0;
                        let view: Vec<u16> = (0..len).map(|_| if extreme { (r.below(2) as u16) * ((1 << bd) - 1) } else { r.below(1 << bd) as u16 }).collect();
                        for fx in 0..fracs {
                            for fy in 0..fracs {
                                let mut want = vec![0i16; bw * bh];
                                let mut tmp = vec![0i16; (bh + taps - 1) * bw];
                                if half == 3 {
                                    filter8_ref(&view, vs, fx, fy, bw, bh, bd - 8, &mut want, &mut tmp);
                                } else {
                                    filter4_ref(&view, vs, fx, fy, bw, bh, bd - 8, &mut want, &mut tmp);
                                }
                                #[cfg(target_arch = "x86_64")]
                                for wide in [false, true] {
                                    if wide && !std::arch::is_x86_feature_detected!("avx2") {
                                        continue;
                                    }
                                    let (cx, cy) = coefficients(half, fx, fy);
                                    let mut got = vec![0i16; bw * bh];
                                    let mut tmp = vec![0i16; (bh + taps - 1) * bw];
                                    // SAFETY: the buffers have the sizes interp checks
                                    unsafe { x86::interp(view.as_ptr() as *const i16, vs, &cx[..taps], &cy[..taps], fx, fy, half, bw, bh, bd - 8, got.as_mut_ptr(), tmp.as_mut_ptr(), wide) };
                                    assert_eq!(got, want, "taps {taps}, {bw}x{bh}, {bd} bits, fraction ({fx}, {fy}), avx2 {wide}");
                                    checked += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
        #[cfg(target_arch = "x86_64")]
        assert!(checked > 1000, "{checked}");
        let _ = checked;
    }

    /// The weighted predictions and SAO's edge offsets: the AVX2 builds give the reference's numbers.
    #[test]
    fn weighted_prediction_and_sao_match_the_reference() {
        let mut r = Rng(0x2545_f491_4f6c_dd1d);
        for _ in 0..200 {
            let bd = if r.below(2) == 0 { 8 } else { 10 };
            let (bw, bh) = ([4usize, 8, 12, 16, 24, 32, 48, 64][r.below(8) as usize], 1 + r.below(16) as usize);
            let a: Vec<i16> = (0..bw * bh).map(|_| r.below(1 << 15) as i16 - 8192).collect();
            let b: Vec<i16> = (0..bw * bh).map(|_| r.below(1 << 15) as i16 - 8192).collect();
            let w = [r.below(256) as i32 - 128, r.below(256) as i32 - 128];
            let o = [r.below(256) as i32 - 128, r.below(256) as i32 - 128];
            let log2wd = (14 - bd as i32) + r.below(8) as i32;
            let stride = bw + 3;
            let run = |f: &dyn Fn(*mut u16)| {
                let mut d = vec![7u16; stride * bh];
                f(d.as_mut_ptr());
                d
            };
            // SAFETY: d holds bh rows of `stride` >= bw samples
            unsafe {
                assert_eq!(run(&|d| avg_uni(&a, bw, bh, bd, d, stride)), run(&|d| avg_uni_ref(&a, bw, bh, bd, d, stride)));
                assert_eq!(run(&|d| avg_bi(&a, &b, bw, bh, bd, d, stride)), run(&|d| avg_bi_ref(&a, &b, bw, bh, bd, d, stride)));
                assert_eq!(run(&|d| weighted_uni(&a, bw, bh, bd, w[0], o[0], log2wd, d, stride)), run(&|d| weighted_uni_ref(&a, bw, bh, bd, w[0], o[0], log2wd, d, stride)));
                assert_eq!(run(&|d| weighted_uni(&a, bw, bh, bd, w[0], o[0], 0, d, stride)), run(&|d| weighted_uni_ref(&a, bw, bh, bd, w[0], o[0], 0, d, stride)));
                assert_eq!(run(&|d| weighted_bi(&a, &b, bw, bh, bd, w, o, log2wd, d, stride)), run(&|d| weighted_bi_ref(&a, &b, bw, bh, bd, w, o, log2wd, d, stride)));
            }
            let maxv = ((1 << bd) - 1) as i16;
            let n = bw * bh;
            let s: Vec<u16> = (0..n).map(|_| r.below(1 << bd) as u16).collect();
            // neighbours often equal to the sample, so every edge class shows up
            let near = |r: &mut Rng, v: u16| if r.below(3) == 0 { v } else { r.below(1 << bd) as u16 };
            let x: Vec<u16> = s.iter().map(|&v| near(&mut r, v)).collect();
            let y: Vec<u16> = s.iter().map(|&v| near(&mut r, v)).collect();
            let off = [r.below(63) as i16 - 31, r.below(63) as i16 - 31, r.below(63) as i16 - 31, r.below(63) as i16 - 31];
            let (mut d1, mut d2) = (vec![0u16; n], vec![0u16; n]);
            sao_edge_run(&s, &x, &y, &mut d1, off, maxv);
            sao_edge_run_ref(&s, &x, &y, &mut d2, off, maxv);
            assert_eq!(d1, d2);
            // the plain version against 8.7.3.2 written out sample by sample
            for i in 0..n {
                let (v, a, b) = (s[i] as i32, x[i] as i32, y[i] as i32);
                let e = match 2 + (v - a).signum() + (v - b).signum() {
                    0 => 1,
                    1 => 2,
                    2 => 0,
                    e => e,
                } as usize;
                let want = if e == 0 { v } else { (v + off[e - 1] as i32).clamp(0, maxv as i32) };
                assert_eq!(d2[i] as i32, want);
            }
        }
    }
}
