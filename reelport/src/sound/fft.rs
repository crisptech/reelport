//! A real FFT of a power-of-two size for the stretcher's phase vocoder: the n real samples are packed as n/2
//! complex ones, transformed by an iterative radix-2 FFT in split form (real and imaginary parts in separate
//! arrays, each stage's twiddles contiguous, so the butterflies of a stage run as plain loops over slices), and
//! unpacked into the n/2 + 1 bins of the real signal's spectrum. Unscaled forward; the inverse returns n/2 x the
//! signal (the caller scales).

use std::f64::consts::PI;

pub struct RealFft {
    n: usize,
    h: usize,
    rev: Vec<u32>,
    /// Stage twiddles e^(-i pi k / m) for k < m at [m + k] (m = 1, 2, 4, ... h/2).
    twr: Vec<f32>,
    twi: Vec<f32>,
    /// Packing twiddles e^(-2 pi i k / n), k <= h / 2.
    sr: Vec<f32>,
    si: Vec<f32>,
    zr: Vec<f32>,
    zi: Vec<f32>,
}

impl RealFft {
    pub fn new(n: usize) -> RealFft {
        assert!(n.is_power_of_two() && n >= 16);
        let h = n / 2;
        let bits = h.trailing_zeros();
        let rev = (0..h as u32).map(|i| i.reverse_bits() >> (32 - bits)).collect();
        let (mut twr, mut twi) = (vec![0.0f32; h], vec![0.0f32; h]);
        let mut m = 1;
        while m < h {
            for k in 0..m {
                let a = -PI * k as f64 / m as f64;
                twr[m + k] = a.cos() as f32;
                twi[m + k] = a.sin() as f32;
            }
            m *= 2;
        }
        let (sr, si) = (0..=h / 2).map(|k| {
            let a = -2.0 * PI * k as f64 / n as f64;
            (a.cos() as f32, a.sin() as f32)
        }).unzip();
        RealFft { n, h, rev, twr, twi, sr, si, zr: vec![0.0; h], zi: vec![0.0; h] }
    }

    pub fn len(&self) -> usize {
        self.n
    }

    pub fn is_empty(&self) -> bool {
        self.n == 0
    }

    /// The complex FFT of zr + i zi in place (forward: e^-; the inverse runs it on the conjugate).
    fn complex(&mut self) {
        let h = self.h;
        let (zr, zi) = (&mut self.zr, &mut self.zi);
        for i in 0..h {
            let j = self.rev[i] as usize;
            if j > i {
                zr.swap(i, j);
                zi.swap(i, j);
            }
        }
        // m = 1 and 2 as one radix-4 pass
        for b in (0..h).step_by(4) {
            let (r0, i0, r1, i1) = (zr[b] + zr[b + 1], zi[b] + zi[b + 1], zr[b] - zr[b + 1], zi[b] - zi[b + 1]);
            let (r2, i2, r3, i3) = (zr[b + 2] + zr[b + 3], zi[b + 2] + zi[b + 3], zr[b + 2] - zr[b + 3], zi[b + 2] - zi[b + 3]);
            // the second pair's odd output times -i
            zr[b] = r0 + r2;
            zi[b] = i0 + i2;
            zr[b + 2] = r0 - r2;
            zi[b + 2] = i0 - i2;
            zr[b + 1] = r1 + i3;
            zi[b + 1] = i1 - r3;
            zr[b + 3] = r1 - i3;
            zi[b + 3] = i1 + r3;
        }
        let mut m = 4;
        while m < h {
            let (wr, wi) = (&self.twr[m..2 * m], &self.twi[m..2 * m]);
            for (cr, ci) in zr.chunks_exact_mut(2 * m).zip(zi.chunks_exact_mut(2 * m)) {
                let (ar, br) = cr.split_at_mut(m);
                let (ai, bi) = ci.split_at_mut(m);
                let (wr, wi) = (&wr[..m], &wi[..m]);
                let (ar, ai, br, bi) = (&mut ar[..m], &mut ai[..m], &mut br[..m], &mut bi[..m]);
                for k in 0..m {
                    let (xr, xi) = (br[k] * wr[k] - bi[k] * wi[k], br[k] * wi[k] + bi[k] * wr[k]);
                    let (yr, yi) = (ar[k], ai[k]);
                    ar[k] = yr + xr;
                    ai[k] = yi + xi;
                    br[k] = yr - xr;
                    bi[k] = yi - xi;
                }
            }
            m *= 2;
        }
    }

    /// The spectrum of `x` (n samples) into `re`/`im` (n/2 + 1 bins each), unscaled.
    pub fn forward(&mut self, x: &[f32], re: &mut [f32], im: &mut [f32]) {
        let h = self.h;
        for ((r, i), p) in self.zr.iter_mut().zip(self.zi.iter_mut()).zip(x[..2 * h].as_chunks::<2>().0) {
            *r = p[0];
            *i = p[1];
        }
        self.complex();
        let (re, im) = (&mut re[..h + 1], &mut im[..h + 1]);
        let (zr, zi) = (&self.zr[..h], &self.zi[..h]);
        let (sr, si) = (&self.sr[..h / 2 + 1], &self.si[..h / 2 + 1]);
        re[0] = zr[0] + zi[0];
        im[0] = 0.0;
        re[h] = zr[0] - zi[0];
        im[h] = 0.0;
        for k in 1..=h / 2 {
            let (ar, ai, br, bi) = (zr[k], zi[k], zr[h - k], -zi[h - k]);
            // E = (Z[k] + conj Z[h-k]) / 2, O = (Z[k] - conj Z[h-k]) / 2i, X[k] = E + W^k O, X[h-k] = conj(E - W^k O)
            let (er, ei) = (0.5 * (ar + br), 0.5 * (ai + bi));
            let (or, oi) = (0.5 * (ai - bi), -0.5 * (ar - br));
            let (wr, wi) = (sr[k], si[k]);
            let (tr, ti) = (wr * or - wi * oi, wr * oi + wi * or);
            re[k] = er + tr;
            im[k] = ei + ti;
            re[h - k] = er - tr;
            im[h - k] = -(ei - ti);
        }
    }

    /// The signal of a spectrum (n/2 + 1 bins) into `x` (n samples), times n/2.
    pub fn inverse(&mut self, re: &[f32], im: &[f32], x: &mut [f32]) {
        let h = self.h;
        let (re, im) = (&re[..h + 1], &im[..h + 1]);
        let (sr, si) = (&self.sr[..h / 2 + 1], &self.si[..h / 2 + 1]);
        let (zr, zi) = (&mut self.zr[..h], &mut self.zi[..h]);
        for k in 0..=h / 2 {
            let (ar, ai) = (re[k], im[k]);
            let (br, bi) = (re[h - k], -im[h - k]);
            // E = (X[k] + conj X[h-k]) / 2, W^k O = (X[k] - conj X[h-k]) / 2, Z[k] = E + i O (conjugated for the
            // inverse through the forward transform)
            let (er, ei) = (0.5 * (ar + br), 0.5 * (ai + bi));
            let (dr, di) = (0.5 * (ar - br), 0.5 * (ai - bi));
            let (wr, wi) = (sr[k], -si[k]);
            let (or, oi) = (wr * dr - wi * di, wr * di + wi * dr);
            // Z[k] = E + i O; Z[h-k] = conj(E) + i conj(O)
            zr[k] = er - oi;
            zi[k] = -(ei + or);
            if k != 0 && k != h - k {
                zr[h - k] = er + oi;
                zi[h - k] = -(-ei + or);
            }
        }
        self.complex();
        for ((r, i), p) in self.zr.iter().zip(self.zi.iter()).zip(x[..2 * h].as_chunks_mut::<2>().0) {
            p[0] = *r;
            p[1] = -*i;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_direct_sums_and_comes_back() {
        for n in [16usize, 64, 1024] {
            let x: Vec<f32> = (0..n).map(|i| ((i * 7919 + 3) % 1013) as f32 / 1013.0 - 0.5 + (i as f32 * 0.37).sin()).collect();
            let mut f = RealFft::new(n);
            let (mut re, mut im) = (vec![0.0; n / 2 + 1], vec![0.0; n / 2 + 1]);
            f.forward(&x, &mut re, &mut im);
            for k in 0..=n / 2 {
                let (mut sr, mut si) = (0.0f64, 0.0f64);
                for (j, &v) in x.iter().enumerate() {
                    let a = -2.0 * PI * (k * j) as f64 / n as f64;
                    sr += v as f64 * a.cos();
                    si += v as f64 * a.sin();
                }
                let tol = 1e-4 * n as f64;
                assert!((re[k] as f64 - sr).abs() < tol && (im[k] as f64 - si).abs() < tol, "n {n} bin {k}: {} {} vs {sr} {si}", re[k], im[k]);
            }
            let mut y = vec![0.0; n];
            f.inverse(&re, &im, &mut y);
            for j in 0..n {
                assert!((y[j] / (n / 2) as f32 - x[j]).abs() < 1e-4, "n {n} sample {j}");
            }
        }
    }
}

#[cfg(test)]
mod bench {
    use super::*;

    /// cargo test --release -- --ignored --nocapture fft_speed
    #[test]
    #[ignore]
    fn fft_speed() {
        let n = 8192;
        let mut f = RealFft::new(n);
        let x: Vec<f32> = (0..n).map(|i| (i as f32 * 0.1).sin()).collect();
        let (mut re, mut im) = (vec![0.0; n / 2 + 1], vec![0.0; n / 2 + 1]);
        let mut y = vec![0.0; n];
        let t = std::time::Instant::now();
        for _ in 0..2000 {
            f.forward(&x, &mut re, &mut im);
            f.inverse(&re, &im, &mut y);
        }
        println!("8192 real forward + inverse: {:.1} us", t.elapsed().as_secs_f64() / 2000.0 * 1e6);
        let t = std::time::Instant::now();
        for _ in 0..4000 {
            f.complex();
        }
        println!("4096 complex: {:.1} us", t.elapsed().as_secs_f64() / 4000.0 * 1e6);
        let t = std::time::Instant::now();
        for _ in 0..4000 {
            for i in 0..f.h {
                let j = f.rev[i] as usize;
                if j > i {
                    f.zr.swap(i, j);
                    f.zi.swap(i, j);
                }
            }
        }
        println!("4096 bit reversal: {:.1} us", t.elapsed().as_secs_f64() / 4000.0 * 1e6);
    }
}
