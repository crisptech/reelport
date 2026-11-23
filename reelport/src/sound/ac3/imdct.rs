//! The AC-3 inverse transform (ETSI TS 102 366 clause 6.9.4): one 512-sample IMDCT, or two 256-sample ones
//! for a switched block, each through an N/4-point (N/8-point) complex inverse FFT with the pre- and
//! post-twiddles of the standard, then windowing, de-interleaving and overlap/add.
//!
//! The window is Table 6.33's: a Kaiser-Bessel derived window with alpha 5, computed here (the table prints
//! five decimals; every printed value is this window rounded, which a test checks).

// the steps follow clause 6.9.4's equations and their indexes
#![allow(clippy::needless_range_loop)]

use std::f64::consts::PI;

#[derive(Clone, Copy, Default)]
struct C {
    r: f32,
    i: f32,
}

/// An unscaled complex inverse FFT of a power-of-two size (z[n] = sum Z[k] e^(+j 2 pi k n / size)).
struct Fft {
    size: usize,
    rev: Vec<u16>,
    tw: Vec<C>,
}

impl Fft {
    fn new(size: usize) -> Fft {
        let bits = size.trailing_zeros();
        let rev = (0..size).map(|i| ((i as u32).reverse_bits() >> (32 - bits)) as u16).collect();
        let tw = (0..size / 2)
            .map(|k| {
                let a = 2.0 * PI * k as f64 / size as f64;
                C { r: a.cos() as f32, i: a.sin() as f32 }
            })
            .collect();
        Fft { size, rev, tw }
    }

    fn run(&self, z: &mut [C]) {
        let n = self.size;
        for i in 0..n {
            let j = self.rev[i] as usize;
            if j > i {
                z.swap(i, j);
            }
        }
        let mut len = 2;
        while len <= n {
            let half = len / 2;
            let step = n / len;
            for start in (0..n).step_by(len) {
                for k in 0..half {
                    let w = self.tw[k * step];
                    let a = z[start + k];
                    let b = z[start + k + half];
                    let t = C { r: b.r * w.r - b.i * w.i, i: b.r * w.i + b.i * w.r };
                    z[start + k] = C { r: a.r + t.r, i: a.i + t.i };
                    z[start + k + half] = C { r: a.r - t.r, i: a.i - t.i };
                }
            }
            len *= 2;
        }
    }
}

/// The Kaiser-Bessel derived window of Table 6.33: 256 values, the first half of the 512-point window.
pub fn window() -> [f32; 256] {
    fn i0(x: f64) -> f64 {
        let (mut s, mut t, mut k) = (1.0, 1.0, 1.0);
        while t > 1e-20 * s {
            t *= (x / 2.0 / k) * (x / 2.0 / k);
            s += t;
            k += 1.0;
        }
        s
    }
    let alpha = 5.0;
    let w: Vec<f64> = (0..=256).map(|k| i0(PI * alpha * (1.0 - (2.0 * k as f64 / 256.0 - 1.0).powi(2)).max(0.0).sqrt())).collect();
    let total: f64 = w.iter().sum();
    let mut out = [0f32; 256];
    let mut acc = 0.0;
    for k in 0..256 {
        acc += w[k];
        out[k] = (acc / total).sqrt() as f32;
    }
    out
}

pub struct Imdct {
    long: Fft,
    short: Fft,
    cos1: Vec<C>,
    cos2: Vec<C>,
    w: [f32; 256],
    z: Vec<C>,
    z2: Vec<C>,
}

impl Default for Imdct {
    fn default() -> Self {
        Self::new()
    }
}

impl Imdct {
    pub fn new() -> Imdct {
        let n = 512.0;
        // xcos1[k] + j xsin1[k] = -(cos + j sin)(2 pi (8k + 1) / 8N); xcos2 with 4N
        let cos1 = (0..128)
            .map(|k| {
                let a = 2.0 * PI * (8.0 * k as f64 + 1.0) / (8.0 * n);
                C { r: -a.cos() as f32, i: -a.sin() as f32 }
            })
            .collect();
        let cos2 = (0..64)
            .map(|k| {
                let a = 2.0 * PI * (8.0 * k as f64 + 1.0) / (4.0 * n);
                C { r: -a.cos() as f32, i: -a.sin() as f32 }
            })
            .collect();
        Imdct { long: Fft::new(128), short: Fft::new(64), cos1, cos2, w: window(), z: vec![C::default(); 128], z2: vec![C::default(); 64] }
    }

    /// One block: 256 coefficients `x` to 256 output samples `pcm`, overlapping with `delay` (updated).
    pub fn block(&mut self, x: &[f32; 256], short: bool, delay: &mut [f32; 256], pcm: &mut [f32]) {
        let mut t = [0f32; 512];
        if short {
            self.short_block(x, &mut t);
        } else {
            self.long_block(x, &mut t);
        }
        for n in 0..256 {
            pcm[n] = 2.0 * (t[n] + delay[n]);
            delay[n] = t[256 + n];
        }
    }

    fn long_block(&mut self, x: &[f32; 256], t: &mut [f32; 512]) {
        let w = &self.w;
        for k in 0..128 {
            let (a, b) = (x[256 - 2 * k - 1], x[2 * k]);
            let c = self.cos1[k];
            self.z[k] = C { r: a * c.r - b * c.i, i: b * c.r + a * c.i };
        }
        self.long.run(&mut self.z);
        let mut y = [C::default(); 128];
        for n in 0..128 {
            let (z, c) = (self.z[n], self.cos1[n]);
            y[n] = C { r: z.r * c.r - z.i * c.i, i: z.i * c.r + z.r * c.i };
        }
        for n in 0..64 {
            t[2 * n] = -y[64 + n].i * w[2 * n];
            t[2 * n + 1] = y[64 - n - 1].r * w[2 * n + 1];
            t[128 + 2 * n] = -y[n].r * w[128 + 2 * n];
            t[128 + 2 * n + 1] = y[128 - n - 1].i * w[128 + 2 * n + 1];
            t[256 + 2 * n] = -y[64 + n].r * w[256 - 2 * n - 1];
            t[256 + 2 * n + 1] = y[64 - n - 1].i * w[256 - 2 * n - 2];
            t[384 + 2 * n] = y[n].i * w[128 - 2 * n - 1];
            t[384 + 2 * n + 1] = -y[128 - n - 1].r * w[128 - 2 * n - 2];
        }
    }

    fn short_block(&mut self, x: &[f32; 256], t: &mut [f32; 512]) {
        let w = &self.w;
        let mut y1 = [C::default(); 64];
        let mut y2 = [C::default(); 64];
        for (half, y) in [(0usize, &mut y1), (1usize, &mut y2)] {
            // x1[k] = X[2k], x2[k] = X[2k + 1]
            let xs = |k: usize| x[2 * k + half];
            for k in 0..64 {
                let (a, b) = (xs(128 - 2 * k - 1), xs(2 * k));
                let c = self.cos2[k];
                self.z2[k] = C { r: a * c.r - b * c.i, i: b * c.r + a * c.i };
            }
            self.short.run(&mut self.z2);
            for n in 0..64 {
                let (z, c) = (self.z2[n], self.cos2[n]);
                y[n] = C { r: z.r * c.r - z.i * c.i, i: z.i * c.r + z.r * c.i };
            }
        }
        for n in 0..64 {
            t[2 * n] = -y1[n].i * w[2 * n];
            t[2 * n + 1] = y1[64 - n - 1].r * w[2 * n + 1];
            t[128 + 2 * n] = -y1[n].r * w[128 + 2 * n];
            t[128 + 2 * n + 1] = y1[64 - n - 1].i * w[128 + 2 * n + 1];
            t[256 + 2 * n] = -y2[n].r * w[256 - 2 * n - 1];
            t[256 + 2 * n + 1] = y2[64 - n - 1].i * w[256 - 2 * n - 2];
            t[384 + 2 * n] = y2[n].i * w[128 - 2 * n - 1];
            t[384 + 2 * n + 1] = -y2[64 - n - 1].r * w[128 - 2 * n - 2];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_is_table_6_33() {
        let w = window();
        for (k, (&a, &b)) in w.iter().zip(super::super::tables::WINDOW_5DP.iter()).enumerate() {
            assert!(((a as f64 * 1e5).round() / 1e5 - b as f64).abs() < 1e-7, "w[{k}] = {a} against {b}");
        }
        // Princen-Bradley: w[n]^2 + w[255 - n]^2 = 1
        for n in 0..256 {
            assert!((w[n] * w[n] + w[255 - n] * w[255 - n] - 1.0).abs() < 1e-5);
        }
    }

    /// The fast long transform against the definition of the IMDCT it computes (the spec's steps 1 to 5 with a
    /// direct sum for the IFFT), on random coefficients.
    #[test]
    fn fft_steps_equal_the_direct_sums() {
        let mut m = Imdct::new();
        let mut seed = 12345u32;
        let mut x = [0f32; 256];
        for v in x.iter_mut() {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            *v = (seed >> 8) as f32 / (1u32 << 24) as f32 - 0.5;
        }
        for short in [false, true] {
            let mut fast = [0f32; 512];
            if short {
                m.short_block(&x, &mut fast);
            } else {
                m.long_block(&x, &mut fast);
            }
            // direct: Z, then z[n] = sum Z[k] e^(j 2 pi k n / M)
            let (mm, cs) = if short { (64usize, &m.cos2) } else { (128usize, &m.cos1) };
            let mut ys = Vec::new();
            for half in 0..if short { 2 } else { 1 } {
                let xs = |k: usize| if short { x[2 * k + half] } else { x[k] };
                let nn = 2 * mm;
                let zz: Vec<(f64, f64)> = (0..mm)
                    .map(|k| {
                        let (a, b) = (xs(nn - 2 * k - 1) as f64, xs(2 * k) as f64);
                        let c = cs[k];
                        (a * c.r as f64 - b * c.i as f64, b * c.r as f64 + a * c.i as f64)
                    })
                    .collect();
                let y: Vec<(f64, f64)> = (0..mm)
                    .map(|n| {
                        let (mut r, mut i) = (0.0, 0.0);
                        for (k, &(zr, zi)) in zz.iter().enumerate() {
                            let a = 2.0 * PI * (k * n) as f64 / mm as f64;
                            r += zr * a.cos() - zi * a.sin();
                            i += zr * a.sin() + zi * a.cos();
                        }
                        let c = cs[n];
                        (r * c.r as f64 - i * c.i as f64, i * c.r as f64 + r * c.i as f64)
                    })
                    .collect();
                ys.push(y);
            }
            // compare the IFFT outputs through one sample of each de-interleaving line
            let w = &m.w;
            let y = &ys[0];
            let e = if short { -y[0].1 * w[0] as f64 } else { -y[64].1 * w[0] as f64 };
            assert!((fast[0] as f64 - e).abs() < 1e-4, "{short}: {} against {e}", fast[0]);
            let e = if short { -ys[1][0].0 * w[255] as f64 } else { -y[64].0 * w[255] as f64 };
            assert!((fast[256] as f64 - e).abs() < 1e-4, "{short}: {} against {e}", fast[256]);
        }
    }
}
