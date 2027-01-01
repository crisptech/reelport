//! Vector versions of the VP9 sample loops, picked at run time: the loop filter on SSE2 (part of x86-64's baseline,
//! so always there), the interpolation filters on AVX2 where the processor has it. The scalar versions in `filter`
//! and `recon` stay the reference (or run when forced: tests and measuring compare them); the vector code gives
//! exactly their results, for 8 and 10 bits (the tests below check that on random input).
//!
//! Both kernels work on 16-bit lanes: 10-bit samples and every intermediate sum of the filters fit, and the products
//! of the interpolation taps are taken to 32 bits (`madd`), so nothing saturates.

use super::filter::Strength;
use super::Pixel;
use std::sync::atomic::{AtomicU8, Ordering};

/// 0 not decided yet, 1 scalar, 2 SSE2, 4 SSE2 and AVX2.
static LEVEL: AtomicU8 = AtomicU8::new(0);

/// Forces the scalar versions (tests and measuring).
pub fn force_scalar(on: bool) {
    LEVEL.store(if on { 1 } else { 0 }, Ordering::Relaxed);
}

/// Caps the level (2: SSE2 only).
pub fn force_at_most(level: u8) {
    LEVEL.store(detect().min(level), Ordering::Relaxed);
}

fn detect() -> u8 {
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            4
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
        2 => "sse2",
        _ => "scalar",
    }
}

/// The loop filter of one run (as `filter::filter_run`), on SSE2 where it can be.
///
/// # Safety
/// As `filter::filter_run`; the vector version also reads (and writes back unchanged) all 8 samples either side of
/// the edge for each of the 8 positions along it, which must be inside the plane and its border.
#[allow(clippy::too_many_arguments)]
#[inline]
pub unsafe fn filter_run<P: Pixel>(p: *mut P, along: isize, across: isize, n: usize, size: u8, s: Strength, bd: u32) {
    #[cfg(target_arch = "x86_64")]
    if current() >= 2 && (along == 1 || across == 1) {
        x86::filter_run(p, along, across, n, size, s, bd);
        return;
    }
    super::filter::filter_run(p, along, across, n, size, s, bd)
}

/// The loop filter of a run of up to 16 positions with one size and strength (as two runs of 8), 16 at once on AVX2.
///
/// # Safety
/// As `filter_run` for both halves; the vector version reads (and writes back unchanged) all 16 positions.
#[allow(clippy::too_many_arguments)]
#[inline]
pub unsafe fn filter_run16<P: Pixel>(p: *mut P, along: isize, across: isize, n: usize, size: u8, s: Strength, bd: u32) {
    #[cfg(target_arch = "x86_64")]
    if current() >= 4 && (along == 1 || across == 1) {
        x86::filter_run16(p, along, across, n, size, s, bd);
        return;
    }
    filter_run(p, along, across, n.min(8), size, s, bd);
    if n > 8 {
        filter_run(p.offset(8 * along), along, across, n - 8, size, s, bd);
    }
}

/// The two-pass interpolation of an unscaled block (as `recon::predict_unscaled`), on AVX2 for widths of 8 and up.
///
/// # Safety
/// As `recon::predict_unscaled`.
#[allow(clippy::too_many_arguments)]
#[inline]
pub unsafe fn predict_unscaled<P: Pixel>(dst: *mut P, dstride: usize, src: *const P, stride: usize, fx: usize, fy: usize, w: usize, h: usize, filter: usize, max: i32) {
    #[cfg(target_arch = "x86_64")]
    if current() >= 4 && w >= 4 && (fx | fy) != 0 {
        x86::predict_unscaled(dst, dstride, src, stride, fx, fy, w, h, filter, max);
        return;
    }
    super::recon::predict_unscaled(dst, dstride, src, stride, fx, fy, w, h, filter, max)
}

/// Compound prediction's average (as `recon::average`), on SSE2.
///
/// # Safety
/// As `recon::average`.
#[inline]
pub unsafe fn average<P: Pixel>(dst: *mut P, dstride: usize, src: *const P, sstride: usize, w: usize, h: usize) {
    #[cfg(target_arch = "x86_64")]
    if current() >= 2 && w * std::mem::size_of::<P>() >= 8 {
        x86::average(dst, dstride, src, sstride, w, h);
        return;
    }
    super::recon::average(dst, dstride, src, sstride, w, h)
}

/// The 2D inverse transform (as `recon::inverse_transform`), eight rows or columns at a time on AVX2 for 8-bit
/// streams from 8x8 up (their values fit 32-bit lanes: see `recon::Lanes`).
#[allow(clippy::too_many_arguments)]
#[inline]
pub fn inverse_transform(coef: &[i32], res: &mut [i32], n: u32, tx_type: u8, lossless: bool, rows: usize, bd: u32) {
    #[cfg(target_arch = "x86_64")]
    if current() >= 4 && bd == 8 && !lossless && n >= 3 && coef.len() >= 1 << (2 * n) && res.len() >= 1 << (2 * n) {
        // SAFETY: AVX2 is there (checked at run time); both hold the n0 x n0 block (checked above)
        unsafe { x86::inverse_transform(coef, res, n, tx_type, rows) };
        return;
    }
    super::recon::inverse_transform(coef, res, n, tx_type, lossless, rows)
}

/// Adds a residue to the predicted samples and clips (as `recon::add_residue`), 8 samples at a time on SSE2.
///
/// # Safety
/// As `recon::add_residue`.
#[inline]
pub unsafe fn add_residue<P: Pixel>(dst: *mut P, stride: usize, res: &[i32], n0: usize, max: i32) {
    #[cfg(target_arch = "x86_64")]
    if current() >= 2 && n0 >= 8 && res.len() >= n0 * n0 {
        x86::add_residue(dst, stride, res, n0, max);
        return;
    }
    super::recon::add_residue(dst, stride, res, n0, max)
}

/// Adds one value to every sample of a block and clips (as `recon::add_value`), on SSE2.
///
/// # Safety
/// As `recon::add_value`.
#[inline]
pub unsafe fn add_value<P: Pixel>(dst: *mut P, stride: usize, v: i32, n0: usize, max: i32) {
    #[cfg(target_arch = "x86_64")]
    if current() >= 2 && n0 >= 8 {
        x86::add_value(dst, stride, v, n0, max);
        return;
    }
    super::recon::add_value(dst, stride, v, n0, max)
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::super::filter::Strength;
    use super::super::recon::{self, Lanes};
    use super::super::tables::SUBPEL_FILTERS;
    use super::super::{Pixel, TX_16X16, TX_8X8};
    use std::arch::x86_64::*;

    /// 8 samples from `p` (u8 or u16) as 16-bit lanes.
    #[inline(always)]
    unsafe fn load8<P: Pixel>(p: *const P) -> __m128i {
        if std::mem::size_of::<P>() == 1 {
            _mm_unpacklo_epi8(_mm_loadl_epi64(p as *const __m128i), _mm_setzero_si128())
        } else {
            _mm_loadu_si128(p as *const __m128i)
        }
    }

    #[inline(always)]
    unsafe fn store8<P: Pixel>(p: *mut P, v: __m128i) {
        if std::mem::size_of::<P>() == 1 {
            _mm_storel_epi64(p as *mut __m128i, _mm_packus_epi16(v, v));
        } else {
            _mm_storeu_si128(p as *mut __m128i, v);
        }
    }

    #[inline(always)]
    unsafe fn absd(a: __m128i, b: __m128i) -> __m128i {
        _mm_max_epi16(_mm_sub_epi16(a, b), _mm_sub_epi16(b, a))
    }

    #[inline(always)]
    unsafe fn sel(m: __m128i, a: __m128i, b: __m128i) -> __m128i {
        _mm_or_si128(_mm_and_si128(m, a), _mm_andnot_si128(m, b))
    }

    /// 8 x 8 transpose of 16-bit lanes.
    #[inline(always)]
    unsafe fn transpose8(r: &mut [__m128i; 8]) {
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
        r[0] = _mm_unpacklo_epi64(b0, b4);
        r[1] = _mm_unpackhi_epi64(b0, b4);
        r[2] = _mm_unpacklo_epi64(b1, b5);
        r[3] = _mm_unpackhi_epi64(b1, b5);
        r[4] = _mm_unpacklo_epi64(b2, b6);
        r[5] = _mm_unpackhi_epi64(b2, b6);
        r[6] = _mm_unpacklo_epi64(b3, b7);
        r[7] = _mm_unpackhi_epi64(b3, b7);
    }

    /// The filter of 8.8.5 on 8 positions at once: `v[k]` holds the samples at k - 8 across the edge (p7 .. q7).
    /// Returns the lowest and highest k changed (as a range to write back).
    #[inline(always)]
    unsafe fn filter_lanes(v: &mut [__m128i; 16], n: usize, size: u8, s: Strength, bd: u32) -> (usize, usize) {
        let sh = bd - 8;
        let limit = _mm_set1_epi16((s.limit << sh) as i16);
        let blimit = _mm_set1_epi16((s.blimit << sh) as i16);
        let thresh = _mm_set1_epi16((s.thresh << sh) as i16);
        let one = _mm_set1_epi16(1 << sh);
        let (p3, p2, p1, p0, q0, q1, q2, q3) = (v[4], v[5], v[6], v[7], v[8], v[9], v[10], v[11]);
        let gt = _mm_cmpgt_epi16;
        let off_mask = _mm_or_si128(
            _mm_or_si128(_mm_or_si128(gt(absd(p3, p2), limit), gt(absd(p2, p1), limit)), _mm_or_si128(gt(absd(p1, p0), limit), gt(absd(q1, q0), limit))),
            _mm_or_si128(
                _mm_or_si128(gt(absd(q2, q1), limit), gt(absd(q3, q2), limit)),
                gt(_mm_add_epi16(_mm_slli_epi16(absd(p0, q0), 1), _mm_srai_epi16(absd(p1, q1), 1)), blimit),
            ),
        );
        // positions past the picture are left alone
        let lanes = _mm_cmpgt_epi16(_mm_set1_epi16(n as i16), _mm_setr_epi16(0, 1, 2, 3, 4, 5, 6, 7));
        let mask = _mm_andnot_si128(off_mask, lanes);
        if _mm_movemask_epi8(mask) == 0 {
            return (8, 8);
        }
        let hev = _mm_or_si128(gt(absd(p1, p0), thresh), gt(absd(q1, q0), thresh));
        let flat = if size >= TX_8X8 {
            let f = _mm_or_si128(
                _mm_or_si128(_mm_or_si128(gt(absd(p1, p0), one), gt(absd(q1, q0), one)), _mm_or_si128(gt(absd(p2, p0), one), gt(absd(q2, q0), one))),
                _mm_or_si128(gt(absd(p3, p0), one), gt(absd(q3, q0), one)),
            );
            _mm_andnot_si128(f, mask)
        } else {
            _mm_setzero_si128()
        };
        let flat2 = if size >= TX_16X16 && _mm_movemask_epi8(flat) != 0 {
            let mut f = _mm_setzero_si128();
            for j in 4..8 {
                f = _mm_or_si128(f, _mm_or_si128(gt(absd(v[7 - j], p0), one), gt(absd(v[8 + j], q0), one)));
            }
            _mm_andnot_si128(f, flat)
        } else {
            _mm_setzero_si128()
        };
        // the narrow filter (8.8.5.2)
        let lo = _mm_set1_epi16(-(1i32 << (bd - 1)) as i16);
        let hi = _mm_set1_epi16(((1i32 << (bd - 1)) - 1) as i16);
        let c = |x: __m128i| _mm_min_epi16(_mm_max_epi16(x, lo), hi);
        let off = _mm_set1_epi16((0x80 << sh) as i16);
        let ps1 = _mm_sub_epi16(p1, off);
        let ps0 = _mm_sub_epi16(p0, off);
        let qs0 = _mm_sub_epi16(q0, off);
        let qs1 = _mm_sub_epi16(q1, off);
        let f = _mm_and_si128(c(_mm_sub_epi16(ps1, qs1)), hev);
        let d = _mm_sub_epi16(qs0, ps0);
        let f = c(_mm_add_epi16(f, _mm_add_epi16(d, _mm_add_epi16(d, d))));
        let f1 = _mm_srai_epi16(c(_mm_add_epi16(f, _mm_set1_epi16(4))), 3);
        let f2 = _mm_srai_epi16(c(_mm_add_epi16(f, _mm_set1_epi16(3))), 3);
        let nq0 = _mm_add_epi16(c(_mm_sub_epi16(qs0, f1)), off);
        let np0 = _mm_add_epi16(c(_mm_add_epi16(ps0, f2)), off);
        let f3 = _mm_srai_epi16(_mm_add_epi16(f1, _mm_set1_epi16(1)), 1);
        let nq1 = sel(hev, q1, _mm_add_epi16(c(_mm_sub_epi16(qs1, f3)), off));
        let np1 = sel(hev, p1, _mm_add_epi16(c(_mm_add_epi16(ps1, f3)), off));
        let narrow = _mm_andnot_si128(flat, mask);
        let mut out = *v;
        out[6] = sel(narrow, np1, v[6]);
        out[7] = sel(narrow, np0, v[7]);
        out[8] = sel(narrow, nq0, v[8]);
        out[9] = sel(narrow, nq1, v[9]);
        let mut range = (6, 10);
        // the wide filters (8.8.5.3): 8 taps for p2..q2, 16 for p6..q6
        let wide8 = _mm_andnot_si128(flat2, flat);
        if _mm_movemask_epi8(wide8) != 0 {
            let at = |j: isize| v[(8 + j.clamp(-4, 3)) as usize];
            let mut sum = _mm_setzero_si128();
            for j in -3..=3 {
                sum = _mm_add_epi16(sum, at(-3 + j));
            }
            for i in -3..3isize {
                let t = _mm_add_epi16(_mm_add_epi16(sum, v[(8 + i) as usize]), _mm_set1_epi16(4));
                let k = (8 + i) as usize;
                out[k] = sel(wide8, _mm_srai_epi16(t, 3), out[k]);
                sum = _mm_add_epi16(_mm_sub_epi16(sum, at(i - 3)), at(i + 4));
            }
            range = (5, 11);
        }
        if _mm_movemask_epi8(flat2) != 0 {
            let at = |j: isize| v[(8 + j.clamp(-8, 7)) as usize];
            let mut sum = _mm_setzero_si128();
            for j in -7..=7 {
                sum = _mm_add_epi16(sum, at(-7 + j));
            }
            for i in -7..7isize {
                let t = _mm_add_epi16(_mm_add_epi16(sum, v[(8 + i) as usize]), _mm_set1_epi16(8));
                let k = (8 + i) as usize;
                out[k] = sel(flat2, _mm_srai_epi16(t, 4), out[k]);
                sum = _mm_add_epi16(_mm_sub_epi16(sum, at(i - 7)), at(i + 8));
            }
            range = (1, 15);
        }
        *v = out;
        range
    }

    #[allow(clippy::too_many_arguments)]
    #[target_feature(enable = "sse2")]
    pub unsafe fn filter_run<P: Pixel>(p: *mut P, along: isize, across: isize, n: usize, size: u8, s: Strength, bd: u32) {
        let mut v = [_mm_setzero_si128(); 16];
        let wide = size >= TX_16X16;
        if along == 1 {
            // a horizontal edge: each row across it is 8 samples side by side
            let (k0, k1) = if wide { (0, 16) } else { (4, 12) };
            for k in k0..k1 {
                v[k] = load8(p.offset((k as isize - 8) * across));
            }
            let (a, b) = filter_lanes(&mut v, n, size, s, bd);
            for k in a..b {
                store8(p.offset((k as isize - 8) * across), v[k]);
            }
        } else if !wide {
            // a vertical edge filtered at most 4 samples either side: 8 rows of 8 samples, transposed into lanes
            // and back
            let mut m = [_mm_setzero_si128(); 8];
            for i in 0..8 {
                m[i] = load8(p.offset(i as isize * along - 4));
            }
            transpose8(&mut m);
            v[4..12].copy_from_slice(&m);
            let (a, b) = filter_lanes(&mut v, n, size, s, bd);
            if a >= b {
                return;
            }
            m.copy_from_slice(&v[4..12]);
            transpose8(&mut m);
            for i in 0..n.min(8) {
                store8(p.offset(i as isize * along - 4), m[i]);
            }
        } else {
            // a vertical edge: 8 rows of 16 samples (8 either side), transposed into lanes and back
            let mut l = [_mm_setzero_si128(); 8];
            let mut r = [_mm_setzero_si128(); 8];
            for i in 0..8 {
                let q = p.offset(i as isize * along - 8);
                l[i] = load8(q);
                r[i] = load8(q.add(8));
            }
            transpose8(&mut l);
            transpose8(&mut r);
            v[..8].copy_from_slice(&l);
            v[8..].copy_from_slice(&r);
            let (a, b) = filter_lanes(&mut v, n, size, s, bd);
            if a >= b {
                return;
            }
            l.copy_from_slice(&v[..8]);
            r.copy_from_slice(&v[8..]);
            transpose8(&mut l);
            transpose8(&mut r);
            for i in 0..n.min(8) {
                let q = p.offset(i as isize * along - 8);
                store8(q, l[i]);
                store8(q.add(8), r[i]);
            }
        }
    }

    #[inline(always)]
    unsafe fn absd16(a: __m256i, b: __m256i) -> __m256i {
        _mm256_max_epi16(_mm256_sub_epi16(a, b), _mm256_sub_epi16(b, a))
    }

    #[inline(always)]
    unsafe fn sel16(m: __m256i, a: __m256i, b: __m256i) -> __m256i {
        _mm256_or_si256(_mm256_and_si256(m, a), _mm256_andnot_si256(m, b))
    }

    /// `filter_lanes` on 16 positions at once (AVX2).
    #[inline(always)]
    unsafe fn filter_lanes16(v: &mut [__m256i; 16], n: usize, size: u8, s: Strength, bd: u32) -> (usize, usize) {
        let sh = bd - 8;
        let limit = _mm256_set1_epi16((s.limit << sh) as i16);
        let blimit = _mm256_set1_epi16((s.blimit << sh) as i16);
        let thresh = _mm256_set1_epi16((s.thresh << sh) as i16);
        let one = _mm256_set1_epi16(1 << sh);
        let (p3, p2, p1, p0, q0, q1, q2, q3) = (v[4], v[5], v[6], v[7], v[8], v[9], v[10], v[11]);
        let gt = |a: __m256i, b: __m256i| _mm256_cmpgt_epi16(a, b);
        let or = |a: __m256i, b: __m256i| _mm256_or_si256(a, b);
        let off_mask = or(
            or(or(gt(absd16(p3, p2), limit), gt(absd16(p2, p1), limit)), or(gt(absd16(p1, p0), limit), gt(absd16(q1, q0), limit))),
            or(
                or(gt(absd16(q2, q1), limit), gt(absd16(q3, q2), limit)),
                gt(_mm256_add_epi16(_mm256_slli_epi16(absd16(p0, q0), 1), _mm256_srai_epi16(absd16(p1, q1), 1)), blimit),
            ),
        );
        // positions past the picture are left alone
        let lanes = _mm256_cmpgt_epi16(_mm256_set1_epi16(n as i16), _mm256_setr_epi16(0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15));
        let mask = _mm256_andnot_si256(off_mask, lanes);
        if _mm256_movemask_epi8(mask) == 0 {
            return (8, 8);
        }
        let hev = or(gt(absd16(p1, p0), thresh), gt(absd16(q1, q0), thresh));
        let flat = if size >= TX_8X8 {
            let f = or(or(or(gt(absd16(p1, p0), one), gt(absd16(q1, q0), one)), or(gt(absd16(p2, p0), one), gt(absd16(q2, q0), one))), or(gt(absd16(p3, p0), one), gt(absd16(q3, q0), one)));
            _mm256_andnot_si256(f, mask)
        } else {
            _mm256_setzero_si256()
        };
        let flat2 = if size >= TX_16X16 && _mm256_movemask_epi8(flat) != 0 {
            let mut f = _mm256_setzero_si256();
            for j in 4..8 {
                f = or(f, or(gt(absd16(v[7 - j], p0), one), gt(absd16(v[8 + j], q0), one)));
            }
            _mm256_andnot_si256(f, flat)
        } else {
            _mm256_setzero_si256()
        };
        // the narrow filter (8.8.5.2)
        let lo = _mm256_set1_epi16(-(1i32 << (bd - 1)) as i16);
        let hi = _mm256_set1_epi16(((1i32 << (bd - 1)) - 1) as i16);
        let c = |x: __m256i| _mm256_min_epi16(_mm256_max_epi16(x, lo), hi);
        let off = _mm256_set1_epi16((0x80 << sh) as i16);
        let ps1 = _mm256_sub_epi16(p1, off);
        let ps0 = _mm256_sub_epi16(p0, off);
        let qs0 = _mm256_sub_epi16(q0, off);
        let qs1 = _mm256_sub_epi16(q1, off);
        let f = _mm256_and_si256(c(_mm256_sub_epi16(ps1, qs1)), hev);
        let d = _mm256_sub_epi16(qs0, ps0);
        let f = c(_mm256_add_epi16(f, _mm256_add_epi16(d, _mm256_add_epi16(d, d))));
        let f1 = _mm256_srai_epi16(c(_mm256_add_epi16(f, _mm256_set1_epi16(4))), 3);
        let f2 = _mm256_srai_epi16(c(_mm256_add_epi16(f, _mm256_set1_epi16(3))), 3);
        let nq0 = _mm256_add_epi16(c(_mm256_sub_epi16(qs0, f1)), off);
        let np0 = _mm256_add_epi16(c(_mm256_add_epi16(ps0, f2)), off);
        let f3 = _mm256_srai_epi16(_mm256_add_epi16(f1, _mm256_set1_epi16(1)), 1);
        let nq1 = sel16(hev, q1, _mm256_add_epi16(c(_mm256_sub_epi16(qs1, f3)), off));
        let np1 = sel16(hev, p1, _mm256_add_epi16(c(_mm256_add_epi16(ps1, f3)), off));
        let narrow = _mm256_andnot_si256(flat, mask);
        let mut out = *v;
        out[6] = sel16(narrow, np1, v[6]);
        out[7] = sel16(narrow, np0, v[7]);
        out[8] = sel16(narrow, nq0, v[8]);
        out[9] = sel16(narrow, nq1, v[9]);
        let mut range = (6, 10);
        // the wide filters (8.8.5.3): 8 taps for p2..q2, 16 for p6..q6
        let wide8 = _mm256_andnot_si256(flat2, flat);
        if _mm256_movemask_epi8(wide8) != 0 {
            let at = |j: isize| v[(8 + j.clamp(-4, 3)) as usize];
            let mut sum = _mm256_setzero_si256();
            for j in -3..=3 {
                sum = _mm256_add_epi16(sum, at(-3 + j));
            }
            for i in -3..3isize {
                let t = _mm256_add_epi16(_mm256_add_epi16(sum, v[(8 + i) as usize]), _mm256_set1_epi16(4));
                let k = (8 + i) as usize;
                out[k] = sel16(wide8, _mm256_srai_epi16(t, 3), out[k]);
                sum = _mm256_add_epi16(_mm256_sub_epi16(sum, at(i - 3)), at(i + 4));
            }
            range = (5, 11);
        }
        if _mm256_movemask_epi8(flat2) != 0 {
            let at = |j: isize| v[(8 + j.clamp(-8, 7)) as usize];
            let mut sum = _mm256_setzero_si256();
            for j in -7..=7 {
                sum = _mm256_add_epi16(sum, at(-7 + j));
            }
            for i in -7..7isize {
                let t = _mm256_add_epi16(_mm256_add_epi16(sum, v[(8 + i) as usize]), _mm256_set1_epi16(8));
                let k = (8 + i) as usize;
                out[k] = sel16(flat2, _mm256_srai_epi16(t, 4), out[k]);
                sum = _mm256_add_epi16(_mm256_sub_epi16(sum, at(i - 7)), at(i + 8));
            }
            range = (1, 15);
        }
        *v = out;
        range
    }

    #[allow(clippy::too_many_arguments)]
    #[target_feature(enable = "avx2")]
    pub unsafe fn filter_run16<P: Pixel>(p: *mut P, along: isize, across: isize, n: usize, size: u8, s: Strength, bd: u32) {
        // each shape with loops of a fixed length (unrolled, the lanes kept in registers)
        match (along == 1, size >= TX_16X16) {
            (true, true) => horizontal16::<P, true>(p, across, n, size, s, bd),
            (true, false) => horizontal16::<P, false>(p, across, n, size, s, bd),
            (false, true) => vertical16::<P, true>(p, along, n, size, s, bd),
            (false, false) => vertical16::<P, false>(p, along, n, size, s, bd),
        }
    }

    /// A horizontal edge: each row across it is 16 samples side by side (8 rows either side when `WIDE`, else 4).
    #[inline(always)]
    unsafe fn horizontal16<P: Pixel, const WIDE: bool>(p: *mut P, across: isize, n: usize, size: u8, s: Strength, bd: u32) {
        let mut v = [_mm256_setzero_si256(); 16];
        let row = |k: usize| p.offset((k as isize - 8) * across);
        if WIDE {
            for k in 0..16 {
                v[k] = load16(row(k));
            }
        } else {
            for k in 4..12 {
                v[k] = load16(row(k));
            }
        }
        match filter_lanes16(&mut v, n, size, s, bd).0 {
            6 => {
                for k in 6..10 {
                    store16(row(k), v[k], 16);
                }
            }
            5 => {
                for k in 5..11 {
                    store16(row(k), v[k], 16);
                }
            }
            1 => {
                for k in 1..15 {
                    store16(row(k), v[k], 16);
                }
            }
            _ => {}
        }
    }

    /// A vertical edge: 16 rows, each transposed into lanes in two groups of 8 (the low and high halves), 8 samples
    /// either side of the edge when `WIDE`, else 4.
    #[inline(always)]
    unsafe fn vertical16<P: Pixel, const WIDE: bool>(p: *mut P, along: isize, n: usize, size: u8, s: Strength, bd: u32) {
        let mut v = [_mm256_setzero_si256(); 16];
        let (k0, groups) = if WIDE { (0, 2) } else { (4, 1) };
        let at = |i: usize, g: usize| p.offset(i as isize * along - 8 + k0 as isize + 8 * g as isize);
        let mut lo = [[_mm_setzero_si128(); 8]; 2];
        let mut hi = [[_mm_setzero_si128(); 8]; 2];
        for g in 0..groups {
            for i in 0..8 {
                lo[g][i] = load8(at(i, g));
                hi[g][i] = load8(at(i + 8, g));
            }
            transpose8(&mut lo[g]);
            transpose8(&mut hi[g]);
            for k in 0..8 {
                v[k0 + 8 * g + k] = _mm256_set_m128i(hi[g][k], lo[g][k]);
            }
        }
        let (a, b) = filter_lanes16(&mut v, n, size, s, bd);
        if a >= b {
            return;
        }
        for g in 0..groups {
            for k in 0..8 {
                lo[g][k] = _mm256_castsi256_si128(v[k0 + 8 * g + k]);
                hi[g][k] = _mm256_extracti128_si256::<1>(v[k0 + 8 * g + k]);
            }
            transpose8(&mut lo[g]);
            transpose8(&mut hi[g]);
            if n >= 16 {
                for i in 0..8 {
                    store8(at(i, g), lo[g][i]);
                    store8(at(i + 8, g), hi[g][i]);
                }
            } else {
                for i in 0..n {
                    store8(at(i, g), if i < 8 { lo[g][i] } else { hi[g][i - 8] });
                }
            }
        }
    }

    /// 16 samples from `p` as 16-bit lanes.
    #[inline(always)]
    unsafe fn load16<P: Pixel>(p: *const P) -> __m256i {
        if std::mem::size_of::<P>() == 1 {
            _mm256_cvtepu8_epi16(_mm_loadu_si128(p as *const __m128i))
        } else {
            _mm256_loadu_si256(p as *const __m256i)
        }
    }

    /// Sum over the 8 taps of `f` times `rows[t]` (16-bit lanes), Round2 by 7 and clipped: 16 lanes back (the
    /// unpacks and `madd` work within each 128-bit half; packing the two halves of sums puts the lanes back in order).
    #[inline(always)]
    unsafe fn taps(rows: &[__m256i; 8], f: &[i32; 8], max: __m256i) -> __m256i {
        let mut lo = _mm256_set1_epi32(64);
        let mut hi = lo;
        for t in (0..8).step_by(2) {
            let k = _mm256_set1_epi32(((f[t] as u16 as u32) | ((f[t + 1] as u16 as u32) << 16)) as i32);
            lo = _mm256_add_epi32(lo, _mm256_madd_epi16(_mm256_unpacklo_epi16(rows[t], rows[t + 1]), k));
            hi = _mm256_add_epi32(hi, _mm256_madd_epi16(_mm256_unpackhi_epi16(rows[t], rows[t + 1]), k));
        }
        let v = _mm256_packs_epi32(_mm256_srai_epi32(lo, 7), _mm256_srai_epi32(hi, 7));
        _mm256_min_epi16(_mm256_max_epi16(v, _mm256_setzero_si256()), max)
    }

    /// 16 lanes (or the first 8 or 4 of them, `n`) to samples at `p`.
    #[inline(always)]
    unsafe fn store16<P: Pixel>(p: *mut P, v: __m256i, n: usize) {
        if std::mem::size_of::<P>() == 1 {
            let b = _mm256_castsi256_si128(_mm256_permute4x64_epi64(_mm256_packus_epi16(v, v), 0b1000));
            if n >= 16 {
                _mm_storeu_si128(p as *mut __m128i, b);
            } else if n >= 8 {
                _mm_storel_epi64(p as *mut __m128i, b);
            } else {
                (p as *mut i32).write_unaligned(_mm_cvtsi128_si32(b));
            }
        } else if n >= 16 {
            _mm256_storeu_si256(p as *mut __m256i, v);
        } else if n >= 8 {
            _mm_storeu_si128(p as *mut __m128i, _mm256_castsi256_si128(v));
        } else {
            _mm_storel_epi64(p as *mut __m128i, _mm256_castsi256_si128(v));
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[target_feature(enable = "avx2")]
    pub unsafe fn predict_unscaled<P: Pixel>(dst: *mut P, dstride: usize, src: *const P, stride: usize, fx: usize, fy: usize, w: usize, h: usize, filter: usize, max: i32) {
        let f = &SUBPEL_FILTERS[filter.min(3)];
        let maxv = _mm256_set1_epi16(max as i16);
        let s = stride as isize;
        let cols = w.div_ceil(16);
        if fy == 0 {
            // one pass, straight to the samples
            for r in 0..h {
                let row = src.offset(r as isize * s);
                for cb in 0..cols {
                    let base = row.add(cb * 16);
                    let mut rows = [_mm256_setzero_si256(); 8];
                    for t in 0..8 {
                        rows[t] = load16(base.offset(t as isize - 3));
                    }
                    store16(dst.add(r * dstride + cb * 16), taps(&rows, &f[fx], maxv), w - cb * 16);
                }
            }
            return;
        }
        // the first pass (rows -3 .. h + 4) into 16-bit lanes, 16 columns at a time
        let mut inter = std::mem::MaybeUninit::<[__m256i; 71 * 4]>::uninit();
        let inter = inter.as_mut_ptr() as *mut __m256i;
        for r in 0..h + 7 {
            let row = src.offset((r as isize - 3) * s);
            for cb in 0..cols {
                let base = row.add(cb * 16);
                let v = if fx == 0 {
                    load16(base)
                } else {
                    let mut rows = [_mm256_setzero_si256(); 8];
                    for t in 0..8 {
                        rows[t] = load16(base.offset(t as isize - 3));
                    }
                    taps(&rows, &f[fx], maxv)
                };
                *inter.add(r * 4 + cb) = v;
            }
        }
        for r in 0..h {
            for cb in 0..cols {
                let mut rows = [_mm256_setzero_si256(); 8];
                for t in 0..8 {
                    rows[t] = *inter.add((r + t) * 4 + cb);
                }
                store16(dst.add(r * dstride + cb * 16), taps(&rows, &f[fy], maxv), w - cb * 16);
            }
        }
    }

    /// pixel + residue (saturated to 16 bits first, which clips to the same samples), clipped to 0..max, for 8
    /// samples.
    #[inline(always)]
    unsafe fn add8<P: Pixel>(p: *mut P, r: __m128i, max: __m128i) {
        let v = _mm_adds_epi16(load8(p), r);
        store8(p, _mm_min_epi16(_mm_max_epi16(v, _mm_setzero_si128()), max));
    }

    #[target_feature(enable = "sse2")]
    pub unsafe fn add_residue<P: Pixel>(dst: *mut P, stride: usize, res: &[i32], n0: usize, max: i32) {
        let maxv = _mm_set1_epi16(max.min(32767) as i16);
        for i in 0..n0 {
            let row = res.as_ptr().add(i * n0);
            for j in (0..n0).step_by(8) {
                let a = _mm_loadu_si128(row.add(j) as *const __m128i);
                let b = _mm_loadu_si128(row.add(j + 4) as *const __m128i);
                add8(dst.add(i * stride + j), _mm_packs_epi32(a, b), maxv);
            }
        }
    }

    #[target_feature(enable = "sse2")]
    pub unsafe fn add_value<P: Pixel>(dst: *mut P, stride: usize, v: i32, n0: usize, max: i32) {
        let maxv = _mm_set1_epi16(max.min(32767) as i16);
        let r = _mm_set1_epi16(v.clamp(-32768, 32767) as i16);
        for i in 0..n0 {
            for j in (0..n0).step_by(8) {
                add8(dst.add(i * stride + j), r, maxv);
            }
        }
    }

    #[target_feature(enable = "sse2")]
    pub unsafe fn average<P: Pixel>(dst: *mut P, dstride: usize, src: *const P, sstride: usize, w: usize, h: usize) {
        let bytes = w * std::mem::size_of::<P>();
        for r in 0..h {
            let d = dst.add(r * dstride) as *mut u8;
            let s = src.add(r * sstride) as *const u8;
            let mut o = 0;
            while o + 16 <= bytes {
                let a = _mm_loadu_si128(d.add(o) as *const __m128i);
                let b = _mm_loadu_si128(s.add(o) as *const __m128i);
                let v = if std::mem::size_of::<P>() == 1 { _mm_avg_epu8(a, b) } else { _mm_avg_epu16(a, b) };
                _mm_storeu_si128(d.add(o) as *mut __m128i, v);
                o += 16;
            }
            if o < bytes {
                let a = _mm_loadl_epi64(d.add(o) as *const __m128i);
                let b = _mm_loadl_epi64(s.add(o) as *const __m128i);
                let v = if std::mem::size_of::<P>() == 1 { _mm_avg_epu8(a, b) } else { _mm_avg_epu16(a, b) };
                _mm_storel_epi64(d.add(o) as *mut __m128i, v);
            }
        }
    }

    /// Eight 32-bit lanes.
    #[derive(Clone, Copy)]
    struct V8(__m256i);

    impl Lanes for V8 {
        #[inline(always)]
        fn add(self, o: V8) -> V8 {
            // SAFETY: only reached from `inverse_transform`, an AVX2 function
            unsafe { V8(_mm256_add_epi32(self.0, o.0)) }
        }
        #[inline(always)]
        fn sub(self, o: V8) -> V8 {
            // SAFETY: as above
            unsafe { V8(_mm256_sub_epi32(self.0, o.0)) }
        }
        #[inline(always)]
        fn mulc(self, c: i64) -> V8 {
            // SAFETY: as above
            unsafe { V8(_mm256_mullo_epi32(self.0, _mm256_set1_epi32(c as i32))) }
        }
        #[inline(always)]
        fn round2(self, n: u32) -> V8 {
            // SAFETY: as above
            unsafe { V8(_mm256_sra_epi32(_mm256_add_epi32(self.0, _mm256_set1_epi32(1 << (n - 1))), _mm_cvtsi32_si128(n as i32))) }
        }
        #[inline(always)]
        fn shr(self, n: u32) -> V8 {
            // SAFETY: as above
            unsafe { V8(_mm256_sra_epi32(self.0, _mm_cvtsi32_si128(n as i32))) }
        }
    }

    /// 8 x 8 transpose of 32-bit lanes.
    #[inline(always)]
    unsafe fn transpose8x8(r: &mut [__m256i; 8]) {
        let t0 = _mm256_unpacklo_epi32(r[0], r[1]);
        let t1 = _mm256_unpackhi_epi32(r[0], r[1]);
        let t2 = _mm256_unpacklo_epi32(r[2], r[3]);
        let t3 = _mm256_unpackhi_epi32(r[2], r[3]);
        let t4 = _mm256_unpacklo_epi32(r[4], r[5]);
        let t5 = _mm256_unpackhi_epi32(r[4], r[5]);
        let t6 = _mm256_unpacklo_epi32(r[6], r[7]);
        let t7 = _mm256_unpackhi_epi32(r[6], r[7]);
        let u0 = _mm256_unpacklo_epi64(t0, t2);
        let u1 = _mm256_unpackhi_epi64(t0, t2);
        let u2 = _mm256_unpacklo_epi64(t1, t3);
        let u3 = _mm256_unpackhi_epi64(t1, t3);
        let u4 = _mm256_unpacklo_epi64(t4, t6);
        let u5 = _mm256_unpackhi_epi64(t4, t6);
        let u6 = _mm256_unpacklo_epi64(t5, t7);
        let u7 = _mm256_unpackhi_epi64(t5, t7);
        r[0] = _mm256_permute2x128_si256(u0, u4, 0x20);
        r[1] = _mm256_permute2x128_si256(u1, u5, 0x20);
        r[2] = _mm256_permute2x128_si256(u2, u6, 0x20);
        r[3] = _mm256_permute2x128_si256(u3, u7, 0x20);
        r[4] = _mm256_permute2x128_si256(u0, u4, 0x31);
        r[5] = _mm256_permute2x128_si256(u1, u5, 0x31);
        r[6] = _mm256_permute2x128_si256(u2, u6, 0x31);
        r[7] = _mm256_permute2x128_si256(u3, u7, 0x31);
    }

    /// The 2D inverse transform of an 8x8, 16x16 or 32x32 block (n 3 to 5, not lossless): the row transforms on eight
    /// rows at a time (transposed in and out), then the column transforms on eight columns at a time.
    #[target_feature(enable = "avx2")]
    pub unsafe fn inverse_transform(coef: &[i32], res: &mut [i32], n: u32, tx_type: u8, rows: usize) {
        let n0 = 1usize << n;
        let cb = n0 / 8;
        let row_dct = tx_type == recon::DCT_DCT || tx_type == recon::ADST_DCT;
        let col_dct = tx_type == recon::DCT_DCT || tx_type == recon::DCT_ADST;
        let groups = rows.clamp(1, n0).div_ceil(8);
        let zero = _mm256_setzero_si256();
        // the row transforms' output: row i, columns 8 jb to 8 jb + 7 at i * 4 + jb
        let mut d = std::mem::MaybeUninit::<[__m256i; 32 * 4]>::uninit();
        let d = d.as_mut_ptr() as *mut __m256i;
        for g in 0..groups {
            let mut t = [V8(zero); 32];
            for jb in 0..cb {
                let mut m = [zero; 8];
                for r in 0..8 {
                    m[r] = _mm256_loadu_si256(coef.as_ptr().add((g * 8 + r) * n0 + jb * 8) as *const __m256i);
                }
                transpose8x8(&mut m);
                for k in 0..8 {
                    t[jb * 8 + k] = V8(m[k]);
                }
            }
            recon::transform1d(&mut t[..n0], n, row_dct);
            for jb in 0..cb {
                let mut m = [zero; 8];
                for k in 0..8 {
                    m[k] = t[jb * 8 + k].0;
                }
                transpose8x8(&mut m);
                for r in 0..8 {
                    *d.add((g * 8 + r) * 4 + jb) = m[r];
                }
            }
        }
        let shift = (n + 2).min(6);
        for jb in 0..cb {
            let mut t = [V8(zero); 32];
            for i in 0..groups * 8 {
                t[i] = V8(*d.add(i * 4 + jb));
            }
            recon::transform1d(&mut t[..n0], n, col_dct);
            for i in 0..n0 {
                _mm256_storeu_si256(res.as_mut_ptr().add(i * n0 + jb * 8) as *mut __m256i, t[i].round2(shift).0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::filter::{self, strengths};
    use super::*;

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 16) as u32
        }
    }

    /// Smooth-ish samples (so the masks and flat checks take both ways) with some noise.
    fn plane<P: Pixel>(rng: &mut Rng, n: usize, bd: u32) -> Vec<P> {
        let max = (1i32 << bd) - 1;
        let mut v = Vec::with_capacity(n);
        let mut x = (rng.next() as i32) & max;
        for _ in 0..n {
            let step = match rng.next() % 4 {
                0 => 0,
                1 => (rng.next() % 3) as i32 - 1,
                2 => ((rng.next() % 9) as i32 - 4) << (bd - 8),
                _ => (rng.next() as i32 % 64) << (bd - 8),
            };
            x = (x + step).clamp(0, max);
            v.push(P::from_i32(x));
        }
        v
    }

    fn filter_matches<P: Pixel + PartialEq + std::fmt::Debug>(bd: u32) {
        let mut rng = Rng(0x9e3779b97f4a7c15 ^ bd as u64);
        let stride = 40usize;
        let mut cases = 0;
        for round in 0..6000 {
            let base: Vec<P> = plane(&mut rng, stride * 40, bd);
            let size = (rng.next() % 3) as u8;
            let lvl = (rng.next() % 64) as usize;
            let sharp = (rng.next() % 8) as u8;
            let s = strengths(sharp)[lvl];
            let n = 1 + (rng.next() % 8) as usize;
            let vertical = round % 2 == 0;
            let (along, across) = if vertical { (stride as isize, 1) } else { (1, stride as isize) };
            let at = 12 * stride + 12;
            let mut a = base.clone();
            let mut b = base.clone();
            // SAFETY: 12 rows and columns of room either side
            unsafe {
                filter::filter_run(a.as_mut_ptr().add(at), along, across, n, size, s, bd);
                filter_run(b.as_mut_ptr().add(at), along, across, n, size, s, bd);
            }
            assert_eq!(a, b, "bd {bd} round {round} size {size} lvl {lvl} sharp {sharp} n {n} vertical {vertical}");
            cases += (a != base) as usize;
            // runs of up to 16: the scalar filter on both halves
            let n = 1 + (rng.next() % 16) as usize;
            let mut a = base.clone();
            let mut b = base.clone();
            // SAFETY: 12 rows and columns of room before, 28 after
            unsafe {
                filter::filter_run(a.as_mut_ptr().add(at), along, across, n.min(8), size, s, bd);
                if n > 8 {
                    filter::filter_run(a.as_mut_ptr().add(at).offset(8 * along), along, across, n - 8, size, s, bd);
                }
                filter_run16(b.as_mut_ptr().add(at), along, across, n, size, s, bd);
            }
            assert_eq!(a, b, "16: bd {bd} round {round} size {size} lvl {lvl} sharp {sharp} n {n} vertical {vertical}");
        }
        // most cases change something (the check is not of an all-skipped filter)
        assert!(cases > 800, "only {cases} cases filtered");
    }

    #[test]
    fn the_vector_loop_filter_matches_the_scalar_one() {
        filter_matches::<u8>(8);
        filter_matches::<u16>(10);
    }

    fn predict_matches<P: Pixel + PartialEq + std::fmt::Debug>(bd: u32) {
        let mut rng = Rng(0x1234_5678_9abc_def1 ^ bd as u64);
        let stride = 96usize;
        let max = (1i32 << bd) - 1;
        for round in 0..3000 {
            let src: Vec<P> = plane(&mut rng, stride * 80, bd);
            let w = [4, 8, 16, 32, 64][rng.next() as usize % 5];
            let h = [4, 8, 16, 32, 64][rng.next() as usize % 5];
            let fx = if round % 7 == 0 { 0 } else { (rng.next() % 16) as usize };
            let fy = if round % 5 == 0 { 0 } else { (rng.next() % 16) as usize };
            let filt = (rng.next() % 4) as usize;
            let mut a: Vec<P> = plane(&mut rng, 64 * 64, bd);
            let mut b = a.clone();
            let other: Vec<P> = plane(&mut rng, 64 * 64, bd);
            // SAFETY: 4 rows and columns of room around the 64 x 64 block at (4, 4)
            unsafe {
                let p = src.as_ptr().add(4 * stride + 4);
                super::super::recon::predict_unscaled(a.as_mut_ptr(), 64, p, stride, fx, fy, w, h, filt, max);
                predict_unscaled(b.as_mut_ptr(), 64, p, stride, fx, fy, w, h, filt, max);
            }
            assert_eq!(a, b, "bd {bd} round {round} {w}x{h} f {filt} ({fx}, {fy})");
            // SAFETY: both are 64 x 64
            unsafe {
                super::super::recon::average(a.as_mut_ptr(), 64, other.as_ptr(), 64, w, h);
                average(b.as_mut_ptr(), 64, other.as_ptr(), 64, w, h);
            }
            assert_eq!(a, b, "average: bd {bd} round {round} {w}x{h}");
        }
    }

    #[test]
    fn the_vector_inverse_transforms_match_the_scalar_ones() {
        let mut rng = Rng(0x0bad_cafe_1234_5678);
        let mut nonzero = 0;
        for round in 0..4000 {
            let n = 3 + (round % 3) as u32;
            let n0 = 1usize << n;
            let tx_type = if n == 5 { 0 } else { (rng.next() % 4) as u8 };
            let rows = 1 + (rng.next() as usize % n0);
            let mut coef = vec![0i32; 1024];
            let fill = 1 + rng.next() as usize % (rows * n0);
            for _ in 0..fill {
                let at = rng.next() as usize % (rows * n0);
                coef[at] = (rng.next() % 601) as i32 - 300;
            }
            let mut a = vec![0i32; 1024];
            let mut b = vec![0i32; 1024];
            super::super::recon::inverse_transform(&coef, &mut a, n, tx_type, false, rows);
            inverse_transform(&coef, &mut b, n, tx_type, false, rows, 8);
            assert_eq!(a[..n0 * n0], b[..n0 * n0], "round {round} n {n} type {tx_type} rows {rows}");
            nonzero += a[..n0 * n0].iter().any(|&v| v != 0) as usize;
        }
        assert!(nonzero > 3000, "{nonzero}");
    }

    fn residue_matches<P: Pixel + PartialEq + std::fmt::Debug>(bd: u32) {
        let mut rng = Rng(0x5eed_0000_1111_2222 ^ bd as u64);
        let max = (1i32 << bd) - 1;
        for round in 0..2000 {
            let n0 = [8, 16, 32][round % 3];
            let base: Vec<P> = plane(&mut rng, 32 * 32, bd);
            let res: Vec<i32> = (0..n0 * n0)
                .map(|_| match rng.next() % 8 {
                    0 => rng.next() as i32,
                    1 => -(rng.next() as i32 & 0xfffff),
                    _ => (rng.next() % 512) as i32 - 256,
                })
                .collect();
            let v = (rng.next() % 4096) as i32 - 2048;
            let (mut a, mut b) = (base.clone(), base.clone());
            // SAFETY: 32 x 32 samples, rows 32 apart
            unsafe {
                super::super::recon::add_residue(a.as_mut_ptr(), 32, &res, n0, max);
                add_residue(b.as_mut_ptr(), 32, &res, n0, max);
            }
            assert_eq!(a, b, "residue: bd {bd} round {round} n0 {n0}");
            let (mut a, mut b) = (base.clone(), base);
            // SAFETY: as above
            unsafe {
                super::super::recon::add_value(a.as_mut_ptr(), 32, v, n0, max);
                add_value(b.as_mut_ptr(), 32, v, n0, max);
            }
            assert_eq!(a, b, "value: bd {bd} round {round} n0 {n0} v {v}");
        }
    }

    #[test]
    fn the_vector_residue_adds_match_the_scalar_ones() {
        residue_matches::<u8>(8);
        residue_matches::<u16>(10);
    }

    #[test]
    fn the_vector_interpolation_matches_the_scalar_one() {
        predict_matches::<u8>(8);
        predict_matches::<u16>(10);
    }
}
