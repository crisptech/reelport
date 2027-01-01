//! The loop filter (7.14): every vertical edge of a plane, then every horizontal one.

use super::tables::*;
use super::*;

/// The adaptive filter strength (7.14.4, 7.14.5) of the block at (row, col): (lvl, limit, blimit, thresh).
fn strength<P>(f: &FrameInfo<P>, row: usize, col: usize, plane: usize, pass: usize) -> (i32, i32, i32, i32) {
    let h = f.h;
    let m = f.g.mi(row, col);
    let segment = m.seg_id as usize & 7;
    let rf = m.ref_frame[0];
    let mode = m.y_mode;
    let mode_type = (mode >= NEARESTMV && mode != GLOBALMV && mode != GLOBAL_GLOBALMV) as usize;
    let i = if plane == 0 { pass } else { plane + 1 };
    let delta_lf = if h.delta_lf_multi { m.delta_lf[i] } else { m.delta_lf[0] } as i32;
    let base = (delta_lf + h.loop_filter_level[i] as i32).clamp(0, 63);
    let mut lvl = base;
    let feature = SEG_LVL_ALT_LF_Y_V + i;
    if f.seg_feature(segment, feature) {
        lvl = (h.feature_data[segment][feature] as i32 + lvl).clamp(0, 63);
    }
    if h.loop_filter_delta_enabled {
        let n_shift = lvl >> 5;
        if rf <= INTRA_FRAME {
            lvl += (h.loop_filter_ref_deltas[0] as i32) << n_shift;
        } else {
            lvl += ((h.loop_filter_ref_deltas[rf as usize] as i32) << n_shift) + ((h.loop_filter_mode_deltas[mode_type] as i32) << n_shift);
        }
        lvl = lvl.clamp(0, 63);
    }
    let sharp = h.loop_filter_sharpness as i32;
    let shift = if sharp > 4 {
        2
    } else if sharp > 0 {
        1
    } else {
        0
    };
    let limit = if sharp > 0 { (lvl >> shift).clamp(1, 9 - sharp) } else { (lvl >> shift).max(1) };
    let blimit = 2 * (lvl + 2) + limit;
    let thresh = lvl >> 4;
    (lvl, limit, blimit, thresh)
}

/// The sample filtering process (7.14.6) across the edge before sample `at` (`step`: from one sample to the next across
/// the edge).
#[allow(clippy::too_many_arguments)]
fn filter_sample<P: Pixel>(buf: &mut [P], at: usize, step: isize, plane: usize, limit: i32, blimit: i32, thresh: i32, size: usize, bd: u32) {
    let get = |k: isize| buf[at.wrapping_add_signed(k * step)].to_i32();
    let (q0, q1, q2, q3) = (get(0), get(1), get(2), get(3));
    let (p0, p1, p2, p3) = (get(-1), get(-2), get(-3), get(-4));
    let sh = bd - 8;
    let thresh_bd = thresh << sh;
    let hev = (p1 - p0).abs() > thresh_bd || (q1 - q0).abs() > thresh_bd;
    let filter_len = if size == 4 {
        4
    } else if plane != 0 {
        6
    } else if size == 8 {
        8
    } else {
        16
    };
    let limit_bd = limit << sh;
    let blimit_bd = blimit << sh;
    let mut mask = (p1 - p0).abs() > limit_bd || (q1 - q0).abs() > limit_bd || (p0 - q0).abs() * 2 + (p1 - q1).abs() / 2 > blimit_bd;
    if filter_len >= 6 {
        mask |= (p2 - p1).abs() > limit_bd || (q2 - q1).abs() > limit_bd;
    }
    if filter_len >= 8 {
        mask |= (p3 - p2).abs() > limit_bd || (q3 - q2).abs() > limit_bd;
    }
    if mask {
        return;
    }
    let one = 1 << sh;
    let mut flat = false;
    if size >= 8 {
        let mut m = (p1 - p0).abs() > one || (q1 - q0).abs() > one || (p2 - p0).abs() > one || (q2 - q0).abs() > one;
        if filter_len >= 8 {
            m |= (p3 - p0).abs() > one || (q3 - q0).abs() > one;
        }
        flat = !m;
    }
    let mut flat2 = false;
    if size >= 16 {
        let (q4, q5, q6) = (get(4), get(5), get(6));
        let (p4, p5, p6) = (get(-5), get(-6), get(-7));
        flat2 = !((p6 - p0).abs() > one || (q6 - q0).abs() > one || (p5 - p0).abs() > one || (q5 - q0).abs() > one || (p4 - p0).abs() > one || (q4 - q0).abs() > one);
    }
    if size == 4 || !flat {
        // the narrow filter (7.14.6.3)
        let half = 0x80 << sh;
        let lo = -(1 << (bd - 1));
        let hi = (1 << (bd - 1)) - 1;
        let c = |v: i32| v.clamp(lo, hi);
        let (ps1, ps0, qs0, qs1) = (p1 - half, p0 - half, q0 - half, q1 - half);
        let mut filter = if hev { c(ps1 - qs1) } else { 0 };
        filter = c(filter + 3 * (qs0 - ps0));
        let filter1 = c(filter + 4) >> 3;
        let filter2 = c(filter + 3) >> 3;
        buf[at] = P::from_i32(c(qs0 - filter1) + half);
        buf[at.wrapping_add_signed(-step)] = P::from_i32(c(ps0 + filter2) + half);
        if !hev {
            let filter = round2(filter1, 1);
            buf[at.wrapping_add_signed(step)] = P::from_i32(c(qs1 - filter) + half);
            buf[at.wrapping_add_signed(-2 * step)] = P::from_i32(c(ps1 + filter) + half);
        }
    } else {
        let log2 = if size == 8 || !flat2 { 3 } else { 4 };
        // the wide filter (7.14.6.4)
        let n: isize = if log2 == 4 {
            6
        } else if plane == 0 {
            3
        } else {
            2
        };
        let n2: isize = if log2 == 3 && plane == 0 { 0 } else { 1 };
        let mut out = [0i32; 12];
        for i in -n..n {
            let mut t = 0;
            for j in -n..=n {
                let p = (i + j).clamp(-(n + 1), n);
                let tap = if j.abs() <= n2 { 2 } else { 1 };
                t += get(p) * tap;
            }
            out[(i + n) as usize] = round2(t, log2);
        }
        for i in -n..n {
            buf[at.wrapping_add_signed(i * step)] = P::from_i32(out[(i + n) as usize]);
        }
    }
}

/// Columns or rows of 4x4 blocks per band of the loop filter's threads.
const BAND: usize = 16;

/// The loop filter process over the whole frame: every plane's vertical edges (in bands of rows, which they never
/// cross), then every plane's horizontal edges (in bands of columns), on up to `threads` threads.
pub fn loop_filter<P: Pixel>(f: &FrameInfo<P>, threads: usize) {
    let planes: Vec<usize> = (0..f.num_planes).filter(|&p| p == 0 || f.h.loop_filter_level[1 + p] != 0).collect();
    for pass in 0..2 {
        let bands = if pass == 0 { f.mi_rows.div_ceil(BAND) } else { f.mi_cols.div_ceil(BAND) };
        par_for(threads, planes.len() * bands, &|i| {
            let (plane, band) = (planes[i / bands], i % bands);
            let lo = band * BAND;
            if pass == 0 {
                edges(f, plane, pass, (lo, (lo + BAND).min(f.mi_rows)), (0, f.mi_cols));
            } else {
                edges(f, plane, pass, (0, f.mi_rows), (lo, (lo + BAND).min(f.mi_cols)));
            }
        });
    }
}

/// The edges of one pass of one plane for the 4x4 blocks in rows `rows` and columns `cols` (multiples of 16).
fn edges<P: Pixel>(f: &FrameInfo<P>, plane: usize, pass: usize, rows: (usize, usize), cols: (usize, usize)) {
    let h = f.h;
    let (fw, fh) = (h.frame_width as usize, h.frame_height as usize);
    {
        let (sx, sy) = f.sub(plane);
        let buf = f.g.plane(plane);
        let stride = f.g.stride[plane];
        let lf_tx = f.g.lf_tx[plane];
        let tx_at = |r: usize, c: usize| -> usize {
            // SAFETY: inside the grid
            unsafe { *lf_tx.add(r * f.g.mi_stride + c) as usize }
        };
        {
            let (dx, dy) = if pass == 0 { (1usize, 0usize) } else { (0, 1) };
            let row_step = 1 << sy;
            let col_step = 1 << sx;
            let mut row = rows.0;
            while row < rows.1 {
                let mut col = cols.0;
                while col < cols.1 {
                    let x = col * 4;
                    let y = row * 4;
                    let on_screen = !(x >= fw || y >= fh || (pass == 0 && x == 0) || (pass == 1 && y == 0));
                    if on_screen {
                        let r = (row | sy).min(f.mi_rows - 1);
                        let c = (col | sx).min(f.mi_cols - 1);
                        let xp = x >> sx;
                        let yp = y >> sy;
                        let prev_row = r - (dy << sy);
                        let prev_col = c - (dx << sx);
                        let m = f.g.mi(r, c);
                        let tx = tx_at(r >> sy, c >> sx).min(18);
                        let plane_size = SUBSAMPLED_SIZE[m.size as usize][sx][sy] as usize;
                        let skip = m.skip;
                        let is_intra = m.ref_frame[0] <= INTRA_FRAME;
                        let prev_tx = tx_at(prev_row >> sy, prev_col >> sx).min(18);
                        let (bw, bh) = if plane_size == BLOCK_INVALID { (4, 4) } else { (block_width(plane_size), block_height(plane_size)) };
                        let is_block_edge = if pass == 0 { xp.is_multiple_of(bw) } else { yp.is_multiple_of(bh) };
                        let is_tx_edge = if pass == 0 { xp.is_multiple_of(TX_WIDTH[tx] as usize) } else { yp.is_multiple_of(TX_HEIGHT[tx] as usize) };
                        let apply = is_tx_edge && (is_block_edge || !skip || is_intra);
                        let base = if pass == 0 { (TX_WIDTH[prev_tx] as usize).min(TX_WIDTH[tx] as usize) } else { (TX_HEIGHT[prev_tx] as usize).min(TX_HEIGHT[tx] as usize) };
                        let size = if plane == 0 { base.min(16) } else { base.min(8) };
                        let (mut lvl, mut limit, mut blimit, mut thresh) = strength(f, r, c, plane, pass);
                        if lvl == 0 {
                            (lvl, limit, blimit, thresh) = strength(f, prev_row, prev_col, plane, pass);
                        }
                        if apply && lvl > 0 {
                            let step = if pass == 0 { 1 } else { stride as isize };
                            for i in 0..4 {
                                let at = (yp + dx * i) * stride + xp + dy * i;
                                filter_sample(buf, at, step, plane, limit, blimit, thresh, size, f.bd);
                            }
                        }
                    }
                    col += col_step;
                }
                row += row_step;
            }
        }
    }
}
