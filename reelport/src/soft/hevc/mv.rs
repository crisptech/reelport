//! Motion vector prediction (H.265 8.5.3.2): the merge candidate list (spatial, temporal, combined bi-predictive and
//! zero candidates) and the AMVP predictor (spatial candidates with scaling, the temporal one), with the prediction
//! block availability of 6.4.2 and the collocated motion of 8.5.3.2.8 and 8.5.3.2.9.

use super::ctu::{PicCtx, PART_2NXN, PART_2NXND, PART_2NXNU, PART_NLX2N, PART_NRX2N, PART_NX2N};
use super::picture::{ColMv, MvField, F_INTER};
use super::slice::SLICE_B;

/// 6.4.2: whether the prediction block covering luma (xn, yn) is available to the current one (and inter coded).
#[inline]
fn avail_pb(p: &PicCtx, xcb: usize, ycb: usize, ncb: usize, xpb: usize, ypb: usize, w: usize, h: usize, part_idx: usize, xn: isize, yn: isize) -> bool {
    let same_cb = xn >= xcb as isize && yn >= ycb as isize && xn < (xcb + ncb) as isize && yn < (ycb + ncb) as isize;
    let ok = if !same_cb {
        p.avail(xpb, ypb, xn, yn)
    } else {
        !((w << 1) == ncb && (h << 1) == ncb && part_idx == 1 && (ycb + h) as isize <= yn && ((xcb + w) as isize) > xn)
    };
    ok && p.pic.get4(p.pic.flags, p.i4(xn as usize, yn as usize)) & F_INTER != 0
}

#[inline]
fn mv_at(p: &PicCtx, x: isize, y: isize) -> MvField {
    p.pic.mv_at(p.i4(x as usize, y as usize))
}

/// (8-179) to (8-181): a motion vector scaled by the ratio of two picture order count distances.
#[inline]
pub fn scale(mv: [i16; 2], td: i32, tb: i32) -> [i16; 2] {
    let td = td.clamp(-128, 127);
    let tb = tb.clamp(-128, 127);
    if td == 0 {
        return mv;
    }
    let tx = (16384 + (td.abs() >> 1)) / td;
    let f = ((tb * tx + 32) >> 6).clamp(-4096, 4095);
    let s = |v: i16| -> i16 {
        let prod = f * v as i32;
        (prod.signum() * ((prod.abs() + 127) >> 8)).clamp(-32768, 32767) as i16
    };
    [s(mv[0]), s(mv[1])]
}

/// The picture order count and long-term marking of entry `idx` of list `l` of segment `seg` (None outside it).
#[inline]
fn ref_of(p: &PicCtx, seg: usize, l: usize, idx: i8) -> Option<(i32, bool)> {
    if idx < 0 {
        return None;
    }
    p.refs[seg].list[l].get(idx as usize).map(|r| (r.poc, r.lt))
}

/// 8.5.3.2.8 and 8.5.3.2.9: the temporal motion vector predictor for list `x` and reference index `ref_idx`.
pub fn temporal(p: &PicCtx, seg: usize, xpb: usize, ypb: usize, w: usize, h: usize, x: usize, ref_idx: i8) -> Option<[i16; 2]> {
    let sh = &p.segs[seg];
    if !sh.temporal_mvp {
        return None;
    }
    let refs = &p.refs[seg];
    let col = refs.col.as_ref()?;
    let (poc_t, lt_t) = ref_of(p, seg, x, ref_idx)?;
    let g = p.geo;
    let at = |xc: usize, yc: usize| -> Option<[i16; 2]> {
        let i = (yc >> 4) * col.w16 + (xc >> 4);
        let c: ColMv = *col.col.get(i)?;
        if c.flags & 3 == 0 {
            return None; // intra (or not decoded)
        }
        let list = if c.flags & 1 == 0 {
            1
        } else if c.flags & 2 == 0 {
            0
        } else if refs.no_backward {
            x
        } else {
            sh.collocated_from_l0 as usize
        };
        let col_lt = c.flags & (4 << list) != 0;
        if col_lt != lt_t {
            return None;
        }
        let col_diff = col.poc.wrapping_sub(c.poc[list]);
        let cur_diff = p.poc.wrapping_sub(poc_t);
        if lt_t || col_diff == cur_diff {
            Some(c.mv[list])
        } else {
            Some(scale(c.mv[list], col_diff, cur_diff))
        }
    };
    let (xbr, ybr) = (xpb + w, ypb + h);
    if ypb >> g.log2_ctb == ybr >> g.log2_ctb && ybr < g.height && xbr < g.width {
        if let Some(v) = at((xbr >> 4) << 4, (ybr >> 4) << 4) {
            return Some(v);
        }
    }
    let (xc, yc) = (xpb + (w >> 1), ypb + (h >> 1));
    at((xc >> 4) << 4, (yc >> 4) << 4)
}

/// Combined bi-predictive candidates: which earlier candidates give list 0 and list 1 (Table 8-7).
const L0_CAND: [usize; 12] = [0, 1, 0, 2, 1, 2, 0, 3, 1, 3, 2, 3];
const L1_CAND: [usize; 12] = [1, 0, 2, 0, 2, 1, 3, 0, 3, 1, 3, 2];

/// 8.5.3.2.2: the motion of a prediction unit in merge mode, candidate `merge_idx`.
pub fn merge(p: &PicCtx, seg: usize, xcb: usize, ycb: usize, ncb: usize, xpb0: usize, ypb0: usize, w0: usize, h0: usize, part_idx0: usize, part: u8, merge_idx: usize) -> MvField {
    let sh = &p.segs[seg];
    let lpml = p.pps.log2_parallel_merge_level_minus2 + 2;
    let (xpb, ypb, w, h, part_idx) = if lpml > 2 && ncb == 8 { (xcb, ycb, ncb, ncb, 0) } else { (xpb0, ypb0, w0, h0, part_idx0) };
    let same_region = |xn: isize, yn: isize| -> bool { (xpb as isize >> lpml) == (xn >> lpml) && (ypb as isize >> lpml) == (yn >> lpml) };
    let av = |xn: isize, yn: isize| avail_pb(p, xcb, ycb, ncb, xpb, ypb, w, h, part_idx, xn, yn);
    let mut cand = [MvField::default(); 5];
    let mut n = 0usize;
    let (x, y, w_, h_) = (xpb as isize, ypb as isize, w as isize, h as isize);
    // A1
    let (xa1, ya1) = (x - 1, y + h_ - 1);
    let avail_a1 = !same_region(xa1, ya1) && !(part_idx == 1 && matches!(part, PART_NX2N | PART_NLX2N | PART_NRX2N)) && av(xa1, ya1);
    let a1 = if avail_a1 { mv_at(p, xa1, ya1) } else { MvField::default() };
    if avail_a1 {
        cand[n] = a1;
        n += 1;
    }
    // B1
    let (xb1, yb1) = (x + w_ - 1, y - 1);
    let avail_b1 = !same_region(xb1, yb1) && !(part_idx == 1 && matches!(part, PART_2NXN | PART_2NXNU | PART_2NXND)) && av(xb1, yb1);
    let b1 = if avail_b1 { mv_at(p, xb1, yb1) } else { MvField::default() };
    if avail_b1 && !(avail_a1 && a1 == b1) {
        cand[n] = b1;
        n += 1;
    }
    // B0
    let (xb0, yb0) = (x + w_, y - 1);
    if !same_region(xb0, yb0) && av(xb0, yb0) {
        let b0 = mv_at(p, xb0, yb0);
        if !(avail_b1 && b1 == b0) {
            cand[n] = b0;
            n += 1;
        }
    }
    // A0
    let (xa0, ya0) = (x - 1, y + h_);
    if !same_region(xa0, ya0) && av(xa0, ya0) {
        let a0 = mv_at(p, xa0, ya0);
        if !(avail_a1 && a1 == a0) {
            cand[n] = a0;
            n += 1;
        }
    }
    // B2
    let (xb2, yb2) = (x - 1, y - 1);
    if n < 4 && !same_region(xb2, yb2) && av(xb2, yb2) {
        let b2 = mv_at(p, xb2, yb2);
        if !(avail_a1 && a1 == b2) && !(avail_b1 && b1 == b2) {
            cand[n] = b2;
            n += 1;
        }
    }
    let max = sh.max_merge.clamp(1, 5);
    let is_b = sh.slice_type == SLICE_B;
    if merge_idx >= n && n < max {
        // temporal (refIdxLXCol 0)
        let l0 = temporal(p, seg, xpb, ypb, w, h, 0, 0);
        let l1 = if is_b { temporal(p, seg, xpb, ypb, w, h, 1, 0) } else { None };
        if l0.is_some() || l1.is_some() {
            let mut m = MvField::default();
            if let Some(v) = l0 {
                m.mv[0] = v;
                m.ref_idx[0] = 0;
            }
            if let Some(v) = l1 {
                m.mv[1] = v;
                m.ref_idx[1] = 0;
            }
            cand[n] = m;
            n += 1;
        }
    }
    if merge_idx >= n && is_b && n > 1 && n < max {
        // combined bi-predictive candidates
        let orig = n;
        let mut comb = 0;
        loop {
            let (c0, c1) = (cand[L0_CAND[comb]], cand[L1_CAND[comb]]);
            if c0.pred(0) && c1.pred(1) {
                let differ = match (ref_of(p, seg, 0, c0.ref_idx[0]), ref_of(p, seg, 1, c1.ref_idx[1])) {
                    (Some(a), Some(b)) => a.0 != b.0,
                    _ => true,
                };
                if differ || c0.mv[0] != c1.mv[1] {
                    cand[n] = MvField { mv: [c0.mv[0], c1.mv[1]], ref_idx: [c0.ref_idx[0], c1.ref_idx[1]] };
                    n += 1;
                }
            }
            comb += 1;
            if comb == orig * (orig - 1) || n == max {
                break;
            }
        }
    }
    if merge_idx >= n {
        // zero candidates
        let num_ref = if is_b { sh.num_ref[0].min(sh.num_ref[1]) } else { sh.num_ref[0] };
        let mut zero = 0usize;
        while n <= merge_idx && n < 5 {
            let r = if zero < num_ref { zero as i8 } else { 0 };
            cand[n] = MvField { mv: [[0; 2]; 2], ref_idx: [r, if is_b { r } else { -1 }] };
            n += 1;
            zero += 1;
        }
    }
    let mut m = cand[merge_idx.min(4)];
    if m.pred(0) && m.pred(1) && w0 + h0 == 12 {
        m.ref_idx[1] = -1;
        m.mv[1] = [0, 0];
    }
    m
}

/// 8.5.3.2.6 and 8.5.3.2.7: the motion vector predictor mvpLX for list `x`, reference index `ref_idx`, chosen by
/// mvp_lX_flag `flag`.
pub fn amvp(p: &PicCtx, seg: usize, xcb: usize, ycb: usize, ncb: usize, xpb: usize, ypb: usize, w: usize, h: usize, part_idx: usize, x: usize, ref_idx: i8, flag: u32) -> [i16; 2] {
    let Some((poc_t, lt_t)) = ref_of(p, seg, x, ref_idx) else { return [0, 0] };
    let y = 1 - x;
    let av = |xn: isize, yn: isize| avail_pb(p, xcb, ycb, ncb, xpb, ypb, w, h, part_idx, xn, yn);
    let (px, py, pw, ph) = (xpb as isize, ypb as isize, w as isize, h as isize);
    // the same picture: no scaling
    let direct = |m: &MvField| -> Option<[i16; 2]> {
        if m.pred(x) && ref_of(p, seg, x, m.ref_idx[x]).is_some_and(|r| r.0 == poc_t) {
            return Some(m.mv[x]);
        }
        if m.pred(y) && ref_of(p, seg, y, m.ref_idx[y]).is_some_and(|r| r.0 == poc_t) {
            return Some(m.mv[y]);
        }
        None
    };
    // the same kind of reference (short or long term): scaled when both are short-term and differ
    let scaled = |m: &MvField| -> Option<[i16; 2]> {
        for l in [x, y] {
            if !m.pred(l) {
                continue;
            }
            let Some((poc_n, lt_n)) = ref_of(p, seg, l, m.ref_idx[l]) else { continue };
            if lt_n != lt_t {
                continue;
            }
            if poc_n != poc_t && !lt_n && !lt_t {
                return Some(scale(m.mv[l], p.poc.wrapping_sub(poc_n), p.poc.wrapping_sub(poc_t)));
            }
            return Some(m.mv[l]);
        }
        None
    };
    // A: A0, then A1
    let a_pos = [(px - 1, py + ph), (px - 1, py + ph - 1)];
    let a_av = [av(a_pos[0].0, a_pos[0].1), av(a_pos[1].0, a_pos[1].1)];
    let is_scaled = a_av[0] || a_av[1];
    let mut a: Option<[i16; 2]> = None;
    for k in 0..2 {
        if a_av[k] && a.is_none() {
            a = direct(&mv_at(p, a_pos[k].0, a_pos[k].1));
        }
    }
    for k in 0..2 {
        if a_av[k] && a.is_none() {
            a = scaled(&mv_at(p, a_pos[k].0, a_pos[k].1));
        }
    }
    // B: B0, B1, B2
    let b_pos = [(px + pw, py - 1), (px + pw - 1, py - 1), (px - 1, py - 1)];
    let b_av = [av(b_pos[0].0, b_pos[0].1), av(b_pos[1].0, b_pos[1].1), av(b_pos[2].0, b_pos[2].1)];
    let mut b: Option<[i16; 2]> = None;
    for k in 0..3 {
        if b_av[k] && b.is_none() {
            b = direct(&mv_at(p, b_pos[k].0, b_pos[k].1));
        }
    }
    if !is_scaled {
        if b.is_some() {
            a = b;
        }
        b = None;
        for k in 0..3 {
            if b_av[k] && b.is_none() {
                b = scaled(&mv_at(p, b_pos[k].0, b_pos[k].1));
            }
        }
    }
    let mut list = [[0i16; 2]; 2];
    let mut i = 0;
    if let Some(va) = a {
        list[i] = va;
        i += 1;
        if let Some(vb) = b {
            if vb != va {
                list[i] = vb;
                i += 1;
            }
        }
    } else if let Some(vb) = b {
        list[i] = vb;
        i += 1;
    }
    if (flag as usize) < i {
        return list[flag as usize];
    }
    // the temporal candidate only when the spatial ones leave room for it
    if i < 2 {
        if let Some(c) = temporal(p, seg, xpb, ypb, w, h, x, ref_idx) {
            list[i] = c;
            i += 1;
        }
    }
    let _ = i;
    list[(flag as usize).min(1)]
}
