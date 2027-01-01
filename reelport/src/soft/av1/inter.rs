//! Inter prediction (7.11.3): motion vector scaling, the block filters, local and global warp, overlapped blocks,
//! wedge, difference-weighted, inter-intra and distance-weighted compounds.

use super::tables::*;
use super::tile::Tile;
use super::*;
use std::sync::OnceLock;

const WARPEDDIFF_PREC_BITS: u32 = 10;
const WARPEDPIXEL_PREC_SHIFTS: i32 = 1 << 6;
const WARP_PARAM_REDUCE_BITS: u32 = 6;
const DIV_LUT_BITS: u32 = 8;
const DIV_LUT_PREC_BITS: u32 = 14;
const NONDIAG_CLAMP: i64 = 1 << 13;
const TRANS_CLAMP: i64 = 1 << 23;
const LS_MV_MAX: i32 = 256;

/// The scratch arrays of one tile's inter prediction.
pub struct Scratch {
    pub preds: [Vec<i32>; 2],
    pub mask: Vec<u8>,
    pub inter: Vec<i32>,
    pub obmc: Vec<i32>,
}

impl Default for Scratch {
    fn default() -> Self {
        Scratch { preds: [vec![0; 128 * 128], vec![0; 128 * 128]], mask: vec![0; 128 * 128], inter: vec![0; (2 * 128 + 16) * 128], obmc: vec![0; 128 * 128] }
    }
}

/// A plane to predict from: its samples and its last column and row (7.11.3.4's lastX and lastY).
struct Src<'a, P> {
    d: &'a [P],
    stride: usize,
    last_x: i32,
    last_y: i32,
}

/// resolve divisor (7.11.3.7): (divShift, divFactor).
fn resolve_divisor(d: i64) -> (u32, i64) {
    let a = d.unsigned_abs();
    let n = 63 - a.leading_zeros();
    let e = a as i64 - (1i64 << n);
    let f = if n > DIV_LUT_BITS { round2_64(e, n - DIV_LUT_BITS) } else { e << (DIV_LUT_BITS - n) };
    let factor = DIV_LUT[f.clamp(0, 256) as usize] as i64;
    (n + DIV_LUT_PREC_BITS, if d < 0 { -factor } else { factor })
}

/// setup shear (7.11.3.6): (warpValid, alpha, beta, gamma, delta).
pub fn setup_shear(p: &[i32; 6]) -> (bool, i32, i32, i32, i32) {
    let alpha0 = (p[2] as i64 - (1 << WARPEDMODEL_PREC_BITS)).clamp(-32768, 32767);
    let beta0 = (p[3] as i64).clamp(-32768, 32767);
    if p[2] == 0 {
        return (false, 0, 0, 0, 0);
    }
    let (div_shift, div_factor) = resolve_divisor(p[2] as i64);
    let v = (p[4] as i64) << WARPEDMODEL_PREC_BITS;
    let gamma0 = round2_signed_64(v.wrapping_mul(div_factor), div_shift).clamp(-32768, 32767);
    let w = p[3] as i64 * p[4] as i64;
    let delta0 = (p[5] as i64 - round2_signed_64(w.wrapping_mul(div_factor), div_shift) - (1 << WARPEDMODEL_PREC_BITS)).clamp(-32768, 32767);
    let reduce = |x: i64| (round2_signed_64(x, WARP_PARAM_REDUCE_BITS) << WARP_PARAM_REDUCE_BITS) as i32;
    let (alpha, beta, gamma, delta) = (reduce(alpha0), reduce(beta0), reduce(gamma0), reduce(delta0));
    let valid = 4 * alpha.abs() + 7 * beta.abs() < (1 << WARPEDMODEL_PREC_BITS) && 4 * gamma.abs() + 4 * delta.abs() < (1 << WARPEDMODEL_PREC_BITS);
    (valid, alpha, beta, gamma, delta)
}

/// WedgeMasks[ bsize ][ flipSign ][ wedge ] (7.11.3.11), each Block_Width x Block_Height.
fn wedge_masks() -> &'static Vec<Vec<Vec<u8>>> {
    static MASKS: OnceLock<Vec<Vec<Vec<u8>>>> = OnceLock::new();
    MASKS.get_or_init(|| {
        const N: usize = 64;
        let mut master = vec![[[0u8; N]; N]; 6];
        for j in 0..N {
            let mut shift = N as i32 / 4;
            let mut i = 0;
            while i < N {
                master[3][i][j] = WEDGE_MASTER_OBLIQUE_EVEN[(j as i32 - shift).clamp(0, N as i32 - 1) as usize];
                shift -= 1;
                master[3][i + 1][j] = WEDGE_MASTER_OBLIQUE_ODD[(j as i32 - shift).clamp(0, N as i32 - 1) as usize];
                master[1][i][j] = WEDGE_MASTER_VERTICAL[j];
                master[1][i + 1][j] = WEDGE_MASTER_VERTICAL[j];
                i += 2;
            }
        }
        for i in 0..N {
            for j in 0..N {
                let msk = master[3][i][j];
                master[2][j][i] = msk;
                master[4][i][N - 1 - j] = 64 - msk;
                master[5][N - 1 - j][i] = 64 - msk;
                master[0][j][i] = master[1][i][j];
            }
        }
        let mut out = vec![Vec::new(); 22];
        for bsize in BLOCK_8X8..22 {
            if WEDGE_BITS[bsize] == 0 {
                continue;
            }
            let (w, h) = (block_width(bsize), block_height(bsize));
            let (w4, h4) = (NUM_4X4_BLOCKS_WIDE[bsize], NUM_4X4_BLOCKS_HIGH[bsize]);
            let shape = if h4 > w4 {
                0
            } else if h4 < w4 {
                1
            } else {
                2
            };
            let mut per = vec![vec![0u8; 16 * w * h]; 2];
            for wedge in 0..16 {
                let cb = WEDGE_CODEBOOK[shape][wedge];
                let dir = cb[0] as usize;
                let xoff = N / 2 - ((cb[1] as usize * w) >> 3);
                let yoff = N / 2 - ((cb[2] as usize * h) >> 3);
                let mut sum = 0usize;
                for i in 0..w {
                    sum += master[dir][yoff][xoff + i] as usize;
                }
                for i in 1..h {
                    sum += master[dir][yoff + i][xoff] as usize;
                }
                let avg = (sum + (w + h - 1) / 2) / (w + h - 1);
                let flip = (avg < 32) as usize;
                for i in 0..h {
                    for j in 0..w {
                        let m = master[dir][yoff + i][xoff + j];
                        per[flip][wedge * w * h + i * w + j] = m;
                        per[1 - flip][wedge * w * h + i * w + j] = 64 - m;
                    }
                }
            }
            out[bsize] = per;
        }
        out
    })
}

impl<P: Pixel> Tile<'_, P> {
    /// The motion vector scaling process (7.11.3.3) for a reference of `ref_w` x `ref_h`: (startX, startY, stepX, stepY).
    fn scale_mv(&self, plane: usize, ref_w: i64, ref_h: i64, x: usize, y: usize, mv: [i32; 2]) -> (i32, i32, i32, i32) {
        let f = self.f;
        let (sx, sy) = f.sub(plane);
        let fw = f.h.frame_width as i64;
        let fh = f.h.frame_height as i64;
        let x_scale = ((ref_w << 14) + fw / 2) / fw;
        let y_scale = ((ref_h << 14) + fh / 2) / fh;
        let half = 1i64 << 3;
        let orig_x = ((x as i64) << 4) + ((2 * mv[1] as i64) >> sx) + half;
        let orig_y = ((y as i64) << 4) + ((2 * mv[0] as i64) >> sy) + half;
        let base_x = orig_x * x_scale - (half << 14);
        let base_y = orig_y * y_scale - (half << 14);
        let off = (1 << (10 - 4)) / 2;
        let start_x = (round2_signed_64(base_x, 14 + 4 - 10) + off) as i32;
        let start_y = (round2_signed_64(base_y, 14 + 4 - 10) + off) as i32;
        let step_x = round2_signed_64(x_scale, 14 - 10) as i32;
        let step_y = round2_signed_64(y_scale, 14 - 10) as i32;
        (start_x, start_y, step_x, step_y)
    }

    /// The block inter prediction process (7.11.3.4) into `out` (w x h, stride w).
    fn block_inter(src: &Src<P>, filt: [u8; 2], x: i32, y: i32, step_x: i32, step_y: i32, w: usize, h: usize, round0: u32, round1: u32, inter: &mut [i32], out: &mut [i32]) {
        let ih = ((((h as i64 - 1) * step_y as i64 + (1 << 10) - 1) >> 10) + 8) as usize;
        let mut fh = filt[1] as usize;
        if w <= 4 {
            if fh == 0 || fh == 2 {
                fh = 4;
            } else if fh == 1 {
                fh = 5;
            }
        }
        let mut fv = filt[0] as usize;
        if h <= 4 {
            if fv == 0 || fv == 2 {
                fv = 4;
            } else if fv == 1 {
                fv = 5;
            }
        }
        let fh = fh.min(5);
        let fv = fv.min(5);
        if step_x == 1 << 10 && step_y == 1 << 10 && w <= 128 && kernels::level() >= 2 {
            kernels::put_unscaled(src.d, src.stride, src.last_x, src.last_y, x >> 10, y >> 10, ((x >> 6) & 15) as usize, ((y >> 6) & 15) as usize, fh, fv, w, h, round0, round1, inter, out);
            return;
        }
        let ih = ih.min(inter.len() / w.max(1));
        for r in 0..ih {
            let yy = ((y >> 10) + r as i32 - 3).clamp(0, src.last_y) as usize;
            let row = &src.d[yy * src.stride..];
            for c in 0..w {
                let p = x + step_x * c as i32;
                let filter = &SUBPEL_FILTERS[fh][((p >> 6) & 15) as usize];
                let mut s = 0i32;
                for t in 0..8 {
                    let xx = ((p >> 10) + t as i32 - 3).clamp(0, src.last_x) as usize;
                    s += filter[t] as i32 * row[xx].to_i32();
                }
                inter[r * w + c] = round2(s, round0);
            }
        }
        for r in 0..h {
            let p = (y & 1023) + step_y * r as i32;
            let filter = &SUBPEL_FILTERS[fv][((p >> 6) & 15) as usize];
            let base = (p >> 10) as usize;
            for c in 0..w {
                let mut s = 0i32;
                for t in 0..8 {
                    s += filter[t] as i32 * inter[((base + t).min(ih - 1)) * w + c];
                }
                out[r * w + c] = round2(s, round1);
            }
        }
    }

    /// The block warp process (7.11.3.5) for the 8x8 at (i8, j8) of a w x h prediction.
    fn block_warp(src: &Src<P>, params: &[i32; 6], sub: (usize, usize), x: usize, y: usize, i8: usize, j8: usize, w: usize, h: usize, round0: u32, round1: u32, out: &mut [i32]) {
        let (sx, sy) = sub;
        let src_x = ((x + j8 * 8 + 4) << sx) as i64;
        let src_y = ((y + i8 * 8 + 4) << sy) as i64;
        let dst_x = params[2] as i64 * src_x + params[3] as i64 * src_y + params[0] as i64;
        let dst_y = params[4] as i64 * src_x + params[5] as i64 * src_y + params[1] as i64;
        let (_, alpha, beta, gamma, delta) = setup_shear(params);
        let x4 = dst_x >> sx;
        let y4 = dst_y >> sy;
        let ix4 = (x4 >> WARPEDMODEL_PREC_BITS) as i32;
        let sx4 = (x4 & ((1 << WARPEDMODEL_PREC_BITS) - 1)) as i32;
        let iy4 = (y4 >> WARPEDMODEL_PREC_BITS) as i32;
        let sy4 = (y4 & ((1 << WARPEDMODEL_PREC_BITS) - 1)) as i32;
        let mut inter = [[0i32; 8]; 15];
        for i1 in -7i32..8 {
            let yy = (iy4 + i1).clamp(0, src.last_y) as usize;
            let row = &src.d[yy * src.stride..];
            for i2 in -4i32..4 {
                let sxx = sx4 + alpha * i2 + beta * i1;
                let offs = (round2(sxx, WARPEDDIFF_PREC_BITS) + WARPEDPIXEL_PREC_SHIFTS).clamp(0, 192) as usize;
                let filter = &WARPED_FILTERS[offs];
                let mut s = 0i32;
                for i3 in 0..8 {
                    let xx = (ix4 + i2 - 3 + i3 as i32).clamp(0, src.last_x) as usize;
                    s += filter[i3] as i32 * row[xx].to_i32();
                }
                inter[(i1 + 7) as usize][(i2 + 4) as usize] = round2(s, round0);
            }
        }
        let lim_y = 4.min(h as i32 - i8 as i32 * 8 - 4);
        let lim_x = 4.min(w as i32 - j8 as i32 * 8 - 4);
        for i1 in -4..lim_y {
            for i2 in -4..lim_x {
                let syy = sy4 + gamma * i2 + delta * i1;
                let offs = (round2(syy, WARPEDDIFF_PREC_BITS) + WARPEDPIXEL_PREC_SHIFTS).clamp(0, 192) as usize;
                let filter = &WARPED_FILTERS[offs];
                let mut s = 0i32;
                for i3 in 0..8 {
                    s += filter[i3] as i32 * inter[(i1 + i3 as i32 + 4) as usize][(i2 + 4) as usize];
                }
                let (r, c) = ((i8 as i32 * 8 + i1 + 4) as usize, (j8 as i32 * 8 + i2 + 4) as usize);
                out[r * w + c] = round2(s, round1);
            }
        }
    }

    /// The warp estimation process (7.11.3.8): LocalWarpParams and LocalValid.
    fn warp_estimation(&mut self) {
        let b = &self.b;
        let mut a = [[0i64; 2]; 2];
        let mut bx = [0i64; 2];
        let mut by = [0i64; 2];
        let mid_y = (b.mi_row * 4 + b.bh4 * 2) as i64 - 1;
        let mid_x = (b.mi_col * 4 + b.bw4 * 2) as i64 - 1;
        let suy = mid_y * 8;
        let sux = mid_x * 8;
        let duy = suy + b.mv[0][0] as i64;
        let dux = sux + b.mv[0][1] as i64;
        let ls = |a: i64, b: i64| ((a * b) >> 2) + (a + b);
        for i in 0..self.s.num_samples.min(8) {
            let c = self.s.cand_list[i];
            let sy = c[0] as i64 - suy;
            let sx = c[1] as i64 - sux;
            let dy = c[2] as i64 - duy;
            let dx = c[3] as i64 - dux;
            if (sx - dx).abs() < LS_MV_MAX as i64 && (sy - dy).abs() < LS_MV_MAX as i64 {
                a[0][0] += ls(sx, sx) + 8;
                a[0][1] += ls(sx, sy) + 4;
                a[1][1] += ls(sy, sy) + 8;
                bx[0] += ls(sx, dx) + 8;
                bx[1] += ls(sy, dx) + 4;
                by[0] += ls(sx, dy) + 4;
                by[1] += ls(sy, dy) + 8;
            }
        }
        let det = a[0][0] * a[1][1] - a[0][1] * a[0][1];
        self.b.local_valid = det != 0;
        if det == 0 {
            return;
        }
        let (div_shift, div_factor) = resolve_divisor(det);
        let mut div_shift = div_shift as i32 - WARPEDMODEL_PREC_BITS as i32;
        let mut div_factor = div_factor as i128;
        if div_shift < 0 {
            div_factor <<= -div_shift;
            div_shift = 0;
        }
        let r2s = |v: i128| -> i128 {
            let x = v * div_factor;
            if div_shift == 0 {
                x
            } else if x >= 0 {
                (x + (1i128 << (div_shift - 1))) >> div_shift
            } else {
                -((-x + (1i128 << (div_shift - 1))) >> div_shift)
            }
        };
        let nondiag = |v: i128| r2s(v).clamp(-(NONDIAG_CLAMP as i128) + 1, NONDIAG_CLAMP as i128 - 1) as i32;
        let diag = |v: i128| r2s(v).clamp((1i128 << WARPEDMODEL_PREC_BITS) - NONDIAG_CLAMP as i128 + 1, (1i128 << WARPEDMODEL_PREC_BITS) + NONDIAG_CLAMP as i128 - 1) as i32;
        let (a00, a01, a11) = (a[0][0] as i128, a[0][1] as i128, a[1][1] as i128);
        let mut p = [0i32; 6];
        p[2] = diag(a11 * bx[0] as i128 - a01 * bx[1] as i128);
        p[3] = nondiag(-a01 * bx[0] as i128 + a00 * bx[1] as i128);
        p[4] = nondiag(a11 * by[0] as i128 - a01 * by[1] as i128);
        p[5] = diag(-a01 * by[0] as i128 + a00 * by[1] as i128);
        let mvx = self.b.mv[0][1] as i64;
        let mvy = self.b.mv[0][0] as i64;
        let vx = mvx * (1 << (WARPEDMODEL_PREC_BITS - 3)) - (mid_x * (p[2] as i64 - (1 << WARPEDMODEL_PREC_BITS)) + mid_y * p[3] as i64);
        let vy = mvy * (1 << (WARPEDMODEL_PREC_BITS - 3)) - (mid_x * p[4] as i64 + mid_y * (p[5] as i64 - (1 << WARPEDMODEL_PREC_BITS)));
        p[0] = vx.clamp(-TRANS_CLAMP, TRANS_CLAMP - 1) as i32;
        p[1] = vy.clamp(-TRANS_CLAMP, TRANS_CLAMP - 1) as i32;
        self.b.local_warp = p;
    }

    /// The plane of the reference `rf` (or of the frame being decoded, for intra block copy) with its last column and
    /// row.
    fn source(&self, plane: usize, rf: i8) -> Option<Src<'_, P>> {
        let f = self.f;
        let (sx, sy) = f.sub(plane);
        if rf <= INTRA_FRAME {
            let w = f.mi_cols * 4;
            let h = f.mi_rows * 4;
            return Some(Src { d: f.g.plane(plane), stride: f.g.stride[plane], last_x: (((w + sx) >> sx) - 1) as i32, last_y: (((h + sy) >> sy) - 1) as i32 });
        }
        let r = f.refs[rf as usize].as_ref()?;
        Some(Src { d: &r.pic.data[plane], stride: r.pic.stride[plane], last_x: (((r.width + sx) >> sx) - 1) as i32, last_y: (((r.height + sy) >> sy) - 1) as i32 })
    }

    /// predict_inter( plane, x, y, w, h, candRow, candCol ).
    pub fn predict_inter(&mut self, plane: usize, x: usize, y: usize, w: usize, h: usize, cand_row: usize, cand_col: usize) {
        let f = self.f;
        if w == 0 || h == 0 || w > 128 || h > 128 {
            return;
        }
        let cand = *self.mi(cand_row.min(f.mi_rows - 1), cand_col.min(f.mi_cols - 1));
        let is_compound = cand.ref_frame[1] > INTRA_FRAME;
        let round0 = 3;
        let round1 = if is_compound { 7 } else { 11 };
        let post = 14 - (round0 + round1);
        if plane == 0 && self.b.motion_mode == LOCALWARP {
            self.warp_estimation();
            if self.b.local_valid {
                self.b.local_valid = setup_shear(&self.b.local_warp).0;
            }
        }
        let mut preds = std::mem::take(&mut self.scratch.preds);
        let mut inter = std::mem::take(&mut self.scratch.inter);
        let (sx, sy) = f.sub(plane);
        let gm = matches!(self.b.y_mode, GLOBALMV | GLOBAL_GLOBALMV);
        for list in 0..1 + is_compound as usize {
            let rf = cand.ref_frame[list];
            let global_valid = gm && rf > INTRA_FRAME && f.h.gm_type[rf as usize] > TRANSLATION && setup_shear(&f.h.gm_params[rf as usize]).0;
            let scaled = rf > INTRA_FRAME && f.refs[rf as usize].as_ref().is_some_and(|r| r.scaled());
            let use_warp = if w < 8 || h < 8 || f.h.force_integer_mv {
                0
            } else if self.b.motion_mode == LOCALWARP && self.b.local_valid {
                1
            } else if gm && rf > INTRA_FRAME && f.h.gm_type[rf as usize] > TRANSLATION && !scaled && global_valid {
                2
            } else {
                0
            };
            let mv = [cand.mv[list][0] as i32, cand.mv[list][1] as i32];
            let Some(src) = self.source(plane, rf) else {
                preds[list][..w * h].fill(0);
                continue;
            };
            let out = &mut preds[list][..w * h];
            if use_warp != 0 {
                let params = if use_warp == 1 { self.b.local_warp } else { f.h.gm_params[rf as usize] };
                for i8 in 0..=((h - 1) >> 3) {
                    for j8 in 0..=((w - 1) >> 3) {
                        Self::block_warp(&src, &params, (sx, sy), x, y, i8, j8, w, h, round0, round1, out);
                    }
                }
            } else {
                let (rw, rh) = if rf <= INTRA_FRAME {
                    (f.h.upscaled_width as i64, f.h.frame_height as i64)
                } else {
                    let r = f.refs[rf as usize].as_ref().map_or((1, 1), |r| (r.width as i64, r.height as i64));
                    r
                };
                let (start_x, start_y, step_x, step_y) = if rf <= INTRA_FRAME {
                    // intra block copy: the frame itself, unscaled
                    self.scale_mv(plane, f.h.frame_width as i64, f.h.frame_height as i64, x, y, mv)
                } else {
                    self.scale_mv(plane, rw, rh, x, y, mv)
                };
                Self::block_inter(&src, cand.interp, start_x, start_y, step_x, step_y, w, h, round0, round1, &mut inter, out);
            }
        }
        let b = &self.b;
        let is_ii = b.is_inter && b.ref_frame[1] == INTRA_FRAME;
        // the mask
        if b.compound_type == COMPOUND_WEDGE && plane == 0 {
            let masks = wedge_masks();
            let m = &masks[b.size];
            if !m.is_empty() {
                let (bw, bh) = (block_width(b.size), block_height(b.size));
                let src = &m[b.wedge_sign & 1][(b.wedge_index & 15) * bw * bh..];
                for i in 0..h.min(bh) {
                    for j in 0..w.min(bw) {
                        self.scratch.mask[i * w + j] = src[i * bw + j];
                    }
                }
            }
        } else if b.compound_type == COMPOUND_INTRA {
            let size_scale = 128 / w.max(h);
            for i in 0..h {
                for j in 0..w {
                    self.scratch.mask[i * w + j] = match b.interintra_mode {
                        1 => II_WEIGHTS_1D[(i * size_scale).min(127)],
                        2 => II_WEIGHTS_1D[(j * size_scale).min(127)],
                        3 => II_WEIGHTS_1D[(i.min(j) * size_scale).min(127)],
                        _ => 32,
                    };
                }
            }
        } else if b.compound_type == COMPOUND_DIFFWTD && plane == 0 && is_compound {
            for i in 0..h * w {
                let diff = (preds[0][i] - preds[1][i]).abs();
                let diff = round2(diff, (f.bd - 8) + post);
                let m = (38 + diff / 16).clamp(0, 64) as u8;
                self.scratch.mask[i] = if b.mask_type == 1 { 64 - m } else { m };
            }
        }
        let max = (1i32 << f.bd) - 1;
        let buf = f.g.plane(plane);
        let stride = f.g.stride[plane];
        let at = |i: usize, j: usize| (y + i) * stride + x + j;
        if !is_compound && !is_ii {
            for i in 0..h {
                for j in 0..w {
                    buf[at(i, j)] = P::from_i32(preds[0][i * w + j].clamp(0, max));
                }
            }
        } else if b.compound_type == COMPOUND_AVERAGE && is_compound {
            for i in 0..h {
                for j in 0..w {
                    let v = round2(preds[0][i * w + j] + preds[1][i * w + j], 1 + post);
                    buf[at(i, j)] = P::from_i32(v.clamp(0, max));
                }
            }
        } else if b.compound_type == COMPOUND_DISTANCE && is_compound {
            let (fwd, bck) = self.distance_weights(&cand);
            for i in 0..h {
                for j in 0..w {
                    let v = round2(fwd * preds[0][i * w + j] + bck * preds[1][i * w + j], 4 + post);
                    buf[at(i, j)] = P::from_i32(v.clamp(0, max));
                }
            }
        } else {
            // the mask blend process (7.11.3.14); the mask of a wedge or difference-weighted compound is luma's (w << subX
            // wide)
            let mask = &self.scratch.mask;
            let plain = (sx == 0 && sy == 0) || (b.interintra && !b.wedge_interintra);
            let mw = if plain { w } else { w << sx };
            for yy in 0..h {
                for xx in 0..w {
                    let m = if plain {
                        mask[yy * w + xx] as i32
                    } else if sx == 1 && sy == 0 {
                        round2(mask[yy * mw + 2 * xx] as i32 + mask[yy * mw + 2 * xx + 1] as i32, 1)
                    } else if sx == 0 && sy == 1 {
                        round2(mask[2 * yy * mw + xx] as i32 + mask[(2 * yy + 1) * mw + xx] as i32, 1)
                    } else {
                        round2(mask[2 * yy * mw + 2 * xx] as i32 + mask[2 * yy * mw + 2 * xx + 1] as i32 + mask[(2 * yy + 1) * mw + 2 * xx] as i32 + mask[(2 * yy + 1) * mw + 2 * xx + 1] as i32, 2)
                    };
                    if b.interintra {
                        let p0 = round2(preds[0][yy * w + xx], post).clamp(0, max);
                        let p1 = buf[at(yy, xx)].to_i32();
                        buf[at(yy, xx)] = P::from_i32(round2(m * p1 + (64 - m) * p0, 6));
                    } else {
                        let p0 = preds[0][yy * w + xx];
                        let p1 = preds[1][yy * w + xx];
                        buf[at(yy, xx)] = P::from_i32(round2(m * p0 + (64 - m) * p1, 6 + post).clamp(0, max));
                    }
                }
            }
        }
        self.scratch.preds = preds;
        self.scratch.inter = inter;
        if self.b.motion_mode == OBMC {
            self.overlapped(plane, w, h);
        }
    }

    fn distance_weights(&self, cand: &Mi) -> (i32, i32) {
        let f = self.f;
        let mut dist = [0i32; 2];
        for list in 0..2 {
            let hint = f.order_hints[cand.ref_frame[list].clamp(0, 7) as usize];
            dist[list] = crate::av1::get_relative_dist(f.seq, hint, f.h.order_hint).abs().clamp(0, 31);
        }
        let (d0, d1) = (dist[1], dist[0]);
        let order = (d0 <= d1) as usize;
        if d0 == 0 || d1 == 0 {
            return (QUANT_DIST_LOOKUP[3][order], QUANT_DIST_LOOKUP[3][1 - order]);
        }
        let mut i = 0;
        while i < 3 {
            let c0 = QUANT_DIST_WEIGHT[i][order];
            let c1 = QUANT_DIST_WEIGHT[i][1 - order];
            if order == 1 {
                if d0 * c0 > d1 * c1 {
                    break;
                }
            } else if d0 * c0 < d1 * c1 {
                break;
            }
            i += 1;
        }
        (QUANT_DIST_LOOKUP[i][order], QUANT_DIST_LOOKUP[i][1 - order])
    }

    /// The overlapped motion compensation process (7.11.3.9).
    fn overlapped(&mut self, plane: usize, w: usize, h: usize) {
        let f = self.f;
        let b = self.b.clone();
        let (sx, sy) = f.sub(plane);
        let max = (1i32 << f.bd) - 1;
        let mut obmc = std::mem::take(&mut self.scratch.obmc);
        let mut inter = std::mem::take(&mut self.scratch.inter);
        let mut predict_overlap = |t: &Self, cand_row: usize, cand_col: usize, x4: usize, y4: usize, pred_w: usize, pred_h: usize, pass: usize, mask: &[u8]| {
            let m = *t.mi(cand_row, cand_col);
            let rf = m.ref_frame[0];
            let Some(src) = t.source(plane, rf) else { return };
            let Some(r) = f.refs[rf as usize].as_ref() else { return };
            let mv = [m.mv[0][0] as i32, m.mv[0][1] as i32];
            let pred_x = (x4 * 4) >> sx;
            let pred_y = (y4 * 4) >> sy;
            let (start_x, start_y, step_x, step_y) = t.scale_mv(plane, r.width as i64, r.height as i64, pred_x, pred_y, mv);
            Self::block_inter(&src, m.interp, start_x, start_y, step_x, step_y, pred_w, pred_h, 3, 11, &mut inter, &mut obmc);
            let buf = f.g.plane(plane);
            let stride = f.g.stride[plane];
            for i in 0..pred_h {
                for j in 0..pred_w {
                    let o = obmc[i * pred_w + j].clamp(0, max);
                    let mm = if pass == 0 { mask[i] } else { mask[j] } as i32;
                    let k = (pred_y + i) * stride + pred_x + j;
                    buf[k] = P::from_i32(round2(mm * buf[k].to_i32() + (64 - mm) * o, 6));
                }
            }
        };
        let get_mask = |len: usize| -> &'static [u8] {
            match len {
                2 => &OBMC_MASK_2,
                4 => &OBMC_MASK_4,
                8 => &OBMC_MASK_8,
                16 => &OBMC_MASK_16,
                _ => &OBMC_MASK_32,
            }
        };
        if b.avail_u && SUBSAMPLED_SIZE[b.size][sx][sy] as usize >= BLOCK_8X8 && SUBSAMPLED_SIZE[b.size][sx][sy] as usize != BLOCK_INVALID {
            let w4 = b.bw4;
            let mut x4 = b.mi_col;
            let y4 = b.mi_row;
            let mut n = 0;
            let limit = 4.min(MI_WIDTH_LOG2[b.size] as usize);
            while n < limit && x4 < f.mi_cols.min(b.mi_col + w4) {
                let cand_row = b.mi_row - 1;
                let cand_col = (x4 | 1).min(f.mi_cols - 1);
                let cand_sz = self.mi(cand_row, cand_col).size as usize;
                let step4 = (NUM_4X4_BLOCKS_WIDE[cand_sz] as usize).clamp(2, 16);
                if self.mi(cand_row, cand_col).ref_frame[0] > INTRA_FRAME {
                    n += 1;
                    let pred_w = w.min((step4 * 4) >> sx);
                    let pred_h = (h >> 1).min(32 >> sy);
                    predict_overlap(self, cand_row, cand_col, x4, y4, pred_w, pred_h, 0, get_mask(pred_h));
                }
                x4 += step4;
            }
        }
        if b.avail_l {
            let h4 = b.bh4;
            let x4 = b.mi_col;
            let mut y4 = b.mi_row;
            let mut n = 0;
            let limit = 4.min(MI_HEIGHT_LOG2[b.size] as usize);
            while n < limit && y4 < f.mi_rows.min(b.mi_row + h4) {
                let cand_col = b.mi_col - 1;
                let cand_row = (y4 | 1).min(f.mi_rows - 1);
                let cand_sz = self.mi(cand_row, cand_col).size as usize;
                let step4 = (NUM_4X4_BLOCKS_HIGH[cand_sz] as usize).clamp(2, 16);
                if self.mi(cand_row, cand_col).ref_frame[0] > INTRA_FRAME {
                    n += 1;
                    let pred_w = (w >> 1).min(32 >> sx);
                    let pred_h = h.min((step4 * 4) >> sy);
                    predict_overlap(self, cand_row, cand_col, x4, y4, pred_w, pred_h, 1, get_mask(pred_w));
                }
                y4 += step4;
            }
        }
        self.scratch.obmc = obmc;
        self.scratch.inter = inter;
    }
}
