//! Film grain synthesis (7.18.3): the grain templates from the random generator and the auto-regressive filter, the
//! scaling tables, then the noise added to a copy of the frame (the reference keeps the frame without grain).
//!
//! The noise image is made and added one stripe (32 luma rows) at a time, on up to the decoder's threads: a stripe's
//! noise depends only on its own random seed, and the two rows where it overlaps the stripe above are made again from
//! that stripe's seed. `apply_reference` (tests only) is the process as the specification writes it, the whole noise
//! image first; the test below checks that both give the same frames.

use super::tables::GAUSSIAN_SEQUENCE;
use super::*;
use std::sync::Mutex;

struct Rng(u16);

impl Rng {
    fn bits(&mut self, bits: u32) -> i32 {
        let r = self.0;
        let bit = (r ^ (r >> 1) ^ (r >> 3) ^ (r >> 12)) & 1;
        let r = (r >> 1) | (bit << 15);
        self.0 = r;
        ((r >> (16 - bits)) & ((1 << bits) - 1)) as i32
    }
}

fn scaling_lut(points: &[(u8, u8)]) -> [i32; 256] {
    let mut lut = [0i32; 256];
    if points.is_empty() {
        return lut;
    }
    for x in 0..points[0].0 as usize {
        lut[x] = points[0].1 as i32;
    }
    for i in 0..points.len() - 1 {
        let delta_y = points[i + 1].1 as i32 - points[i].1 as i32;
        let delta_x = points[i + 1].0 as i32 - points[i].0 as i32;
        if delta_x <= 0 {
            continue;
        }
        let delta = delta_y * ((65536 + (delta_x >> 1)) / delta_x);
        for x in 0..delta_x {
            let v = points[i].1 as i32 + ((x * delta + 32768) >> 16);
            let k = points[i].0 as usize + x as usize;
            if k < 256 {
                lut[k] = v;
            }
        }
    }
    let last = points[points.len() - 1];
    for x in last.0 as usize..256 {
        lut[x] = last.1 as i32;
    }
    lut
}

fn scale_lut(lut: &[i32; 256], index: i32, bd: u32) -> i32 {
    let shift = bd - 8;
    let x = (index >> shift).clamp(0, 255);
    let rem = index - (x << shift);
    if bd == 8 || x == 255 {
        lut[x as usize]
    } else {
        let start = lut[x as usize];
        let end = lut[x as usize + 1];
        start + round2((end - start) * rem, shift)
    }
}

type Template = Vec<[i32; 82]>;

/// What the noise is made from: the three grain templates (7.18.3.3), the scaling tables (7.18.3.4) and the ranges.
struct Grain<'a> {
    g: &'a FilmGrain,
    bd: u32,
    sx: usize,
    sy: usize,
    mono: bool,
    tmpl: [Template; 3],
    lut: [[i32; 256]; 3],
    gmin: i32,
    gmax: i32,
}

impl Grain<'_> {
    fn new<'a>(seq: &SequenceHeader, g: &'a FilmGrain) -> Grain<'a> {
        let bd = seq.bit_depth;
        let mono = seq.mono_chrome;
        let (sx, sy) = (seq.subsampling_x as usize, seq.subsampling_y as usize);
        let center = 128i32 << (bd - 8);
        let gmin = -center;
        let gmax = (256i32 << (bd - 8)) - 1 - center;
        let num_y = g.points_y.len();
        let num_cb = g.points_cb.len();
        let num_cr = g.points_cr.len();
        let cfl = g.chroma_scaling_from_luma;

        let mut rng = Rng(g.seed);
        let shift = 12 - bd as i32 + g.grain_scale_shift as i32;
        let mut luma = vec![[0i32; 82]; 73];
        for y in 0..73 {
            for x in 0..82 {
                let v = if num_y > 0 { GAUSSIAN_SEQUENCE[rng.bits(11) as usize] as i32 } else { 0 };
                luma[y][x] = round2(v, shift.max(0) as u32);
            }
        }
        let lag = g.ar_coeff_lag as i32;
        let ar_shift = g.ar_coeff_shift_minus_6 as u32 + 6;
        let coef = |a: &[u8], pos: usize| a.get(pos).map_or(0, |&c| c as i32 - 128);
        for y in 3..73 {
            for x in 3..82 - 3 {
                let mut s = 0;
                let mut pos = 0;
                'rows: for dr in -lag..=0 {
                    for dc in -lag..=lag {
                        if dr == 0 && dc == 0 {
                            break 'rows;
                        }
                        s += luma[(y as i32 + dr) as usize][(x as i32 + dc) as usize] * coef(&g.ar_y, pos);
                        pos += 1;
                    }
                }
                luma[y][x] = (luma[y][x] + round2(s, ar_shift)).clamp(gmin, gmax);
            }
        }
        let cw = if sx == 1 { 44 } else { 82 };
        let ch = if sy == 1 { 38 } else { 73 };
        let mut cb = vec![[0i32; 82]; 73];
        let mut cr = vec![[0i32; 82]; 73];
        if !mono {
            let mut rng = Rng(g.seed ^ 0xb524);
            for y in 0..ch {
                for x in 0..cw {
                    let v = if num_cb > 0 || cfl { GAUSSIAN_SEQUENCE[rng.bits(11) as usize] as i32 } else { 0 };
                    cb[y][x] = round2(v, shift.max(0) as u32);
                }
            }
            let mut rng = Rng(g.seed ^ 0x49d8);
            for y in 0..ch {
                for x in 0..cw {
                    let v = if num_cr > 0 || cfl { GAUSSIAN_SEQUENCE[rng.bits(11) as usize] as i32 } else { 0 };
                    cr[y][x] = round2(v, shift.max(0) as u32);
                }
            }
            for y in 3..ch {
                for x in 3..cw - 3 {
                    let mut s0 = 0;
                    let mut s1 = 0;
                    let mut pos = 0;
                    'rows2: for dr in -lag..=0 {
                        for dc in -lag..=lag {
                            let c0 = coef(&g.ar_cb, pos);
                            let c1 = coef(&g.ar_cr, pos);
                            if dr == 0 && dc == 0 {
                                if num_y > 0 {
                                    let mut l = 0;
                                    let lx = ((x - 3) << sx) + 3;
                                    let ly = ((y - 3) << sy) + 3;
                                    for i in 0..=sy {
                                        for j in 0..=sx {
                                            l += luma[ly + i][lx + j];
                                        }
                                    }
                                    let l = round2(l, (sx + sy) as u32);
                                    s0 += l * c0;
                                    s1 += l * c1;
                                }
                                break 'rows2;
                            }
                            s0 += cb[(y as i32 + dr) as usize][(x as i32 + dc) as usize] * c0;
                            s1 += cr[(y as i32 + dr) as usize][(x as i32 + dc) as usize] * c1;
                            pos += 1;
                        }
                    }
                    cb[y][x] = (cb[y][x] + round2(s0, ar_shift)).clamp(gmin, gmax);
                    cr[y][x] = (cr[y][x] + round2(s1, ar_shift)).clamp(gmin, gmax);
                }
            }
        }
        let lut_y = scaling_lut(&g.points_y);
        let lut_cb = if cfl { lut_y } else { scaling_lut(&g.points_cb) };
        let lut_cr = if cfl { lut_y } else { scaling_lut(&g.points_cr) };
        Grain { g, bd, sx, sy, mono, tmpl: [luma, cb, cr], lut: [lut_y, lut_cb, lut_cr], gmin, gmax }
    }

    /// Plane `plane`'s rows i0..i1 (of the 34 >> psy a stripe has) of noise stripe `ln` (7.18.3.5's noise stripe
    /// process; rows are made independently of each other), into `dst` (row i at (i - i0) * sw).
    fn stripe_rows(&self, ln: usize, plane: usize, w: usize, i0: usize, i1: usize, sw: usize, dst: &mut [i32]) {
        let g = self.g;
        let (psx, psy) = if plane > 0 { (self.sx, self.sy) } else { (0, 0) };
        let tmpl = &self.tmpl[plane];
        let mut rng = Rng(g.seed);
        rng.0 ^= (((ln * 37 + 178) & 255) << 8) as u16;
        rng.0 ^= ((ln * 173 + 105) & 255) as u16;
        let i1 = i1.min(34 >> psy);
        let mut x = 0;
        while x < w.div_ceil(2) {
            let rand = rng.bits(8) as usize;
            let off_x = rand >> 4;
            let off_y = rand & 15;
            let pox = if psx == 1 { 6 + off_x } else { 9 + off_x * 2 };
            let poy = if psy == 1 { 6 + off_y } else { 9 + off_y * 2 };
            for i in i0..i1 {
                let t = &tmpl[(poy + i).min(72)];
                let row = &mut dst[(i - i0) * sw..(i - i0 + 1) * sw];
                if psx == 0 {
                    let base = x * 2;
                    for j in 0..34 {
                        let mut gv = t[(pox + j).min(81)];
                        if j < 2 && g.overlap && x > 0 {
                            let old = row[base + j];
                            gv = if j == 0 { old * 27 + gv * 17 } else { old * 17 + gv * 27 };
                            gv = round2(gv, 5).clamp(self.gmin, self.gmax);
                        }
                        row[base + j] = gv;
                    }
                } else {
                    let base = x;
                    for j in 0..17 {
                        let mut gv = t[(pox + j).min(81)];
                        if j == 0 && g.overlap && x > 0 {
                            let old = row[base];
                            gv = old * 23 + gv * 22;
                            gv = round2(gv, 5).clamp(self.gmin, self.gmax);
                        }
                        row[base + j] = gv;
                    }
                }
            }
            x += 16;
        }
    }
}

/// A plane being written by several threads, each its own stripes.
#[derive(Clone, Copy)]
struct Shared<P>(*mut P, usize);
// SAFETY: the threads write the rows of disjoint stripes and read only the source frame
unsafe impl<P> Send for Shared<P> {}
unsafe impl<P> Sync for Shared<P> {}

/// Scratch for the noise rows, one per worker (kept by the decoder from frame to frame).
pub type Scratch = Vec<Mutex<Vec<i32>>>;

/// The frame `p` with the film grain `g` added, into `out` (a picture of the same size), on up to `threads` threads.
pub fn apply<P: Pixel>(seq: &SequenceHeader, g: &FilmGrain, p: &Pic<P>, out: &mut Pic<P>, threads: usize, scratch: &mut Scratch) {
    let gr = Grain::new(seq, g);
    let bd = gr.bd;
    let (sx, sy, mono) = (gr.sx, gr.sy, gr.mono);
    let (w, h) = (p.width, p.height);
    let cfl = g.chroma_scaling_from_luma;
    // the planes the noise is added to; the others are copied
    let noisy = [!g.points_y.is_empty(), !mono && (!g.points_cb.is_empty() || cfl), !mono && (!g.points_cr.is_empty() || cfl)];
    for k in 0..3 {
        if noisy[k] && out.data[k].len() == p.data[k].len() {
            continue;
        }
        if out.data[k].len() == p.data[k].len() {
            out.data[k].copy_from_slice(&p.data[k]);
        } else {
            out.data[k] = p.data[k].clone();
        }
    }
    (out.stride, out.pad, out.alloc, out.width, out.height) = (p.stride, p.pad, p.alloc, p.width, p.height);
    if w == 0 || h == 0 {
        return;
    }
    // scale_lut over every sample value, looked up once per value
    let full = |lut: &[i32; 256]| -> Vec<i32> { (0..1i32 << bd).map(|v| scale_lut(lut, v, bd)).collect() };
    let luts: [Vec<i32>; 3] = std::array::from_fn(|k| if noisy[k] { full(&gr.lut[k]) } else { Vec::new() });
    let (min_v, max_luma, max_chroma) = if g.clip_to_restricted_range {
        let max_l = 235 << (bd - 8);
        (16 << (bd - 8), max_l, if seq.matrix_coefficients == 0 { max_l } else { 240 << (bd - 8) })
    } else {
        (0, (256 << (bd - 8)) - 1, (256 << (bd - 8)) - 1)
    };
    let scaling_shift = g.scaling_minus_8 as u32 + 8;
    let max = (1i32 << bd) - 1;
    let r2 = |v: i32| (v + (1 << (scaling_shift - 1))) >> scaling_shift;
    let planes: [Shared<P>; 3] = std::array::from_fn(|k| Shared(out.data[k].as_mut_ptr(), out.data[k].len()));
    let sw = w + 64;
    // per worker: 34 rows of each plane's noise (the stripe's 32 and the two of the stripe above it)
    let need = 3 * 34 * sw;
    let workers = threads.min(h.div_ceil(32)).max(1);
    if scratch.len() < workers {
        scratch.resize_with(workers, || Mutex::new(Vec::new()));
    }
    let scratch = &*scratch;
    let overlap = g.overlap;
    let (gmin, gmax) = (gr.gmin, gr.gmax);
    par_for_w(threads, h.div_ceil(32), &|wk, ln| {
        let mut buf = scratch[wk].lock().unwrap_or_else(|e| e.into_inner());
        if buf.len() < need {
            buf.resize(need, 0);
        }
        let (bl, rest) = buf.split_at_mut(34 * sw);
        let (bc, br) = rest.split_at_mut(34 * sw);
        let bufs: [&mut [i32]; 3] = [bl, bc, br];
        for (plane, nb) in bufs.into_iter().enumerate() {
            if !noisy[plane] {
                continue;
            }
            let psy = if plane > 0 { sy } else { 0 };
            let psx = if plane > 0 { sx } else { 0 };
            let rows = 32 >> psy;
            let over = if psy == 0 { 2 } else { 1 };
            // the stripe's own rows, then the overlap rows of the stripe above (rows `rows..rows + over` of it)
            let (own, above) = nb.split_at_mut(32 * sw);
            gr.stripe_rows(ln, plane, w, 0, rows, sw, own);
            let blend = overlap && ln > 0;
            if blend {
                gr.stripe_rows(ln - 1, plane, w, rows, rows + over, sw, above);
            }
            let ph = (h + psy) >> psy;
            let pw = (w + psx) >> psx;
            let lut = &luts[plane];
            // SAFETY: the plane's whole allocation; this thread writes only the rows of its stripe
            let dst = unsafe { std::slice::from_raw_parts_mut(planes[plane].0, planes[plane].1) };
            let ds = p.stride[plane];
            let mut noise_row = vec![0i32; pw];
            for i in 0..rows {
                let y = ln * rows + i;
                if y >= ph {
                    break;
                }
                let n_own = &own[i * sw..i * sw + pw];
                let row: &[i32] = if blend && i < over {
                    let old = &above[i * sw..i * sw + pw];
                    for x in 0..pw {
                        let gv = if psy == 0 {
                            if i == 0 {
                                old[x] * 27 + n_own[x] * 17
                            } else {
                                old[x] * 17 + n_own[x] * 27
                            }
                        } else {
                            old[x] * 23 + n_own[x] * 22
                        };
                        noise_row[x] = round2(gv, 5).clamp(gmin, gmax);
                    }
                    &noise_row
                } else {
                    n_own
                };
                let o = &mut dst[y * ds..y * ds + pw];
                if plane == 0 {
                    let s = &p.data[0][y * ds..y * ds + pw];
                    for x in 0..pw {
                        let orig = s[x].to_i32();
                        let n = r2(lut[orig as usize] * row[x]);
                        o[x] = P::from_i32((orig + n).clamp(min_v, max_luma));
                    }
                } else {
                    let ys = p.stride[0];
                    let ly = y << sy;
                    let lrow = &p.data[0][ly * ys..ly * ys + w];
                    let s = &p.data[plane][y * ds..y * ds + pw];
                    let (luma_mult, mult, offset) = if plane == 1 { (g.cb_luma_mult, g.cb_mult, g.cb_offset) } else { (g.cr_luma_mult, g.cr_mult, g.cr_offset) };
                    let (luma_mult, mult, offset) = (luma_mult as i32 - 128, mult as i32 - 128, (offset as i32 - 256) << (bd - 8));
                    for x in 0..pw {
                        let lx = x << sx;
                        let avg = if sx == 1 { round2(lrow[lx].to_i32() + lrow[(lx + 1).min(w - 1)].to_i32(), 1) } else { lrow[lx].to_i32() };
                        let orig = s[x].to_i32();
                        let merged = if cfl { avg } else { (((avg * luma_mult + orig * mult) >> 6) + offset).clamp(0, max) };
                        let n = r2(lut[merged as usize] * row[x]);
                        o[x] = P::from_i32((orig + n).clamp(min_v, max_chroma));
                    }
                }
            }
        }
    });
}

/// The specification's form (7.18.3.5): every noise stripe, then the noise image sample by sample (the test reference).
#[cfg(test)]
pub fn apply_reference<P: Pixel>(seq: &SequenceHeader, g: &FilmGrain, p: &Pic<P>) -> Pic<P> {
    let gr = Grain::new(seq, g);
    let (bd, sx, sy, mono) = (gr.bd, gr.sx, gr.sy, gr.mono);
    let (gmin, gmax) = (gr.gmin, gr.gmax);
    let mut out = Pic { data: p.data.clone(), stride: p.stride, pad: p.pad, alloc: p.alloc, width: p.width, height: p.height };
    let (w, h) = (p.width, p.height);
    let num_y = g.points_y.len();
    let num_cb = g.points_cb.len();
    let num_cr = g.points_cr.len();
    let cfl = g.chroma_scaling_from_luma;
    let [lut_y, lut_cb, lut_cr] = gr.lut;
    let num_planes = if mono { 1 } else { 3 };
    let sw = w + 64;
    let mut noise: Vec<[Vec<i32>; 3]> = Vec::new();
    let mut luma_num = 0;
    let mut y = 0;
    while y < h.div_ceil(2) {
        let mut st = [vec![0i32; 34 * sw], vec![0i32; 17 * sw], vec![0i32; 17 * sw]];
        let mut rng = Rng(g.seed);
        rng.0 ^= (((luma_num * 37 + 178) & 255) << 8) as u16;
        rng.0 ^= ((luma_num * 173 + 105) & 255) as u16;
        let mut x = 0;
        while x < w.div_ceil(2) {
            let rand = rng.bits(8) as usize;
            let off_x = rand >> 4;
            let off_y = rand & 15;
            for plane in 0..num_planes {
                let (psx, psy) = if plane > 0 { (sx, sy) } else { (0, 0) };
                let pox = if psx == 1 { 6 + off_x } else { 9 + off_x * 2 };
                let poy = if psy == 1 { 6 + off_y } else { 9 + off_y * 2 };
                let tmpl = &gr.tmpl[plane];
                for i in 0..(34 >> psy) {
                    for j in 0..(34 >> psx) {
                        let mut gv = tmpl[(poy + i).min(72)][(pox + j).min(81)];
                        if psx == 0 {
                            let k = i * sw + x * 2 + j;
                            if j < 2 && g.overlap && x > 0 {
                                let old = st[plane][k];
                                gv = if j == 0 { old * 27 + gv * 17 } else { old * 17 + gv * 27 };
                                gv = round2(gv, 5).clamp(gmin, gmax);
                            }
                            st[plane][k] = gv;
                        } else {
                            let k = i * sw + x + j;
                            if j == 0 && g.overlap && x > 0 {
                                let old = st[plane][k];
                                gv = old * 23 + gv * 22;
                                gv = round2(gv, 5).clamp(gmin, gmax);
                            }
                            st[plane][k] = gv;
                        }
                    }
                }
            }
            x += 16;
        }
        noise.push(st);
        luma_num += 1;
        y += 16;
    }
    let noise_at = |plane: usize, yy: usize, xx: usize| -> i32 {
        let psy = if plane > 0 { sy } else { 0 };
        let ln = yy >> (5 - psy);
        let i = yy - (ln << (5 - psy));
        if ln >= noise.len() {
            return 0;
        }
        let mut gv = noise[ln][plane][i * sw + xx];
        if psy == 0 {
            if i < 2 && ln > 0 && g.overlap {
                let old = noise[ln - 1][plane][(i + 32) * sw + xx];
                gv = if i == 0 { old * 27 + gv * 17 } else { old * 17 + gv * 27 };
                gv = round2(gv, 5).clamp(gmin, gmax);
            }
        } else if i < 1 && ln > 0 && g.overlap {
            let old = noise[ln - 1][plane][(i + 16) * sw + xx];
            gv = old * 23 + gv * 22;
            gv = round2(gv, 5).clamp(gmin, gmax);
        }
        gv
    };
    let (min_v, max_luma, max_chroma) = if g.clip_to_restricted_range {
        let max_l = 235 << (bd - 8);
        (16 << (bd - 8), max_l, if seq.matrix_coefficients == 0 { max_l } else { 240 << (bd - 8) })
    } else {
        (0, (256 << (bd - 8)) - 1, (256 << (bd - 8)) - 1)
    };
    let scaling_shift = g.scaling_minus_8 as u32 + 8;
    let max = (1i32 << bd) - 1;
    let ys = p.stride[0];
    if !mono {
        let (us, vs) = (p.stride[1], p.stride[2]);
        for y in 0..(h + sy) >> sy {
            for x in 0..(w + sx) >> sx {
                let lx = x << sx;
                let ly = y << sy;
                let lnx = (lx + 1).min(w - 1);
                let avg = if sx == 1 { round2(p.data[0][ly * ys + lx].to_i32() + p.data[0][ly * ys + lnx].to_i32(), 1) } else { p.data[0][ly * ys + lx].to_i32() };
                if num_cb > 0 || cfl {
                    let orig = p.data[1][y * us + x].to_i32();
                    let merged = if cfl {
                        avg
                    } else {
                        let combined = avg * (g.cb_luma_mult as i32 - 128) + orig * (g.cb_mult as i32 - 128);
                        ((combined >> 6) + ((g.cb_offset as i32 - 256) << (bd - 8))).clamp(0, max)
                    };
                    let n = round2(scale_lut(&lut_cb, merged, bd) * noise_at(1, y, x), scaling_shift);
                    out.data[1][y * us + x] = P::from_i32((orig + n).clamp(min_v, max_chroma));
                }
                if num_cr > 0 || cfl {
                    let orig = p.data[2][y * vs + x].to_i32();
                    let merged = if cfl {
                        avg
                    } else {
                        let combined = avg * (g.cr_luma_mult as i32 - 128) + orig * (g.cr_mult as i32 - 128);
                        ((combined >> 6) + ((g.cr_offset as i32 - 256) << (bd - 8))).clamp(0, max)
                    };
                    let n = round2(scale_lut(&lut_cr, merged, bd) * noise_at(2, y, x), scaling_shift);
                    out.data[2][y * vs + x] = P::from_i32((orig + n).clamp(min_v, max_chroma));
                }
            }
        }
    }
    if num_y > 0 {
        for y in 0..h {
            for x in 0..w {
                let orig = p.data[0][y * ys + x].to_i32();
                let n = round2(scale_lut(&lut_y, orig, bd) * noise_at(0, y, x), scaling_shift);
                out.data[0][y * ys + x] = P::from_i32((orig + n).clamp(min_v, max_luma));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u32 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) as u32
        }
        fn below(&mut self, n: u32) -> u32 {
            self.next() % n
        }
    }

    fn points(r: &mut Lcg, n: usize) -> Vec<(u8, u8)> {
        let mut x = 0u32;
        let mut v = Vec::new();
        for _ in 0..n {
            x += 1 + r.below(40);
            if x > 255 {
                break;
            }
            v.push((x as u8, r.below(256) as u8));
        }
        v
    }

    fn case<P: Pixel>(r: &mut Lcg, bd: u32, mono: bool, threads: usize) -> (usize, usize) {
        let lag = r.below(4) as u8;
        let n = (2 * lag as usize + 1) * lag as usize;
        let ar = |r: &mut Lcg, k: usize| -> Vec<u8> { (0..k).map(|_| 96 + r.below(64) as u8).collect() };
        let cfl = r.below(4) == 0;
        let g = FilmGrain {
            apply: true,
            seed: r.next() as u16,
            update: true,
            points_y: { let k = r.below(8) as usize; points(r, k) },
            chroma_scaling_from_luma: cfl,
            points_cb: if cfl { Vec::new() } else { { let k = r.below(6) as usize; points(r, k) } },
            points_cr: if cfl { Vec::new() } else { { let k = r.below(6) as usize; points(r, k) } },
            scaling_minus_8: r.below(4) as u8,
            ar_coeff_lag: lag,
            ar_y: ar(r, n),
            ar_cb: ar(r, n + 1),
            ar_cr: ar(r, n + 1),
            ar_coeff_shift_minus_6: r.below(4) as u8,
            grain_scale_shift: r.below(4) as u8,
            cb_mult: r.below(256) as u8,
            cb_luma_mult: r.below(256) as u8,
            cb_offset: r.below(512) as u16,
            cr_mult: r.below(256) as u8,
            cr_luma_mult: r.below(256) as u8,
            cr_offset: r.below(512) as u16,
            overlap: r.below(2) == 1,
            clip_to_restricted_range: r.below(2) == 1,
        };
        let seq = SequenceHeader { bit_depth: bd, mono_chrome: mono, subsampling_x: true, subsampling_y: true, matrix_coefficients: r.below(3) as u8, ..Default::default() };
        let (w, h) = (1 + r.below(300) as usize, 1 + r.below(200) as usize);
        let mut p = new_pic::<P>(w, h, bd, mono);
        for k in 0..if mono { 1 } else { 3 } {
            for v in p.data[k].iter_mut() {
                *v = P::from_i32(r.below(1 << bd) as i32);
            }
        }
        let want = apply_reference(&seq, &g, &p);
        let mut got = new_pic::<P>(w, h, bd, mono);
        let mut scratch = Scratch::new();
        apply(&seq, &g, &p, &mut got, threads, &mut scratch);
        let mut same = 0;
        let mut diff = 0;
        for k in 0..3 {
            let (pw, ph) = if k == 0 { (w, h) } else { (w.div_ceil(2), h.div_ceil(2)) };
            for y in 0..ph {
                for x in 0..pw {
                    let i = y * p.stride[k] + x;
                    if got.data[k][i].to_i32() == want.data[k][i].to_i32() {
                        same += 1;
                    } else {
                        diff += 1;
                    }
                }
            }
        }
        (same, diff)
    }

    #[test]
    fn grain_by_stripes_on_threads_equals_the_specifications_form() {
        let mut r = Lcg(12);
        let (mut same, mut diff) = (0, 0);
        for i in 0..240 {
            let threads = 1 + i % 4;
            let mono = i % 7 == 3;
            let (s, d) = if i % 2 == 0 { case::<u8>(&mut r, 8, mono, threads) } else { case::<u16>(&mut r, 10, mono, threads) };
            same += s;
            diff += d;
        }
        assert_eq!(diff, 0, "{diff} samples differ ({same} equal)");
        assert!(same > 1_000_000, "{same}");
    }
}
