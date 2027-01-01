//! The 32-band synthesis filter of clause C.3.6: 32 subband samples in, 32 PCM samples out.
//!
//! The history is kept as the last sixteen blocks of 32 values, turned round instead of moved along. There is
//! a plain path and an AVX2 one, chosen when the processor has it; the AVX2 path does the same additions and
//! multiplications in the same order (no fused multiply-add), eight outputs at a time, so both give the same
//! bits, which a test checks.

use std::sync::OnceLock;

/// The cosine modulation table of clause C.3.6, the two 16 x 16 parts turned so that a row holds one input's
/// factor for each output.
struct Cos {
    a: [[f32; 16]; 16],
    b: [[f32; 16]; 16],
    /// The factors of the 16 sums and of the 16 differences.
    sum: [f32; 16],
    diff: [f32; 16],
}

fn cos_mod() -> &'static Cos {
    static C: OnceLock<Cos> = OnceLock::new();
    C.get_or_init(|| {
        let pi = std::f64::consts::PI;
        Cos {
            a: std::array::from_fn(|i| std::array::from_fn(|k| ((2 * i + 1) as f64 * (2 * k + 1) as f64 * pi / 64.0).cos() as f32)),
            b: std::array::from_fn(|i| std::array::from_fn(|k| (i as f64 * (2 * k + 1) as f64 * pi / 32.0).cos() as f32)),
            sum: std::array::from_fn(|k| (0.25 / (2.0 * ((2 * k + 1) as f64 * pi / 128.0).cos())) as f32),
            diff: std::array::from_fn(|k| (-0.25 / (2.0 * ((2 * k + 1) as f64 * pi / 128.0).sin())) as f32),
        }
    })
}

/// One channel's synthesis filter.
#[derive(Clone)]
pub struct Qmf {
    /// The history: block `(head + n) % 16` is the one made n calls ago.
    x: [[f32; 32]; 16],
    head: usize,
    /// What the last call left for this one's output.
    z: [f32; 32],
    avx2: bool,
}

impl Qmf {
    pub fn new() -> Qmf {
        #[cfg(target_arch = "x86_64")]
        let avx2 = std::arch::is_x86_feature_detected!("avx2");
        #[cfg(not(target_arch = "x86_64"))]
        let avx2 = false;
        Qmf { x: [[0.0; 32]; 16], head: 0, z: [0.0; 32], avx2 }
    }

    /// 32 subband samples in, 32 PCM samples out.
    pub fn run(&mut self, xin: &[f32; 32], coef: &[f32; 512], out: &mut [f32; 32]) {
        let cm = cos_mod();
        self.head = (self.head + 15) & 15;
        #[cfg(target_arch = "x86_64")]
        if self.avx2 {
            // SAFETY: `avx2` is only set when the processor has it
            unsafe { avx2::run(self, cm, xin, coef, out) };
            return;
        }
        let mut a = [0f32; 16];
        let mut v = [0f32; 16];
        for i in 0..16 {
            let s = xin[2 * i] + xin[2 * i + 1];
            for k in 0..16 {
                a[k] += s * cm.a[i][k];
            }
        }
        for k in 0..16 {
            v[k] = xin[0] * cm.b[0][k];
        }
        for i in 1..16 {
            let s = xin[2 * i] + xin[2 * i - 1];
            for k in 0..16 {
                v[k] += s * cm.b[i][k];
            }
        }
        let new = &mut self.x[self.head];
        for k in 0..16 {
            new[k] = cm.sum[k] * (a[k] + v[k]);
            new[31 - k] = cm.diff[k] * (a[k] - v[k]);
        }
        let (mut lo, mut hi) = ([0f32; 32], [0f32; 32]);
        for t in 0..8 {
            let x = &self.x[(self.head + 2 * t) & 15];
            for i in 0..32 {
                lo[i] += coef[64 * t + i] * (x[i] - x[31 - i]);
                hi[i] += coef[64 * t + 32 + i] * (-x[i] - x[31 - i]);
            }
        }
        for i in 0..32 {
            out[i] = self.z[i] + lo[i];
        }
        self.z = hi;
    }
}

/// The plain path's steps, eight outputs in a register.
#[cfg(target_arch = "x86_64")]
mod avx2 {
    use super::{Cos, Qmf};
    use std::arch::x86_64::*;

    #[target_feature(enable = "avx2")]
    pub unsafe fn run(q: &mut Qmf, cm: &Cos, xin: &[f32; 32], coef: &[f32; 512], out: &mut [f32; 32]) {
        // SAFETY, throughout: every load and store is of 8 floats at an offset of at most 8 into 16, 24 into 32
        // or 504 into 512
        let x = xin.as_ptr();
        let (mut a0, mut a1) = (_mm256_setzero_ps(), _mm256_setzero_ps());
        for i in 0..16 {
            let s = _mm256_set1_ps(*x.add(2 * i) + *x.add(2 * i + 1));
            let row = cm.a[i].as_ptr();
            a0 = _mm256_add_ps(a0, _mm256_mul_ps(s, _mm256_loadu_ps(row)));
            a1 = _mm256_add_ps(a1, _mm256_mul_ps(s, _mm256_loadu_ps(row.add(8))));
        }
        let s = _mm256_set1_ps(xin[0]);
        let mut v0 = _mm256_mul_ps(s, _mm256_loadu_ps(cm.b[0].as_ptr()));
        let mut v1 = _mm256_mul_ps(s, _mm256_loadu_ps(cm.b[0].as_ptr().add(8)));
        for i in 1..16 {
            let s = _mm256_set1_ps(*x.add(2 * i) + *x.add(2 * i - 1));
            let row = cm.b[i].as_ptr();
            v0 = _mm256_add_ps(v0, _mm256_mul_ps(s, _mm256_loadu_ps(row)));
            v1 = _mm256_add_ps(v1, _mm256_mul_ps(s, _mm256_loadu_ps(row.add(8))));
        }
        let back = _mm256_setr_epi32(7, 6, 5, 4, 3, 2, 1, 0);
        let new = q.x[q.head].as_mut_ptr();
        for (half, a, v) in [(0, a0, v0), (8, a1, v1)] {
            let s = _mm256_mul_ps(_mm256_loadu_ps(cm.sum.as_ptr().add(half)), _mm256_add_ps(a, v));
            let d = _mm256_mul_ps(_mm256_loadu_ps(cm.diff.as_ptr().add(half)), _mm256_sub_ps(a, v));
            _mm256_storeu_ps(new.add(half), s);
            _mm256_storeu_ps(new.add(24 - half), _mm256_permutevar8x32_ps(d, back));
        }
        let minus = _mm256_set1_ps(-0.0);
        let mut lo = [_mm256_setzero_ps(); 4];
        let mut hi = [_mm256_setzero_ps(); 4];
        for t in 0..8 {
            let block = q.x[(q.head + 2 * t) & 15].as_ptr();
            let c = coef.as_ptr().add(64 * t);
            for j in 0..4 {
                let fwd = _mm256_loadu_ps(block.add(8 * j));
                let rev = _mm256_permutevar8x32_ps(_mm256_loadu_ps(block.add(24 - 8 * j)), back);
                lo[j] = _mm256_add_ps(lo[j], _mm256_mul_ps(_mm256_loadu_ps(c.add(8 * j)), _mm256_sub_ps(fwd, rev)));
                let neg = _mm256_xor_ps(fwd, minus);
                hi[j] = _mm256_add_ps(hi[j], _mm256_mul_ps(_mm256_loadu_ps(c.add(32 + 8 * j)), _mm256_sub_ps(neg, rev)));
            }
        }
        for j in 0..4 {
            let z = q.z.as_mut_ptr().add(8 * j);
            _mm256_storeu_ps(out.as_mut_ptr().add(8 * j), _mm256_add_ps(_mm256_loadu_ps(z), lo[j]));
            _mm256_storeu_ps(z, hi[j]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Clause C.3.6 as it is written: one sum at a time, over a history that moves along.
    struct Written {
        x: [f32; 512],
        z: [f32; 64],
    }

    impl Written {
        fn run(&mut self, xin: &[f32; 32], coef: &[f32; 512], out: &mut [f32; 32]) {
            let cm = cos_mod();
            let mut a = [0f32; 16];
            for k in 0..16 {
                let mut v = 0.0;
                for i in 0..16 {
                    v += (xin[2 * i] + xin[2 * i + 1]) * cm.a[i][k];
                }
                a[k] = v;
            }
            let (mut s, mut d) = ([0f32; 16], [0f32; 16]);
            for k in 0..16 {
                let mut v = xin[0] * cm.b[0][k];
                for i in 1..16 {
                    v += (xin[2 * i] + xin[2 * i - 1]) * cm.b[i][k];
                }
                s[k] = a[k] + v;
                d[k] = a[k] - v;
            }
            self.x.copy_within(0..480, 32);
            for k in 0..16 {
                self.x[k] = cm.sum[k] * s[k];
                self.x[31 - k] = cm.diff[k] * d[k];
            }
            for i in 0..32 {
                let k = 31 - i;
                let (mut lo, mut hi) = (0f32, 0f32);
                for jj in (0..512).step_by(64) {
                    lo += coef[i + jj] * (self.x[i + jj] - self.x[jj + k]);
                    hi += coef[32 + i + jj] * (-self.x[i + jj] - self.x[jj + k]);
                }
                self.z[i] += lo;
                self.z[32 + i] += hi;
            }
            out.copy_from_slice(&self.z[..32]);
            self.z.copy_within(32..64, 0);
            self.z[32..].fill(0.0);
        }
    }

    /// Both paths give the bits of the filter written out, block after block, so that the history carries
    /// over, with zeros of both signs and empty bands among the inputs, and both filters of the standard.
    #[test]
    fn both_paths_give_the_written_filter_bit_for_bit() {
        let mut seed = 99u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let have = Qmf::new().avx2;
        if !have {
            eprintln!("no AVX2 here: that path is not tested");
        }
        for coef in [&super::super::tables::QMF_PERFECT, &super::super::tables::QMF_LOSSY] {
            let mut written = Written { x: [0.0; 512], z: [0.0; 64] };
            let mut plain = Qmf::new();
            plain.avx2 = false;
            let mut fast = Qmf::new();
            for round in 0..300 {
                let scale = (1u32 << (next() % 24)) as f32;
                let top = next() % 33;
                let xin: [f32; 32] = std::array::from_fn(|n| match next() % 9 {
                    _ if n as u32 >= top || round % 41 == 0 => 0.0,
                    0 => -0.0,
                    _ => (next() as i32 as f32 / 2_147_483_648.0) * scale,
                });
                let (mut w, mut p, mut f) = ([0f32; 32], [0f32; 32], [0f32; 32]);
                written.run(&xin, coef, &mut w);
                plain.run(&xin, coef, &mut p);
                fast.run(&xin, coef, &mut f);
                for n in 0..32 {
                    assert_eq!(p[n].to_bits(), w[n].to_bits(), "round {round}: plain sample {n}");
                    assert_eq!(f[n].to_bits(), w[n].to_bits(), "round {round}: fast sample {n}");
                }
            }
        }
    }
}
