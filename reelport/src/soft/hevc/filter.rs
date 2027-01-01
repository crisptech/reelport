//! In-loop filters: deblocking (H.265 8.7.2) with the boundary strengths of 8.7.2.4 (intra, coded coefficients, and
//! the reference pictures and motion vectors on both sides), and sample adaptive offset (8.7.3). Both work on bands
//! of rows so several threads can share a picture. From pixport's HEVC decoder (intra pictures, every edge bS 2).

use super::ctu::PicCtx;
use super::picture::{MvField, E_HOR, E_VER, F_INTER, F_NZ, F_PCM_LF_OFF, P_HOR, P_VER};
use super::simd;
use super::tables::{qpc_420, BETA_TABLE, TC_TABLE};

#[inline(always)]
fn seg_of(p: &PicCtx, x: usize, y: usize) -> usize {
    let s = p.pic.slice_of(p.geo.ctb_of(x, y));
    if s == u32::MAX {
        0
    } else {
        s as usize
    }
}

#[inline(always)]
fn i4(p: &PicCtx, x: usize, y: usize) -> usize {
    (y >> 2) * p.geo.w4 + (x >> 2)
}

/// The reference pictures (as their places in the decoded picture buffer) and motion vectors a block predicts with.
#[inline(always)]
fn motion(p: &PicCtx, x: usize, y: usize, m: &MvField) -> ([u32; 2], [[i16; 2]; 2], usize) {
    let refs = &p.refs[seg_of(p, x, y)];
    let mut ids = [u32::MAX; 2];
    let mut mvs = [[0i16; 2]; 2];
    let mut n = 0;
    for l in 0..2 {
        if m.pred(l) {
            ids[n] = refs.list[l].get(m.ref_idx[l] as usize).map_or(u32::MAX - 1, |r| r.id);
            mvs[n] = m.mv[l];
            n += 1;
        }
    }
    (ids, mvs, n)
}

#[inline(always)]
fn far(a: [i16; 2], b: [i16; 2]) -> bool {
    (a[0] as i32 - b[0] as i32).abs() >= 4 || (a[1] as i32 - b[1] as i32).abs() >= 4
}

/// bS (8.7.2.4) of the edge between the 4x4 blocks kp (p side, at luma (xp, yp)) and k (q side, at (x, y)); `tu`: the
/// edge is a transform block edge.
fn strength(p: &PicCtx, k: usize, kp: usize, x: usize, y: usize, xp: usize, yp: usize, tu: bool) -> u8 {
    let fq = p.pic.get4(p.pic.flags, k);
    let fp = p.pic.get4(p.pic.flags, kp);
    if fq & F_INTER == 0 || fp & F_INTER == 0 {
        return 2;
    }
    if tu && (fq | fp) & F_NZ != 0 {
        return 1;
    }
    let (mq, mp) = (p.pic.mv_at(k), p.pic.mv_at(kp));
    let (iq, vq, nq) = motion(p, x, y, &mq);
    let (ip, vp, np) = motion(p, xp, yp, &mp);
    if nq != np {
        return 1;
    }
    if nq == 1 {
        return (iq[0] != ip[0] || far(vq[0], vp[0])) as u8;
    }
    // two motion vectors each
    let same_set = (iq[0] == ip[0] && iq[1] == ip[1]) || (iq[0] == ip[1] && iq[1] == ip[0]);
    if !same_set {
        return 1;
    }
    if iq[0] != iq[1] {
        // two different pictures: compare the vectors that point to the same one
        if iq[0] == ip[0] {
            return (far(vq[0], vp[0]) || far(vq[1], vp[1])) as u8;
        }
        return (far(vq[0], vp[1]) || far(vq[1], vp[0])) as u8;
    }
    // both vectors on each side point to the same picture
    ((far(vp[0], vq[0]) || far(vp[1], vq[1])) && (far(vp[0], vq[1]) || far(vp[1], vq[0]))) as u8
}

/// Filters one 4-sample luma edge segment of strength `bs`.
///
/// # Safety
/// `base` must point at q0 of line 0 with `along` the step between lines and `across` the step over the edge, valid
/// for 4 samples each side.
unsafe fn luma_edge(base: *mut u16, along: isize, across: isize, bs: i32, qp_p: i32, qp_q: i32, beta_off: i32, tc_off: i32, bd: u32, keep_p: bool, keep_q: bool) {
    let px = |k: isize, i: isize| -> i32 { *base.offset(k * along - (i + 1) * across) as i32 };
    let qx = |k: isize, i: isize| -> i32 { *base.offset(k * along + i * across) as i32 };
    let qpl = (qp_q + qp_p + 1) >> 1;
    let qb = (qpl + (beta_off << 1)).clamp(0, 51);
    let beta = (BETA_TABLE[qb as usize] as i32) << (bd - 8);
    let qt = (qpl + 2 * (bs - 1) + (tc_off << 1)).clamp(0, 53);
    let tc = (TC_TABLE[qt as usize] as i32) << (bd - 8);
    let dp0 = (px(0, 2) - 2 * px(0, 1) + px(0, 0)).abs();
    let dp3 = (px(3, 2) - 2 * px(3, 1) + px(3, 0)).abs();
    let dq0 = (qx(0, 2) - 2 * qx(0, 1) + qx(0, 0)).abs();
    let dq3 = (qx(3, 2) - 2 * qx(3, 1) + qx(3, 0)).abs();
    let dpq0 = dp0 + dq0;
    let dpq3 = dp3 + dq3;
    let dp = dp0 + dp3;
    let dq = dq0 + dq3;
    let d = dpq0 + dpq3;
    if d >= beta {
        return;
    }
    let dsam = |k: isize, dpq: i32| -> bool {
        dpq < (beta >> 2) && (px(k, 3) - px(k, 0)).abs() + (qx(k, 0) - qx(k, 3)).abs() < (beta >> 3) && (px(k, 0) - qx(k, 0)).abs() < ((5 * tc + 1) >> 1)
    };
    let strong = dsam(0, 2 * dpq0) && dsam(3, 2 * dpq3);
    let dep = dp < ((beta + (beta >> 1)) >> 3);
    let deq = dq < ((beta + (beta >> 1)) >> 3);
    let maxv = (1i32 << bd) - 1;
    for k in 0..4isize {
        let (p0, p1, p2, p3) = (px(k, 0), px(k, 1), px(k, 2), px(k, 3));
        let (q0, q1, q2, q3) = (qx(k, 0), qx(k, 1), qx(k, 2), qx(k, 3));
        let pp = |i: isize| base.offset(k * along - (i + 1) * across);
        let qq = |i: isize| base.offset(k * along + i * across);
        if strong {
            let t2 = 2 * tc;
            if !keep_p {
                *pp(0) = ((p2 + 2 * p1 + 2 * p0 + 2 * q0 + q1 + 4) >> 3).clamp(p0 - t2, p0 + t2) as u16;
                *pp(1) = ((p2 + p1 + p0 + q0 + 2) >> 2).clamp(p1 - t2, p1 + t2) as u16;
                *pp(2) = ((2 * p3 + 3 * p2 + p1 + p0 + q0 + 4) >> 3).clamp(p2 - t2, p2 + t2) as u16;
            }
            if !keep_q {
                *qq(0) = ((p1 + 2 * p0 + 2 * q0 + 2 * q1 + q2 + 4) >> 3).clamp(q0 - t2, q0 + t2) as u16;
                *qq(1) = ((p0 + q0 + q1 + q2 + 2) >> 2).clamp(q1 - t2, q1 + t2) as u16;
                *qq(2) = ((p0 + q0 + q1 + 3 * q2 + 2 * q3 + 4) >> 3).clamp(q2 - t2, q2 + t2) as u16;
            }
        } else {
            let mut delta = (9 * (q0 - p0) - 3 * (q1 - p1) + 8) >> 4;
            if delta.abs() >= tc * 10 {
                continue;
            }
            delta = delta.clamp(-tc, tc);
            if !keep_p {
                *pp(0) = (p0 + delta).clamp(0, maxv) as u16;
                if dep {
                    let dp = ((((p2 + p0 + 1) >> 1) - p1 + delta) >> 1).clamp(-(tc >> 1), tc >> 1);
                    *pp(1) = (p1 + dp).clamp(0, maxv) as u16;
                }
            }
            if !keep_q {
                *qq(0) = (q0 - delta).clamp(0, maxv) as u16;
                if deq {
                    let dq = ((((q2 + q0 + 1) >> 1) - q1 - delta) >> 1).clamp(-(tc >> 1), tc >> 1);
                    *qq(1) = (q1 + dq).clamp(0, maxv) as u16;
                }
            }
        }
    }
}

/// # Safety
/// As `luma_edge`, for 2 samples each side.
unsafe fn chroma_edge(base: *mut u16, along: isize, across: isize, qp_p: i32, qp_q: i32, pic_off: i32, tc_off: i32, bd: u32, keep_p: bool, keep_q: bool) {
    let qpi = ((qp_q + qp_p + 1) >> 1) + pic_off;
    let qpc = qpc_420(qpi);
    let q = (qpc + 2 + (tc_off << 1)).clamp(0, 53);
    let tc = (TC_TABLE[q as usize] as i32) << (bd - 8);
    if tc == 0 {
        return;
    }
    let maxv = (1i32 << bd) - 1;
    for k in 0..4isize {
        let p0p = base.offset(k * along - across);
        let p1 = *base.offset(k * along - 2 * across) as i32;
        let q0p = base.offset(k * along);
        let q1 = *base.offset(k * along + across) as i32;
        let (p0, q0) = (*p0p as i32, *q0p as i32);
        let delta = ((((q0 - p0) << 2) + p1 - q1 + 4) >> 3).clamp(-tc, tc);
        if !keep_p {
            *p0p = (p0 + delta).clamp(0, maxv) as u16;
        }
        if !keep_q {
            *q0p = (q0 - delta).clamp(0, maxv) as u16;
        }
    }
}

/// Deblocks the vertical edges (vertical = true) or the horizontal edges of luma rows y0..y1 (multiples of 8;
/// horizontal edges at y0 belong to this band).
pub fn deblock(p: &PicCtx, vertical: bool, y0: usize, y1: usize) {
    let g = p.geo;
    let (w, h) = (g.width, g.height);
    let bd_y = p.seq.bd_y;
    let bd_c = p.seq.bd_c;
    let (fe, fp) = if vertical { (E_VER, P_VER) } else { (E_HOR, P_HOR) };
    let s0 = p.pic.stride[0] as isize;
    let (along, across) = if vertical { (s0, 1isize) } else { (1, s0) };
    let y1 = y1.min(h);
    // luma, remembering bS 2 edges for chroma
    let mut y = y0;
    while y < y1 {
        let mut x = if vertical { 8 } else { 0 };
        if !vertical && y == 0 {
            y += 8;
            continue;
        }
        while x < w {
            let k = i4(p, x, y);
            let e = p.pic.get4(p.pic.edges, k);
            if e & (fe | fp) != 0 {
                let (xp, yp) = if vertical { (x - 1, y) } else { (x, y - 1) };
                let kp = i4(p, xp, yp);
                let bs = strength(p, k, kp, x, y, xp, yp, e & fe != 0);
                if bs > 0 {
                    let seg = &p.segs[seg_of(p, x, y)];
                    if let Some(base) = p.pic.at(0, x, y, 1) {
                        let keep_q = p.pic.get4(p.pic.flags, k) & F_PCM_LF_OFF != 0;
                        let keep_p = p.pic.get4(p.pic.flags, kp) & F_PCM_LF_OFF != 0;
                        // SAFETY: the edge is inside the picture, 8 samples from its left or top edge
                        unsafe {
                            luma_edge(base, along, across, bs as i32, p.pic.qp_at(kp), p.pic.qp_at(k), seg.beta_offset_div2, seg.tc_offset_div2, bd_y, keep_p, keep_q);
                        }
                    }
                }
            }
            x += if vertical { 8 } else { 4 };
        }
        y += if vertical { 4 } else { 8 };
    }
    if !g.chroma {
        return;
    }
    // chroma: bS 2 edges on its own 8x8 grid (16 luma samples apart), 4 chroma samples a segment
    let sc = p.pic.stride[1] as isize;
    let (along, across) = if vertical { (sc, 1isize) } else { (1, sc) };
    let mut y = y0;
    while y < y1 {
        if !vertical && (!y.is_multiple_of(16) || y == 0) {
            y += 8;
            continue;
        }
        let mut x = if vertical { 16 } else { 0 };
        while x < w {
            let k = i4(p, x, y);
            let e = p.pic.get4(p.pic.edges, k);
            if e & (fe | fp) != 0 {
                let (xp, yp) = if vertical { (x - 1, y) } else { (x, y - 1) };
                let kp = i4(p, xp, yp);
                let intra = p.pic.get4(p.pic.flags, k) & F_INTER == 0 || p.pic.get4(p.pic.flags, kp) & F_INTER == 0;
                if intra {
                    let seg = &p.segs[seg_of(p, x, y)];
                    let keep_q = p.pic.get4(p.pic.flags, k) & F_PCM_LF_OFF != 0;
                    let keep_p = p.pic.get4(p.pic.flags, kp) & F_PCM_LF_OFF != 0;
                    let (qp_p, qp_q) = (p.pic.qp_at(kp), p.pic.qp_at(k));
                    for (c, off) in [(1usize, p.pps.cb_qp_offset), (2, p.pps.cr_qp_offset)] {
                        if let Some(base) = p.pic.at(c, x / 2, y / 2, 1) {
                            // SAFETY: as for luma, 2 samples each side
                            unsafe { chroma_edge(base, along, across, qp_p, qp_q, off, seg.tc_offset_div2, bd_c, keep_p, keep_q) };
                        }
                    }
                }
            }
            x += if vertical { 16 } else { 8 };
        }
        y += 8;
    }
}

/// SAO (8.7.3) of the CTB rows ry0..ry1, reading the deblocked planes `src` and writing `dst` (which starts as a copy
/// of them).
///
/// # Safety
/// src and dst are the picture's planes and their copies (same layout as the picture).
pub unsafe fn sao(p: &PicCtx, src: [*const u16; 3], dst: [*mut u16; 3], ry0: usize, ry1: usize) {
    let g = p.geo;
    let comps = if g.chroma { 3 } else { 1 };
    for ry in ry0..ry1.min(g.hctb) {
        for rx in 0..g.wctb {
            let rs = ry * g.wctb + rx;
            let s = p.pic.slice_of(rs);
            if s == u32::MAX {
                continue;
            }
            let seg = &p.segs[s as usize];
            let params = p.pic.sao_at(rs);
            for (c, sp) in params.iter().enumerate().take(comps) {
                if sp.kind == 0 || (c == 0 && !seg.sao_luma) || (c > 0 && !seg.sao_chroma) {
                    continue;
                }
                let sub = if c == 0 { 1 } else { 2 };
                let ctb = g.ctb / sub;
                let (pw, ph) = (g.width / sub, g.height / sub);
                let (x0, y0) = (rx * ctb, ry * ctb);
                let (x1, y1) = ((x0 + ctb).min(pw), (y0 + ctb).min(ph));
                let stride = p.pic.stride[c];
                let bd = if c == 0 { p.seq.bd_y } else { p.seq.bd_c };
                let maxv = (1i32 << bd) - 1;
                let s_ptr = src[c];
                let d_ptr = dst[c];
                let keep_any = p.seq.pcm.is_some_and(|c| c.4) || p.pps.transquant_bypass;
                if sp.kind == 1 {
                    let mut table = [0usize; 32];
                    for k in 0..4 {
                        table[(k + sp.class as usize) & 31] = k + 1;
                    }
                    let shift = bd - 5;
                    for y in y0..y1 {
                        for x in x0..x1 {
                            if keep_any && p.pic.get4(p.pic.flags, i4(p, x * sub, y * sub)) & F_PCM_LF_OFF != 0 {
                                continue;
                            }
                            let v = *s_ptr.add(y * stride + x) as i32;
                            let b = table[(v >> shift) as usize & 31];
                            if b != 0 {
                                *d_ptr.add(y * stride + x) = (v + sp.offsets[b] as i32).clamp(0, maxv) as u16;
                            }
                        }
                    }
                    continue;
                }
                let (hp, vp): ([isize; 2], [isize; 2]) = match sp.class {
                    0 => ([-1, 1], [0, 0]),
                    1 => ([0, 0], [-1, 1]),
                    2 => ([-1, 1], [-1, 1]),
                    _ => ([1, -1], [-1, 1]),
                };
                // neighbour CTBs in another slice or tile need the per-sample checks of 8.7.3.2
                let mut simple = true;
                for dy in -1isize..=1 {
                    for dx in -1isize..=1 {
                        let (nx, ny) = (rx as isize + dx, ry as isize + dy);
                        if nx < 0 || ny < 0 || nx >= g.wctb as isize || ny >= g.hctb as isize {
                            continue;
                        }
                        let n = ny as usize * g.wctb + nx as usize;
                        let ns = p.pic.slice_of(n);
                        if g.tile_id[n] != g.tile_id[rs] || ns == u32::MAX || p.segs[ns as usize].slice_addr != seg.slice_addr {
                            simple = false;
                        }
                    }
                }
                if simple && !keep_any {
                    // whole runs: only the picture's edges leave samples out, the first and last column when the
                    // class looks sideways, the first and last row when it looks up and down
                    let (xa, xb) = if hp[0] != 0 { (x0.max(1), x1.min(pw - 1)) } else { (x0, x1) };
                    let off = [sp.offsets[1], sp.offsets[2], sp.offsets[3], sp.offsets[4]].map(|o| o as i16);
                    for y in y0..y1 {
                        if xa >= xb || (vp[0] != 0 && (y == 0 || y + 1 >= ph)) {
                            continue;
                        }
                        let n = xb - xa;
                        let at = |dy: isize, dx: isize| ((y as isize + dy) * stride as isize + xa as isize + dx) as usize;
                        // SAFETY: rows y + dy and columns xa + dx .. xb + dx are inside the plane (checked above)
                        let (sv, a, b, d) = (
                            std::slice::from_raw_parts(s_ptr.add(at(0, 0)), n),
                            std::slice::from_raw_parts(s_ptr.add(at(vp[0], hp[0])), n),
                            std::slice::from_raw_parts(s_ptr.add(at(vp[1], hp[1])), n),
                            std::slice::from_raw_parts_mut(d_ptr.add(at(0, 0)), n),
                        );
                        simd::sao_edge_run(sv, a, b, d, off, maxv as i16);
                    }
                    continue;
                }
                for y in y0..y1 {
                    for x in x0..x1 {
                        if keep_any && p.pic.get4(p.pic.flags, i4(p, x * sub, y * sub)) & F_PCM_LF_OFF != 0 {
                            continue;
                        }
                        let mut skip = false;
                        for k in 0..2 {
                            let (nx, ny) = (x as isize + hp[k], y as isize + vp[k]);
                            if nx < 0 || ny < 0 || nx >= pw as isize || ny >= ph as isize {
                                skip = true;
                                break;
                            }
                            if !simple {
                                let (lx, ly) = (nx as usize * sub, ny as usize * sub);
                                let nctb = g.ctb_of(lx, ly);
                                if nctb == rs {
                                    continue;
                                }
                                if !p.pps.loop_filter_across_tiles && g.tile_id[nctb] != g.tile_id[rs] {
                                    skip = true;
                                    break;
                                }
                                let ns = p.pic.slice_of(nctb);
                                if ns == u32::MAX {
                                    skip = true;
                                    break;
                                }
                                let nseg = &p.segs[ns as usize];
                                if nseg.slice_addr != seg.slice_addr {
                                    let n_first = g.rs2ts[nctb] < g.rs2ts[rs];
                                    if (n_first && !seg.loop_filter_across_slices) || (!n_first && !nseg.loop_filter_across_slices) {
                                        skip = true;
                                        break;
                                    }
                                }
                            }
                        }
                        if skip {
                            continue;
                        }
                        let v = *s_ptr.add(y * stride + x) as i32;
                        let a = *s_ptr.offset((y as isize + vp[0]) * stride as isize + x as isize + hp[0]) as i32;
                        let b = *s_ptr.offset((y as isize + vp[1]) * stride as isize + x as isize + hp[1]) as i32;
                        let e = 2 + (v - a).signum() + (v - b).signum();
                        let e = match e {
                            0 => 1,
                            1 => 2,
                            2 => 0,
                            e => e,
                        } as usize;
                        if e != 0 {
                            *d_ptr.add(y * stride + x) = (v + sp.offsets[e] as i32).clamp(0, maxv) as u16;
                        }
                    }
                }
            }
        }
    }
}
