//! CDEF (7.15): the direction of each 8x8 of luma, then its primary and secondary filters, into a copy of the frame.

use super::tables::*;
use super::*;

fn constrain(diff: i32, threshold: i32, damping: i32) -> i32 {
    if threshold == 0 {
        return 0;
    }
    let adj = (damping - floor_log2(threshold as u32) as i32).max(0);
    let v = (threshold - (diff.abs() >> adj)).clamp(0, diff.abs());
    if diff < 0 {
        -v
    } else {
        v
    }
}

/// The CDEF direction process (7.15.2): (yDir, var).
fn direction<P: Pixel>(src: &[P], stride: usize, x0: usize, y0: usize, bd: u32) -> (usize, i32) {
    let mut cost = [0i64; 8];
    let mut partial = [[0i64; 15]; 8];
    for i in 0..8 {
        for j in 0..8 {
            let x = ((src[(y0 + i) * stride + x0 + j].to_i32() >> (bd - 8)) - 128) as i64;
            partial[0][i + j] += x;
            partial[1][i + j / 2] += x;
            partial[2][i] += x;
            partial[3][3 + i - j / 2] += x;
            partial[4][7 + i - j] += x;
            partial[5][3 - i / 2 + j] += x;
            partial[6][j] += x;
            partial[7][i / 2 + j] += x;
        }
    }
    for i in 0..8 {
        cost[2] += partial[2][i] * partial[2][i];
        cost[6] += partial[6][i] * partial[6][i];
    }
    let dt = |k: usize| DIV_TABLE[k] as i64;
    cost[2] *= dt(8);
    cost[6] *= dt(8);
    for i in 0..7 {
        cost[0] += (partial[0][i] * partial[0][i] + partial[0][14 - i] * partial[0][14 - i]) * dt(i + 1);
        cost[4] += (partial[4][i] * partial[4][i] + partial[4][14 - i] * partial[4][14 - i]) * dt(i + 1);
    }
    cost[0] += partial[0][7] * partial[0][7] * dt(8);
    cost[4] += partial[4][7] * partial[4][7] * dt(8);
    let mut i = 1;
    while i < 8 {
        for j in 0..5 {
            cost[i] += partial[i][3 + j] * partial[i][3 + j];
        }
        cost[i] *= dt(8);
        for j in 0..3 {
            cost[i] += (partial[i][j] * partial[i][j] + partial[i][10 - j] * partial[i][10 - j]) * dt(2 * j + 2);
        }
        i += 2;
    }
    let mut best = 0;
    let mut dir = 0;
    for i in 0..8 {
        if cost[i] > best {
            best = cost[i];
            dir = i;
        }
    }
    (dir, ((best - cost[(dir + 4) & 7]) >> 10) as i32)
}

/// The CDEF filter process (7.15.3) of one 8x8 (4x4 in chroma) block.
#[allow(clippy::too_many_arguments)]
fn filter<P: Pixel>(f: &FrameInfo<P>, src: &[P], dst: &mut [P], stride: usize, plane: usize, r: usize, c: usize, pri: i32, sec: i32, damping: i32, dir: usize) {
    let (sx, sy) = f.sub(plane);
    let (rows, cols) = (f.mi_rows as isize, f.mi_cols as isize);
    let avail = |y: isize, x: isize| y >= 0 && x >= 0 && (y << sy) >> 2 < rows && (x << sx) >> 2 < cols;
    let parity = ((pri >> (f.bd - 8)) & 1) as usize;
    let (x0, y0, w, h) = ((c * 4) >> sx, (r * 4) >> sy, 8 >> sx, 8 >> sy);
    if super::kernels::level() >= 2 {
        super::kernels::cdef_block(src, dst, stride, x0, y0, w, h, (cols * 4) >> sx, (rows * 4) >> sy, pri, sec, damping, dir, parity);
    } else {
        filter_spec(src, dst, stride, x0, y0, w, h, &avail, pri, sec, damping, dir, parity);
    }
}

/// The specification's form of the filter of one block (the reference `kernels::cdef_block` is checked against):
/// the w x h samples at (x0, y0); `avail(y, x)` is CdefAvailable for a sample of the plane.
#[allow(clippy::too_many_arguments)]
pub fn filter_spec<P: Pixel>(src: &[P], dst: &mut [P], stride: usize, x0: usize, y0: usize, w: usize, h: usize, avail: &dyn Fn(isize, isize) -> bool, pri: i32, sec: i32, damping: i32, dir: usize, parity: usize) {
    let pri_taps = &CDEF_PRI_TAPS[parity];
    let sec_taps = &CDEF_SEC_TAPS[parity];
    let get = |i: usize, j: usize, d: usize, k: usize, sign: isize| -> Option<i32> {
        let y = (y0 + i) as isize + sign * CDEF_DIRECTIONS[d][k][0] as isize;
        let x = (x0 + j) as isize + sign * CDEF_DIRECTIONS[d][k][1] as isize;
        if !avail(y, x) {
            return None;
        }
        Some(src[y as usize * stride + x as usize].to_i32())
    };
    for i in 0..h {
        for j in 0..w {
            let x = src[(y0 + i) * stride + x0 + j].to_i32();
            let mut sum = 0;
            let mut max = x;
            let mut min = x;
            for k in 0..2 {
                for sign in [-1isize, 1] {
                    if let Some(p) = get(i, j, dir, k, sign) {
                        sum += pri_taps[k] * constrain(p - x, pri, damping);
                        max = max.max(p);
                        min = min.min(p);
                    }
                    for off in [-2i32, 2] {
                        if let Some(s) = get(i, j, ((dir as i32 + off) & 7) as usize, k, sign) {
                            sum += sec_taps[k] * constrain(s - x, sec, damping);
                            max = max.max(s);
                            min = min.min(s);
                        }
                    }
                }
            }
            dst[(y0 + i) * stride + x0 + j] = P::from_i32((x + ((8 + sum - (sum < 0) as i32) >> 4)).clamp(min, max));
        }
    }
}

/// A plane being written by several threads, each its own rows.
#[derive(Clone, Copy)]
struct Shared<P>(*mut P, usize);
// SAFETY: the threads write disjoint rows and read only the source frame
unsafe impl<P> Send for Shared<P> {}
unsafe impl<P> Sync for Shared<P> {}

impl<P> Shared<P> {
    #[allow(clippy::mut_from_ref)]
    fn get(&self) -> &mut [P] {
        // SAFETY: the plane's whole allocation; each thread writes only the rows of its own 64x64 blocks
        unsafe { std::slice::from_raw_parts_mut(self.0, self.1) }
    }
}

/// The CDEF process: CdefFrame from CurrFrame (`cur`), one row of 64x64 blocks at a time on up to `threads` threads.
pub fn cdef<P: Pixel>(f: &FrameInfo<P>, cur: &Pic<P>, out: &mut Pic<P>, threads: usize) {
    // `out` is a picture of the same size (a recycled one): the frame copied in, then filtered
    for p in 0..3 {
        if out.data[p].len() == cur.data[p].len() {
            out.data[p].copy_from_slice(&cur.data[p]);
        } else {
            out.data[p] = cur.data[p].clone();
        }
    }
    (out.stride, out.pad, out.alloc, out.width, out.height) = (cur.stride, cur.pad, cur.alloc, cur.width, cur.height);
    let planes: [Shared<P>; 3] = std::array::from_fn(|p| Shared(out.data[p].as_mut_ptr(), out.data[p].len()));
    par_for(threads, f.mi_rows.div_ceil(16), &|band| cdef_rows(f, cur, &planes, band * 16, (band * 16 + 16).min(f.mi_rows)));
}

fn cdef_rows<P: Pixel>(f: &FrameInfo<P>, cur: &Pic<P>, out: &[Shared<P>; 3], r0: usize, r1: usize) {
    let h = f.h;
    let coeff_shift = f.bd - 8;
    let damping = h.cdef_damping_minus_3 as i32 + 3;
    let sec_of = |s: u8| if s == 3 { 4 } else { s as i32 };
    let mut r = r0;
    while r < r1 {
        let mut c = 0;
        while c < f.mi_cols {
            // SAFETY: inside the 64x64 grid
            let idx = unsafe { *f.g.cdef_idx.add((r >> 4) * f.g.cdef_stride + (c >> 4)) };
            if idx >= 0 {
                let idx = idx as usize & 7;
                let skip = f.g.mi(r, c).skip && f.g.mi(r + 1, c).skip && f.g.mi(r, c + 1).skip && f.g.mi(r + 1, c + 1).skip;
                if !skip {
                    // a filter with both strengths 0 leaves its block as it is (the sum is 0 and the sample lies
                    // between the minimum and maximum), and the direction is used only by a primary filter
                    let y_pri = (h.cdef_y[idx].0 as i32) << coeff_shift;
                    let uv_pri = (h.cdef_uv[idx].0 as i32) << coeff_shift;
                    let (y_dir, var) = if y_pri != 0 || (uv_pri != 0 && f.num_planes > 1) { direction(&cur.data[0], cur.stride[0], c * 4, r * 4, f.bd) } else { (0, 0) };
                    let sec = sec_of(h.cdef_y[idx].1) << coeff_shift;
                    let dir = if y_pri == 0 { 0 } else { y_dir };
                    let var_str = if (var >> 6) != 0 { floor_log2((var >> 6) as u32).min(12) as i32 } else { 0 };
                    let pri = if var != 0 { (y_pri * (4 + var_str) + 8) >> 4 } else { 0 };
                    if pri != 0 || sec != 0 {
                        filter(f, &cur.data[0], out[0].get(), cur.stride[0], 0, r, c, pri, sec, damping + coeff_shift as i32, dir);
                    }
                    if f.num_planes > 1 {
                        let pri = uv_pri;
                        let sec = sec_of(h.cdef_uv[idx].1) << coeff_shift;
                        let sx = f.seq.subsampling_x as usize;
                        let sy = f.seq.subsampling_y as usize;
                        let dir = if pri == 0 { 0 } else { CDEF_UV_DIR[sx][sy][y_dir] as usize };
                        if pri != 0 || sec != 0 {
                            for p in 1..3 {
                                filter(f, &cur.data[p], out[p].get(), cur.stride[p], p, r, c, pri, sec, damping + coeff_shift as i32 - 1, dir);
                            }
                        }
                    }
                }
            }
            c += 2;
        }
        r += 2;
    }
}
