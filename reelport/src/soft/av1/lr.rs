//! Superres upscaling (7.16) and loop restoration (7.17): the Wiener filter and the self-guided filter, in stripes of
//! 64 luma rows (offset by 8) and restoration units.

use super::tables::*;
use super::*;

/// The upscaling process: `src` (FrameWidth wide) to UpscaledWidth.
pub fn upscale<P: Pixel>(f: &FrameInfo<P>, src: &Pic<P>, up_width: usize) -> Pic<P> {
    let h = f.h;
    let mut out = new_pic::<P>(up_width, h.frame_height as usize, f.bd, f.num_planes == 1);
    let max = (1i32 << f.bd) - 1;
    for plane in 0..f.num_planes {
        let (sx, sy) = f.sub(plane);
        let down_w = round2(h.frame_width as i32, sx as u32) as i64;
        let up_w = round2(up_width as i32, sx as u32) as i64;
        let plane_h = round2(h.frame_height as i32, sy as u32) as usize;
        let step = ((down_w << 14) + up_w / 2) / up_w;
        let err = up_w * step - (down_w << 14);
        let mut init = (-((up_w - down_w) << (14 - 1)) + up_w / 2) / up_w + (1 << (8 - 1)) - err / 2;
        init &= (1 << 14) - 1;
        let mi_w = (f.mi_cols >> sx) as i64;
        let max_x = mi_w * 4 - 1;
        let (ss, ds) = (src.stride[plane], out.stride[plane]);
        for y in 0..plane_h {
            let srow = &src.data[plane][y * ss..];
            for x in 0..up_w as usize {
                let src_x = -(1i64 << 14) + init + x as i64 * step;
                let px = src_x >> 14;
                let sub = ((src_x & ((1 << 14) - 1)) >> 8) as usize;
                let mut sum = 0i32;
                for k in 0..8 {
                    let sxp = (px + k as i64 - 3).clamp(0, max_x) as usize;
                    sum += srow[sxp].to_i32() * UPSCALE_FILTER[sub][k] as i32;
                }
                out.data[plane][y * ds + x] = P::from_i32(round2(sum, 7).clamp(0, max));
            }
        }
    }
    out
}

struct Stripe<'a, P> {
    cur: &'a [P],
    cdef: &'a [P],
    stride: usize,
    end_x: i32,
    end_y: i32,
    start_y: i32,
    stripe_end_y: i32,
}

impl<P: Pixel> Stripe<'_, P> {
    /// The get source sample process (7.17.6): the row it reads for row y: (the frame it is in, its row).
    #[inline(always)]
    fn row(&self, y: i32) -> &[P] {
        let y = y.min(self.end_y).max(0);
        let (d, y) = if y < self.start_y {
            (self.cur, (self.start_y - 2).max(y))
        } else if y > self.stripe_end_y {
            (self.cur, (self.stripe_end_y + 2).min(y))
        } else {
            (self.cdef, y)
        };
        &d[y as usize * self.stride..]
    }

    /// Samples x - pad .. x + w + pad of row y as the get source sample process gives them, into `out`.
    #[inline(always)]
    fn fill(&self, out: &mut [i32], x: usize, y: i32, w: usize, pad: usize) {
        let row = self.row(y);
        let n = w + 2 * pad;
        let x0 = x as i32 - pad as i32;
        if x0 >= 0 && x0 + n as i32 - 1 <= self.end_x {
            for (o, v) in out[..n].iter_mut().zip(&row[x0 as usize..x0 as usize + n]) {
                *o = v.to_i32();
            }
        } else {
            for (k, o) in out[..n].iter_mut().enumerate() {
                *o = row[(x0 + k as i32).min(self.end_x).max(0) as usize].to_i32();
            }
        }
    }
}

fn wiener<P: Pixel>(s: &Stripe<P>, out: &mut [P], u: &LrUnit, x: usize, y: usize, w: usize, h: usize, bd: u32) {
    let coeffs = |c: [i8; 3]| -> [i32; 7] {
        let mut f = [0i32; 7];
        f[3] = 128;
        for i in 0..3 {
            let v = c[i] as i32;
            f[i] = v;
            f[6 - i] = v;
            f[3] -= 2 * v;
        }
        f
    };
    let vf = coeffs(u.wiener[0]);
    let hf = coeffs(u.wiener[1]);
    let round0 = 3;
    let round1 = 11;
    let offset = 1i32 << (bd + 7 - round0 - 1);
    let limit = (1i32 << (bd + 1 + 7 - round0)) - 1;
    let mut inter = vec![0i32; (h + 6) * w];
    let mut row = vec![0i32; w + 6];
    for r in 0..h + 6 {
        s.fill(&mut row, x, (y + r) as i32 - 3, w, 3);
        for c in 0..w {
            let mut sum = 0;
            for t in 0..7 {
                sum += hf[t] * row[c + t];
            }
            inter[r * w + c] = round2(sum, round0).clamp(-offset, limit - offset);
        }
    }
    let max = (1i32 << bd) - 1;
    for r in 0..h {
        for c in 0..w {
            let mut sum = 0;
            for t in 0..7 {
                sum += vf[t] * inter[(r + t) * w + c];
            }
            out[(y + r) * s.stride + x + c] = P::from_i32(round2(sum, round1).clamp(0, max));
        }
    }
}

/// The box filter process (7.17.3): F for the w x h block at (x, y), or None when the pass's radius is 0.
fn box_filter<P: Pixel>(s: &Stripe<P>, x: usize, y: usize, w: usize, h: usize, set: usize, pass: usize, bd: u32) -> Option<Vec<i32>> {
    let r = SGR_PARAMS[set][pass * 2];
    if r == 0 {
        return None;
    }
    let eps = SGR_PARAMS[set][pass * 2 + 1] as i64;
    let n = ((2 * r + 1) * (2 * r + 1)) as i64;
    let n2e = n * n * eps;
    let sc = ((1i64 << 20) + n2e / 2) / n2e;
    let aw = w + 2;
    let mut a_arr = vec![0i32; (h + 2) * aw];
    let mut b_arr = vec![0i32; (h + 2) * aw];
    let one_over_n = ((1i64 << 12) + n / 2) / n;
    // the samples the boxes read: rows y - 1 - r .. y + h + r, columns x - 1 - r .. x + w + r
    let pad = (r + 1) as usize;
    let pw = w + 2 * pad;
    let mut src = vec![0i32; (h + 2 * pad) * pw];
    for k in 0..h + 2 * pad {
        s.fill(&mut src[k * pw..(k + 1) * pw], x, y as i32 + k as i32 - pad as i32, w, pad);
    }
    for i in -1..(h as i32 + 1) {
        for j in -1..(w as i32 + 1) {
            let mut a = 0i64;
            let mut b = 0i64;
            for dy in -r..=r {
                let row = &src[(i + dy + pad as i32) as usize * pw..];
                for dx in -r..=r {
                    let c = row[(j + dx + pad as i32) as usize] as i64;
                    a += c * c;
                    b += c;
                }
            }
            let a = round2_64(a, 2 * (bd - 8));
            let d = round2_64(b, bd - 8);
            let p = (a * n - d * d).max(0);
            let z = round2_64(p * sc, 20);
            let a2 = if z >= 255 {
                256
            } else if z == 0 {
                1
            } else {
                ((z << 8) + z / 2) / (z + 1)
            };
            let b2 = ((1 << 8) - a2) * b * one_over_n;
            let k = (i + 1) as usize * aw + (j + 1) as usize;
            a_arr[k] = a2 as i32;
            b_arr[k] = round2_64(b2, 12) as i32;
        }
    }
    let mut out = vec![0i32; w * h];
    for i in 0..h {
        let shift = if pass == 0 && i & 1 == 1 { 4 } else { 5 };
        for j in 0..w {
            let mut a = 0i64;
            let mut b = 0i64;
            for dy in -1i32..=1 {
                for dx in -1i32..=1 {
                    let weight = if pass == 0 {
                        if (i as i32 + dy) & 1 != 0 {
                            if dx == 0 {
                                6
                            } else {
                                5
                            }
                        } else {
                            0
                        }
                    } else if dx == 0 || dy == 0 {
                        4
                    } else {
                        3
                    };
                    let k = (i as i32 + 1 + dy) as usize * aw + (j as i32 + 1 + dx) as usize;
                    a += weight * a_arr[k] as i64;
                    b += weight * b_arr[k] as i64;
                }
            }
            let v = a * s.cdef[(y + i) * s.stride + x + j].to_i32() as i64 + b;
            out[i * w + j] = round2_64(v, 8 + shift - 4) as i32;
        }
    }
    Some(out)
}

fn self_guided<P: Pixel>(s: &Stripe<P>, out: &mut [P], u: &LrUnit, x: usize, y: usize, w: usize, h: usize, bd: u32) {
    let set = u.sgr_set as usize & 15;
    let flt0 = box_filter(s, x, y, w, h, set, 0, bd);
    let flt1 = box_filter(s, x, y, w, h, set, 1, bd);
    let w0 = u.sgr_xqd[0] as i64;
    let w1 = u.sgr_xqd[1] as i64;
    let w2 = (1 << 7) - w0 - w1;
    let max = (1i64 << bd) - 1;
    for i in 0..h {
        for j in 0..w {
            let uu = (s.cdef[(y + i) * s.stride + x + j].to_i32() as i64) << 4;
            let mut v = w1 * uu;
            v += match &flt0 {
                Some(f0) => w0 * f0[i * w + j] as i64,
                None => w0 * uu,
            };
            v += match &flt1 {
                Some(f1) => w2 * f1[i * w + j] as i64,
                None => w2 * uu,
            };
            let sres = round2_64(v, 4 + 7);
            out[(y + i) * s.stride + x + j] = P::from_i32(sres.clamp(0, max) as i32);
        }
    }
}

/// The loop restoration process: LrFrame (`out`) from UpscaledCurrFrame (`cur`) and UpscaledCdefFrame (`cdef`).
/// A plane being written by several threads, each its own stripes.
#[derive(Clone, Copy)]
struct Shared<P>(*mut P, usize);
// SAFETY: the threads write the rows of disjoint stripes and read only the source frames
unsafe impl<P> Send for Shared<P> {}
unsafe impl<P> Sync for Shared<P> {}

pub fn restore<P: Pixel>(f: &FrameInfo<P>, cur: &Pic<P>, cdef: &Pic<P>, out: &mut Pic<P>, units: &[Vec<LrUnit>; 3], threads: usize) {
    for p in 0..3 {
        out.data[p].copy_from_slice(&cdef.data[p]);
    }
    let planes: [Shared<P>; 3] = std::array::from_fn(|p| Shared(out.data[p].as_mut_ptr(), out.data[p].len()));
    let stripes = (f.h.frame_height as usize + 8).div_ceil(64);
    par_for(threads, stripes, &|stripe| {
        for plane in 0..f.num_planes {
            // SAFETY: the plane's whole allocation; this thread writes only the rows of its stripe
            let dst = unsafe { std::slice::from_raw_parts_mut(planes[plane].0, planes[plane].1) };
            restore_stripe(f, cur, cdef, dst, units, plane, stripe as i32);
        }
    });
}

/// One stripe of one plane.
fn restore_stripe<P: Pixel>(f: &FrameInfo<P>, cur: &Pic<P>, cdef: &Pic<P>, out: &mut [P], units: &[Vec<LrUnit>; 3], plane: usize, stripe: i32) {
    let h = f.h;
    let up_w = h.upscaled_width as i32;
    let fh = h.frame_height as i32;
    {
        if h.lr_type[plane] == RESTORE_NONE {
            return;
        }
        let (sx, sy) = f.sub(plane);
        let unit_size = 1usize << h.lr_unit_log2[plane];
        let unit_rows = f.g.lr_rows[plane];
        let unit_cols = f.g.lr_cols[plane];
        if unit_rows == 0 || unit_cols == 0 || units[plane].len() != unit_rows * unit_cols {
            return;
        }
        let end_x = round2(up_w, sx as u32) - 1;
        let end_y = round2(fh, sy as u32) - 1;
        let stride = cur.stride[plane];
        // the stripes: 64 luma rows, the first 56
        {
            let luma_start = (stripe * 64 - 8).max(0);
            if luma_start >= fh {
                return;
            }
            let luma_end = (stripe * 64 + 56).min(fh);
            let start_y = (-8 + stripe * 64) >> sy;
            let stripe_end_y = start_y + (64 >> sy) - 1;
            let s = Stripe { cur: &cur.data[plane], cdef: &cdef.data[plane], stride, end_x, end_y, start_y, stripe_end_y };
            // rows of this plane in the stripe (whole 4x4 luma rows)
            let y0 = (luma_start >> sy) as usize;
            let y1 = ((((luma_end + 3) & !3) >> sy) as usize).min(end_y as usize + 1);
            if y1 > y0 {
                let unit_row = (unit_rows - 1).min((((luma_start + 8) >> sy) as usize) / unit_size);
                let mut x = 0usize;
                while x <= end_x as usize {
                    let unit_col = (unit_cols - 1).min(x / unit_size);
                    let x_end = if unit_col == unit_cols - 1 { end_x as usize + 1 } else { ((unit_col + 1) * unit_size).min(end_x as usize + 1) };
                    let u = units[plane][unit_row * unit_cols + unit_col];
                    let (w, hh) = (x_end - x, y1 - y0);
                    match u.kind {
                        RESTORE_WIENER => wiener(&s, out, &u, x, y0, w, hh, f.bd),
                        RESTORE_SGRPROJ => self_guided(&s, out, &u, x, y0, w, hh, f.bd),
                        _ => {}
                    }
                    x = x_end;
                }
            }
        }
    }
}
