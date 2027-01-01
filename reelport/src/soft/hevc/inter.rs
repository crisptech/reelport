//! Inter prediction samples (H.265 8.5.3.3): fractional sample interpolation (8-tap luma and 4-tap chroma filters,
//! 8.5.3.3.3) from reference pictures whose edges repeat outward, then the default (8.5.3.3.4.2) or explicit
//! (8.5.3.3.4.3) weighted sample prediction into the current picture. Intermediate samples are 16 bits, as the
//! standard's ranges allow.

use super::ctu::PicCtx;
use super::picture::{Frame, MvField};
use super::simd;
use super::{bad, Result};

/// fL (Table 8-12), by quarter-sample position 1 to 3.
pub const LUMA_FILTER: [[i32; 8]; 4] = [
    [0, 0, 0, 64, 0, 0, 0, 0],
    [-1, 4, -10, 58, 17, -5, 1, 0],
    [-1, 4, -11, 40, 40, -11, 4, -1],
    [0, 1, -5, 17, 58, -10, 4, -1],
];

/// fC (Table 8-13), by eighth-sample position 1 to 7.
pub const CHROMA_FILTER: [[i32; 4]; 8] = [
    [0, 64, 0, 0],
    [-2, 58, 10, -2],
    [-4, 54, 16, -2],
    [-6, 46, 28, -4],
    [-4, 36, 36, -4],
    [-4, 28, 46, -6],
    [-2, 16, 54, -4],
    [-2, 10, 58, -2],
];

/// Scratch space for one prediction block (at most 64x64).
pub struct Scratch {
    src: Vec<u16>,
    tmp: Vec<i16>,
    pred: [Vec<i16>; 2],
}

impl Scratch {
    pub fn new() -> Scratch {
        Scratch { src: vec![0; 72 * 72], tmp: vec![0; 72 * 64], pred: [vec![0; 64 * 64], vec![0; 64 * 64]] }
    }
}

impl Default for Scratch {
    fn default() -> Self {
        Scratch::new()
    }
}

/// Predicts the block (x, y, w, h) (luma samples) of the current picture with motion `m`, every component.
pub fn predict(p: &PicCtx, seg: usize, x: usize, y: usize, w: usize, h: usize, m: MvField, s: &mut Scratch) -> Result<()> {
    if w == 0 || h == 0 || w > 64 || h > 64 {
        return Err(bad("a prediction block has an impossible size"));
    }
    let sh = &p.segs[seg];
    let refs = &p.refs[seg];
    let mut frames: [Option<&Frame>; 2] = [None, None];
    for l in 0..2 {
        if m.pred(l) {
            let r = refs.list[l].get(m.ref_idx[l] as usize).ok_or_else(|| bad("a prediction block names a reference picture its slice has not"))?;
            frames[l] = Some(&r.frame);
        }
    }
    if frames[0].is_none() && frames[1].is_none() {
        return Err(bad("an inter prediction block predicts from no list"));
    }
    let comps = if p.geo.chroma { 3 } else { 1 };
    let Scratch { src, tmp, pred } = s;
    for c in 0..comps {
        let (bx, by, bw, bh) = if c == 0 { (x, y, w, h) } else { (x / 2, y / 2, w / 2, h / 2) };
        let bd = if c == 0 { p.seq.bd_y } else { p.seq.bd_c };
        // the destination rows
        p.pic.at(c, bx, by + bh - 1, bw).ok_or_else(|| bad("a prediction block lies outside its picture"))?;
        let dst = p.pic.at(c, bx, by, bw).ok_or_else(|| bad("a prediction block lies outside its picture"))?;
        let stride = p.pic.stride[c];
        let shift1 = 14 - bd as i32;
        let both = frames[0].is_some() && frames[1].is_some();
        let one = if frames[0].is_some() { 0 } else { 1 };
        // one list, default weights, a whole-sample vector inside the reference: (v << shift3 + offset1) >> shift1
        // gives v back, so the samples are copied as they are
        if !both && sh.weights.is_none() {
            if let Some(f) = frames[one] {
                // SAFETY: dst rows 0..bh of bw samples are inside the plane (checked above)
                if unsafe { copy_whole(f, c, bx, by, bw, bh, m.mv[one], dst, stride) } {
                    continue;
                }
            }
        }
        for l in 0..2 {
            if let Some(f) = frames[l] {
                interpolate(f, c, bx, by, bw, bh, m.mv[l], bd, &mut pred[l], src, tmp)?;
            }
        }
        // SAFETY: rows 0..bh of `bw` samples from dst are inside the plane (first and last row checked above)
        unsafe {
            match &sh.weights {
                None => {
                    if both {
                        simd::avg_bi(&pred[0], &pred[1], bw, bh, bd, dst, stride);
                    } else {
                        simd::avg_uni(&pred[one], bw, bh, bd, dst, stride);
                    }
                }
                Some(wt) => {
                    let (denom, wo) = if c == 0 {
                        let d = sh.log2_wd.0 as i32;
                        let get = |l: usize| wt[l].luma.get(m.ref_idx[l].max(0) as usize).copied().unwrap_or((1 << d, 0));
                        (d, [get(0), get(1)])
                    } else {
                        let d = sh.log2_wd.1 as i32;
                        let get = |l: usize| wt[l].chroma.get(m.ref_idx[l].max(0) as usize).map(|v| v[c - 1]).unwrap_or((1 << d, 0));
                        (d, [get(0), get(1)])
                    };
                    let log2wd = denom + shift1;
                    let o = [wo[0].1 << (bd - 8), wo[1].1 << (bd - 8)];
                    if both {
                        simd::weighted_bi(&pred[0], &pred[1], bw, bh, bd, [wo[0].0, wo[1].0], o, log2wd, dst, stride);
                    } else {
                        simd::weighted_uni(&pred[one], bw, bh, bd, wo[one].0, o[one], log2wd, dst, stride);
                    }
                }
            }
        }
    }
    Ok(())
}

/// Copies the block (bx, by, bw, bh) of plane c moved by `mv` from the reference into `dst` when the vector has no
/// fraction and the block lies inside the reference; false (nothing written) otherwise.
///
/// # Safety
/// `dst` must be valid for `bh` rows of `bw` samples, `stride` apart.
#[allow(clippy::too_many_arguments)]
unsafe fn copy_whole(f: &Frame, c: usize, bx: usize, by: usize, bw: usize, bh: usize, mv: [i16; 2], dst: *mut u16, stride: usize) -> bool {
    let (fw, fh) = if c == 0 { (f.width, f.height) } else { (f.width / 2, f.height / 2) };
    let (frac, sh) = if c == 0 { (3, 2) } else { (7, 3) };
    if mv[0] as i32 & frac != 0 || mv[1] as i32 & frac != 0 {
        return false;
    }
    let (sx, sy) = (bx as isize + (mv[0] as isize >> sh), by as isize + (mv[1] as isize >> sh));
    let ss = f.stride[c];
    if sx < 0 || sy < 0 || sx as usize + bw > fw || sy as usize + bh > fh || ss < fw || f.planes[c].len() < ss * fh {
        return false;
    }
    let (sx, sy) = (sx as usize, sy as usize);
    for j in 0..bh {
        let from = &f.planes[c][(sy + j) * ss + sx..(sy + j) * ss + sx + bw];
        std::ptr::copy_nonoverlapping(from.as_ptr(), dst.add(j * stride), bw);
    }
    true
}

/// predSamplesLX of one component (8.5.3.3.3.1 luma, 8.5.3.3.3.2 chroma): the block (bx, by, bw, bh) of plane c
/// moved by `mv` (quarter luma samples), at 14-bit precision.
fn interpolate(f: &Frame, c: usize, bx: usize, by: usize, bw: usize, bh: usize, mv: [i16; 2], bd: u32, out: &mut [i16], src: &mut [u16], tmp: &mut [i16]) -> Result<()> {
    let (fw, fh) = if c == 0 { (f.width, f.height) } else { (f.width / 2, f.height / 2) };
    let stride = f.stride[c];
    let plane = &f.planes[c];
    if fw == 0 || fh == 0 || plane.len() < stride * fh || stride < fw {
        return Err(bad("a reference picture has no samples"));
    }
    let (mvx, mvy) = (mv[0] as isize, mv[1] as isize);
    let (fx, fy, xi, yi, taps) =
        if c == 0 { ((mvx & 3) as usize, (mvy & 3) as usize, bx as isize + (mvx >> 2), by as isize + (mvy >> 2), 8usize) } else { ((mvx & 7) as usize, (mvy & 7) as usize, bx as isize + (mvx >> 3), by as isize + (mvy >> 3), 4) };
    let half = (taps / 2 - 1) as isize;
    let (sx0, sy0) = (xi - half, yi - half);
    let (sw, shh) = (bw + taps - 1, bh + taps - 1);
    // the samples the filters read: straight from the plane when inside it, else a copy with its edges repeated
    let (view, vs): (&[u16], usize) = if sx0 >= 0 && sy0 >= 0 && sx0 as usize + sw <= fw && sy0 as usize + shh <= fh {
        (&plane[sy0 as usize * stride + sx0 as usize..], stride)
    } else {
        for j in 0..shh {
            let yy = (sy0 + j as isize).clamp(0, fh as isize - 1) as usize;
            let row = &plane[yy * stride..yy * stride + fw];
            let d = &mut src[j * sw..j * sw + sw];
            for (i, v) in d.iter_mut().enumerate() {
                *v = row[(sx0 + i as isize).clamp(0, fw as isize - 1) as usize];
            }
        }
        (&src[..sw * shh], sw)
    };
    let shift1 = bd - 8;
    let out = &mut out[..bw * bh];
    if c == 0 {
        simd::filter8(view, vs, fx, fy, bw, bh, shift1, out, tmp);
    } else {
        simd::filter4(view, vs, fx, fy, bw, bh, shift1, out, tmp);
    }
    Ok(())
}
