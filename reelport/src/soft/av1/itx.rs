//! Dequantization and reconstruction (7.12.3) and the inverse transforms (7.13): DCT 4 to 64, ADST 4 to 16, identity
//! 4 to 32 and Walsh-Hadamard, written as the specification's butterflies.

use super::tables::*;
use super::*;

#[inline(always)]
fn cos128(angle: i32) -> i64 {
    let a = angle & 255;
    (match a {
        0..=64 => COS128_LOOKUP[a as usize],
        65..=128 => -COS128_LOOKUP[(128 - a) as usize],
        129..=192 => -COS128_LOOKUP[(a - 128) as usize],
        _ => COS128_LOOKUP[(256 - a) as usize],
    }) as i64
}

#[inline(always)]
fn sin128(angle: i32) -> i64 {
    cos128(angle - 64)
}

#[inline(always)]
fn r12(x: i64) -> i32 {
    ((x + (1 << 11)) >> 12) as i32
}

/// One value of a transform's array, or eight of them (eight transforms at once): the butterflies B and H of
/// 7.13.2.1 and 7.13.2.2 and the other steps that work on single values.
pub trait Lane: Copy + Default {
    /// B( a, b, angle, flip ).
    fn bf(t: &mut [Self], a: usize, b: usize, angle: i32, flip: bool);
    /// H( a, b, flip, r ).
    fn hf(t: &mut [Self], a: usize, b: usize, flip: bool, r: u32);
    fn neg(self) -> Self;
    /// The inverse ADST4 (7.13.2.6).
    fn adst4(t: &mut [Self]);
    /// The inverse identity transform (7.13.2.15) of 2^n values.
    fn identity(t: &mut [Self], n: u32);
}

/// The specification's arithmetic (products and sums in 64 bits): the reference.
impl Lane for i32 {
    #[inline(always)]
    fn bf(t: &mut [i32], a: usize, b: usize, angle: i32, flip: bool) {
        let (ta, tb) = (t[a] as i64, t[b] as i64);
        let x = ta * cos128(angle) - tb * sin128(angle);
        let y = ta * sin128(angle) + tb * cos128(angle);
        t[a] = r12(x);
        t[b] = r12(y);
        if flip {
            t.swap(a, b);
        }
    }

    #[inline(always)]
    fn hf(t: &mut [i32], a: usize, b: usize, flip: bool, r: u32) {
        let (a, b) = if flip { (b, a) } else { (a, b) };
        let (x, y) = (t[a] as i64, t[b] as i64);
        let lo = -(1i64 << (r - 1));
        let hi = (1i64 << (r - 1)) - 1;
        t[a] = (x + y).clamp(lo, hi) as i32;
        t[b] = (x - y).clamp(lo, hi) as i32;
    }

    #[inline(always)]
    fn neg(self) -> i32 {
        self.wrapping_neg()
    }

    fn adst4(t: &mut [i32]) {
        const S1: i64 = 1321;
        const S2: i64 = 2482;
        const S3: i64 = 3344;
        const S4: i64 = 3803;
        let (t0, t1, t2, t3) = (t[0] as i64, t[1] as i64, t[2] as i64, t[3] as i64);
        let mut s = [S1 * t0, S2 * t0, S3 * t1, S4 * t2, S1 * t2, S2 * t3, S4 * t3];
        let a7 = t0 - t2;
        let b7 = a7 + t3;
        s[0] += s[3];
        s[1] -= s[4];
        s[3] = s[2];
        s[2] = S3 * b7;
        s[0] += s[5];
        s[1] -= s[6];
        let x0 = s[0] + s[3];
        let x1 = s[1] + s[3];
        let x2 = s[2];
        let x3 = s[0] + s[1] - s[3];
        t[0] = r12(x0);
        t[1] = r12(x1);
        t[2] = r12(x2);
        t[3] = r12(x3);
    }

    fn identity(t: &mut [i32], n: u32) {
        let len = 1usize << n;
        for v in t[..len].iter_mut() {
            *v = match n {
                2 => r12(*v as i64 * 5793),
                3 => v.wrapping_mul(2),
                4 => r12(*v as i64 * 11586),
                _ => v.wrapping_mul(4),
            };
        }
    }
}

/// Eight transforms at once, in 32-bit arithmetic: the same results as the reference for every conformant stream
/// (the specification requires the values of T and of the ADST's sums to fit in 8 + BitDepth and 8 + BitDepth + 12
/// bits, so no product or sum here leaves 32 bits); other input wraps instead of panicking.
impl Lane for [i32; 8] {
    #[inline(always)]
    fn bf(t: &mut [[i32; 8]], a: usize, b: usize, angle: i32, flip: bool) {
        let (c, s) = (cos128(angle) as i32, sin128(angle) as i32);
        let (ta, tb) = (t[a], t[b]);
        let mut x = [0i32; 8];
        let mut y = [0i32; 8];
        for l in 0..8 {
            x[l] = ta[l].wrapping_mul(c).wrapping_sub(tb[l].wrapping_mul(s)).wrapping_add(1 << 11) >> 12;
            y[l] = ta[l].wrapping_mul(s).wrapping_add(tb[l].wrapping_mul(c)).wrapping_add(1 << 11) >> 12;
        }
        if flip {
            t[a] = y;
            t[b] = x;
        } else {
            t[a] = x;
            t[b] = y;
        }
    }

    #[inline(always)]
    fn hf(t: &mut [[i32; 8]], a: usize, b: usize, flip: bool, r: u32) {
        let (a, b) = if flip { (b, a) } else { (a, b) };
        let (x, y) = (t[a], t[b]);
        let lo = -(1i32 << (r - 1));
        let hi = (1i32 << (r - 1)) - 1;
        let mut s = [0i32; 8];
        let mut d = [0i32; 8];
        for l in 0..8 {
            s[l] = x[l].saturating_add(y[l]).clamp(lo, hi);
            d[l] = x[l].saturating_sub(y[l]).clamp(lo, hi);
        }
        t[a] = s;
        t[b] = d;
    }

    #[inline(always)]
    fn neg(self) -> [i32; 8] {
        self.map(|v| v.wrapping_neg())
    }

    fn adst4(t: &mut [[i32; 8]]) {
        for l in 0..8 {
            let (t0, t1, t2, t3) = (t[0][l], t[1][l], t[2][l], t[3][l]);
            let m = |k: i32, v: i32| k.wrapping_mul(v);
            let mut s = [m(1321, t0), m(2482, t0), m(3344, t1), m(3803, t2), m(1321, t2), m(2482, t3), m(3803, t3)];
            let b7 = t0.wrapping_sub(t2).wrapping_add(t3);
            s[0] = s[0].wrapping_add(s[3]);
            s[1] = s[1].wrapping_sub(s[4]);
            s[3] = s[2];
            s[2] = m(3344, b7);
            s[0] = s[0].wrapping_add(s[5]);
            s[1] = s[1].wrapping_sub(s[6]);
            let r = |x: i32| x.wrapping_add(1 << 11) >> 12;
            t[0][l] = r(s[0].wrapping_add(s[3]));
            t[1][l] = r(s[1].wrapping_add(s[3]));
            t[2][l] = r(s[2]);
            t[3][l] = r(s[0].wrapping_add(s[1]).wrapping_sub(s[3]));
        }
    }

    fn identity(t: &mut [[i32; 8]], n: u32) {
        let len = 1usize << n;
        for v in t[..len].iter_mut() {
            for x in v.iter_mut() {
                *x = match n {
                    2 => x.wrapping_mul(5793).wrapping_add(1 << 11) >> 12,
                    3 => x.wrapping_mul(2),
                    4 => x.wrapping_mul(11586).wrapping_add(1 << 11) >> 12,
                    _ => x.wrapping_mul(4),
                };
            }
        }
    }
}

/// brev( numBits, x ): the low `bits` bits of x in reverse order.
#[inline(always)]
fn brev(bits: u32, x: usize) -> usize {
    ((x as u32).reverse_bits() >> (32 - bits)) as usize
}

/// The inverse DCT (7.13.2.3) of 2^n values.
pub fn idct<T: Lane>(t: &mut [T], n: u32, r: u32) {
    let len = 1usize << n;
    let mut copy = [T::default(); 64];
    copy[..len].copy_from_slice(&t[..len]);
    for i in 0..len {
        t[i] = copy[brev(n, i)];
    }
    if n == 6 {
        for i in 0..16 {
            T::bf(t, 32 + i, 63 - i, 63 - 4 * brev(4, i) as i32, false);
        }
    }
    if n >= 5 {
        for i in 0..8 {
            T::bf(t, 16 + i, 31 - i, 6 + ((brev(3, 7 - i) as i32) << 3), false);
        }
    }
    if n == 6 {
        for i in 0..16 {
            T::hf(t, 32 + i * 2, 33 + i * 2, i & 1 == 1, r);
        }
    }
    if n >= 4 {
        for i in 0..4 {
            T::bf(t, 8 + i, 15 - i, 12 + ((brev(2, 3 - i) as i32) << 4), false);
        }
    }
    if n >= 5 {
        for i in 0..8 {
            T::hf(t, 16 + 2 * i, 17 + 2 * i, i & 1 == 1, r);
        }
    }
    if n == 6 {
        for i in 0..4 {
            for j in 0..2 {
                T::bf(t, 62 - i * 4 - j, 33 + i * 4 + j, 60 - 16 * brev(2, i) as i32 + 64 * j as i32, true);
            }
        }
    }
    if n >= 3 {
        for i in 0..2 {
            T::bf(t, 4 + i, 7 - i, 56 - 32 * i as i32, false);
        }
    }
    if n >= 4 {
        for i in 0..4 {
            T::hf(t, 8 + 2 * i, 9 + 2 * i, i & 1 == 1, r);
        }
    }
    if n >= 5 {
        for i in 0..2 {
            for j in 0..2 {
                T::bf(t, 30 - 4 * i - j, 17 + 4 * i + j, 24 + ((j as i32) << 6) + ((1 - i as i32) << 5), true);
            }
        }
    }
    if n == 6 {
        for i in 0..8 {
            for j in 0..2 {
                T::hf(t, 32 + i * 4 + j, 35 + i * 4 - j, i & 1 == 1, r);
            }
        }
    }
    for i in 0..2 {
        T::bf(t, 2 * i, 2 * i + 1, 32 + 16 * i as i32, i == 0);
    }
    if n >= 3 {
        for i in 0..2 {
            T::hf(t, 4 + 2 * i, 5 + 2 * i, i == 1, r);
        }
    }
    if n >= 4 {
        for i in 0..2 {
            T::bf(t, 14 - i, 9 + i, 48 + 64 * i as i32, true);
        }
    }
    if n >= 5 {
        for i in 0..4 {
            for j in 0..2 {
                T::hf(t, 16 + 4 * i + j, 19 + 4 * i - j, i & 1 == 1, r);
            }
        }
    }
    if n == 6 {
        for i in 0..2 {
            for j in 0..4 {
                T::bf(t, 61 - i * 8 - j, 34 + i * 8 + j, 56 - i as i32 * 32 + (j as i32 >> 1) * 64, true);
            }
        }
    }
    for i in 0..2 {
        T::hf(t, i, 3 - i, false, r);
    }
    if n >= 3 {
        T::bf(t, 6, 5, 32, true);
    }
    if n >= 4 {
        for i in 0..2 {
            for j in 0..2 {
                T::hf(t, 8 + 4 * i + j, 11 + 4 * i - j, i == 1, r);
            }
        }
    }
    if n >= 5 {
        for i in 0..4 {
            T::bf(t, 29 - i, 18 + i, 48 + (i as i32 >> 1) * 64, true);
        }
    }
    if n == 6 {
        for i in 0..4 {
            for j in 0..4 {
                T::hf(t, 32 + 8 * i + j, 39 + 8 * i - j, i & 1 == 1, r);
            }
        }
    }
    if n >= 3 {
        for i in 0..4 {
            T::hf(t, i, 7 - i, false, r);
        }
    }
    if n >= 4 {
        for i in 0..2 {
            T::bf(t, 13 - i, 10 + i, 32, true);
        }
    }
    if n >= 5 {
        for i in 0..2 {
            for j in 0..4 {
                T::hf(t, 16 + i * 8 + j, 23 + i * 8 - j, i == 1, r);
            }
        }
    }
    if n == 6 {
        for i in 0..8 {
            T::bf(t, 59 - i, 36 + i, if i < 4 { 48 } else { 112 }, true);
        }
    }
    if n >= 4 {
        for i in 0..8 {
            T::hf(t, i, 15 - i, false, r);
        }
    }
    if n >= 5 {
        for i in 0..4 {
            T::bf(t, 27 - i, 20 + i, 32, true);
        }
    }
    if n == 6 {
        for i in 0..8 {
            T::hf(t, 32 + i, 47 - i, false, r);
            T::hf(t, 48 + i, 63 - i, true, r);
        }
    }
    if n >= 5 {
        for i in 0..16 {
            T::hf(t, i, 31 - i, false, r);
        }
    }
    if n == 6 {
        for i in 0..8 {
            T::bf(t, 55 - i, 40 + i, 32, true);
        }
    }
    if n == 6 {
        for i in 0..32 {
            T::hf(t, i, 63 - i, false, r);
        }
    }
}

fn adst_in_perm<T: Lane>(t: &mut [T], n: u32) {
    let n0 = 1usize << n;
    let mut copy = [T::default(); 16];
    copy[..n0].copy_from_slice(&t[..n0]);
    for i in 0..n0 {
        let idx = if i & 1 == 1 { i - 1 } else { n0 - i - 1 };
        t[i] = copy[idx];
    }
}

fn adst_out_perm<T: Lane>(t: &mut [T], n: u32) {
    let n0 = 1usize << n;
    let mut copy = [T::default(); 16];
    copy[..n0].copy_from_slice(&t[..n0]);
    for i in 0..n0 {
        let a = (i >> 3) & 1;
        let b = ((i >> 2) & 1) ^ ((i >> 3) & 1);
        let c = ((i >> 1) & 1) ^ ((i >> 2) & 1);
        let d = (i & 1) ^ ((i >> 1) & 1);
        let idx = ((d << 3) | (c << 2) | (b << 1) | a) >> (4 - n);
        t[i] = if i & 1 == 1 { copy[idx].neg() } else { copy[idx] };
    }
}

fn adst8<T: Lane>(t: &mut [T], r: u32) {
    adst_in_perm(t, 3);
    for i in 0..4 {
        T::bf(t, 2 * i, 2 * i + 1, 60 - 16 * i as i32, true);
    }
    for i in 0..4 {
        T::hf(t, i, 4 + i, false, r);
    }
    for i in 0..2 {
        T::bf(t, 4 + 3 * i, 5 + i, 48 - 32 * i as i32, true);
    }
    for i in 0..2 {
        for j in 0..2 {
            T::hf(t, 4 * j + i, 2 + 4 * j + i, false, r);
        }
    }
    for i in 0..2 {
        T::bf(t, 2 + 4 * i, 3 + 4 * i, 32, true);
    }
    adst_out_perm(t, 3);
}

fn adst16<T: Lane>(t: &mut [T], r: u32) {
    adst_in_perm(t, 4);
    for i in 0..8 {
        T::bf(t, 2 * i, 2 * i + 1, 62 - 8 * i as i32, true);
    }
    for i in 0..8 {
        T::hf(t, i, 8 + i, false, r);
    }
    for i in 0..2 {
        T::bf(t, 8 + 2 * i, 9 + 2 * i, 56 - 32 * i as i32, true);
        T::bf(t, 13 + 2 * i, 12 + 2 * i, 8 + 32 * i as i32, true);
    }
    for i in 0..4 {
        for j in 0..2 {
            T::hf(t, 8 * j + i, 4 + 8 * j + i, false, r);
        }
    }
    for i in 0..2 {
        for j in 0..2 {
            T::bf(t, 4 + 8 * j + 3 * i, 5 + 8 * j + i, 48 - 32 * i as i32, true);
        }
    }
    for i in 0..2 {
        for j in 0..4 {
            T::hf(t, 4 * j + i, 2 + 4 * j + i, false, r);
        }
    }
    for i in 0..4 {
        T::bf(t, 2 + 4 * i, 3 + 4 * i, 32, true);
    }
    adst_out_perm(t, 4);
}

pub fn iadst<T: Lane>(t: &mut [T], n: u32, r: u32) {
    match n {
        2 => T::adst4(t),
        3 => adst8(t, r),
        _ => adst16(t, r),
    }
}

fn iwht(t: &mut [i32], shift: u32) {
    let mut a = t[0] >> shift;
    let mut c = t[1] >> shift;
    let mut d = t[2] >> shift;
    let mut b = t[3] >> shift;
    a += c;
    d -= b;
    let e = (a - d) >> 1;
    b = e - b;
    c = e - c;
    a -= b;
    d += c;
    t[0] = a;
    t[1] = b;
    t[2] = c;
    t[3] = d;
}

pub fn row_kind(t: u8) -> u8 {
    match t {
        DCT_DCT | ADST_DCT | FLIPADST_DCT | H_DCT => 0,
        DCT_ADST | ADST_ADST | DCT_FLIPADST | FLIPADST_FLIPADST | ADST_FLIPADST | FLIPADST_ADST | H_ADST | H_FLIPADST => 1,
        _ => 2,
    }
}

pub fn col_kind(t: u8) -> u8 {
    match t {
        DCT_DCT | DCT_ADST | DCT_FLIPADST | V_DCT => 0,
        ADST_DCT | ADST_ADST | FLIPADST_DCT | FLIPADST_FLIPADST | ADST_FLIPADST | FLIPADST_ADST | V_ADST | V_FLIPADST => 1,
        _ => 2,
    }
}

/// The arrays of one tile's reconstruction (kept, so no call clears 20 KB).
pub struct Scratch {
    pub dq: [i32; 1024],
    pub res: [[i32; 64]; 64],
}

impl Default for Scratch {
    fn default() -> Self {
        Scratch { dq: [0; 1024], res: [[0; 64]; 64] }
    }
}

/// Dequantizes the levels in `quant` (cleared afterwards), inverse transforms them and adds the residual to the
/// samples at `origin` of `buf` (the reconstruct process, 7.12.3).
#[allow(clippy::too_many_arguments)]
pub fn reconstruct<P: Pixel>(buf: &mut [P], origin: usize, stride: usize, tx: usize, tx_type: u8, quant: &mut [i32; 1024], _eob: usize, dc_q: i32, ac_q: i32, qm: Option<(usize, usize)>, lossless: bool, bd: u32, scratch: &mut Scratch) {
    let dq_denom: i64 = match tx {
        TX_32X32 | TX_16X32 | TX_32X16 | TX_16X64 | TX_64X16 => 2,
        TX_64X64 | TX_32X64 | TX_64X32 => 4,
        _ => 1,
    };
    let log2w = TX_WIDTH_LOG2[tx] as u32;
    let log2h = TX_HEIGHT_LOG2[tx] as u32;
    let (w, h) = (1usize << log2w, 1usize << log2h);
    let tw = w.min(32);
    let th = h.min(32);
    let flip_ud = matches!(tx_type, FLIPADST_DCT | FLIPADST_ADST | V_FLIPADST | FLIPADST_FLIPADST);
    let flip_lr = matches!(tx_type, DCT_FLIPADST | ADST_FLIPADST | H_FLIPADST | FLIPADST_FLIPADST);
    let lim = 1i64 << (7 + bd);
    // Dequant[ i ][ j ] for i < th, j < tw (stride 32); the rows past the last one with a coefficient stay zero
    // through the row transforms (every transform of zeros is zero), so they are not transformed
    let dq = &mut scratch.dq;
    for i in 0..th {
        dq[i * 32..i * 32 + tw].fill(0);
    }
    let mut rows = 0;
    let mut only_dc = true;
    for i in 0..th {
        for j in 0..tw {
            let level = quant[i * tw + j];
            if level == 0 {
                continue;
            }
            rows = i + 1;
            only_dc &= i == 0 && j == 0;
            let q = if i == 0 && j == 0 { dc_q } else { ac_q } as i64;
            let q2 = match qm {
                Some((lvl, uv)) => round2_64(q * QUANTIZER_MATRIX[lvl.min(14)][uv][QM_OFFSET[tx] as usize + i * tw + j] as i64, 5),
                None => q,
            };
            let v = level as i64 * q2;
            let v2 = if v < 0 { -((-v) & 0xFFFFFF) / dq_denom } else { (v & 0xFFFFFF) / dq_denom };
            dq[i * 32 + j] = v2.clamp(-lim, lim - 1) as i32;
        }
    }
    quant[..tw * th].fill(0);
    if !lossless && super::kernels::level() >= 2 {
        super::kernels::itx_add(buf, origin, stride, tx, tx_type, &scratch.dq, &mut scratch.res, rows, only_dc, bd);
        return;
    }
    let mut res = [0i32; 64 * 64];
    let res = &mut res[..w * h];
    let row_shift = if lossless { 0 } else { TRANSFORM_ROW_SHIFT[tx] as u32 };
    let col_shift = if lossless { 0 } else { 4 };
    let row_r = bd + 8;
    let col_r = (bd + 6).max(16);
    let rk = row_kind(tx_type);
    let ck = col_kind(tx_type);
    let mut t = [0i32; 64];
    let col_lo = -(1i32 << (col_r - 1));
    let col_hi = (1i32 << (col_r - 1)) - 1;
    for i in 0..rows.min(h) {
        for j in 0..w {
            t[j] = if j < 32 { dq[i * 32 + j] } else { 0 };
        }
        if (log2w as i32 - log2h as i32).abs() == 1 {
            for j in 0..w {
                t[j] = r12(t[j] as i64 * 2896);
            }
        }
        if lossless {
            iwht(&mut t, 2);
        } else if rk == 0 {
            idct(&mut t, log2w, row_r);
        } else if rk == 1 {
            iadst(&mut t, log2w, row_r);
        } else {
            i32::identity(&mut t, log2w);
        }
        for j in 0..w {
            res[i * w + j] = round2(t[j], row_shift).clamp(col_lo, col_hi);
        }
    }
    // a block with only its DC coefficient and DCT both ways: every column holds one value at the top (equal across
    // the row if the row transform gave one value), so one column transform serves all of them
    let same_cols = only_dc && !lossless && rk == 0 && ck == 0 && res[..w].iter().all(|&v| v == res[0]);
    let mut first = true;
    for j in 0..w {
        if same_cols && !first {
            for i in 0..h {
                res[i * w + j] = res[i * w];
            }
            continue;
        }
        first = false;
        for i in 0..h {
            t[i] = res[i * w + j];
        }
        if lossless {
            iwht(&mut t, 0);
        } else if ck == 0 {
            idct(&mut t, log2h, col_r);
        } else if ck == 1 {
            iadst(&mut t, log2h, col_r);
        } else {
            i32::identity(&mut t, log2h);
        }
        for i in 0..h {
            res[i * w + j] = round2(t[i], col_shift);
        }
    }
    let max = (1i32 << bd) - 1;
    for i in 0..h {
        for j in 0..w {
            let xx = if flip_lr { w - j - 1 } else { j };
            let yy = if flip_ud { h - i - 1 } else { i };
            let k = origin + yy * stride + xx;
            buf[k] = P::from_i32((buf[k].to_i32() + res[i * w + j]).clamp(0, max));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The DCT of a single DC value is flat; an ADST and the identity transform of zeros stay zero.
    #[test]
    fn the_transforms_of_simple_inputs() {
        for n in 2..=6u32 {
            let mut t = [0i32; 64];
            t[0] = 1024;
            idct(&mut t, n, 18);
            let len = 1usize << n;
            assert!(t[..len].iter().all(|&v| v == t[0]), "n {n}: {:?}", &t[..len]);
            assert_eq!(t[0], 724);
        }
        for n in 2..=4u32 {
            let mut t = [0i32; 64];
            iadst(&mut t, n, 18);
            assert!(t.iter().all(|&v| v == 0));
        }
    }
}
