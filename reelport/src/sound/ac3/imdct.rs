//! The AC-3 inverse transform (ETSI TS 102 366 clause 6.9.4): one 512-sample IMDCT, or two 256-sample ones
//! for a switched block, each through an N/4-point (N/8-point) complex inverse FFT with the pre- and
//! post-twiddles of the standard, then windowing, de-interleaving and overlap/add.
//!
//! The window is Table 6.33's: a Kaiser-Bessel derived window with alpha 5, computed here (the table prints
//! five decimals; every printed value is this window rounded, which a test checks).
//!
//! The transform has a plain path and an AVX2 one, chosen when the processor has it. The AVX2 path does the
//! same additions and multiplications in the same order (no fused multiply-add), eight at a time, so both give
//! the same bits, which a test checks.

// the steps follow clause 6.9.4's equations and their indexes
#![allow(clippy::needless_range_loop)]

use std::f64::consts::PI;

#[derive(Clone, Copy, Default)]
#[repr(C)]
struct C {
    r: f32,
    i: f32,
}

/// An unscaled complex inverse FFT of a power-of-two size (z[n] = sum Z[k] e^(+j 2 pi k n / size)), of input
/// already in bit-reversed order.
struct Fft {
    size: usize,
    rev: Vec<u16>,
    tw: Vec<C>,
    /// The twiddles of each pass of eight values or more, one after another (half a pass each).
    #[cfg_attr(not(target_arch = "x86_64"), allow(dead_code))]
    passes: Vec<C>,
}

impl Fft {
    fn new(size: usize) -> Fft {
        let bits = size.trailing_zeros();
        let rev = (0..size).map(|i| ((i as u32).reverse_bits() >> (32 - bits)) as u16).collect();
        let tw: Vec<C> = (0..size / 2)
            .map(|k| {
                let a = 2.0 * PI * k as f64 / size as f64;
                C { r: a.cos() as f32, i: a.sin() as f32 }
            })
            .collect();
        let mut passes = Vec::new();
        let mut len = 8;
        while len <= size {
            passes.extend((0..len / 2).map(|k| tw[k * (size / len)]));
            len *= 2;
        }
        Fft { size, rev, tw, passes }
    }

    fn run(&self, z: &mut [C]) {
        let n = self.size;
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
    cos1: [C; 128],
    cos2: [C; 64],
    w: [f32; 256],
    z: [C; 128],
    avx2: bool,
}

impl Default for Imdct {
    fn default() -> Self {
        Self::new()
    }
}

fn have_avx2() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::is_x86_feature_detected!("avx2")
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}

impl Imdct {
    pub fn new() -> Imdct {
        let n = 512.0;
        // xcos1[k] + j xsin1[k] = -(cos + j sin)(2 pi (8k + 1) / 8N); xcos2 with 4N
        let cos1 = std::array::from_fn(|k| {
            let a = 2.0 * PI * (8.0 * k as f64 + 1.0) / (8.0 * n);
            C { r: -a.cos() as f32, i: -a.sin() as f32 }
        });
        let cos2 = std::array::from_fn(|k| {
            let a = 2.0 * PI * (8.0 * k as f64 + 1.0) / (4.0 * n);
            C { r: -a.cos() as f32, i: -a.sin() as f32 }
        });
        Imdct { long: Fft::new(128), short: Fft::new(64), cos1, cos2, w: window(), z: [C::default(); 128], avx2: have_avx2() }
    }

    /// One block: 256 coefficients `x` to 256 output samples `pcm`, overlapping with `delay` (updated).
    pub fn block(&mut self, x: &[f32; 256], short: bool, delay: &mut [f32; 256], pcm: &mut [f32]) {
        let mut t = [0f32; 512];
        if short {
            self.short_block(x, &mut t);
        } else {
            self.long_block(x, &mut t);
        }
        let pcm = &mut pcm[..256];
        for n in 0..256 {
            pcm[n] = 2.0 * (t[n] + delay[n]);
            delay[n] = t[256 + n];
        }
    }

    fn long_block(&mut self, x: &[f32; 256], t: &mut [f32; 512]) {
        #[cfg(target_arch = "x86_64")]
        if self.avx2 {
            // SAFETY: `avx2` is only set when the processor has it
            unsafe { avx2::long_block(self, x, t) };
            return;
        }
        let w = &self.w;
        for k in 0..128 {
            let (a, b) = (x[256 - 2 * k - 1], x[2 * k]);
            let c = self.cos1[k];
            self.z[self.long.rev[k] as usize] = C { r: a * c.r - b * c.i, i: b * c.r + a * c.i };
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
        let mut y1 = [C::default(); 64];
        let mut y2 = [C::default(); 64];
        for (half, y) in [(0usize, &mut y1), (1usize, &mut y2)] {
            // x1[k] = X[2k], x2[k] = X[2k + 1]
            let xs = |k: usize| x[2 * k + half];
            let z2: &mut [C; 64] = (&mut self.z[..64]).try_into().unwrap();
            for k in 0..64 {
                let (a, b) = (xs(128 - 2 * k - 1), xs(2 * k));
                let c = self.cos2[k];
                z2[self.short.rev[k] as usize] = C { r: a * c.r - b * c.i, i: b * c.r + a * c.i };
            }
            #[cfg(target_arch = "x86_64")]
            if self.avx2 {
                // SAFETY: `avx2` is only set when the processor has it
                unsafe { avx2::fft_and_twiddle(&self.short, z2, &self.cos2, y) };
                continue;
            }
            self.short.run(z2);
            for n in 0..64 {
                let (z, c) = (z2[n], self.cos2[n]);
                y[n] = C { r: z.r * c.r - z.i * c.i, i: z.i * c.r + z.r * c.i };
            }
        }
        let w = &self.w;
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

/// The plain path's steps, four complex values in a register.
#[cfg(target_arch = "x86_64")]
mod avx2 {
    use super::{Fft, Imdct, C};
    use std::arch::x86_64::*;

    /// (b.r w.r - b.i w.i, b.r w.i + b.i w.r), four at once.
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn mul(b: __m256, w: __m256) -> __m256 {
        let p = _mm256_mul_ps(b, _mm256_moveldup_ps(w));
        let q = _mm256_mul_ps(_mm256_permute_ps(b, 0b10_11_00_01), _mm256_movehdup_ps(w));
        _mm256_addsub_ps(p, q)
    }

    /// `z` (in bit-reversed order) through the inverse FFT, then times `cos`, into `y`.
    #[target_feature(enable = "avx2")]
    pub unsafe fn fft_and_twiddle<const N: usize>(f: &Fft, z: &mut [C; N], cos: &[C; N], y: &mut [C; N]) {
        assert!(f.size == N && f.passes.len() == N - 4 && N >= 8);
        let p = z.as_mut_ptr() as *mut f32;
        // the passes of two and four values, inside one register
        let w0 = f.tw[0];
        let w1 = f.tw[N / 4];
        let two = _mm256_setr_ps(w0.r, w0.i, w0.r, w0.i, w0.r, w0.i, w0.r, w0.i);
        let four = _mm256_setr_ps(w0.r, w0.i, w1.r, w1.i, w0.r, w0.i, w1.r, w1.i);
        for at in (0..2 * N).step_by(8) {
            // SAFETY: at + 8 <= 2 N floats
            let v = _mm256_loadu_ps(p.add(at));
            let pd = _mm256_castps_pd(v);
            let a = _mm256_castpd_ps(_mm256_movedup_pd(pd));
            let t = mul(_mm256_castpd_ps(_mm256_permute_pd(pd, 0b1111)), two);
            let v = _mm256_blend_ps(_mm256_add_ps(a, t), _mm256_sub_ps(a, t), 0b1100_1100);
            let a = _mm256_permute2f128_ps(v, v, 0x00);
            let t = mul(_mm256_permute2f128_ps(v, v, 0x11), four);
            _mm256_storeu_ps(p.add(at), _mm256_blend_ps(_mm256_add_ps(a, t), _mm256_sub_ps(a, t), 0b1111_0000));
        }
        let w = f.passes.as_ptr() as *const f32;
        let mut done = 0;
        let mut half = 4;
        while half < N {
            for start in (0..N).step_by(2 * half) {
                for k in (0..half).step_by(4) {
                    // SAFETY: start + half + k + 4 <= N; done + half <= passes.len()
                    let (pa, pb) = (p.add(2 * (start + k)), p.add(2 * (start + k + half)));
                    let a = _mm256_loadu_ps(pa);
                    let t = mul(_mm256_loadu_ps(pb), _mm256_loadu_ps(w.add(2 * (done + k))));
                    _mm256_storeu_ps(pa, _mm256_add_ps(a, t));
                    _mm256_storeu_ps(pb, _mm256_sub_ps(a, t));
                }
            }
            done += half;
            half *= 2;
        }
        let c = cos.as_ptr() as *const f32;
        let out = y.as_mut_ptr() as *mut f32;
        for at in (0..2 * N).step_by(8) {
            // SAFETY: at + 8 <= 2 N floats in each of the three
            _mm256_storeu_ps(out.add(at), mul(_mm256_loadu_ps(p.add(at)), _mm256_loadu_ps(c.add(at))));
        }
    }

    /// A quarter of the windowed output, t[2n] = +-y[A + n] and t[2n + 1] = +-y[B - 1 - n], each times the
    /// window going up from `W` (or, REV, down from W + 127). ERE and ORE take the real part, else the
    /// imaginary; ENEG and ONEG change the sign.
    #[inline]
    #[target_feature(enable = "avx2")]
    unsafe fn quarter<const A: usize, const B: usize, const W: usize, const ERE: bool, const ORE: bool, const ENEG: bool, const ONEG: bool, const REV: bool>(y: &[C; 128], w: &[f32; 256], t: &mut [f32]) {
        const { assert!(A + 64 <= 128 && B <= 128 && B >= 64 && W + 128 <= 256) };
        let t = &mut t[..128];
        let y = y.as_ptr() as *const f32;
        let z = 0.0f32;
        let e = if ENEG { -0.0 } else { z };
        let o = if ONEG { -0.0 } else { z };
        let sign = _mm256_setr_ps(e, o, e, o, e, o, e, o);
        let back = _mm256_setr_epi32(7, 6, 5, 4, 3, 2, 1, 0);
        for n in (0..64).step_by(4) {
            // SAFETY: A + n + 4 <= 128, B - n - 4 >= 0; W + 2 n + 8 <= W + 128 <= 256; 2 n + 8 <= 128
            let first = _mm256_loadu_ps(y.add(2 * (A + n)));
            let even = if ERE { _mm256_moveldup_ps(first) } else { _mm256_movehdup_ps(first) };
            let second = _mm256_castps_pd(_mm256_loadu_ps(y.add(2 * (B - n - 4))));
            let second = _mm256_castpd_ps(_mm256_permute4x64_pd(second, 0b00_01_10_11));
            let odd = if ORE { _mm256_moveldup_ps(second) } else { _mm256_movehdup_ps(second) };
            let v = _mm256_xor_ps(_mm256_blend_ps(even, odd, 0b1010_1010), sign);
            let win = if REV {
                _mm256_permutevar8x32_ps(_mm256_loadu_ps(w.as_ptr().add(W + 120 - 2 * n)), back)
            } else {
                _mm256_loadu_ps(w.as_ptr().add(W + 2 * n))
            };
            _mm256_storeu_ps(t.as_mut_ptr().add(2 * n), _mm256_mul_ps(v, win));
        }
    }

    #[target_feature(enable = "avx2")]
    pub unsafe fn long_block(m: &mut Imdct, x: &[f32; 256], t: &mut [f32; 512]) {
        // the pre-twiddle: a = x[255 - 2k], b = x[2k], each result to its bit-reversed place
        let odd_down = _mm256_setr_epi32(7, 7, 5, 5, 3, 3, 1, 1);
        let c = m.cos1.as_ptr() as *const f32;
        let z = m.z.as_mut_ptr() as *mut f64;
        let rev: &[u16; 128] = (&m.long.rev[..]).try_into().unwrap();
        for k in (0..128).step_by(4) {
            // SAFETY: 2k + 8 <= 256 floats of x and of cos1; rev holds numbers below 128 (z's length)
            let a = _mm256_permutevar8x32_ps(_mm256_loadu_ps(x.as_ptr().add(248 - 2 * k)), odd_down);
            let b = _mm256_moveldup_ps(_mm256_loadu_ps(x.as_ptr().add(2 * k)));
            let ab = _mm256_blend_ps(a, b, 0b1010_1010);
            let v = _mm256_castps_pd(mul(ab, _mm256_loadu_ps(c.add(2 * k))));
            let (lo, hi) = (_mm256_castpd256_pd128(v), _mm256_extractf128_pd(v, 1));
            _mm_storel_pd(z.add((rev[k] & 127) as usize), lo);
            _mm_storeh_pd(z.add((rev[k + 1] & 127) as usize), lo);
            _mm_storel_pd(z.add((rev[k + 2] & 127) as usize), hi);
            _mm_storeh_pd(z.add((rev[k + 3] & 127) as usize), hi);
        }
        let mut y = [C::default(); 128];
        fft_and_twiddle(&m.long, &mut m.z, &m.cos1, &mut y);
        let w = &m.w;
        quarter::<64, 64, 0, false, true, true, false, false>(&y, w, &mut t[0..]);
        quarter::<0, 128, 128, true, false, true, false, false>(&y, w, &mut t[128..]);
        quarter::<64, 64, 128, true, false, true, false, true>(&y, w, &mut t[256..]);
        quarter::<0, 128, 0, false, true, false, true, true>(&y, w, &mut t[384..]);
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
            let (mm, cs): (usize, &[C]) = if short { (64, &m.cos2) } else { (128, &m.cos1) };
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

    /// The AVX2 path gives the plain path's bits: long and short blocks in a row, so that the overlap carries
    /// over, over coefficients from tiny to large with zeros of both signs among them.
    #[test]
    fn the_avx2_transform_gives_the_plain_one_bit_for_bit() {
        if !have_avx2() {
            eprintln!("no AVX2 here: not tested");
            return;
        }
        let (mut fast, mut plain) = (Imdct::new(), Imdct::new());
        assert!(fast.avx2);
        plain.avx2 = false;
        let (mut d1, mut d2) = ([0f32; 256], [0f32; 256]);
        let mut seed = 7u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for round in 0..400 {
            let scale = 2f32.powi(-((next() % 30) as i32));
            let x: [f32; 256] = std::array::from_fn(|_| match next() % 8 {
                0 => 0.0,
                1 => -0.0,
                _ => (next() as i32 as f32 / 2_147_483_648.0) * scale,
            });
            let x = if round % 37 == 0 { [0.0; 256] } else { x };
            let short = next() % 3 == 0;
            let (mut a, mut b) = ([0f32; 256], [0f32; 256]);
            fast.block(&x, short, &mut d1, &mut a);
            plain.block(&x, short, &mut d2, &mut b);
            for n in 0..256 {
                assert_eq!(a[n].to_bits(), b[n].to_bits(), "round {round} short {short}: sample {n}");
                assert_eq!(d1[n].to_bits(), d2[n].to_bits(), "round {round} short {short}: overlap {n}");
            }
        }
    }
}
