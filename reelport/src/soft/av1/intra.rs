//! Intra prediction (7.11.2), palette prediction (7.11.4) and chroma from luma (7.11.5), on one plane of the frame
//! being decoded.

use super::tables::*;
use super::Pixel;

pub const DC_PRED: u8 = 0;
pub const V_PRED: u8 = 1;
pub const H_PRED: u8 = 2;
pub const D45_PRED: u8 = 3;
pub const D67_PRED: u8 = 8;
pub const SMOOTH_PRED: u8 = 9;
pub const SMOOTH_V_PRED: u8 = 10;
pub const SMOOTH_H_PRED: u8 = 11;
pub const PAETH_PRED: u8 = 12;
pub const UV_CFL_PRED: u8 = 13;

pub fn is_directional(mode: u8) -> bool {
    (V_PRED..=D67_PRED).contains(&mode)
}

/// The edge arrays hold indices -16..272: AboveRow[ -2 ] after upsampling, up to 2 * 129 samples.
const OFF: usize = 16;
const EDGE: usize = 288;

/// What predict_intra needs besides the samples.
pub struct IntraParams {
    pub have_left: bool,
    pub have_above: bool,
    pub have_above_right: bool,
    pub have_below_left: bool,
    pub mode: u8,
    pub log2w: u32,
    pub log2h: u32,
    /// The plane's largest valid x and y (from MiCols and MiRows).
    pub max_x: i32,
    pub max_y: i32,
    pub bit_depth: u32,
    /// use_filter_intra on luma: the filter intra mode.
    pub filter_intra: Option<u8>,
    pub angle_delta: i32,
    pub edge_filter: bool,
    /// The intra filter type of 7.11.2.8 (needs the neighbours' modes: the caller works it out).
    pub filter_type: bool,
}

/// predict_intra( ) at sample (x, y) of a plane (`origin` is the index of sample (0, 0) in `buf`).
#[allow(clippy::too_many_arguments)]
pub fn predict<P: Pixel>(buf: &mut [P], origin: usize, stride: usize, x: i32, y: i32, p: &IntraParams) {
    let w = 1i32 << p.log2w;
    let h = 1i32 << p.log2h;
    let bd = p.bit_depth;
    let at = |xx: i32, yy: i32| origin.wrapping_add_signed((yy as isize) * stride as isize + xx as isize);
    let mut above = [0i32; EDGE];
    let mut left = [0i32; EDGE];
    let n = (w + h) as usize;
    if !p.have_above && p.have_left {
        let v = buf[at(x - 1, y)].to_i32();
        above[OFF..OFF + n].fill(v);
    } else if !p.have_above && !p.have_left {
        above[OFF..OFF + n].fill((1 << (bd - 1)) - 1);
    } else {
        let limit = p.max_x.min(x + if p.have_above_right { 2 * w } else { w } - 1);
        let row = at(0, y - 1);
        for i in 0..n {
            above[OFF + i] = buf[row.wrapping_add_signed(limit.min(x + i as i32) as isize)].to_i32();
        }
    }
    if !p.have_left && p.have_above {
        let v = buf[at(x, y - 1)].to_i32();
        left[OFF..OFF + n].fill(v);
    } else if !p.have_left && !p.have_above {
        left[OFF..OFF + n].fill((1 << (bd - 1)) + 1);
    } else {
        let limit = p.max_y.min(y + if p.have_below_left { 2 * h } else { h } - 1);
        for i in 0..n {
            left[OFF + i] = buf[at(x - 1, limit.min(y + i as i32))].to_i32();
        }
    }
    let corner = if p.have_above && p.have_left {
        buf[at(x - 1, y - 1)].to_i32()
    } else if p.have_above {
        buf[at(x, y - 1)].to_i32()
    } else if p.have_left {
        buf[at(x - 1, y)].to_i32()
    } else {
        1 << (bd - 1)
    };
    above[OFF - 1] = corner;
    left[OFF - 1] = corner;

    let (wu, hu) = (w as usize, h as usize);
    let max = (1i32 << bd) - 1;
    let mut put = |i: usize, j: usize, v: i32| {
        let k = at(x + j as i32, y + i as i32);
        buf[k] = P::from_i32(v);
    };
    if let Some(fmode) = p.filter_intra {
        // 7.11.2.3: in 4x2 blocks, each from 7 neighbours (filtered ones from the blocks before it)
        let mut pred = [[0i32; 32]; 32];
        let taps = &INTRA_FILTER_TAPS[fmode as usize];
        for i2 in 0..hu / 2 {
            for j4 in 0..wu / 4 {
                let mut pp = [0i32; 7];
                for (i, v) in pp.iter_mut().enumerate() {
                    *v = if i < 5 {
                        if i2 == 0 {
                            above[OFF + (j4 << 2) + i - 1]
                        } else if j4 == 0 && i == 0 {
                            left[OFF + (i2 << 1) - 1]
                        } else {
                            pred[(i2 << 1) - 1][(j4 << 2) + i - 1]
                        }
                    } else if j4 == 0 {
                        left[OFF + (i2 << 1) + i - 5]
                    } else {
                        pred[(i2 << 1) + i - 5][(j4 << 2) - 1]
                    };
                }
                for i1 in 0..2 {
                    for j1 in 0..4 {
                        let tap = &taps[(i1 << 2) + j1];
                        let pr: i32 = (0..7).map(|i| tap[i] * pp[i]).sum();
                        pred[(i2 << 1) + i1][(j4 << 2) + j1] = round2_signed(pr, 4).clamp(0, max);
                    }
                }
            }
        }
        for i in 0..hu {
            for j in 0..wu {
                put(i, j, pred[i][j]);
            }
        }
        return;
    }
    let mode = p.mode;
    if is_directional(mode) {
        let p_angle = MODE_TO_ANGLE[mode as usize] + p.angle_delta * 3;
        let mut up_above = 0usize;
        let mut up_left = 0usize;
        if p.edge_filter {
            if p_angle != 90 && p_angle != 180 {
                if p_angle > 90 && p_angle < 180 && w + h >= 24 {
                    let s = left[OFF] * 5 + above[OFF - 1] * 6 + above[OFF] * 5;
                    let c = (s + 8) >> 4;
                    left[OFF - 1] = c;
                    above[OFF - 1] = c;
                }
                if p.have_above {
                    let strength = edge_strength(w, h, p.filter_type, p_angle - 90);
                    let num = w.min(p.max_x - x + 1) + if p_angle < 90 { h } else { 0 } + 1;
                    edge_filter(&mut above, num as usize, strength);
                }
                if p.have_left {
                    let strength = edge_strength(w, h, p.filter_type, p_angle - 180);
                    let num = h.min(p.max_y - y + 1) + if p_angle > 180 { w } else { 0 } + 1;
                    edge_filter(&mut left, num as usize, strength);
                }
            }
            up_above = use_upsample(w, h, p.filter_type, p_angle - 90) as usize;
            if up_above == 1 {
                let num = w + if p_angle < 90 { h } else { 0 };
                upsample(&mut above, num as usize, max);
            }
            up_left = use_upsample(w, h, p.filter_type, p_angle - 180) as usize;
            if up_left == 1 {
                let num = h + if p_angle > 180 { w } else { 0 };
                upsample(&mut left, num as usize, max);
            }
        }
        let ab = |k: i32| above[(OFF as i32 + k) as usize];
        let lf = |k: i32| left[(OFF as i32 + k) as usize];
        if p_angle < 90 {
            let dx = DR_INTRA_DERIVATIVE[p_angle as usize];
            let max_base_x = (w + h - 1) << up_above;
            for i in 0..h {
                let idx = (i + 1) * dx;
                let shift = ((idx << up_above) >> 1) & 0x1f;
                for j in 0..w {
                    let base = (idx >> (6 - up_above)) + (j << up_above);
                    let v = if base < max_base_x { (ab(base) * (32 - shift) + ab(base + 1) * shift + 16) >> 5 } else { ab(max_base_x) };
                    put(i as usize, j as usize, v);
                }
            }
        } else if p_angle > 90 && p_angle < 180 {
            let dx = DR_INTRA_DERIVATIVE[(180 - p_angle) as usize];
            let dy = DR_INTRA_DERIVATIVE[(p_angle - 90) as usize];
            for i in 0..h {
                for j in 0..w {
                    let idx = (j << 6) - (i + 1) * dx;
                    let base = idx >> (6 - up_above);
                    let v = if base >= -(1 << up_above) {
                        let shift = ((idx << up_above) >> 1) & 0x1f;
                        (ab(base) * (32 - shift) + ab(base + 1) * shift + 16) >> 5
                    } else {
                        let idx = (i << 6) - (j + 1) * dy;
                        let base = idx >> (6 - up_left);
                        let shift = ((idx << up_left) >> 1) & 0x1f;
                        (lf(base) * (32 - shift) + lf(base + 1) * shift + 16) >> 5
                    };
                    put(i as usize, j as usize, v);
                }
            }
        } else if p_angle > 180 {
            let dy = DR_INTRA_DERIVATIVE[(270 - p_angle) as usize];
            for j in 0..w {
                let idx = (j + 1) * dy;
                let shift = ((idx << up_left) >> 1) & 0x1f;
                for i in 0..h {
                    let base = (idx >> (6 - up_left)) + (i << up_left);
                    put(i as usize, j as usize, (lf(base) * (32 - shift) + lf(base + 1) * shift + 16) >> 5);
                }
            }
        } else if p_angle == 90 {
            for i in 0..hu {
                for j in 0..wu {
                    put(i, j, above[OFF + j]);
                }
            }
        } else {
            for i in 0..hu {
                for j in 0..wu {
                    put(i, j, left[OFF + i]);
                }
            }
        }
        return;
    }
    match mode {
        SMOOTH_PRED => {
            let wx = sm_weights(p.log2w);
            let wy = sm_weights(p.log2h);
            for i in 0..hu {
                for j in 0..wu {
                    let s = wy[i] as i32 * above[OFF + j]
                        + (256 - wy[i] as i32) * left[OFF + hu - 1]
                        + wx[j] as i32 * left[OFF + i]
                        + (256 - wx[j] as i32) * above[OFF + wu - 1];
                    put(i, j, (s + 256) >> 9);
                }
            }
        }
        SMOOTH_V_PRED => {
            let wy = sm_weights(p.log2h);
            for i in 0..hu {
                for j in 0..wu {
                    let s = wy[i] as i32 * above[OFF + j] + (256 - wy[i] as i32) * left[OFF + hu - 1];
                    put(i, j, (s + 128) >> 8);
                }
            }
        }
        SMOOTH_H_PRED => {
            let wx = sm_weights(p.log2w);
            for i in 0..hu {
                for j in 0..wu {
                    let s = wx[j] as i32 * left[OFF + i] + (256 - wx[j] as i32) * above[OFF + wu - 1];
                    put(i, j, (s + 128) >> 8);
                }
            }
        }
        DC_PRED => {
            let v = if p.have_left && p.have_above {
                let sum: i32 = left[OFF..OFF + hu].iter().sum::<i32>() + above[OFF..OFF + wu].iter().sum::<i32>();
                (sum + ((w + h) >> 1)) / (w + h)
            } else if p.have_left {
                let sum: i32 = left[OFF..OFF + hu].iter().sum();
                ((sum + (h >> 1)) >> p.log2h).clamp(0, max)
            } else if p.have_above {
                let sum: i32 = above[OFF..OFF + wu].iter().sum();
                ((sum + (w >> 1)) >> p.log2w).clamp(0, max)
            } else {
                1 << (bd - 1)
            };
            for i in 0..hu {
                for j in 0..wu {
                    put(i, j, v);
                }
            }
        }
        _ => {
            // PAETH_PRED (7.11.2.2)
            let tl = above[OFF - 1];
            for i in 0..hu {
                for j in 0..wu {
                    let base = above[OFF + j] + left[OFF + i] - tl;
                    let pl = (base - left[OFF + i]).abs();
                    let pt = (base - above[OFF + j]).abs();
                    let ptl = (base - tl).abs();
                    let v = if pl <= pt && pl <= ptl {
                        left[OFF + i]
                    } else if pt <= ptl {
                        above[OFF + j]
                    } else {
                        tl
                    };
                    put(i, j, v);
                }
            }
        }
    }
}

fn round2_signed(x: i32, n: u32) -> i32 {
    if x >= 0 {
        (x + (1 << (n - 1))) >> n
    } else {
        -((-x + (1 << (n - 1))) >> n)
    }
}

fn sm_weights(log2: u32) -> &'static [u8] {
    match log2 {
        2 => &SM_WEIGHTS_TX_4X4,
        3 => &SM_WEIGHTS_TX_8X8,
        4 => &SM_WEIGHTS_TX_16X16,
        5 => &SM_WEIGHTS_TX_32X32,
        _ => &SM_WEIGHTS_TX_64X64,
    }
}

/// 7.11.2.9.
fn edge_strength(w: i32, h: i32, filter_type: bool, delta: i32) -> u32 {
    let d = delta.abs();
    let blk = w + h;
    let mut s = 0;
    if !filter_type {
        if blk <= 8 {
            if d >= 56 {
                s = 1;
            }
        } else if blk <= 16 {
            if d >= 40 {
                s = 1;
            }
        } else if blk <= 24 {
            if d >= 8 {
                s = 1;
            }
            if d >= 16 {
                s = 2;
            }
            if d >= 32 {
                s = 3;
            }
        } else if blk <= 32 {
            s = 1;
            if d >= 4 {
                s = 2;
            }
            if d >= 32 {
                s = 3;
            }
        } else {
            s = 3;
        }
    } else if blk <= 8 {
        if d >= 40 {
            s = 1;
        }
        if d >= 64 {
            s = 2;
        }
    } else if blk <= 16 {
        if d >= 20 {
            s = 1;
        }
        if d >= 48 {
            s = 2;
        }
    } else if blk <= 24 {
        if d >= 4 {
            s = 3;
        }
    } else {
        s = 3;
    }
    s
}

/// 7.11.2.10.
fn use_upsample(w: i32, h: i32, filter_type: bool, delta: i32) -> bool {
    let d = delta.abs();
    let blk = w + h;
    if d <= 0 || d >= 40 {
        false
    } else if !filter_type {
        blk <= 16
    } else {
        blk <= 8
    }
}

/// 7.11.2.12 on an edge array (index OFF is entry 0).
fn edge_filter(buf: &mut [i32; EDGE], sz: usize, strength: u32) {
    if strength == 0 {
        return;
    }
    let mut edge = [0i32; 160];
    for i in 0..sz {
        edge[i] = buf[OFF + i - 1];
    }
    let k = &INTRA_EDGE_KERNEL[strength as usize - 1];
    for i in 1..sz {
        let mut s = 0;
        for j in 0..5 {
            let kk = (i as i32 - 2 + j as i32).clamp(0, sz as i32 - 1) as usize;
            s += k[j] * edge[kk];
        }
        buf[OFF + i - 1] = (s + 8) >> 4;
    }
}

/// 7.11.2.11.
fn upsample(buf: &mut [i32; EDGE], num: usize, max: i32) {
    let mut dup = [0i32; 80];
    dup[0] = buf[OFF - 1];
    for i in -1..num as i32 {
        dup[(i + 2) as usize] = buf[(OFF as i32 + i) as usize];
    }
    dup[num + 2] = buf[OFF + num - 1];
    buf[OFF - 2] = dup[0];
    for i in 0..num {
        let s = -dup[i] + 9 * dup[i + 1] + 9 * dup[i + 2] - dup[i + 3];
        let s = ((s + 8) >> 4).clamp(0, max);
        buf[OFF + 2 * i - 1] = s;
        buf[OFF + 2 * i] = dup[i + 2];
    }
}

/// predict_chroma_from_luma( ) (7.11.5): `luma` is plane 0 of the frame, `max_luma` = (MaxLumaW, MaxLumaH).
#[allow(clippy::too_many_arguments)]
pub fn cfl<P: Pixel>(
    chroma: &mut [P],
    c_origin: usize,
    c_stride: usize,
    luma: &[P],
    l_origin: usize,
    l_stride: usize,
    start_x: i32,
    start_y: i32,
    log2w: u32,
    log2h: u32,
    sub_x: u32,
    sub_y: u32,
    max_luma: (i32, i32),
    alpha: i32,
    bit_depth: u32,
) {
    let (w, h) = (1usize << log2w, 1usize << log2h);
    let mut l = [0i32; 32 * 32];
    let mut sum = 0i32;
    for i in 0..h {
        let ly = ((start_y + i as i32) << sub_y).min(max_luma.1 - (1 << sub_y));
        for j in 0..w {
            let lx = ((start_x + j as i32) << sub_x).min(max_luma.0 - (1 << sub_x));
            let mut t = 0;
            for dy in 0..=sub_y as i32 {
                for dx in 0..=sub_x as i32 {
                    t += luma[l_origin.wrapping_add_signed(((ly + dy) as isize) * l_stride as isize + (lx + dx) as isize)].to_i32();
                }
            }
            let v = t << (3 - sub_x - sub_y);
            l[i * w + j] = v;
            sum += v;
        }
    }
    let avg = (sum + (1 << (log2w + log2h - 1))) >> (log2w + log2h);
    let max = (1i32 << bit_depth) - 1;
    for i in 0..h {
        let row = c_origin.wrapping_add_signed(((start_y + i as i32) as isize) * c_stride as isize + start_x as isize);
        for j in 0..w {
            let dc = chroma[row + j].to_i32();
            let scaled = round2_signed(alpha * (l[i * w + j] - avg), 6);
            chroma[row + j] = P::from_i32((dc + scaled).clamp(0, max));
        }
    }
}
