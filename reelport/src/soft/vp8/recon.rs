//! Scalar reconstruction kernels (RFC 6386 sections 12, 14 and 18): intra prediction, the inverse Walsh-Hadamard
//! and DCT transforms, and sub-pixel interpolation. Planes are slices with a stride; `o` is the offset of a block's
//! top left sample. These are the reference the vector versions in `simd` are checked against.

/// The six-tap filters by eighth-sample position (section 18.3).
pub const SIXTAP: [[i32; 6]; 8] = [
    [0, 0, 128, 0, 0, 0],
    [0, -6, 123, 12, -1, 0],
    [2, -11, 108, 36, -8, 1],
    [0, -9, 93, 50, -6, 0],
    [3, -16, 77, 77, -16, 3],
    [0, -6, 50, 93, -9, 0],
    [1, -8, 36, 108, -11, 2],
    [0, -1, 12, 123, -6, 0],
];

/// The bilinear filters (versions 1 to 3), the two taps of each position.
pub const BILINEAR: [[i32; 2]; 8] = [[128, 0], [112, 16], [96, 32], [80, 48], [64, 64], [48, 80], [32, 96], [16, 112]];

#[inline(always)]
fn clamp255(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

/// The inverse Walsh-Hadamard transform of the second-order block: the DC of each of the 16 luma blocks.
pub fn iwht(input: &[i16; 16]) -> [i16; 16] {
    let mut t = [0i32; 16];
    for i in 0..4 {
        let (i0, i1, i2, i3) = (input[i] as i32, input[4 + i] as i32, input[8 + i] as i32, input[12 + i] as i32);
        let a1 = i0 + i3;
        let b1 = i1 + i2;
        let c1 = i1 - i2;
        let d1 = i0 - i3;
        t[i] = a1 + b1;
        t[4 + i] = c1 + d1;
        t[8 + i] = a1 - b1;
        t[12 + i] = d1 - c1;
    }
    let mut out = [0i16; 16];
    for i in 0..4 {
        let r = &t[4 * i..4 * i + 4];
        let a1 = r[0] + r[3];
        let b1 = r[1] + r[2];
        let c1 = r[1] - r[2];
        let d1 = r[0] - r[3];
        out[4 * i] = ((a1 + b1 + 3) >> 3) as i16;
        out[4 * i + 1] = ((c1 + d1 + 3) >> 3) as i16;
        out[4 * i + 2] = ((a1 - b1 + 3) >> 3) as i16;
        out[4 * i + 3] = ((d1 - c1 + 3) >> 3) as i16;
    }
    out
}

const C1: i32 = 20091; // cos(pi/8) * sqrt(2) - 1, in 16 bits
const S1: i32 = 35468; // sin(pi/8) * sqrt(2), in 16 bits

/// The inverse DCT of a 4x4 block (section 14.4), added to the prediction already in the plane.
pub fn idct_add(p: &mut [u8], o: usize, s: usize, c: &[i16; 16]) {
    let mut t = [0i32; 16];
    for i in 0..4 {
        let (i0, i1, i2, i3) = (c[i] as i32, c[4 + i] as i32, c[8 + i] as i32, c[12 + i] as i32);
        let a1 = i0 + i2;
        let b1 = i0 - i2;
        let c1 = ((i1 * S1) >> 16) - (i3 + ((i3 * C1) >> 16));
        let d1 = (i1 + ((i1 * C1) >> 16)) + ((i3 * S1) >> 16);
        t[i] = a1 + d1;
        t[12 + i] = a1 - d1;
        t[4 + i] = b1 + c1;
        t[8 + i] = b1 - c1;
    }
    for i in 0..4 {
        let r = &t[4 * i..4 * i + 4];
        let a1 = r[0] + r[2];
        let b1 = r[0] - r[2];
        let c1 = ((r[1] * S1) >> 16) - (r[3] + ((r[3] * C1) >> 16));
        let d1 = (r[1] + ((r[1] * C1) >> 16)) + ((r[3] * S1) >> 16);
        let row = &mut p[o + i * s..o + i * s + 4];
        row[0] = clamp255(row[0] as i32 + ((a1 + d1 + 4) >> 3));
        row[3] = clamp255(row[3] as i32 + ((a1 - d1 + 4) >> 3));
        row[1] = clamp255(row[1] as i32 + ((b1 + c1 + 4) >> 3));
        row[2] = clamp255(row[2] as i32 + ((b1 - c1 + 4) >> 3));
    }
}

/// A block whose only coefficient is its DC: the inverse DCT adds (dc + 4) >> 3 everywhere.
pub fn dc_add(p: &mut [u8], o: usize, s: usize, dc: i16) {
    let d = (dc as i32 + 4) >> 3;
    for i in 0..4 {
        for v in &mut p[o + i * s..o + i * s + 4] {
            *v = clamp255(*v as i32 + d);
        }
    }
}

pub const DC_PRED: u8 = 0;
pub const V_PRED: u8 = 1;
pub const H_PRED: u8 = 2;
pub const TM_PRED: u8 = 3;
pub const B_PRED: u8 = 4;

/// Whole-block intra prediction of an n x n block (16 luma, 8 chroma; section 12.2). The row above and the column to
/// the left are in the plane (outside the picture the decoder has put 127 above and 129 to the left there); DC uses
/// only the edges inside the picture, 128 with none.
pub fn predict_block(p: &mut [u8], o: usize, s: usize, n: usize, mode: u8, above: bool, left: bool) {
    match mode {
        V_PRED => {
            for i in 0..n {
                p.copy_within(o - s..o - s + n, o + i * s);
            }
        }
        H_PRED => {
            for i in 0..n {
                let v = p[o + i * s - 1];
                p[o + i * s..o + i * s + n].fill(v);
            }
        }
        TM_PRED => {
            let corner = p[o - s - 1] as i32;
            for i in 0..n {
                let l = p[o + i * s - 1] as i32 - corner;
                for j in 0..n {
                    p[o + i * s + j] = clamp255(l + p[o - s + j] as i32);
                }
            }
        }
        _ => {
            let shift = if n == 16 { 4 } else { 3 };
            let mut sum = 0u32;
            let mut count = 0;
            if above {
                sum += p[o - s..o - s + n].iter().map(|&v| v as u32).sum::<u32>();
                count += 1;
            }
            if left {
                sum += (0..n).map(|i| p[o + i * s - 1] as u32).sum::<u32>();
                count += 1;
            }
            let dc = match count {
                0 => 128,
                1 => (sum + (1 << (shift - 1))) >> shift,
                _ => (sum + (1 << shift)) >> (shift + 1),
            } as u8;
            for i in 0..n {
                p[o + i * s..o + i * s + n].fill(dc);
            }
        }
    }
}

pub const B_DC_PRED: u8 = 0;
pub const B_TM_PRED: u8 = 1;
pub const B_VE_PRED: u8 = 2;
pub const B_HE_PRED: u8 = 3;
pub const B_LD_PRED: u8 = 4;
pub const B_RD_PRED: u8 = 5;
pub const B_VR_PRED: u8 = 6;
pub const B_VL_PRED: u8 = 7;
pub const B_HD_PRED: u8 = 8;
pub const B_HU_PRED: u8 = 9;

/// One 4x4 subblock's intra prediction (section 12.3): the 8 samples above (4 above and 4 above right), the corner
/// and the 4 to the left are in the plane.
pub fn predict_sub(p: &mut [u8], o: usize, s: usize, mode: u8) {
    let a = |i: usize| p[o - s + i] as i32;
    let top: [i32; 8] = [a(0), a(1), a(2), a(3), a(4), a(5), a(6), a(7)];
    let e = p[o - s - 1] as i32;
    let l: [i32; 4] = [p[o - 1] as i32, p[o + s - 1] as i32, p[o + 2 * s - 1] as i32, p[o + 3 * s - 1] as i32];
    let avg3 = |x: i32, y: i32, z: i32| ((x + 2 * y + z + 2) >> 2) as u8;
    let avg2 = |x: i32, y: i32| ((x + y + 1) >> 1) as u8;
    let mut b = [[0u8; 4]; 4];
    match mode {
        B_DC_PRED => {
            let v = ((top[..4].iter().sum::<i32>() + l.iter().sum::<i32>() + 4) >> 3) as u8;
            b = [[v; 4]; 4];
        }
        B_TM_PRED => {
            for (r, row) in b.iter_mut().enumerate() {
                for (c, v) in row.iter_mut().enumerate() {
                    *v = clamp255(l[r] + top[c] - e);
                }
            }
        }
        B_VE_PRED => {
            let v = [avg3(e, top[0], top[1]), avg3(top[0], top[1], top[2]), avg3(top[1], top[2], top[3]), avg3(top[2], top[3], top[4])];
            b = [v; 4];
        }
        B_HE_PRED => {
            let v = [avg3(e, l[0], l[1]), avg3(l[0], l[1], l[2]), avg3(l[1], l[2], l[3]), avg3(l[2], l[3], l[3])];
            for (row, &x) in b.iter_mut().zip(&v) {
                *row = [x; 4];
            }
        }
        B_LD_PRED => {
            for (r, row) in b.iter_mut().enumerate() {
                for (c, v) in row.iter_mut().enumerate() {
                    let i = r + c;
                    *v = if i < 6 { avg3(top[i], top[i + 1], top[i + 2]) } else { avg3(top[6], top[7], top[7]) };
                }
            }
        }
        B_RD_PRED => {
            // the edge from the bottom left up the left column, through the corner and along the top
            let edge = [l[3], l[2], l[1], l[0], e, top[0], top[1], top[2], top[3]];
            for (r, row) in b.iter_mut().enumerate() {
                for (c, v) in row.iter_mut().enumerate() {
                    let i = 3 - r + c;
                    *v = avg3(edge[i], edge[i + 1], edge[i + 2]);
                }
            }
        }
        B_VR_PRED => {
            let edge = [l[3], l[2], l[1], l[0], e, top[0], top[1], top[2], top[3]];
            b[3][0] = avg3(edge[1], edge[2], edge[3]);
            b[2][0] = avg3(edge[2], edge[3], edge[4]);
            b[3][1] = avg3(edge[3], edge[4], edge[5]);
            b[1][0] = b[3][1];
            b[2][1] = avg2(edge[4], edge[5]);
            b[0][0] = b[2][1];
            b[3][2] = avg3(edge[4], edge[5], edge[6]);
            b[1][1] = b[3][2];
            b[2][2] = avg2(edge[5], edge[6]);
            b[0][1] = b[2][2];
            b[3][3] = avg3(edge[5], edge[6], edge[7]);
            b[1][2] = b[3][3];
            b[2][3] = avg2(edge[6], edge[7]);
            b[0][2] = b[2][3];
            b[1][3] = avg3(edge[6], edge[7], edge[8]);
            b[0][3] = avg2(edge[7], edge[8]);
        }
        B_VL_PRED => {
            b[0][0] = avg2(top[0], top[1]);
            b[1][0] = avg3(top[0], top[1], top[2]);
            b[2][0] = avg2(top[1], top[2]);
            b[0][1] = b[2][0];
            b[1][1] = avg3(top[1], top[2], top[3]);
            b[3][0] = b[1][1];
            b[2][1] = avg2(top[2], top[3]);
            b[0][2] = b[2][1];
            b[3][1] = avg3(top[2], top[3], top[4]);
            b[1][2] = b[3][1];
            b[2][2] = avg2(top[3], top[4]);
            b[0][3] = b[2][2];
            b[3][2] = avg3(top[3], top[4], top[5]);
            b[1][3] = b[3][2];
            // the last two break the pattern (section 12.3)
            b[2][3] = avg3(top[4], top[5], top[6]);
            b[3][3] = avg3(top[5], top[6], top[7]);
        }
        B_HD_PRED => {
            let edge = [l[3], l[2], l[1], l[0], e, top[0], top[1], top[2], top[3]];
            b[3][0] = avg2(edge[0], edge[1]);
            b[3][1] = avg3(edge[0], edge[1], edge[2]);
            b[2][0] = avg2(edge[1], edge[2]);
            b[3][2] = b[2][0];
            b[2][1] = avg3(edge[1], edge[2], edge[3]);
            b[3][3] = b[2][1];
            b[2][2] = avg2(edge[2], edge[3]);
            b[1][0] = b[2][2];
            b[2][3] = avg3(edge[2], edge[3], edge[4]);
            b[1][1] = b[2][3];
            b[1][2] = avg2(edge[3], edge[4]);
            b[0][0] = b[1][2];
            b[1][3] = avg3(edge[3], edge[4], edge[5]);
            b[0][1] = b[1][3];
            b[0][2] = avg3(edge[4], edge[5], edge[6]);
            b[0][3] = avg3(edge[5], edge[6], edge[7]);
        }
        _ => {
            // B_HU_PRED
            b[0][0] = avg2(l[0], l[1]);
            b[0][1] = avg3(l[0], l[1], l[2]);
            b[0][2] = avg2(l[1], l[2]);
            b[1][0] = b[0][2];
            b[0][3] = avg3(l[1], l[2], l[3]);
            b[1][1] = b[0][3];
            b[1][2] = avg2(l[2], l[3]);
            b[2][0] = b[1][2];
            b[1][3] = avg3(l[2], l[3], l[3]);
            b[2][1] = b[1][3];
            let last = l[3] as u8;
            b[2][2] = last;
            b[2][3] = last;
            b[3] = [last; 4];
        }
    }
    for (r, row) in b.iter().enumerate() {
        p[o + r * s..o + r * s + 4].copy_from_slice(row);
    }
}

/// Motion-compensated prediction of a w x h block (section 18.3): from `src` at `so` (the whole-sample position the
/// vector points to; the filters read 2 samples before and 3 after each way) into `dst` at `d`, `mx` and `my` the
/// eighth-sample fractions. The six-tap filter is applied horizontally first over the rows the vertical pass needs,
/// rounded and clamped to 8 bits between the passes; a zero fraction is the identity filter, so that pass is left
/// out.
#[allow(clippy::too_many_arguments)]
pub fn predict_inter(dst: &mut [u8], d: usize, ds: usize, src: &[u8], so: usize, ss: usize, w: usize, h: usize, mx: usize, my: usize, bilinear: bool) {
    if mx == 0 && my == 0 {
        for r in 0..h {
            dst[d + r * ds..d + r * ds + w].copy_from_slice(&src[so + r * ss..so + r * ss + w]);
        }
        return;
    }
    if bilinear {
        let fx = BILINEAR[mx];
        let fy = BILINEAR[my];
        // horizontal over h + 1 rows, then vertical
        let mut t = [0u8; 17 * 16];
        for r in 0..h + 1 {
            for c in 0..w {
                let a = src[so + r * ss + c] as i32;
                let b = src[so + r * ss + c + 1] as i32;
                t[r * 16 + c] = ((a * fx[0] + b * fx[1] + 64) >> 7) as u8;
            }
        }
        for r in 0..h {
            for c in 0..w {
                let a = t[r * 16 + c] as i32;
                let b = t[(r + 1) * 16 + c] as i32;
                dst[d + r * ds + c] = ((a * fy[0] + b * fy[1] + 64) >> 7) as u8;
            }
        }
        return;
    }
    let fx = SIXTAP[mx];
    let fy = SIXTAP[my];
    let tap = |s: &[u8], o: usize, step: usize, f: &[i32; 6]| {
        let v = s[o - 2 * step] as i32 * f[0]
            + s[o - step] as i32 * f[1]
            + s[o] as i32 * f[2]
            + s[o + step] as i32 * f[3]
            + s[o + 2 * step] as i32 * f[4]
            + s[o + 3 * step] as i32 * f[5];
        clamp255((v + 64) >> 7)
    };
    if my == 0 {
        for r in 0..h {
            for c in 0..w {
                dst[d + r * ds + c] = tap(src, so + r * ss + c, 1, &fx);
            }
        }
        return;
    }
    if mx == 0 {
        for r in 0..h {
            for c in 0..w {
                dst[d + r * ds + c] = tap(src, so + r * ss + c, ss, &fy);
            }
        }
        return;
    }
    let mut t = [0u8; 21 * 16];
    for r in 0..h + 5 {
        for c in 0..w {
            t[r * 16 + c] = tap(src, so + r * ss + c - 2 * ss, 1, &fx);
        }
    }
    for r in 0..h {
        for c in 0..w {
            dst[d + r * ds + c] = tap(&t, (r + 2) * 16 + c, 16, &fy);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_walsh_hadamard_inverse_of_a_dc_alone_spreads_it_evenly() {
        // a lone second-order DC of 80: every block's DC is (80 + 3) >> 3 = 10 (section 14.3's arithmetic)
        let mut c = [0i16; 16];
        c[0] = 80;
        assert_eq!(iwht(&c), [10; 16]);
        // the first-order basis: coefficient 1 alone gives +-(1*a) by the butterflies, rounded
        let mut c = [0i16; 16];
        c[1] = 24;
        let out = iwht(&c);
        // the column pass puts 24 in the second column of every row; the row pass then gives a1 = 0, b1 = c1 = 24,
        // d1 = 0: (24 + 3) >> 3 = 3 twice, (-24 + 3) >> 3 = -3 twice
        assert_eq!(out, [3, 3, -3, -3, 3, 3, -3, -3, 3, 3, -3, -3, 3, 3, -3, -3]);
    }

    #[test]
    fn the_inverse_dct_matches_the_rfc_arithmetic_by_hand() {
        // DC only: (dc + 4) >> 3 on every sample after both passes
        let mut p = vec![100u8; 4 * 4];
        let mut c = [0i16; 16];
        c[0] = 81;
        idct_add(&mut p, 0, 4, &c);
        assert!(p.iter().all(|&v| v == 110));
        let mut q = vec![100u8; 16];
        dc_add(&mut q, 0, 4, 81);
        assert_eq!(p, q);
        // the first AC coefficient: rows get a1 = 0, d1 = 64 + (64 * 20091 >> 16) + 0 = 83 ... worked out:
        // column pass on coefficient (0, 1) = 64: i1 = 64 -> c1 = (64 * 35468) >> 16 = 34, d1 = 64 + 19 = 83
        let mut p = vec![128u8; 16];
        let mut c = [0i16; 16];
        c[4] = 64;
        idct_add(&mut p, 0, 4, &c);
        // row 0: a1 + d1 = 83 -> (83 + 4) >> 3 = 10; row 1: b1 + c1 = 34 -> 4; row 2: b1 - c1 = -34 -> -4;
        // row 3: a1 - d1 = -83 -> -10 (the row pass leaves a constant row as it is, after the rounding shift)
        assert_eq!(&p[0..4], &[138; 4]);
        assert_eq!(&p[4..8], &[132; 4]);
        assert_eq!(&p[8..12], &[124; 4]);
        assert_eq!(&p[12..16], &[118; 4]);
        // clamping at both ends
        let mut p = vec![250u8; 16];
        let mut c = [0i16; 16];
        c[0] = 200;
        idct_add(&mut p, 0, 4, &c);
        assert!(p.iter().all(|&v| v == 255));
    }

    #[test]
    fn whole_block_prediction_follows_the_edges() {
        let s = 20;
        let mut p = vec![0u8; s * 20];
        let o = s + 1;
        for i in 0..16 {
            p[o - s + i] = 10 + i as u8; // above
            p[o + i * s - 1] = 50 + i as u8; // left
        }
        p[o - s - 1] = 30;
        predict_block(&mut p, o, s, 16, DC_PRED, true, true);
        // (sum above 280 + sum left 920 + 16) >> 5 = 38
        assert_eq!(p[o], 38);
        predict_block(&mut p, o, s, 16, DC_PRED, true, false);
        assert_eq!(p[o + 5 * s + 5], ((280 + 8) >> 4) as u8);
        predict_block(&mut p, o, s, 16, DC_PRED, false, false);
        assert_eq!(p[o + 15 * s + 15], 128);
        predict_block(&mut p, o, s, 16, TM_PRED, true, true);
        // left + above - corner: row 3, column 7: 53 + 17 - 30 = 40
        assert_eq!(p[o + 3 * s + 7], 40);
        predict_block(&mut p, o, s, 16, H_PRED, true, true);
        assert_eq!(p[o + 9 * s + 4], 59);
        predict_block(&mut p, o, s, 16, V_PRED, true, true);
        assert_eq!(p[o + 9 * s + 4], 14);
    }

    #[test]
    fn subblock_prediction_matches_the_rfc_formulas() {
        let s = 16;
        let mut p = vec![0u8; s * 8];
        let o = s + 1;
        let top = [10u8, 20, 30, 40, 50, 60, 70, 80];
        p[o - s..o - s + 8].copy_from_slice(&top);
        p[o - s - 1] = 5; // corner
        for (i, v) in [100u8, 110, 120, 130].iter().enumerate() {
            p[o + i * s - 1] = *v;
        }
        let get = |p: &Vec<u8>| -> [[u8; 4]; 4] { std::array::from_fn(|r| std::array::from_fn(|c| p[o + r * s + c])) };
        predict_sub(&mut p, o, s, B_DC_PRED);
        assert_eq!(get(&p)[2][2], ((100 + 460 + 4) >> 3) as u8);
        predict_sub(&mut p, o, s, B_VE_PRED);
        // (E + 2A0 + A1 + 2) >> 2 = (5 + 20 + 20 + 2) >> 2 = 11, then (10 + 40 + 30 + 2) >> 2 = 20, ...
        assert_eq!(get(&p)[3], [11, 20, 30, 40]);
        predict_sub(&mut p, o, s, B_HE_PRED);
        // the last row: (L2 + 2 L3 + L3 + 2) >> 2 = (120 + 390 + 2) >> 2 = 128
        assert_eq!([get(&p)[0][0], get(&p)[3][3]], [((5 + 200 + 110 + 2) >> 2) as u8, 128]);
        predict_sub(&mut p, o, s, B_LD_PRED);
        // B[3][3] = (A6 + 2 A7 + A7 + 2) >> 2 = (70 + 240 + 2) >> 2 = 78
        assert_eq!(get(&p)[3][3], 78);
        assert_eq!(get(&p)[0][0], ((10 + 40 + 30 + 2) >> 2) as u8);
        predict_sub(&mut p, o, s, B_HU_PRED);
        assert_eq!(get(&p)[3], [130; 4]);
        assert_eq!(get(&p)[0][0], 105);
        predict_sub(&mut p, o, s, B_TM_PRED);
        assert_eq!(get(&p)[1][2], (110 + 30 - 5) as u8);
    }

    #[test]
    fn the_six_tap_and_bilinear_filters_keep_flat_areas_and_interpolate_ramps() {
        let s = 32;
        let mut src = vec![0u8; s * 32];
        for y in 0..32 {
            for x in 0..32 {
                src[y * s + x] = (x * 4 + y) as u8;
            }
        }
        let mut dst = vec![0u8; 16 * 16];
        // half-sample horizontal position on a ramp of 4 a sample: the six-tap filter gives the midpoint exactly
        predict_inter(&mut dst, 0, 16, &src, 8 * s + 8, s, 4, 4, 4, 0, false);
        assert_eq!(dst[0], (8 * 4 + 8 + 2) as u8);
        // the same from the bilinear filter
        predict_inter(&mut dst, 0, 16, &src, 8 * s + 8, s, 4, 4, 4, 0, true);
        assert_eq!(dst[0], (8 * 4 + 8 + 2) as u8);
        // flat input stays flat at any position, both ways
        let flat = vec![77u8; s * 32];
        for mx in 0..8 {
            for my in 0..8 {
                predict_inter(&mut dst, 0, 16, &flat, 8 * s + 8, s, 16, 16, mx, my, false);
                assert!(dst.iter().all(|&v| v == 77));
            }
        }
        // first pass clamped to 8 bits: a step from 0 to 255 overshoots and is clamped at 255 and 0
        let mut step = vec![0u8; s * 32];
        for y in 0..32 {
            for x in 16..32 {
                step[y * s + x] = 255;
            }
        }
        predict_inter(&mut dst, 0, 16, &step, 8 * s + 13, s, 4, 4, 2, 0, false);
        // positions 13..16 at 2/8: the last one (x = 16 + 2/8) reads 0,0,255,255,255,255 -> (2*0 - 11*0 + 108*255 +
        // 36*255 - 8*255 + 255) / 128 > 255 -> 255
        assert_eq!(dst[3], 255);
    }
}
