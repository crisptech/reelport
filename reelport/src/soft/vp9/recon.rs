//! Scalar kernels, written from the specification as it reads (the reference the vector versions are tested
//! against): intra prediction (8.5.1), the block inter prediction filters (8.5.2.4), the inverse transforms (8.7) and
//! adding a residue (8.6.2). Generic over 8-bit (u8) and 10-bit (u16) samples.

use super::tables::{COS64_LOOKUP, SUBPEL_FILTERS};
use super::Pixel;

pub const DC_PRED: u8 = 0;
pub const V_PRED: u8 = 1;
pub const H_PRED: u8 = 2;
pub const D45_PRED: u8 = 3;
pub const D135_PRED: u8 = 4;
pub const D117_PRED: u8 = 5;
pub const D153_PRED: u8 = 6;
pub const D207_PRED: u8 = 7;
pub const D63_PRED: u8 = 8;
pub const TM_PRED: u8 = 9;

pub const DCT_DCT: u8 = 0;
pub const ADST_DCT: u8 = 1;
pub const DCT_ADST: u8 = 2;
pub const ADST_ADST: u8 = 3;

#[inline(always)]
fn round2(x: i32, n: u32) -> i32 {
    if n == 0 {
        x
    } else {
        (x + (1 << (n - 1))) >> n
    }
}

#[inline(always)]
fn round2_64(x: i64, n: u32) -> i64 {
    (x + (1 << (n - 1))) >> n
}

/// The edges intra prediction reads (8.5.1): `above[0]` is aboveRow[ -1 ], `above[1 + i]` aboveRow[ i ] for
/// i = 0..2*size-1; `left[i]` leftCol[ i ].
pub struct Edges {
    pub above: [i32; 65],
    pub left: [i32; 32],
}

/// Intra prediction of a `1 << log2` square from its edges into `dst` (row stride `stride`).
///
/// # Safety
/// `dst` must be valid for writes of the square: rows 0..size, each `size` samples, `stride` apart.
#[allow(clippy::too_many_arguments)]
pub unsafe fn predict_intra<P: Pixel>(dst: *mut P, stride: usize, mode: u8, log2: u32, e: &Edges, have_left: bool, have_above: bool, bd: u32) {
    let size = 1usize << log2;
    let a = |i: isize| e.above[(i + 1) as usize];
    let l = |i: usize| e.left[i];
    let max = (1i32 << bd) - 1;
    let mut pred = [[0i32; 32]; 32];
    match mode {
        V_PRED => {
            for row in pred.iter_mut().take(size) {
                for j in 0..size {
                    row[j] = a(j as isize);
                }
            }
        }
        H_PRED => {
            for (i, row) in pred.iter_mut().enumerate().take(size) {
                row[..size].fill(l(i));
            }
        }
        D207_PRED => {
            for j in 0..size {
                pred[size - 1][j] = l(size - 1);
            }
            for i in 0..size - 1 {
                pred[i][0] = round2(l(i) + l(i + 1), 1);
            }
            for i in 0..size.saturating_sub(2) {
                pred[i][1] = round2(l(i) + 2 * l(i + 1) + l(i + 2), 2);
            }
            pred[size - 2][1] = round2(l(size - 2) + 3 * l(size - 1), 2);
            for i in (0..size - 1).rev() {
                for j in 2..size {
                    pred[i][j] = pred[i + 1][j - 2];
                }
            }
        }
        D45_PRED => {
            for i in 0..size {
                for j in 0..size {
                    let k = (i + j) as isize;
                    pred[i][j] = if i + j + 2 < size * 2 { round2(a(k) + a(k + 1) * 2 + a(k + 2), 2) } else { a(2 * size as isize - 1) };
                }
            }
        }
        D63_PRED => {
            for i in 0..size {
                for j in 0..size {
                    let k = (i / 2 + j) as isize;
                    pred[i][j] = if i & 1 != 0 { round2(a(k) + a(k + 1) * 2 + a(k + 2), 2) } else { round2(a(k) + a(k + 1), 1) };
                }
            }
        }
        D117_PRED => {
            for j in 0..size {
                pred[0][j] = round2(a(j as isize - 1) + a(j as isize), 1);
            }
            pred[1][0] = round2(l(0) + 2 * a(-1) + a(0), 2);
            for j in 1..size {
                pred[1][j] = round2(a(j as isize - 2) + 2 * a(j as isize - 1) + a(j as isize), 2);
            }
            pred[2][0] = round2(a(-1) + 2 * l(0) + l(1), 2);
            for i in 3..size {
                pred[i][0] = round2(l(i - 3) + 2 * l(i - 2) + l(i - 1), 2);
            }
            for i in 2..size {
                for j in 1..size {
                    pred[i][j] = pred[i - 2][j - 1];
                }
            }
        }
        D135_PRED => {
            pred[0][0] = round2(l(0) + 2 * a(-1) + a(0), 2);
            for j in 1..size {
                pred[0][j] = round2(a(j as isize - 2) + 2 * a(j as isize - 1) + a(j as isize), 2);
            }
            pred[1][0] = round2(a(-1) + 2 * l(0) + l(1), 2);
            for i in 2..size {
                pred[i][0] = round2(l(i - 2) + 2 * l(i - 1) + l(i), 2);
            }
            for i in 1..size {
                for j in 1..size {
                    pred[i][j] = pred[i - 1][j - 1];
                }
            }
        }
        D153_PRED => {
            pred[0][0] = round2(l(0) + a(-1), 1);
            for i in 1..size {
                pred[i][0] = round2(l(i - 1) + l(i), 1);
            }
            pred[0][1] = round2(l(0) + 2 * a(-1) + a(0), 2);
            pred[1][1] = round2(a(-1) + 2 * l(0) + l(1), 2);
            for i in 2..size {
                pred[i][1] = round2(l(i - 2) + 2 * l(i - 1) + l(i), 2);
            }
            for j in 2..size {
                pred[0][j] = round2(a(j as isize - 3) + 2 * a(j as isize - 2) + a(j as isize - 1), 2);
            }
            for i in 1..size {
                for j in 2..size {
                    pred[i][j] = pred[i - 1][j - 2];
                }
            }
        }
        TM_PRED => {
            for i in 0..size {
                for j in 0..size {
                    pred[i][j] = (a(j as isize) + l(i) - a(-1)).clamp(0, max);
                }
            }
        }
        _ => {
            // DC_PRED
            let v = if have_left && have_above {
                let mut sum = 0;
                for k in 0..size {
                    sum += l(k) + a(k as isize);
                }
                (sum + size as i32) >> (log2 + 1)
            } else if have_left {
                let sum: i32 = (0..size).map(l).sum();
                (sum + (1 << (log2 - 1))) >> log2
            } else if have_above {
                let sum: i32 = (0..size).map(|k| a(k as isize)).sum();
                (sum + (1 << (log2 - 1))) >> log2
            } else {
                1 << (bd - 1)
            };
            for row in pred.iter_mut().take(size) {
                row[..size].fill(v);
            }
        }
    }
    for (i, row) in pred.iter().enumerate().take(size) {
        let d = dst.add(i * stride);
        for (j, &v) in row.iter().enumerate().take(size) {
            *d.add(j) = P::from_i32(v);
        }
    }
}

// ---- inter prediction (8.5.2.4) ----

/// The block inter prediction process with whole-plane clamping (any step: scaled references too). `x` and `y`
/// are the position in 1/16 samples, `last_x`/`last_y` the reference plane's last column and row; `get(row, col)`
/// reads the reference. The prediction (w x h, at most 64 x 64) goes to `out` (row stride 64).
#[allow(clippy::too_many_arguments)]
pub fn predict_scaled(out: &mut [i32], get: &dyn Fn(i32, i32) -> i32, last_x: i32, last_y: i32, x: i32, y: i32, step_x: i32, step_y: i32, w: usize, h: usize, filter: usize, max: i32) {
    let f = &SUBPEL_FILTERS[filter.min(3)];
    let ih = ((((h as i32 - 1) * step_y + 15) >> 4) + 8) as usize;
    let mut inter = vec![0i32; ih * w];
    for r in 0..ih {
        for c in 0..w {
            let p = x + step_x * c as i32;
            let mut s = 0;
            for t in 0..8 {
                let yy = ((y >> 4) + r as i32 - 3).clamp(0, last_y);
                let xx = ((p >> 4) + t as i32 - 3).clamp(0, last_x);
                s += f[(p & 15) as usize][t] * get(yy, xx);
            }
            inter[r * w + c] = round2(s, 7).clamp(0, max);
        }
    }
    for r in 0..h {
        for c in 0..w {
            let p = (y & 15) + step_y * r as i32;
            let mut s = 0;
            for t in 0..8 {
                s += f[(p & 15) as usize][t] * inter[((p >> 4) as usize + t) * w + c];
            }
            out[r * 64 + c] = round2(s, 7).clamp(0, max);
        }
    }
}

/// The same process at the reference's own size (steps of 16) where the block and the filters' reach lie inside
/// the reference's padded plane: `src` at the block's whole-sample position, fractions `fx`, `fy` (1/16). The
/// prediction goes to `dst` (rows `dstride` apart).
///
/// # Safety
/// `src` must be readable from 3 rows above and 3 columns left of the block to 4 rows below and 4 columns right;
/// `dst` writable for w x h.
#[allow(clippy::too_many_arguments)]
pub unsafe fn predict_unscaled<P: Pixel>(dst: *mut P, dstride: usize, src: *const P, stride: usize, fx: usize, fy: usize, w: usize, h: usize, filter: usize, max: i32) {
    if fx == 0 && fy == 0 {
        // whole samples: rows copied as blocks of a fixed size (a call to the general copy for each short row cost
        // more than the copying)
        let sz = std::mem::size_of::<P>();
        let (d, s) = (dst as *mut u8, src as *const u8);
        macro_rules! rows {
            ($n:expr) => {
                for r in 0..h {
                    (d.add(r * dstride * sz) as *mut [u8; $n]).write_unaligned((s.add(r * stride * sz) as *const [u8; $n]).read_unaligned())
                }
            };
        }
        match w * sz {
            4 => rows!(4),
            8 => rows!(8),
            16 => rows!(16),
            32 => rows!(32),
            64 => rows!(64),
            128 => rows!(128),
            _ => {
                for r in 0..h {
                    std::ptr::copy_nonoverlapping(src.add(r * stride), dst.add(r * dstride), w);
                }
            }
        }
        return;
    }
    let f = &SUBPEL_FILTERS[filter.min(3)];
    let mut inter = std::mem::MaybeUninit::<[i32; 71 * 64]>::uninit();
    let inter = inter.as_mut_ptr() as *mut i32;
    let s = stride as isize;
    let base = src.offset(-3 * s);
    for r in 0..h + 7 {
        let row = base.offset(r as isize * s);
        for c in 0..w {
            let v = if fx == 0 {
                (*row.add(c)).to_i32()
            } else {
                let mut acc = 0;
                for t in 0..8 {
                    acc += f[fx][t] * (*row.offset(c as isize + t as isize - 3)).to_i32();
                }
                round2(acc, 7).clamp(0, max)
            };
            *inter.add(r * 64 + c) = v;
        }
    }
    for r in 0..h {
        let d = dst.add(r * dstride);
        for c in 0..w {
            let v = if fy == 0 {
                *inter.add((r + 3) * 64 + c)
            } else {
                let mut acc = 0;
                for t in 0..8 {
                    acc += f[fy][t] * *inter.add((r + t) * 64 + c);
                }
                round2(acc, 7).clamp(0, max)
            };
            *d.add(c) = P::from_i32(v);
        }
    }
}

/// The average of two predictions (compound prediction, 8.5.2.5): `dst` = Round2(dst + src, 1).
///
/// # Safety
/// Both must be valid for w x h at their strides.
pub unsafe fn average<P: Pixel>(dst: *mut P, dstride: usize, src: *const P, sstride: usize, w: usize, h: usize) {
    for r in 0..h {
        let d = dst.add(r * dstride);
        let s = src.add(r * sstride);
        for c in 0..w {
            *d.add(c) = P::from_i32(((*d.add(c)).to_i32() + (*s.add(c)).to_i32() + 1) >> 1);
        }
    }
}

// ---- inverse transforms (8.7) ----
//
// The 1D transforms are written once over `Lanes`: plain i64 (the reference, any bit depth and any input), and in
// `simd` eight 32-bit lanes at a time (8-bit streams, whose transform values fit 16 bits: 8.7.2's conformance
// requirement, so every product and sum here fits 32 bits). The idct's recursion (8.7.1.3) runs as a loop over
// its steps, smallest size first, so the whole transform inlines into one function.

/// What the 1D transforms need of a number (or of a vector of them).
pub trait Lanes: Copy {
    fn add(self, o: Self) -> Self;
    fn sub(self, o: Self) -> Self;
    /// Times a constant (a cosine or sine of 8.7.1.1, at most 16384).
    fn mulc(self, c: i64) -> Self;
    /// Round2( x, n ), n >= 1.
    fn round2(self, n: u32) -> Self;
    /// x >> n (arithmetic).
    fn shr(self, n: u32) -> Self;
}

impl Lanes for i64 {
    #[inline(always)]
    fn add(self, o: i64) -> i64 {
        self.wrapping_add(o)
    }
    #[inline(always)]
    fn sub(self, o: i64) -> i64 {
        self.wrapping_sub(o)
    }
    #[inline(always)]
    fn mulc(self, c: i64) -> i64 {
        self.wrapping_mul(c)
    }
    #[inline(always)]
    fn round2(self, n: u32) -> i64 {
        self.wrapping_add(1 << (n - 1)) >> n
    }
    #[inline(always)]
    fn shr(self, n: u32) -> i64 {
        self >> n
    }
}

#[inline(always)]
fn brev(bits: u32, x: usize) -> usize {
    let mut t = 0;
    for i in 0..bits {
        t |= ((x >> i) & 1) << (bits - 1 - i);
    }
    t
}

#[inline(always)]
fn cos64(angle: i32) -> i64 {
    let a2 = angle & 127;
    (match a2 {
        0..=32 => COS64_LOOKUP[a2 as usize],
        33..=64 => -COS64_LOOKUP[(64 - a2) as usize],
        65..=96 => -COS64_LOOKUP[(a2 - 64) as usize],
        _ => COS64_LOOKUP[(128 - a2) as usize],
    }) as i64
}

#[inline(always)]
fn sin64(angle: i32) -> i64 {
    cos64(angle - 32)
}

/// B( a, b, angle, flip ).
#[inline(always)]
fn bf<L: Lanes>(t: &mut [L], a: usize, b: usize, angle: i32, flip: bool) {
    let (c, s) = (cos64(angle), sin64(angle));
    let x = t[a].mulc(c).sub(t[b].mulc(s));
    let y = t[a].mulc(s).add(t[b].mulc(c));
    t[a] = x.round2(14);
    t[b] = y.round2(14);
    if flip {
        t.swap(a, b);
    }
}

/// H( a, b, flip ).
#[inline(always)]
fn hf<L: Lanes>(t: &mut [L], a: usize, b: usize, flip: bool) {
    let (a, b) = if flip { (b, a) } else { (a, b) };
    let (x, y) = (t[a], t[b]);
    t[a] = x.add(y);
    t[b] = x.sub(y);
}

/// SB( a, b, angle, flip ) into S.
#[inline(always)]
fn sb<L: Lanes>(t: &[L], s: &mut [L], a: usize, b: usize, angle: i32, flip: bool) {
    let (c, si) = (cos64(angle), sin64(angle));
    s[a] = t[a].mulc(c).sub(t[b].mulc(si));
    s[b] = t[a].mulc(si).add(t[b].mulc(c));
    if flip {
        s.swap(a, b);
    }
}

/// SH( a, b ).
#[inline(always)]
fn sh<L: Lanes>(t: &mut [L], s: &[L], a: usize, b: usize) {
    t[a] = s[a].add(s[b]).round2(14);
    t[b] = s[a].sub(s[b]).round2(14);
}

/// The inverse DCT array permutation (8.7.1.2).
#[inline(always)]
fn dct_permute<L: Lanes>(t: &mut [L], n: u32) {
    let n0 = 1usize << n;
    let mut copy = [t[0]; 32];
    copy[..n0].copy_from_slice(&t[..n0]);
    for i in 0..n0 {
        t[i] = copy[brev(n, i)];
    }
}

/// The steps of the inverse DCT process (8.7.1.3) at size 2^n, after the same process at 2^(n-1) on the first half.
#[inline(always)]
fn idct_steps<L: Lanes>(t: &mut [L], n: u32) {
    let n0 = 1usize << n;
    let n1 = n0 >> 1;
    let n2 = n0 >> 2;
    let n3 = n0 >> 3;
    let ni = n as usize;
    for i in 0..n2 {
        bf(t, n1 + i, n0 - 1 - i, 32 - brev(5, n1 + i) as i32, false);
    }
    if n >= 3 {
        for i in 0..n3 {
            for j in 0..2 {
                hf(t, n1 + 4 * i + 2 * j, n1 + 1 + 4 * i + 2 * j, j == 1);
            }
        }
    }
    if n == 5 {
        for i in 0..2 {
            for j in 0..2 {
                bf(t, n0 - ni + 3 - n2 * j - 4 * i, n1 + ni - 4 + n2 * j + 4 * i, 28 - 16 * i as i32 + 56 * j as i32, true);
            }
        }
        for i in 0..2 {
            for j in 0..4 {
                hf(t, n1 + n3 * j + i, n1 + n2 - 5 + n3 * j - i, j & 1 == 1);
            }
        }
    }
    if n >= 4 {
        for i in 0..=(n == 5) as usize {
            for j in 0..2 {
                bf(t, n0 - ni + 2 - i - n2 * j, n1 + ni - 3 + i + n2 * j, 24 + 48 * j as i32, true);
            }
        }
        for i in 0..(2 * ni - 6) {
            for j in 0..2 {
                hf(t, n1 + n2 * j + i, n1 + n2 - 1 + n2 * j - i, j & 1 == 1);
            }
        }
    }
    if n >= 3 {
        for i in 0..n3 {
            bf(t, n0 - n3 - 1 - i, n1 + n3 + i, 16, true);
        }
    }
    for i in 0..n1 {
        hf(t, i, n0 - 1 - i, false);
    }
}

/// The inverse DCT process (8.7.1.3) on T[0..2^n]: the recursion from 4 points up, as a loop.
#[inline(always)]
fn idct<L: Lanes>(t: &mut [L], n: u32) {
    bf(t, 0, 1, 16, true);
    for m in 2..=n {
        idct_steps(t, m);
    }
}

/// The ADST input permutation (8.7.1.4).
#[inline(always)]
fn adst_in<L: Lanes>(t: &mut [L], n: u32) {
    let n0 = 1usize << n;
    let n1 = n0 >> 1;
    let mut copy = [t[0]; 32];
    copy[..n0].copy_from_slice(&t[..n0]);
    for i in 0..n1 {
        t[2 * i] = copy[n0 - 1 - 2 * i];
        t[2 * i + 1] = copy[2 * i];
    }
}

/// The ADST output permutation (8.7.1.5).
#[inline(always)]
fn adst_out<L: Lanes>(t: &mut [L], n: u32) {
    let n0 = 1usize << n;
    let mut copy = [t[0]; 32];
    copy[..n0].copy_from_slice(&t[..n0]);
    if n == 4 {
        for a in 0..2 {
            for b in 0..2 {
                for c in 0..2 {
                    for d in 0..2 {
                        t[8 * a + 4 * b + 2 * c + d] = copy[8 * (d ^ c) + 4 * (c ^ b) + 2 * (b ^ a) + a];
                    }
                }
            }
        }
    } else {
        for a in 0..2 {
            for b in 0..2 {
                for c in 0..2 {
                    t[4 * a + 2 * b + c] = copy[4 * (c ^ b) + 2 * (b ^ a) + a];
                }
            }
        }
    }
}

const SINPI_1_9: i64 = 5283;
const SINPI_2_9: i64 = 9929;
const SINPI_3_9: i64 = 13377;
const SINPI_4_9: i64 = 15212;

#[inline(always)]
fn iadst4<L: Lanes>(t: &mut [L]) {
    let s0 = t[0].mulc(SINPI_1_9);
    let s1 = t[0].mulc(SINPI_2_9);
    let s2 = t[1].mulc(SINPI_3_9);
    let s3 = t[2].mulc(SINPI_4_9);
    let s4 = t[2].mulc(SINPI_1_9);
    let s5 = t[3].mulc(SINPI_2_9);
    let s6 = t[3].mulc(SINPI_4_9);
    let v = t[0].sub(t[2]).add(t[3]);
    let s7 = v.mulc(SINPI_3_9);
    let x0 = s0.add(s3).add(s5);
    let x1 = s1.sub(s4).sub(s6);
    let x2 = s7;
    let x3 = s2;
    t[0] = x0.add(x3).round2(14);
    t[1] = x1.add(x3).round2(14);
    t[2] = x2.round2(14);
    t[3] = x0.add(x1).sub(x3).round2(14);
}

#[inline(always)]
fn iadst8<L: Lanes>(t: &mut [L]) {
    let mut s = [t[0]; 8];
    adst_in(t, 3);
    for i in 0..4 {
        sb(t, &mut s, 2 * i, 1 + 2 * i, 30 - 8 * i as i32, true);
    }
    for i in 0..4 {
        sh(t, &s, i, 4 + i);
    }
    for i in 0..2 {
        sb(t, &mut s, 4 + 3 * i, 5 + i, 24 - 16 * i as i32, true);
    }
    for i in 0..2 {
        sh(t, &s, 4 + i, 6 + i);
    }
    for i in 0..2 {
        hf(t, i, 2 + i, false);
    }
    for i in 0..2 {
        bf(t, 2 + 4 * i, 3 + 4 * i, 16, true);
    }
    adst_out(t, 3);
    for i in 0..4 {
        t[1 + 2 * i] = t[1 + 2 * i].mulc(-1);
    }
}

#[inline(always)]
fn iadst16<L: Lanes>(t: &mut [L]) {
    let mut s = [t[0]; 16];
    adst_in(t, 4);
    for i in 0..8 {
        sb(t, &mut s, 2 * i, 1 + 2 * i, 31 - 4 * i as i32, true);
    }
    for i in 0..8 {
        sh(t, &s, i, 8 + i);
    }
    for i in 0..4 {
        sb(t, &mut s, 8 + 2 * i, 9 + 2 * i, 28 - 16 * i as i32, true);
    }
    for i in 0..4 {
        sh(t, &s, 8 + i, 12 + i);
    }
    for i in 0..4 {
        hf(t, i, 4 + i, false);
    }
    for i in 0..2 {
        for j in 0..2 {
            sb(t, &mut s, 4 + 8 * i + 3 * j, 5 + 8 * i + j, 24 - 16 * j as i32, true);
        }
    }
    for i in 0..2 {
        for j in 0..2 {
            sh(t, &s, 4 + 8 * j + i, 6 + 8 * j + i);
        }
    }
    for i in 0..2 {
        for j in 0..2 {
            hf(t, 8 * j + i, 2 + 8 * j + i, false);
        }
    }
    for i in 0..2 {
        for j in 0..2 {
            bf(t, 2 + 4 * j + 8 * i, 3 + 4 * j + 8 * i, 48 + 64 * (i ^ j) as i32, false);
        }
    }
    adst_out(t, 4);
    for i in 0..2 {
        for j in 0..2 {
            t[1 + 12 * j + 2 * i] = t[1 + 12 * j + 2 * i].mulc(-1);
        }
    }
}

#[inline(always)]
fn iadst<L: Lanes>(t: &mut [L], n: u32) {
    match n {
        2 => iadst4(t),
        3 => iadst8(t),
        _ => iadst16(t),
    }
}

/// The inverse Walsh-Hadamard transform (8.7.1.10).
#[inline(always)]
fn iwht<L: Lanes>(t: &mut [L], shift: u32) {
    let mut a = t[0].shr(shift);
    let mut c = t[1].shr(shift);
    let mut d = t[2].shr(shift);
    let mut b = t[3].shr(shift);
    a = a.add(c);
    d = d.sub(b);
    let e = a.sub(d).shr(1);
    b = e.sub(b);
    c = e.sub(c);
    a = a.sub(b);
    d = d.add(c);
    t[0] = a;
    t[1] = b;
    t[2] = c;
    t[3] = d;
}

/// One 1D transform of 2^n points: the DCT (with its input permutation) or the ADST.
#[inline(always)]
pub fn transform1d<L: Lanes>(t: &mut [L], n: u32, dct: bool) {
    if dct {
        dct_permute(t, n);
        idct(t, n);
    } else {
        iadst(t, n);
    }
}

/// The 2D inverse transform (8.7.2) of the dequantised `coef` (row-major, `1 << n` wide) into `res`. Only the first
/// `rows` rows of `coef` may hold anything but zeros (the others' row transforms are zeros, and are not run).
pub fn inverse_transform(coef: &[i32], res: &mut [i32], n: u32, tx_type: u8, lossless: bool, rows: usize) {
    // the row transforms' output, only as large as the block (setting a 32x32 one to zeros cost more than a 4x4
    // transform)
    match n {
        2 => inverse_transform_in(coef, res, n, tx_type, lossless, rows, &mut [0; 16]),
        3 => inverse_transform_in(coef, res, n, tx_type, lossless, rows, &mut [0; 64]),
        4 => inverse_transform_in(coef, res, n, tx_type, lossless, rows, &mut [0; 256]),
        _ => inverse_transform_in(coef, res, n, tx_type, lossless, rows, &mut [0; 1024]),
    }
}

#[inline(always)]
fn inverse_transform_in(coef: &[i32], res: &mut [i32], n: u32, tx_type: u8, lossless: bool, rows: usize, d: &mut [i64]) {
    let n0 = 1usize << n;
    let rows = rows.clamp(1, n0);
    let mut t = [0i64; 32];
    let row_dct = tx_type == DCT_DCT || tx_type == ADST_DCT;
    let col_dct = tx_type == DCT_DCT || tx_type == DCT_ADST;
    for i in 0..rows {
        for j in 0..n0 {
            t[j] = coef[i * n0 + j] as i64;
        }
        if lossless {
            iwht(&mut t, 2);
        } else {
            transform1d(&mut t, n, row_dct);
        }
        d[i * n0..(i + 1) * n0].copy_from_slice(&t[..n0]);
    }
    for j in 0..n0 {
        for i in 0..n0 {
            t[i] = if i < rows { d[i * n0 + j] } else { 0 };
        }
        if lossless {
            iwht(&mut t, 0);
        } else {
            transform1d(&mut t, n, col_dct);
        }
        for i in 0..n0 {
            let v = if lossless { t[i] } else { round2_64(t[i], (n + 2).min(6)) };
            res[i * n0 + j] = v as i32;
        }
    }
}

/// The residue of a DCT_DCT block whose only coefficient is the DC one: every row and column transform of a lone
/// first input gives that input times cos64( 16 ), so the block is one value.
pub fn dc_only(dc: i32, n: u32) -> i32 {
    let a = round2_64(dc as i64 * 11585, 14);
    let b = round2_64(a * 11585, 14);
    round2_64(b, (n + 2).min(6)) as i32
}

/// Adds one value to every sample of an n0 x n0 block and clips.
///
/// # Safety
/// `dst` must be valid for reads and writes of the n0 x n0 square, rows `stride` apart.
pub unsafe fn add_value<P: Pixel>(dst: *mut P, stride: usize, v: i32, n0: usize, max: i32) {
    for i in 0..n0 {
        let d = dst.add(i * stride);
        for j in 0..n0 {
            *d.add(j) = P::from_i32(((*d.add(j)).to_i32() + v).clamp(0, max));
        }
    }
}

/// Adds a residue (`res`, row-major, `n0` wide) to the predicted samples and clips (8.6.2 step 4).
///
/// # Safety
/// `dst` must be valid for reads and writes of the n0 x n0 square, rows `stride` apart.
pub unsafe fn add_residue<P: Pixel>(dst: *mut P, stride: usize, res: &[i32], n0: usize, max: i32) {
    for i in 0..n0 {
        let d = dst.add(i * stride);
        for j in 0..n0 {
            let v = (*d.add(j)).to_i32() + res[i * n0 + j];
            *d.add(j) = P::from_i32(v.clamp(0, max));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The 1D DCT matches the cosine sums it approximates (within the rounding of each butterfly), at every size:
    /// a check on the reading of 8.7.1.3's index formulas.
    #[test]
    fn the_inverse_dct_is_close_to_the_cosine_sum_at_every_size() {
        for n in 2..=5u32 {
            let n0 = 1usize << n;
            for k in 0..n0 {
                let mut t = [0i64; 32];
                t[k] = 1000;
                dct_permute(&mut t, n);
                idct(&mut t, n);
                for (x, &v) in t.iter().enumerate().take(n0) {
                    let c = if k == 0 { std::f64::consts::FRAC_1_SQRT_2 } else { 1.0 };
                    let want = 1000.0 * c * ((2 * x + 1) as f64 * k as f64 * std::f64::consts::PI / (2.0 * n0 as f64)).cos();
                    assert!((v as f64 - want).abs() < 2.0 + n as f64, "n {n} k {k} x {x}: {v} against {want:.1}");
                }
            }
        }
    }

    #[test]
    fn the_inverse_adst_is_close_to_the_sine_sums() {
        // ADST8/16: sin(pi (2x+1)(2k+1) / 4N); ADST4: sin(pi (x+1)(2k+1) / 9) scaled by 2 sqrt(2) / 3
        for n in 2..=4u32 {
            let n0 = 1usize << n;
            for k in 0..n0 {
                let mut t = [0i64; 32];
                t[k] = 1000;
                iadst(&mut t, n);
                for (x, &v) in t.iter().enumerate().take(n0) {
                    let want = if n == 2 {
                        1000.0 * 2.0 * 2f64.sqrt() / 3.0 * ((x + 1) as f64 * (2 * k + 1) as f64 * std::f64::consts::PI / 9.0).sin()
                    } else {
                        1000.0 * ((2 * x + 1) as f64 * (2 * k + 1) as f64 * std::f64::consts::PI / (4.0 * n0 as f64)).sin()
                    };
                    assert!((v as f64 - want).abs() < 3.0 + n as f64, "n {n} k {k} x {x}: {v} against {want:.1}");
                }
            }
        }
    }
}
