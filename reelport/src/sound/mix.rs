//! Channel mixing from a source layout to the sound device's layout (WAVE channel masks; channels in mask
//! bit order). Speakers the device has are passed through; the others fold into the nearest ones the device
//! has (centre and surrounds at -3 dB), LFE is dropped when the device has none, and the matrix is scaled
//! down when an output would sum to more than full scale.

pub const FL: u32 = 0x1;
pub const FR: u32 = 0x2;
pub const FC: u32 = 0x4;
pub const LFE: u32 = 0x8;
pub const BL: u32 = 0x10;
pub const BR: u32 = 0x20;
pub const FLC: u32 = 0x40;
pub const FRC: u32 = 0x80;
pub const BC: u32 = 0x100;
pub const SL: u32 = 0x200;
pub const SR: u32 = 0x400;

const H: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// The speakers of a mask in channel order.
fn speakers(mask: u32, channels: usize) -> Vec<u32> {
    let mut v: Vec<u32> = (0..32).map(|b| 1u32 << b).filter(|b| mask & b != 0).collect();
    v.truncate(channels);
    v
}

/// A mixing matrix: out[o] = sum_i m[o][i] * in[i].
#[derive(Clone, Debug, PartialEq)]
pub struct Mix {
    pub inputs: usize,
    pub outputs: usize,
    pub m: Vec<f32>,
    /// The identity (nothing to do).
    pub identity: bool,
}

impl Mix {
    pub fn new(src_mask: u32, src_channels: usize, dst_mask: u32, dst_channels: usize) -> Mix {
        let src = speakers(src_mask, src_channels);
        let dst = speakers(dst_mask, dst_channels);
        let mut m = vec![0f32; dst_channels * src_channels];
        if src.len() != src_channels || dst.len() != dst_channels {
            // a layout without (enough) speaker bits: channel i to channel i
            for i in 0..src_channels.min(dst_channels) {
                m[i * src_channels + i] = 1.0;
            }
            return Mix::finish(src_channels, dst_channels, m);
        }
        let has = |s: u32| dst.iter().position(|&d| d == s);
        let mut put = |s_idx: usize, spk: u32, g: f32| {
            if let Some(o) = has(spk) {
                m[o * src_channels + s_idx] += g;
                true
            } else {
                false
            }
        };
        let mono_src = src == [FC];
        for (i, &s) in src.iter().enumerate() {
            if put(i, s, 1.0) {
                continue;
            }
            let pair = |a: u32, b: u32| (a, b);
            let done = match s {
                FC if mono_src => {
                    let a = put(i, FL, 1.0);
                    let b = put(i, FR, 1.0);
                    a || b
                }
                FC => {
                    let a = put(i, FL, H);
                    let b = put(i, FR, H);
                    a || b
                }
                FL | FR | FLC | FRC => {
                    let side = if s == FL || s == FLC { FL } else { FR };
                    put(i, side, if s == FLC || s == FRC { H } else { 1.0 }) || put(i, FC, H)
                }
                BL | BR | SL | SR => {
                    let left = s == BL || s == SL;
                    let (other, front) = match s {
                        BL => pair(SL, FL),
                        BR => pair(SR, FR),
                        SL => pair(BL, FL),
                        _ => pair(BR, FR),
                    };
                    let _ = left;
                    put(i, other, 1.0) || put(i, front, H) || put(i, FC, 0.5)
                }
                BC => {
                    let a = put(i, BL, H) | put(i, BR, H);
                    a || (put(i, SL, H) | put(i, SR, H)) || (put(i, FL, 0.5) | put(i, FR, 0.5)) || put(i, FC, 0.5)
                }
                LFE => false,
                _ => {
                    let a = put(i, FL, H);
                    let b = put(i, FR, H);
                    a || b || put(i, FC, H)
                }
            };
            let _ = done;
        }
        Mix::finish(src_channels, dst_channels, m)
    }

    fn finish(inputs: usize, outputs: usize, mut m: Vec<f32>) -> Mix {
        let worst = (0..outputs).map(|o| m[o * inputs..(o + 1) * inputs].iter().map(|g| g.abs()).sum::<f32>()).fold(0f32, f32::max);
        if worst > 1.0 + 1e-6 {
            m.iter_mut().for_each(|g| *g /= worst);
        }
        let identity = inputs == outputs && (0..outputs).all(|o| (0..inputs).all(|i| m[o * inputs + i] == if o == i { 1.0 } else { 0.0 }));
        Mix { inputs, outputs, m, identity }
    }

    /// Mixes interleaved frames from `src` into `dst` (appended).
    pub fn run(&self, src: &[f32], dst: &mut Vec<f32>) {
        if self.identity {
            dst.extend_from_slice(src);
            return;
        }
        let (ni, no) = (self.inputs, self.outputs);
        let frames = src.len() / ni;
        let start = dst.len();
        dst.resize(start + frames * no, 0.0);
        for (f, x) in src.chunks_exact(ni).enumerate() {
            let y = &mut dst[start + f * no..start + (f + 1) * no];
            for (o, yo) in y.iter_mut().enumerate() {
                let row = &self.m[o * ni..(o + 1) * ni];
                *yo = row.iter().zip(x).map(|(g, v)| g * v).sum();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts_fold_into_stereo_and_pass_through() {
        let st = Mix::new(FL | FR, 2, FL | FR, 2);
        assert!(st.identity);
        // 5.1 to stereo: L + 0.707 C + 0.707 BL, scaled by 1 / (1 + 2 * 0.707)
        let m = Mix::new(0x3F, 6, FL | FR, 2);
        let k = 1.0 / (1.0 + 2.0 * H);
        let row0 = &m.m[0..6];
        let want = [k, 0.0, H * k, 0.0, H * k, 0.0];
        for (g, w) in row0.iter().zip(want) {
            assert!((g - w).abs() < 1e-6, "{row0:?}");
        }
        let mut out = Vec::new();
        m.run(&[1.0, 0.0, 1.0, 1.0, 1.0, 0.0], &mut out);
        assert!((out[0] - 1.0).abs() < 1e-6 && (out[1] - H * k * 1.0).abs() < 1e-6, "{out:?}");
        // mono to stereo: both sides at full level
        let m = Mix::new(FC, 1, FL | FR, 2);
        let mut out = Vec::new();
        m.run(&[0.5], &mut out);
        assert_eq!(out, vec![0.5, 0.5]);
        // stereo to a 7.1 device: passes through to the front pair
        let m = Mix::new(FL | FR, 2, 0x63F, 8);
        let mut out = Vec::new();
        m.run(&[0.25, -0.25], &mut out);
        assert_eq!(out, vec![0.25, -0.25, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
        // 7.1 to 5.1 (side pair onto the back pair)
        let m = Mix::new(0x63F, 8, 0x3F, 6);
        let mut out = Vec::new();
        m.run(&[0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.4, 0.0], &mut out);
        assert!(out[4] > 0.0 && out[5] == 0.0, "{out:?}");
    }
}
