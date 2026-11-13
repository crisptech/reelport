//! The deblocking filter (8.7): the boundary strengths of 8.7.2.1, worked out when a macroblock has been
//! decoded, and the filtering of whole macroblock rows (per macroblock in address order: the vertical
//! edges, then the horizontal ones, luma and both chroma components) with the filters of 8.7.2.3 and
//! 8.7.2.4. A row is filtered once the row below it has been decoded, because intra prediction reads
//! unfiltered samples.

use super::tables::{ALPHA, BETA, TC0};
use super::{simd, DbInfo, Frame, MbCtx, Scratch, F_INTRA, F_T8};

/// 1 when the motion of two inter-predicted 4x4 blocks (picture coordinates in 4x4 units) differs enough
/// to filter the edge between them: different reference pictures, a different number of vectors, or a
/// vector component apart by a full sample or more.
#[inline]
fn motion(f: &Frame, px: usize, py: usize, qx: usize, qy: usize) -> u8 {
    let (gp, gq) = (py * f.s4 + px, qy * f.s4 + qx);
    let (hp, hq) = ((py >> 1) * f.s8 + (px >> 1), (qy >> 1) * f.s8 + (qx >> 1));
    let pr = [f.refid[0][hp], f.refid[1][hp]];
    let qr = [f.refid[0][hq], f.refid[1][hq]];
    let far = |a: [i16; 2], b: [i16; 2]| (a[0] as i32 - b[0] as i32).abs() >= 4 || (a[1] as i32 - b[1] as i32).abs() >= 4;
    let np = (pr[0] != -1) as u32 + (pr[1] != -1) as u32;
    let nq = (qr[0] != -1) as u32 + (qr[1] != -1) as u32;
    if np != nq {
        return 1;
    }
    match np {
        1 => {
            let (lp, lq) = ((pr[0] == -1) as usize, (qr[0] == -1) as usize);
            (pr[lp] != qr[lq] || far(f.mv[lp][gp], f.mv[lq][gq])) as u8
        }
        2 => {
            let same = (pr[0] == qr[0] && pr[1] == qr[1]) || (pr[0] == qr[1] && pr[1] == qr[0]);
            if !same {
                return 1;
            }
            let pm = [f.mv[0][gp], f.mv[1][gp]];
            let qm = [f.mv[0][gq], f.mv[1][gq]];
            if pr[0] != pr[1] {
                if pr[0] == qr[0] {
                    (far(pm[0], qm[0]) || far(pm[1], qm[1])) as u8
                } else {
                    (far(pm[0], qm[1]) || far(pm[1], qm[0])) as u8
                }
            } else {
                ((far(pm[0], qm[0]) || far(pm[1], qm[1])) && (far(pm[0], qm[1]) || far(pm[1], qm[0]))) as u8
            }
        }
        _ => 1,
    }
}

/// The boundary strengths of macroblock `addr` (just decoded; `cur` describes it). `left` and `top` say
/// whether its left and top macroblock edges are filtered at all; `uniform` that the whole macroblock
/// has one motion (so its inner edges only depend on the coefficients).
#[allow(clippy::too_many_arguments)]
pub fn strengths(f: &Frame, mbs: &[MbCtx], addr: usize, cur: &MbCtx, left: bool, top: bool, uniform: bool, bs: &mut [u8; 32]) {
    let t8 = cur.flags & F_T8 != 0;
    if cur.flags & F_INTRA != 0 {
        for e in 0..4 {
            let v = if e == 0 {
                4
            } else if t8 && e & 1 == 1 {
                0
            } else {
                3
            };
            if e > 0 || left {
                bs[e * 4..e * 4 + 4].fill(v);
            }
            if e > 0 || top {
                bs[16 + e * 4..16 + e * 4 + 4].fill(v);
            }
        }
        return;
    }
    let (x0, y0) = ((addr % f.mbw) * 4, (addr / f.mbw) * 4);
    let nz = cur.nzd;
    if left {
        let l = &mbs[addr - 1];
        if l.flags & F_INTRA != 0 {
            bs[0..4].fill(4);
        } else {
            let both = if uniform && l.uni { motion(f, x0 - 1, y0, x0, y0) } else { 255 };
            for k in 0..4 {
                bs[k] = if ((nz >> (k * 4)) | (l.nzd >> (k * 4 + 3))) & 1 != 0 {
                    2
                } else if both != 255 {
                    both
                } else {
                    motion(f, x0 - 1, y0 + k, x0, y0 + k)
                };
            }
        }
    }
    if top {
        let t = &mbs[addr - f.mbw];
        if t.flags & F_INTRA != 0 {
            bs[16..20].fill(4);
        } else {
            let both = if uniform && t.uni { motion(f, x0, y0 - 1, x0, y0) } else { 255 };
            for k in 0..4 {
                bs[16 + k] = if ((nz >> k) | (t.nzd >> (12 + k))) & 1 != 0 {
                    2
                } else if both != 255 {
                    both
                } else {
                    motion(f, x0 + k, y0 - 1, x0 + k, y0)
                };
            }
        }
    }
    if uniform && nz == 0 {
        return;
    }
    for e in 1..4 {
        if t8 && e & 1 == 1 {
            continue;
        }
        for k in 0..4 {
            bs[e * 4 + k] = if ((nz >> (k * 4 + e - 1)) | (nz >> (k * 4 + e))) & 1 != 0 {
                2
            } else if uniform {
                0
            } else {
                motion(f, x0 + e - 1, y0 + k, x0 + e, y0 + k)
            };
            bs[16 + e * 4 + k] = if ((nz >> ((e - 1) * 4 + k)) | (nz >> (e * 4 + k))) & 1 != 0 {
                2
            } else if uniform {
                0
            } else {
                motion(f, x0 + k, y0 + e - 1, x0 + k, y0 + e)
            };
        }
    }
}

/// alpha, beta and tC0 per boundary strength (index bS - 1) for an edge between macroblocks with QPs
/// `qp`, `qq` and the slice's filter offsets (8.7.2.2).
#[inline]
fn thresholds(qp: u8, qq: u8, a: i8, b: i8) -> (i32, i32, [u8; 3]) {
    let av = (qp as i32 + qq as i32 + 1) >> 1;
    let ia = (av + a as i32).clamp(0, 51) as usize;
    let ib = (av + b as i32).clamp(0, 51) as usize;
    (ALPHA[ia] as i32, BETA[ib] as i32, TC0[ia])
}

#[inline]
fn tc0s(bs: [u8; 4], t: [u8; 3]) -> [i32; 4] {
    let one = |b: u8| if (1..4).contains(&b) { t[b as usize - 1] as i32 } else { 0 };
    [one(bs[0]), one(bs[1]), one(bs[2]), one(bs[3])]
}

/// Filters every edge of macroblock `addr`.
fn macroblock(f: &mut Frame, db: &[DbInfo], addr: usize) {
    let d = &db[addr];
    if d.bs == [0u8; 32] {
        return;
    }
    let mbw = f.mbw;
    let (mx, my) = (addr % mbw, addr / mbw);
    let (ys, cs) = (f.ystride, f.cstride);
    let yo = f.yo(mx * 16, my * 16);
    let co = f.co(mx * 8, my * 8);
    for dir in 0..2 {
        // dir 0: vertical edges (samples across the edge are 1 apart, lines are a stride apart)
        let (ystep, yline, cstep, cline) = if dir == 0 { (1, ys, 1, cs) } else { (ys, 1, cs, 1) };
        for e in 0..4 {
            let b = &d.bs[dir * 16 + e * 4..dir * 16 + e * 4 + 4];
            let bs = [b[0], b[1], b[2], b[3]];
            if bs == [0; 4] {
                continue;
            }
            let p = if e > 0 {
                d
            } else if dir == 0 {
                &db[addr - 1]
            } else {
                &db[addr - mbw]
            };
            let (alpha, beta, t) = thresholds(p.qp, d.qp, d.a, d.b);
            if alpha != 0 && beta != 0 {
                simd::deblock_luma(&mut f.y, yo + e * 4 * ystep, ystep, yline, bs, alpha, beta, tc0s(bs, t));
            }
            if e & 1 == 0 {
                for c in 0..2 {
                    let (alpha, beta, t) = thresholds(p.qpc[c], d.qpc[c], d.a, d.b);
                    if alpha != 0 && beta != 0 {
                        let plane = if c == 0 { &mut f.u } else { &mut f.v };
                        simd::deblock_chroma(plane, co + e * 2 * cstep, cstep, cline, bs, alpha, beta, tc0s(bs, t));
                    }
                }
            }
        }
    }
}

/// Filters the macroblock rows that have not been filtered yet, up to (not including) row `upto`.
pub fn rows(f: &mut Frame, s: &mut Scratch, upto: usize) {
    let upto = upto.min(f.mbh);
    for row in s.deblocked..upto {
        for mx in 0..f.mbw {
            macroblock(f, &s.db, row * f.mbw + mx);
        }
    }
    s.deblocked = s.deblocked.max(upto);
}
