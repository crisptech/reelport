//! The loop filter's scalar kernels (RFC 6386 section 15). An edge is filtered at `n` positions along it: position k
//! has q0 at `o + k * along` and p0 one `across` step before it. The arithmetic follows the reference decoder: the
//! signed forms of section 15.2 (u ^ 0x80) are the unsigned values less 128, and the differences and the clamps to
//! 0..=255 come out the same.

#[inline(always)]
fn s8(x: i32) -> i32 {
    x.clamp(-128, 127)
}

#[inline(always)]
fn u8c(x: i32) -> u8 {
    x.clamp(0, 255) as u8
}

/// The filter strength of one macroblock (section 15.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Strength {
    /// The edge limit of macroblock edges and of subblock edges (normal filter: 2 * (level + 2) + interior and
    /// 2 * level + interior, compared with |p0 - q0| * 2 + |p1 - q1| / 2).
    pub mb_limit: u8,
    pub sub_limit: u8,
    pub interior: u8,
    pub hev: u8,
}

impl Strength {
    pub fn new(level: i32, sharpness: u32, key: bool) -> Strength {
        let mut interior = level;
        if sharpness != 0 {
            interior >>= if sharpness > 4 { 2 } else { 1 };
            interior = interior.min(9 - sharpness as i32);
        }
        let interior = interior.max(1);
        let mut hev = 0;
        if level >= 40 {
            hev = 2;
        } else if level >= 15 {
            hev = 1;
        }
        if !key && level >= 20 {
            hev += 1;
        }
        Strength { mb_limit: ((level + 2) * 2 + interior) as u8, sub_limit: (level * 2 + interior) as u8, interior: interior as u8, hev }
    }
}

#[inline(always)]
fn px(p: &[u8], o: usize, i: isize, across: usize) -> i32 {
    p[(o as isize + i * across as isize) as usize] as i32
}

/// Whether the simple filter's edge test passes (also the first part of the normal one).
#[inline(always)]
fn simple_ok(p0: i32, q0: i32, p1: i32, q1: i32, limit: i32) -> bool {
    (p0 - q0).abs() * 2 + ((p1 - q1).abs() >> 1) <= limit
}

/// The common adjustment (section 15.2): with `outer` the p1 - q1 term is used and only p0, q0 change; without it
/// p1 and q1 move as well (the subblock filter's low-variance case).
#[inline(always)]
fn common(p: &mut [u8], o: usize, across: usize, outer: bool) {
    let (p1, p0, q0, q1) = (px(p, o, -2, across), px(p, o, -1, across), px(p, o, 0, across), px(p, o, 1, across));
    let mut a = 3 * (q0 - p0);
    if outer {
        a += s8(p1 - q1);
    }
    let a = s8(a);
    let f1 = (a + 4).min(127) >> 3;
    let f2 = (a + 3).min(127) >> 3;
    p[o - across] = u8c(p0 + f2);
    p[o] = u8c(q0 - f1);
    if !outer {
        let a = (f1 + 1) >> 1;
        p[o - 2 * across] = u8c(p1 + a);
        p[o + across] = u8c(q1 - a);
    }
}

/// The simple filter over an edge (luma only).
pub fn simple(p: &mut [u8], o: usize, across: usize, along: usize, n: usize, limit: u8) {
    for k in 0..n {
        let o = o + k * along;
        let (p1, p0, q0, q1) = (px(p, o, -2, across), px(p, o, -1, across), px(p, o, 0, across), px(p, o, 1, across));
        if simple_ok(p0, q0, p1, q1, limit as i32) {
            common(p, o, across, true);
        }
    }
}

#[inline(always)]
fn normal_ok(p: &[u8], o: usize, across: usize, e: i32, i: i32) -> bool {
    let v = |k: isize| px(p, o, k, across);
    let (p3, p2, p1, p0, q0, q1, q2, q3) = (v(-4), v(-3), v(-2), v(-1), v(0), v(1), v(2), v(3));
    simple_ok(p0, q0, p1, q1, e)
        && (p3 - p2).abs() <= i
        && (p2 - p1).abs() <= i
        && (p1 - p0).abs() <= i
        && (q3 - q2).abs() <= i
        && (q2 - q1).abs() <= i
        && (q1 - q0).abs() <= i
}

#[inline(always)]
fn high_variance(p: &[u8], o: usize, across: usize, t: i32) -> bool {
    (px(p, o, -2, across) - px(p, o, -1, across)).abs() > t || (px(p, o, 1, across) - px(p, o, 0, across)).abs() > t
}

/// The normal filter over a macroblock edge.
pub fn mb_edge(p: &mut [u8], o: usize, across: usize, along: usize, n: usize, s: Strength) {
    for k in 0..n {
        let o = o + k * along;
        if !normal_ok(p, o, across, s.mb_limit as i32, s.interior as i32) {
            continue;
        }
        if high_variance(p, o, across, s.hev as i32) {
            common(p, o, across, true);
            continue;
        }
        let v = |k: isize| px(p, o, k, across);
        let (p2, p1, p0, q0, q1, q2) = (v(-3), v(-2), v(-1), v(0), v(1), v(2));
        let w = s8(s8(p1 - q1) + 3 * (q0 - p0));
        let a = (27 * w + 63) >> 7;
        p[o - across] = u8c(p0 + a);
        p[o] = u8c(q0 - a);
        let a = (18 * w + 63) >> 7;
        p[o - 2 * across] = u8c(p1 + a);
        p[o + across] = u8c(q1 - a);
        let a = (9 * w + 63) >> 7;
        p[o - 3 * across] = u8c(p2 + a);
        p[o + 2 * across] = u8c(q2 - a);
    }
}

/// The normal filter over an edge between subblocks inside a macroblock.
pub fn sub_edge(p: &mut [u8], o: usize, across: usize, along: usize, n: usize, s: Strength) {
    for k in 0..n {
        let o = o + k * along;
        if normal_ok(p, o, across, s.sub_limit as i32, s.interior as i32) {
            let hev = high_variance(p, o, across, s.hev as i32);
            common(p, o, across, hev);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strength_follows_section_15_4() {
        // level 32, sharpness 0, key frame: interior 32, hev 1 (15..39 on key frames)
        assert_eq!(Strength::new(32, 0, true), Strength { mb_limit: 32 * 2 + 4 + 32, sub_limit: 64 + 32, interior: 32, hev: 1 });
        // inter frames add one from 20
        assert_eq!(Strength::new(32, 0, false).hev, 2);
        assert_eq!(Strength::new(45, 0, false).hev, 3);
        assert_eq!(Strength::new(14, 0, false).hev, 0);
        // sharpness 3: interior 32 >> 1 = 16, at most 9 - 3 = 6; sharpness 5: 32 >> 2 = 8, at most 4
        assert_eq!(Strength::new(32, 3, true).interior, 6);
        assert_eq!(Strength::new(32, 5, true).interior, 4);
        // never under 1
        assert_eq!(Strength::new(1, 7, true).interior, 1);
    }

    #[test]
    fn the_simple_filter_smooths_a_small_step_and_keeps_a_big_one() {
        // a step of 8 across a vertical edge (along rows): p = 100, q = 108
        let mut p = vec![100u8, 100, 100, 100, 108, 108, 108, 108];
        simple(&mut p, 4, 1, 0, 1, 40);
        // a = 3 * 8 + (p1 - q1 = -8) = 16; f1 = 20 >> 3 = 2, f2 = 19 >> 3 = 2: p0 102, q0 106
        assert_eq!(p, [100, 100, 100, 102, 106, 108, 108, 108]);
        // the same step over a limit too small: |p0 - q0| * 2 + |p1 - q1| / 2 = 16 + 4 > 19
        let mut p = vec![100u8, 100, 100, 100, 108, 108, 108, 108];
        simple(&mut p, 4, 1, 0, 1, 19);
        assert_eq!(p[3], 100);
    }

    #[test]
    fn the_macroblock_edge_filter_moves_three_samples_each_side() {
        let mut p = vec![100u8, 100, 100, 100, 110, 110, 110, 110];
        let s = Strength { mb_limit: 60, sub_limit: 40, interior: 10, hev: 3 };
        mb_edge(&mut p, 4, 1, 0, 1, s);
        // w = clamp(clamp(100 - 110) + 3 * 10) = 20; a = (27 * 20 + 63) >> 7 = 4, (18 * 20 + 63) >> 7 = 3,
        // (9 * 20 + 63) >> 7 = 1
        assert_eq!(p, [100, 101, 103, 104, 106, 107, 109, 110]);
        // high edge variance (|p1 - p0| > hev): only p0 and q0 move, by the common adjustment
        let mut p = vec![100u8, 100, 90, 100, 110, 110, 110, 110];
        let s = Strength { mb_limit: 80, sub_limit: 40, interior: 12, hev: 3 };
        mb_edge(&mut p, 4, 1, 0, 1, s);
        // a = 3 * 10 + clamp(90 - 110) = 10; f1 = 14 >> 3 = 1, f2 = 13 >> 3 = 1
        assert_eq!(p, [100, 100, 90, 101, 109, 110, 110, 110]);
    }

    #[test]
    fn the_subblock_filter_moves_the_outer_samples_when_variance_is_low() {
        let mut p = vec![100u8, 100, 100, 100, 108, 108, 108, 108];
        let s = Strength { mb_limit: 60, sub_limit: 40, interior: 10, hev: 3 };
        sub_edge(&mut p, 4, 1, 0, 1, s);
        // a = 3 * 8 = 24 (no p1 - q1 term); f1 = 28 >> 3 = 3, f2 = 27 >> 3 = 3; outer (f1 + 1) >> 1 = 2
        assert_eq!(p, [100, 100, 102, 103, 105, 106, 108, 108]);
    }
}
