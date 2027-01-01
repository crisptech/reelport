//! Faster forms of the decoder's sample loops, picked at run time: each kernel is written once as plain Rust that the
//! compiler turns into vector code, and built twice, for x86-64's baseline (SSE2) and for AVX2 (used where the
//! processor has it). The specification's forms (in `inter`, `cdef`, `itx`) stay the reference: they run when the
//! scalar level is forced (`soft::vp9::simd::force_scalar`, shared by the soft decoders), and the tests below check
//! that the kernels give exactly their results on random input, at 8 and 10 bits.

use super::itx;
use super::tables::{CDEF_DIRECTIONS, CDEF_PRI_TAPS, CDEF_SEC_TAPS, SUBPEL_FILTERS, TRANSFORM_ROW_SHIFT, TX_HEIGHT_LOG2, TX_WIDTH_LOG2};
use super::*;

/// The vector level in use: 1 the specification's scalar forms, 2 the kernels on SSE2, 4 the kernels on AVX2.
#[inline]
pub fn level() -> u8 {
    crate::soft::vp9::simd::current()
}

/// Calls `$body(args)` built for AVX2 when the processor has it, else built for the baseline.
macro_rules! pick {
    ($avx2:ident, $body:ident, $($a:expr),*) => {{
        #[cfg(target_arch = "x86_64")]
        {
            if level() >= 4 {
                // SAFETY: the processor has AVX2 (checked once, at the first call of `level`)
                unsafe { $avx2($($a),*) }
            } else {
                $body($($a),*)
            }
        }
        #[cfg(not(target_arch = "x86_64"))]
        {
            $body($($a),*)
        }
    }};
}

/// The block inter prediction process (7.11.3.4) of an unscaled reference (stepX = stepY = 1 << 10): every column
/// uses one horizontal filter and every row one vertical filter. `d` is the reference plane (`stride`, last column
/// and row `last_x`, `last_y`); (ix, iy) the whole-sample position of the block's first sample, (fx, fy) the
/// sixteenths; `fh`, `fv` the filter sets (after 7.11.3.4's choice for narrow blocks). `inter` holds (h + 7) x w.
#[allow(clippy::too_many_arguments)]
pub fn put_unscaled<P: Pixel>(d: &[P], stride: usize, last_x: i32, last_y: i32, ix: i32, iy: i32, fx: usize, fy: usize, fh: usize, fv: usize, w: usize, h: usize, round0: u32, round1: u32, inter: &mut [i32], out: &mut [i32]) {
    pick!(put_unscaled_avx2, put_unscaled_body, d, stride, last_x, last_y, ix, iy, fx, fy, fh, fv, w, h, round0, round1, inter, out)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn put_unscaled_avx2<P: Pixel>(d: &[P], stride: usize, last_x: i32, last_y: i32, ix: i32, iy: i32, fx: usize, fy: usize, fh: usize, fv: usize, w: usize, h: usize, round0: u32, round1: u32, inter: &mut [i32], out: &mut [i32]) {
    put_unscaled_body(d, stride, last_x, last_y, ix, iy, fx, fy, fh, fv, w, h, round0, round1, inter, out)
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn put_unscaled_body<P: Pixel>(d: &[P], stride: usize, last_x: i32, last_y: i32, ix: i32, iy: i32, fx: usize, fy: usize, fh: usize, fv: usize, w: usize, h: usize, round0: u32, round1: u32, inter: &mut [i32], out: &mut [i32]) {
    let ih = h + 7;
    let inter = &mut inter[..ih * w];
    let out = &mut out[..h * w];
    let mut row = [0i32; 128 + 8];
    let n = w + 7;
    let x0 = ix - 3;
    let inside = x0 >= 0 && x0 + n as i32 - 1 <= last_x;
    let hf: [i32; 8] = std::array::from_fn(|t| SUBPEL_FILTERS[fh][fx][t] as i32);
    let r0h = if round0 == 0 { 0 } else { 1 << (round0 - 1) };
    for r in 0..ih {
        let yy = (iy + r as i32 - 3).clamp(0, last_y) as usize;
        let s = &d[yy * stride..];
        if inside {
            let s = &s[x0 as usize..x0 as usize + n];
            for k in 0..n {
                row[k] = s[k].to_i32();
            }
        } else {
            for (k, v) in row[..n].iter_mut().enumerate() {
                *v = s[(x0 + k as i32).clamp(0, last_x) as usize].to_i32();
            }
        }
        let dst = &mut inter[r * w..(r + 1) * w];
        if fx == 0 {
            // the whole-sample filter is 128 at tap 3: Round2(128 x, InterRound0)
            for c in 0..w {
                dst[c] = (row[c + 3] * 128 + r0h) >> round0;
            }
        } else {
            for c in 0..w {
                let mut acc = 0;
                for t in 0..8 {
                    acc += hf[t] * row[c + t];
                }
                dst[c] = (acc + r0h) >> round0;
            }
        }
    }
    let vf: [i32; 8] = std::array::from_fn(|t| SUBPEL_FILTERS[fv][fy][t] as i32);
    let r1h = 1 << (round1 - 1);
    if fy == 0 {
        for r in 0..h {
            let src = &inter[(r + 3) * w..(r + 4) * w];
            let dst = &mut out[r * w..(r + 1) * w];
            for c in 0..w {
                dst[c] = (src[c] * 128 + r1h) >> round1;
            }
        }
    } else {
        for r in 0..h {
            let dst = &mut out[r * w..(r + 1) * w];
            let rows: [&[i32]; 8] = std::array::from_fn(|t| &inter[(r + t) * w..(r + t + 1) * w]);
            for c in 0..w {
                let mut acc = 0;
                for t in 0..8 {
                    acc += vf[t] * rows[t][c];
                }
                dst[c] = (acc + r1h) >> round1;
            }
        }
    }
}

/// A sample CDEF may not read (outside the frame): large enough that its constrained difference is 0 at every
/// strength and damping, and left out of the maximum.
const CDEF_NONE: i32 = 1 << 16;

/// The CDEF filter process (7.15.3) of one block of w x h (8 or 4) samples at (x0, y0) of a plane: `src` is the
/// plane before CDEF, `dst` the copy written. A sample may be read (CdefAvailable) when 0 <= y < `lim_y` and
/// 0 <= x < `lim_x` (plane coordinates). `pri` and `sec` are the strengths, `damping` the damping, `dir` the
/// direction; the taps are chosen by `pri_parity` ((priStr >> coeffShift) & 1).
#[allow(clippy::too_many_arguments)]
pub fn cdef_block<P: Pixel>(src: &[P], dst: &mut [P], stride: usize, x0: usize, y0: usize, w: usize, h: usize, lim_x: isize, lim_y: isize, pri: i32, sec: i32, damping: i32, dir: usize, pri_parity: usize) {
    // the block and two samples around it
    let mut pad = [[CDEF_NONE; 12]; 12];
    let (bx, by) = (x0 as isize - 2, y0 as isize - 2);
    if bx >= 0 && by >= 0 && bx + w as isize + 4 <= lim_x && by + h as isize + 4 <= lim_y {
        for i in 0..h + 4 {
            let s = &src[(by as usize + i) * stride + bx as usize..];
            for j in 0..w + 4 {
                pad[i][j] = s[j].to_i32();
            }
        }
    } else {
        for i in 0..h + 4 {
            let y = by + i as isize;
            if y < 0 || y >= lim_y {
                continue;
            }
            for j in 0..w + 4 {
                let x = bx + j as isize;
                if x >= 0 && x < lim_x {
                    pad[i][j] = src[y as usize * stride + x as usize].to_i32();
                }
            }
        }
    }
    // the block's own samples (read even past the frame's last column or row, as the specification's loop does)
    let mut me = [[0i32; 8]; 8];
    for i in 0..h {
        let s = &src[(y0 + i) * stride + x0..];
        for j in 0..w {
            me[i][j] = s[j].to_i32();
        }
    }
    let mut out = [[0i32; 8]; 8];
    pick!(cdef_avx2, cdef_body, &pad, &me, &mut out, h, pri, sec, damping, dir, pri_parity);
    for i in 0..h {
        let d = &mut dst[(y0 + i) * stride + x0..];
        for j in 0..w {
            d[j] = P::from_i32(out[i][j]);
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn cdef_avx2(pad: &[[i32; 12]; 12], me: &[[i32; 8]; 8], out: &mut [[i32; 8]; 8], h: usize, pri: i32, sec: i32, damping: i32, dir: usize, pri_parity: usize) {
    cdef_body(pad, me, out, h, pri, sec, damping, dir, pri_parity)
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn cdef_body(pad: &[[i32; 12]; 12], me: &[[i32; 8]; 8], out: &mut [[i32; 8]; 8], h: usize, pri: i32, sec: i32, damping: i32, dir: usize, pri_parity: usize) {
    let adj = |t: i32| if t == 0 { 0 } else { (damping - floor_log2(t as u32) as i32).max(0) };
    let (pri_adj, sec_adj) = (adj(pri), adj(sec));
    // the twelve taps: (row offset, column offset, weight, strength, shift); a tap of strength 0 adds nothing to the
    // sum but its sample still bounds the result
    let mut taps = [(0isize, 0usize, 0i32, 0i32, 0i32); 12];
    let mut n = 0;
    for k in 0..2 {
        for sign in [-1isize, 1] {
            let d = CDEF_DIRECTIONS[dir][k];
            taps[n] = (sign * d[0] as isize, (2 + sign * d[1] as isize) as usize, CDEF_PRI_TAPS[pri_parity][k], pri, pri_adj);
            n += 1;
            for off in [-2i32, 2] {
                let d = CDEF_DIRECTIONS[((dir as i32 + off) & 7) as usize][k];
                taps[n] = (sign * d[0] as isize, (2 + sign * d[1] as isize) as usize, CDEF_SEC_TAPS[pri_parity][k], sec, sec_adj);
                n += 1;
            }
        }
    }
    for i in 0..h {
        let x: [i32; 8] = me[i];
        let mut sum = [0i32; 8];
        let mut max = x;
        let mut min = x;
        for &(dy, base, weight, strength, shift) in &taps {
            let row = &pad[(i as isize + 2 + dy) as usize];
            let p: [i32; 8] = std::array::from_fn(|j| row[base + j]);
            for j in 0..8 {
                let diff = p[j] - x[j];
                let ad = diff.abs();
                let v = (strength - (ad >> shift)).max(0).min(ad);
                sum[j] += weight * if diff < 0 { -v } else { v };
                max[j] = max[j].max(if p[j] == CDEF_NONE { x[j] } else { p[j] });
                min[j] = min[j].min(p[j]);
            }
        }
        for j in 0..8 {
            let s = sum[j];
            out[i][j] = (x[j] + ((8 + s - (s < 0) as i32) >> 4)).clamp(min[j], max[j]);
        }
    }
}

/// The 2D inverse transform process (7.13.3) and the addition of the residual (7.12.3) for a block that is not
/// lossless, as `itx::reconstruct` does it, eight rows or eight columns at a time. `dq` holds Dequant (stride 32),
/// zero past row `rows`; `only_dc`: no coefficient but the first.
#[allow(clippy::too_many_arguments)]
pub fn itx_add<P: Pixel>(buf: &mut [P], origin: usize, stride: usize, tx: usize, tx_type: u8, dq: &[i32; 1024], res: &mut [[i32; 64]; 64], rows: usize, only_dc: bool, bd: u32) {
    pick!(itx_avx2, itx_body, res, tx, tx_type, dq, rows, only_dc, bd);
    let log2w = TX_WIDTH_LOG2[tx] as u32;
    let log2h = TX_HEIGHT_LOG2[tx] as u32;
    let (w, h) = (1usize << log2w, 1usize << log2h);
    let flip_ud = matches!(tx_type, FLIPADST_DCT | FLIPADST_ADST | V_FLIPADST | FLIPADST_FLIPADST);
    let flip_lr = matches!(tx_type, DCT_FLIPADST | ADST_FLIPADST | H_FLIPADST | FLIPADST_FLIPADST);
    let max = (1i32 << bd) - 1;
    for i in 0..h {
        let yy = if flip_ud { h - i - 1 } else { i };
        let d = &mut buf[origin + yy * stride..origin + yy * stride + w];
        let r = &res[i];
        if flip_lr {
            for j in 0..w {
                d[w - j - 1] = P::from_i32((d[w - j - 1].to_i32() + r[j]).clamp(0, max));
            }
        } else {
            for j in 0..w {
                d[j] = P::from_i32((d[j].to_i32() + r[j]).clamp(0, max));
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn itx_avx2(res: &mut [[i32; 64]; 64], tx: usize, tx_type: u8, dq: &[i32; 1024], rows: usize, only_dc: bool, bd: u32) {
    itx_body(res, tx, tx_type, dq, rows, only_dc, bd)
}

#[inline(always)]
fn transform8(t: &mut [[i32; 8]; 64], kind: u8, n: u32, r: u32) {
    match kind {
        0 => itx::idct(t, n, r),
        1 => itx::iadst(t, n, r),
        _ => <[i32; 8] as itx::Lane>::identity(t, n),
    }
}

#[inline(always)]
fn itx_body(res: &mut [[i32; 64]; 64], tx: usize, tx_type: u8, dq: &[i32; 1024], rows: usize, only_dc: bool, bd: u32) {
    let log2w = TX_WIDTH_LOG2[tx] as u32;
    let log2h = TX_HEIGHT_LOG2[tx] as u32;
    let (w, h) = (1usize << log2w, 1usize << log2h);
    let row_shift = TRANSFORM_ROW_SHIFT[tx] as u32;
    let row_r = bd + 8;
    let col_r = (bd + 6).max(16);
    let (rk, ck) = (itx::row_kind(tx_type), itx::col_kind(tx_type));
    let col_lo = -(1i32 << (col_r - 1));
    let col_hi = (1i32 << (col_r - 1)) - 1;
    let rect = (log2w as i32 - log2h as i32).abs() == 1;
    let rnd = |v: i32, s: u32| if s == 0 { v } else { v.wrapping_add(1 << (s - 1)) >> s };
    let mut t = [[0i32; 8]; 64];
    // the row transforms, eight rows at a time (lanes: rows)
    let mut g = 0;
    while g < rows.min(h) {
        for k in 0..w {
            t[k] = [0; 8];
        }
        for l in 0..8 {
            let i = g + l;
            if i < rows {
                for k in 0..w.min(32) {
                    t[k][l] = dq[i * 32 + k];
                }
            }
        }
        if rect {
            for k in 0..w {
                for l in 0..8 {
                    t[k][l] = t[k][l].wrapping_mul(2896).wrapping_add(1 << 11) >> 12;
                }
            }
        }
        transform8(&mut t, rk, log2w, row_r);
        for l in 0..8 {
            let i = g + l;
            if i >= h {
                break;
            }
            for k in 0..w {
                res[i][k] = rnd(t[k][l], row_shift).clamp(col_lo, col_hi);
            }
        }
        g += 8;
    }
    // the rows past them are zero (`res` is kept between blocks: the columns past w are read but not used)
    for i in g.min(h)..h {
        res[i][..w].fill(0);
    }
    // the column transforms, eight columns at a time (lanes: columns); a block of only a DC coefficient with the DCT
    // both ways has one value across its first row and so the same column everywhere
    let one = only_dc && rk == 0 && ck == 0 && res[0][..w].iter().all(|&v| v == res[0][0]);
    let mut g = 0;
    while g < w {
        for k in 0..h {
            t[k] = std::array::from_fn(|l| res[k][g + l]);
        }
        transform8(&mut t, ck, log2h, col_r);
        for k in 0..h {
            for l in 0..8.min(w - g) {
                res[k][g + l] = rnd(t[k][l], 4);
            }
        }
        if one {
            for k in 0..h {
                let v = res[k][0];
                res[k][..w].fill(v);
            }
            break;
        }
        g += 8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A small deterministic generator.
    pub struct Lcg(pub u64);
    impl Lcg {
        pub fn next(&mut self) -> u32 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) as u32
        }
    }

    /// put_unscaled against the specification's loop (the general form with steps of 1 << 10), at every filter and
    /// fraction, block sizes 2 to 128, positions inside and across every edge, 8 and 10 bits.
    #[test]
    fn unscaled_inter_prediction_matches_the_specification() {
        let mut g = Lcg(7);
        let (pw, ph) = (150usize, 140usize);
        for bd in [8u32, 10] {
            let plane: Vec<u16> = (0..pw * ph).map(|_| (g.next() % (1 << bd)) as u16).collect();
            let mut cases = 0;
            for &(w, h) in &[(2usize, 2usize), (4, 4), (4, 8), (8, 4), (8, 8), (16, 8), (16, 16), (32, 32), (64, 16), (128, 128), (2, 4), (32, 8)] {
                for _ in 0..40 {
                    let ix = (g.next() % (pw as u32 + 40)) as i32 - 20 - w as i32 / 2;
                    let iy = (g.next() % (ph as u32 + 40)) as i32 - 20 - h as i32 / 2;
                    let (fx, fy) = ((g.next() % 16) as usize, (g.next() % 16) as usize);
                    let (fh, fv) = ((g.next() % 6) as usize, (g.next() % 6) as usize);
                    let round1 = if g.next() & 1 == 1 { 7 } else { 11 };
                    let (lx, ly) = (pw as i32 - 1 - (g.next() % 5) as i32, ph as i32 - 1 - (g.next() % 5) as i32);
                    let mut inter = vec![0i32; (h + 7) * w];
                    let mut got = vec![0i32; w * h];
                    let mut want = vec![0i32; w * h];
                    put_unscaled(&plane, pw, lx, ly, ix, iy, fx, fy, fh, fv, w, h, 3, round1, &mut inter, &mut got);
                    // the specification's loop
                    let x = (ix << 10) + ((fx as i32) << 6);
                    let y = (iy << 10) + ((fy as i32) << 6);
                    let mut inter2 = vec![0i32; (h + 7) * w];
                    for r in 0..h + 7 {
                        for c in 0..w {
                            let p = x + 1024 * c as i32;
                            let mut s = 0;
                            for t in 0..8 {
                                let xx = ((p >> 10) + t as i32 - 3).clamp(0, lx) as usize;
                                let yy = ((y >> 10) + r as i32 - 3).clamp(0, ly) as usize;
                                s += SUBPEL_FILTERS[fh][((p >> 6) & 15) as usize][t] as i32 * plane[yy * pw + xx] as i32;
                            }
                            inter2[r * w + c] = round2(s, 3);
                        }
                    }
                    for r in 0..h {
                        let p = (y & 1023) + 1024 * r as i32;
                        for c in 0..w {
                            let mut s = 0;
                            for t in 0..8 {
                                s += SUBPEL_FILTERS[fv][((p >> 6) & 15) as usize][t] as i32 * inter2[((p >> 10) as usize + t) * w + c];
                            }
                            want[r * w + c] = round2(s, round1);
                        }
                    }
                    assert_eq!(got, want, "bd {bd} {w}x{h} at ({ix}, {iy}) fraction ({fx}, {fy}) filters ({fh}, {fv})");
                    cases += 1;
                }
            }
            assert_eq!(cases, 480);
        }
    }

    /// cdef_block against the specification's form (cdef::filter_spec): every direction, strengths 0 to 15 and
    /// 0 to 4 (scaled for 10 bits), dampings 2 to 8, 8x8 and 4x4 blocks with every edge of the frame near.
    #[test]
    fn cdef_blocks_match_the_specification() {
        let mut g = Lcg(11);
        let (pw, ph) = (40usize, 36usize);
        let mut cases = 0;
        for bd in [8u32, 10] {
            for _ in 0..1500 {
                let plane: Vec<u16> = (0..pw * ph).map(|_| (g.next() % (1 << bd)) as u16).collect();
                let small = g.next() & 1 == 1;
                let (w, h) = if small { (4, 4) } else { (8, 8) };
                let x0 = ((g.next() % (pw as u32 / w as u32)) * w as u32) as usize;
                let y0 = ((g.next() % (ph as u32 / h as u32)) * h as u32) as usize;
                let (lw, lh) = (pw as isize - (g.next() % 6) as isize, ph as isize - (g.next() % 6) as isize);
                let avail = |y: isize, x: isize| y >= 0 && x >= 0 && y < lh && x < lw;
                let shift = bd - 8;
                let pri = ((g.next() % 16) as i32) << shift;
                let sec = ([0, 1, 2, 4][(g.next() % 4) as usize]) << shift;
                let damping = 2 + (g.next() % 7) as i32;
                let dir = (g.next() % 8) as usize;
                let parity = ((pri >> shift) & 1) as usize;
                let mut a = plane.clone();
                let mut b = plane.clone();
                cdef_block(&plane, &mut a, pw, x0, y0, w, h, lw, lh, pri, sec, damping, dir, parity);
                super::super::cdef::filter_spec(&plane, &mut b, pw, x0, y0, w, h, &avail, pri, sec, damping, dir, parity);
                crate::soft::vp9::simd::force_at_most(2);
                let mut c2 = plane.clone();
                cdef_block(&plane, &mut c2, pw, x0, y0, w, h, lw, lh, pri, sec, damping, dir, parity);
                crate::soft::vp9::simd::force_at_most(4);
                assert_eq!(a, c2, "sse2 and avx2 differ");
                assert_eq!(a, b, "bd {bd} {w}x{h} at ({x0}, {y0}) pri {pri} sec {sec} damping {damping} dir {dir}");
                cases += 1;
            }
        }
        assert_eq!(cases, 3000);
    }

    /// itx_add (through itx::reconstruct) against the specification's form (the scalar level): every transform size,
    /// every type the size allows, sparse and dense coefficients, DC alone, 8 and 10 bits; on SSE2 and on AVX2.
    #[test]
    fn inverse_transforms_match_the_specification() {
        use crate::soft::vp9::simd;
        let mut g = Lcg(5);
        let mut cases = 0;
        for bd in [8u32, 10] {
            for tx in 0..19usize {
                let (w, h) = (1usize << TX_WIDTH_LOG2[tx], 1usize << TX_HEIGHT_LOG2[tx]);
                for tx_type in 0..16u8 {
                    let adst = !matches!(tx_type, DCT_DCT | IDTX | V_DCT | H_DCT);
                    if (adst && (w > 16 || h > 16)) || (tx_type != DCT_DCT && (w > 32 || h > 32)) || (tx_type == IDTX && (w > 32 || h > 32)) {
                        continue;
                    }
                    for round in 0..6 {
                        let mut quant = [0i32; 1024];
                        let (tw, th) = (w.min(32), h.min(32));
                        let n = match round {
                            0 => 1,
                            1 => 3,
                            _ => 1 + (g.next() as usize % (tw * th)),
                        };
                        for k in 0..n {
                            let at = if k == 0 { 0 } else { g.next() as usize % (tw * th) };
                            let span = if round == 5 { 2000 } else { 60 };
                            quant[at] = (g.next() % (2 * span)) as i32 - span as i32;
                        }
                        let base: Vec<u16> = (0..64 * 64).map(|_| (g.next() % (1 << bd)) as u16).collect();
                        let (dc_q, ac_q) = (4 + (g.next() % 200) as i32, 4 + (g.next() % 300) as i32);
                        let mut out = Vec::new();
                        for level in [1u8, 2, 4] {
                            if level == 1 {
                                simd::force_scalar(true);
                            } else {
                                simd::force_at_most(level);
                            }
                            let mut b = base.clone();
                            let mut q = quant;
                            // a scratch left dirty by earlier blocks
                            let mut scratch = itx::Scratch { res: [[g.next() as i32; 64]; 64], dq: [g.next() as i32; 1024] };
                            itx::reconstruct(&mut b, 0, 64, tx, tx_type, &mut q, 0, dc_q, ac_q, None, false, bd, &mut scratch);
                            out.push(b);
                        }
                        simd::force_at_most(4);
                        assert!(out[0] == out[1] && out[0] == out[2], "bd {bd} tx {tx} type {tx_type} round {round}");
                        cases += 1;
                    }
                }
            }
        }
        assert!(cases > 1000, "{cases}");
    }
}
