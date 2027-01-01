//! The loop filter (8.8): per superblock, plane and direction, the edge decisions of 8.8.2 to 8.8.4 for each run
//! of 8 samples that share them (one 8x8 block of luma, two of 4:2:0 chroma), and the sample filters of 8.8.5.
//!
//! What the decisions read of each 8x8 block of mode info (its level, transform sizes, whether transform edges
//! apply inside it, and whether it is the first column or row of its block) is written as the block is decoded, two
//! octets per 8x8 (`lf_info`), so the filter never reads the mode info itself.

use super::{Pixel, TX_16X16, TX_4X4, TX_8X8};

/// `lf_info` flags: the 8x8 is in its block's first column, first row; transform edges apply inside its block (an
/// intra block, or one coded with coefficients). Bits 3 and 4 hold the luma transform size, 5 and 6 the chroma one.
pub const LF_LEFT: u8 = 1;
pub const LF_TOP: u8 = 2;
pub const LF_INNER: u8 = 4;

/// The strength of one filtered run (8.8.4).
#[derive(Clone, Copy, Default)]
pub struct Strength {
    pub limit: i32,
    pub blimit: i32,
    pub thresh: i32,
}

/// limit, blimit and thresh for each level and the frame's sharpness.
pub fn strengths(sharpness: u8) -> [Strength; 64] {
    let mut t = [Strength::default(); 64];
    let shift = if sharpness > 4 { 2 } else if sharpness > 0 { 1 } else { 0 };
    for (lvl, s) in t.iter_mut().enumerate() {
        let lvl = lvl as i32;
        let limit = if sharpness > 0 { (lvl >> shift).clamp(1, 9 - sharpness as i32) } else { (lvl >> shift).max(1) };
        *s = Strength { limit, blimit: 2 * (lvl + 2) + limit, thresh: lvl >> 4 };
    }
    t
}

/// Filters one run of `n` samples along an edge: sample k of the run is at `p + k * along`, its neighbours across
/// the edge at `p + j * across` (j = -8..7). `size`: the filter size of 8.8.3 (TX_4X4, TX_8X8, TX_16X16).
///
/// # Safety
/// Every sample read (8 before the edge to 7 after it, for each of the n samples) must be valid.
#[allow(clippy::too_many_arguments)]
pub unsafe fn filter_run<P: Pixel>(p: *mut P, along: isize, across: isize, n: usize, size: u8, s: Strength, bd: u32) {
    let sh = bd - 8;
    let (limit, blimit, thresh) = (s.limit << sh, s.blimit << sh, s.thresh << sh);
    let one = 1i32 << sh;
    for k in 0..n {
        let q = p.offset(k as isize * along);
        let at = |j: isize| (*q.offset(j * across)).to_i32();
        let (p3, p2, p1, p0) = (at(-4), at(-3), at(-2), at(-1));
        let (q0, q1, q2, q3) = (at(0), at(1), at(2), at(3));
        let hev = (p1 - p0).abs() > thresh || (q1 - q0).abs() > thresh;
        let mask = (p3 - p2).abs() > limit
            || (p2 - p1).abs() > limit
            || (p1 - p0).abs() > limit
            || (q1 - q0).abs() > limit
            || (q2 - q1).abs() > limit
            || (q3 - q2).abs() > limit
            || (p0 - q0).abs() * 2 + (p1 - q1).abs() / 2 > blimit;
        if mask {
            continue;
        }
        let flat = size >= TX_8X8
            && (p1 - p0).abs() <= one
            && (q1 - q0).abs() <= one
            && (p2 - p0).abs() <= one
            && (q2 - q0).abs() <= one
            && (p3 - p0).abs() <= one
            && (q3 - q0).abs() <= one;
        if size == TX_4X4 || !flat {
            narrow(q, across, hev, bd);
            continue;
        }
        let flat2 = size >= TX_16X16 && (4..8).all(|j| (at(-1 - j) - p0).abs() <= one && (at(j) - q0).abs() <= one);
        wide(q, across, if size == TX_8X8 || !flat2 { 3 } else { 4 });
    }
}

/// The narrow filter (8.8.5.2).
unsafe fn narrow<P: Pixel>(q: *mut P, across: isize, hev: bool, bd: u32) {
    let lo = -(1i32 << (bd - 1));
    let hi = (1i32 << (bd - 1)) - 1;
    let c = |v: i32| v.clamp(lo, hi);
    let off = 0x80i32 << (bd - 8);
    let at = |j: isize| (*q.offset(j * across)).to_i32();
    let ps1 = at(-2) - off;
    let ps0 = at(-1) - off;
    let qs0 = at(0) - off;
    let qs1 = at(1) - off;
    let f = if hev { c(ps1 - qs1) } else { 0 };
    let f = c(f + 3 * (qs0 - ps0));
    let f1 = c(f + 4) >> 3;
    let f2 = c(f + 3) >> 3;
    *q = P::from_i32(c(qs0 - f1) + off);
    *q.offset(-across) = P::from_i32(c(ps0 + f2) + off);
    if !hev {
        let f = (f1 + 1) >> 1;
        *q.offset(across) = P::from_i32(c(qs1 - f) + off);
        *q.offset(-2 * across) = P::from_i32(c(ps1 + f) + off);
    }
}

/// The wide filter (8.8.5.3) with 2^log2 taps.
unsafe fn wide<P: Pixel>(q: *mut P, across: isize, log2: u32) {
    let n = (1isize << (log2 - 1)) - 1;
    let mut v = [0i32; 16];
    for j in -(n + 1)..=n {
        v[(j + 8) as usize] = (*q.offset(j * across)).to_i32();
    }
    let mut f = [0i32; 16];
    for i in -n..n {
        let mut t = v[(i + 8) as usize];
        for j in -n..=n {
            let p = (i + j).clamp(-(n + 1), n);
            t += v[(p + 8) as usize];
        }
        f[(i + 8) as usize] = (t + (1 << (log2 - 1))) >> log2;
    }
    for i in -n..n {
        *q.offset(i * across) = P::from_i32(f[(i + 8) as usize]);
    }
}

/// What the filter of one frame reads: each 8x8's `lf_info` (written by the tiles as they decode) and the
/// strength of each level.
pub struct Plan<'a> {
    /// MiRows x MiCols entries of [level, flags] (`LF_*`); level 0: not filtered.
    pub lf: *const [u8; 2],
    pub mi_cols: usize,
    pub mi_rows: usize,
    pub strengths: &'a [Strength; 64],
    pub bd: u32,
}

/// The uv transform size of a block (get_uv_tx_size( ), 4:2:0).
#[inline]
pub fn uv_tx(size: u8, tx: u8) -> u8 {
    if size < super::BLOCK_8X8 {
        return TX_4X4;
    }
    // the largest transform of the 4:2:0 chroma block (max_txsize_lookup of ss_size_lookup[size][1][1])
    tx.min(super::UV_MAX_TX[size as usize])
}

/// The `lf_info` of an 8x8 of a block (8.8.1's level from `lvl`, by segment, reference and mode type): `x0`, `y0`
/// whether it is in the block's first column, first row.
#[inline]
pub fn lf_info(lvl: &[[[u8; 2]; 4]; 8], size: u8, tx: u8, skip: bool, seg: u8, ref0: i8, y_mode: u8) -> [u8; 2] {
    let mode_type = (y_mode == super::NEARESTMV || y_mode == super::NEARMV || y_mode == super::NEWMV) as usize;
    let level = lvl[(seg & 7) as usize][ref0.clamp(0, 3) as usize][mode_type];
    let inner = if ref0 <= 0 || !skip { LF_INNER } else { 0 };
    [level, inner | ((tx & 3) << 3) | ((uv_tx(size, tx) & 3) << 5)]
}

/// One in each octet of a u64.
const B1: u64 = 0x0101_0101_0101_0101;
const B7F: u64 = 0x7f7f_7f7f_7f7f_7f7f;
const B80: u64 = 0x8080_8080_8080_8080;

/// The decisions of 8.8.2 and 8.8.3 for the 8x8 blocks of samples along one line across the edges (a column of
/// them for vertical edges, a row for horizontal ones), eight at a time, one per octet: `l` their levels, `f` their
/// flags (`LF_*`), `k` the line's index in its superblock (the edge at the blocks' start is edge 2k, in 4-sample
/// steps), `edge_flag` LF_LEFT or LF_TOP. Returns, per octet, the edge at the blocks' start and the one 4 samples
/// in: 0 not filtered, else level | filter size << 6.
///
/// `first_ok`: the line is not the picture's own edge. `last`: 4:2:0 chroma at the picture's last 8x8 column (or row)
/// of luma, where 16-sample filters become 8. `second_ok`: in which octets the edge 4 samples in may be filtered.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn decide(l: u64, f: u64, tx_shift: u32, edge_flag: u8, k: usize, first_ok: bool, last: bool, second_ok: u64) -> (u64, u64) {
    let t = (f >> tx_shift) & (3 * B1);
    let inner = (f >> 2) & B1;
    let block_edge = (f >> edge_flag.trailing_zeros()) & B1;
    let t_odd = t & B1;
    let t_hi = (t >> 1) & B1;
    let t0 = !t_hi & !t_odd & B1;
    let t2 = t_hi & !t_odd & B1;
    let t3 = t_hi & t_odd;
    let k_even = if k.is_multiple_of(2) { B1 } else { 0 };
    let k_mod4 = if k.is_multiple_of(4) { B1 } else { 0 };
    // a transform edge at 2k: 4x4 and 8x8 transforms always, 16x16 at even k, 32x32 at multiples of 4
    let tx_edge = (!t_hi & B1) | (t2 & k_even) | (t3 & k_mod4);
    let cond = if first_ok { block_edge | (inner & tx_edge) } else { 0 };
    // 8.8.3: min(tx, 16x16), a 4x4 transform at a multiple of 32 samples as 8x8
    let mut size = t - t3 + (t0 & k_mod4);
    if last {
        size -= (size >> 1) & B1;
    }
    // level 0: never filtered
    let nz = ((((l & B7F) + B7F) | l) & B80) >> 7;
    let d0 = (l | (size << 6)) & ((cond & nz) * 0xff);
    let d1 = l & ((t0 & inner & second_ok) * 0xff);
    (d0, d1)
}

/// Both passes' decisions for one plane of a superblock from its 8x8 blocks' levels and flags (`lv`, `fl`, row by
/// row; nb x nb used, zeros off the picture): for vertical edges `dv[e]` (octet: the 8x8 row along the edge), for
/// horizontal ones `dh[e]` (octet: the 8x8 column).
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn decisions(lv: &[u64; 8], fl: &[u64; 8], ss: usize, row: usize, col: usize, mi_cols: usize, mi_rows: usize) -> ([u64; 16], [u64; 16]) {
    let nb = 8 >> ss;
    let step = 1 << ss;
    let tx_shift = if ss == 0 { 3 } else { 5 };
    // the columns, for vertical edges
    let (mut lc, mut fc) = ([0u64; 8], [0u64; 8]);
    for by in 0..nb {
        for bx in 0..nb {
            lc[bx] |= ((lv[by] >> (8 * bx)) & 0xff) << (8 * by);
            fc[bx] |= ((fl[by] >> (8 * bx)) & 0xff) << (8 * by);
        }
    }
    // horizontal edges 4 samples into 4:2:0 chroma are not filtered in the picture's last 8x8 column of luma
    // when MiCols is odd
    let mut last_col = 0u64;
    if ss == 1 && mi_cols & 1 == 1 {
        for bx in 0..nb {
            if col + bx * step + 1 >= mi_cols {
                last_col |= 1 << (8 * bx);
            }
        }
    }
    let (mut dv, mut dh) = ([0u64; 16], [0u64; 16]);
    for k in 0..nb {
        let mi = col + k * step;
        let second = if mi + step - 1 < mi_cols { B1 } else { 0 };
        (dv[2 * k], dv[2 * k + 1]) = decide(lc[k], fc[k], tx_shift, LF_LEFT, k, mi > 0, ss == 1 && mi + 1 == mi_cols, second);
        let mi = row + k * step;
        let second = if mi + step - 1 < mi_rows { B1 & !last_col } else { 0 };
        (dh[2 * k], dh[2 * k + 1]) = decide(lv[k], fl[k], tx_shift, LF_TOP, k, mi > 0, ss == 1 && mi + 1 == mi_rows, second);
    }
    (dv, dh)
}

/// The runs of one plane of a superblock, both passes, from their decisions: edges in order (left to right, then
/// top to bottom), two neighbouring 8x8s along an edge with the same size and level as one run of 16.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
unsafe fn runs<P: Pixel>(plan: &Plan, base: *mut P, stride: usize, ss: usize, row: usize, col: usize, d: &[[u64; 16]; 2]) {
    let nb = 8 >> ss;
    let (x0, y0) = ((col * 8) >> ss, (row * 8) >> ss);
    let (lim_x, lim_y) = ((8 * plan.mi_cols) >> ss, (8 * plan.mi_rows) >> ss);
    for (pass, dp) in d.iter().enumerate() {
        for (e, &de) in dp.iter().enumerate().take(2 * nb) {
            if de == 0 {
                continue;
            }
            let de = de.to_le_bytes();
            let mut pos = 0;
            while pos < nb {
                let v = de[pos];
                if v == 0 {
                    pos += 1;
                    continue;
                }
                let pair = pos + 1 < nb && de[pos + 1] == v;
                let s = plan.strengths[(v & 63) as usize];
                let size = v >> 6;
                let len = if pair { 16 } else { 8 };
                if pass == 0 {
                    let (px, py) = (x0 + e * 4, y0 + pos * 8);
                    let n = len.min(lim_y - py);
                    let p = base.add(py * stride + px);
                    if pair {
                        super::simd::filter_run16(p, stride as isize, 1, n, size, s, plan.bd);
                    } else {
                        super::simd::filter_run(p, stride as isize, 1, n, size, s, plan.bd);
                    }
                } else {
                    let (px, py) = (x0 + pos * 8, y0 + e * 4);
                    let n = len.min(lim_x - px);
                    let p = base.add(py * stride + px);
                    if pair {
                        super::simd::filter_run16(p, 1, stride as isize, n, size, s, plan.bd);
                    } else {
                        super::simd::filter_run(p, 1, stride as isize, n, size, s, plan.bd);
                    }
                }
                pos += len / 8;
            }
        }
    }
}

/// One superblock (`row`, `col` in 8x8 units), every plane, both directions (8.8.2), in place. The runs are filtered
/// in an order equivalent to 8.8's: a vertical edge's run changes only its own rows and a horizontal edge's only its
/// own columns, so only the order of edges along each row (vertical edges) or column (horizontal ones) matters, and
/// that is kept; the planes are independent. The two chroma planes share their decisions.
///
/// # Safety
/// `base[plane]` must point at the plane's sample (0, 0), with every sample the superblock's filters read (8 before
/// each edge, 7 after, and the 16 positions of a run) valid at `stride[plane]` per row; `plan.lf` must hold
/// MiRows x MiCols entries.
pub unsafe fn superblock<P: Pixel>(plan: &Plan, base: [*mut P; 3], stride: [usize; 3], row: usize, col: usize) {
    let (mi_cols, mi_rows) = (plan.mi_cols, plan.mi_rows);
    // each 8x8's level and flags, one octet each (zeros off the picture)
    let (mut lv, mut fl) = ([0u64; 8], [0u64; 8]);
    for by in 0..(mi_rows - row).min(8) {
        let at = (row + by) * mi_cols + col;
        for bx in 0..(mi_cols - col).min(8) {
            // SAFETY: (row + by, col + bx) is inside the MiRows x MiCols grid
            let [l, f] = *plan.lf.add(at + bx);
            lv[by] |= (l as u64) << (8 * bx);
            fl[by] |= (f as u64) << (8 * bx);
        }
    }
    let (dv, dh) = decisions(&lv, &fl, 0, row, col, mi_cols, mi_rows);
    runs(plan, base[0], stride[0], 0, row, col, &[dv, dh]);
    // 4:2:0 chroma: the 8x8 of luma at each even column and row
    let (mut lc, mut fc) = ([0u64; 8], [0u64; 8]);
    for by in 0..4 {
        for bx in 0..4 {
            lc[by] |= ((lv[2 * by] >> (16 * bx)) & 0xff) << (8 * bx);
            fc[by] |= ((fl[2 * by] >> (16 * bx)) & 0xff) << (8 * bx);
        }
    }
    let (dv, dh) = decisions(&lc, &fc, 1, row, col, mi_cols, mi_rows);
    runs(plan, base[1], stride[1], 1, row, col, &[dv, dh]);
    runs(plan, base[2], stride[2], 1, row, col, &[dv, dh]);
}
