//! The CELT layer of Opus (RFC 6716 section 4.3, with the RFC 8251 fixes), in floating point as the RFC's
//! normative configuration: band energies (coarse Laplace-coded, fine, final bits), time-frequency changes,
//! spreading, dynamic allocation and the bit allocation, PVQ shapes with band splitting, folding and stereo
//! (intensity, mid/side angles, dual stereo), anti-collapse, denormalisation, the inverse MDCT with its
//! overlap, the pitch post-filter and de-emphasis. A lost frame is concealed with shaped noise from the last
//! energies (the simplest conforming concealment; 4.4 leaves the method to the decoder).

use super::range::{ilog, Dec as Ec, BITRES};
use super::tables::*;

const NB_EBANDS: usize = 21;
const OVERLAP: usize = 120;
const SHORT_MDCT: usize = 120;
const MAX_LM: usize = 3;
const DECODE_BUFFER: usize = 2048;
const PREEMPH: f32 = 0.850_006_1;
const SPREAD_NONE: i32 = 0;
const SPREAD_NORMAL: i32 = 2;
const SPREAD_AGGRESSIVE: i32 = 3;
const MAX_FINE_BITS: i32 = 8;
const FINE_OFFSET: i32 = 21;
const QTHETA_OFFSET: i32 = 4;
const QTHETA_OFFSET_TWOPHASE: i32 = 16;
const COMBFILTER_MINPERIOD: i32 = 15;

const TRIM_ICDF: [u8; 11] = [126, 124, 119, 109, 87, 41, 19, 9, 4, 2, 0];
const SPREAD_ICDF: [u8; 4] = [25, 23, 2, 0];
const TAPSET_ICDF: [u8; 3] = [2, 1, 0];
const SMALL_ENERGY_ICDF: [u8; 3] = [2, 1, 0];
const TF_SELECT_TABLE: [[i32; 8]; 4] = [[0, -1, 0, -1, 0, -1, 0, -1], [0, -1, 0, -2, 1, 0, 1, -1], [0, -2, 0, -3, 2, 0, 1, -1], [0, -2, 0, -3, 3, 0, 1, -1]];
const LOG2_FRAC_TABLE: [i32; 24] = [0, 8, 13, 16, 19, 21, 23, 24, 26, 27, 28, 29, 30, 31, 32, 32, 33, 34, 34, 35, 36, 36, 37, 37];
/// Mean band energies (log2 units), the coarse prediction coefficients and their betas (4.3.2.1).
const E_MEANS: [f32; 25] = [
    6.4375, 6.25, 5.75, 5.3125, 5.0625, 4.8125, 4.5, 4.375, 4.875, 4.6875, 4.5625, 4.4375, 4.875, 4.625, 4.3125, 4.5, 4.375, 4.625, 4.75, 4.4375, 3.75, 3.75, 3.75, 3.75, 3.75,
];
const PRED_COEF: [f32; 4] = [29440.0 / 32768.0, 26112.0 / 32768.0, 21248.0 / 32768.0, 16384.0 / 32768.0];
const BETA_COEF: [f32; 4] = [30147.0 / 32768.0, 22282.0 / 32768.0, 12124.0 / 32768.0, 6554.0 / 32768.0];
const BETA_INTRA: f32 = 4915.0 / 32768.0;
const ORDERY: [usize; 30] = [1, 0, 3, 0, 2, 1, 7, 0, 4, 3, 6, 1, 5, 2, 15, 0, 8, 7, 12, 3, 11, 4, 14, 1, 9, 6, 13, 2, 10, 5];
const PI: f32 = std::f32::consts::PI;

#[inline]
fn exp2(x: f32) -> f32 {
    (std::f64::consts::LN_2 * x as f64).exp() as f32
}

#[inline]
fn lcg_rand(seed: u32) -> u32 {
    seed.wrapping_mul(1664525).wrapping_add(1013904223)
}

fn isqrt32(v: u32) -> u32 {
    let mut r = (v as f64).sqrt() as u32;
    while (r as u64) * (r as u64) > v as u64 {
        r -= 1;
    }
    while ((r + 1) as u64) * ((r + 1) as u64) <= v as u64 {
        r += 1;
    }
    r
}

#[inline]
fn frac_mul16(a: i32, b: i32) -> i32 {
    (16384 + (a as i16 as i32) * (b as i16 as i32)) >> 15
}

fn bitexact_cos(x: i32) -> i32 {
    let tmp = (4096 + x * x) >> 13;
    let x2 = tmp;
    let x2 = (32767 - x2) + frac_mul16(x2, -7651 + frac_mul16(x2, 8277 + frac_mul16(-626, x2)));
    1 + x2
}

fn bitexact_log2tan(isin: i32, icos: i32) -> i32 {
    let lc = ilog(icos as u32);
    let ls = ilog(isin as u32);
    let icos = icos << (15 - lc);
    let isin = isin << (15 - ls);
    (ls - lc) * (1 << 11) + frac_mul16(isin, frac_mul16(isin, -2597) + 7932) - frac_mul16(icos, frac_mul16(icos, -2597) + 7932)
}

// ---- the inverse FFT and MDCT ----

#[derive(Clone, Copy, Default)]
struct Cpx {
    r: f32,
    i: f32,
}

struct Fft {
    n: usize,
    factors: Vec<(usize, usize)>,
    tw: Vec<Cpx>,
}

impl Fft {
    fn new(n: usize) -> Fft {
        let mut factors = Vec::new();
        let mut m = n;
        for p in [4usize, 2, 3, 5] {
            while m.is_multiple_of(p) && m > 1 {
                m /= p;
                factors.push((p, m));
            }
        }
        let tw = (0..n)
            .map(|k| {
                let ph = 2.0 * std::f64::consts::PI * k as f64 / n as f64;
                Cpx { r: ph.cos() as f32, i: ph.sin() as f32 }
            })
            .collect();
        Fft { n, factors, tw }
    }

    /// The unscaled inverse DFT (exponent +2 pi i nk / n).
    fn inverse(&self, input: &[Cpx], out: &mut [Cpx]) {
        self.work(out, input, 0, 1, 0);
    }

    fn work(&self, out: &mut [Cpx], input: &[Cpx], at: usize, fstride: usize, stage: usize) {
        let (p, m) = self.factors[stage];
        if m == 1 {
            for q in 0..p {
                out[q] = input[at + q * fstride];
            }
        } else {
            for q in 0..p {
                self.work(&mut out[q * m..(q + 1) * m], input, at + q * fstride, fstride * p, stage + 1);
            }
        }
        // generic radix-p butterflies with twiddles
        let n = self.n;
        let mut scratch = [Cpx::default(); 5];
        for u in 0..m {
            for q in 0..p {
                scratch[q] = out[u + q * m];
            }
            for q1 in 0..p {
                let k = u + q1 * m;
                let mut acc = scratch[0];
                let mut tw = 0usize;
                for s in scratch.iter().take(p).skip(1) {
                    tw += fstride * k;
                    tw %= n;
                    let t = self.tw[tw];
                    acc.r += s.r * t.r - s.i * t.i;
                    acc.i += s.r * t.i + s.i * t.r;
                }
                out[k] = acc;
            }
        }
    }
}

struct Mdct {
    n: usize,
    fft: [Fft; 4],
    trig: Vec<f32>,
}

impl Mdct {
    fn new() -> Mdct {
        let n = 1920usize;
        let trig = (0..=n / 4).map(|i| ((2.0 * PI * i as f32 / n as f32) as f64).cos() as f32).collect();
        Mdct { n, fft: [Fft::new(480), Fft::new(240), Fft::new(120), Fft::new(60)], trig }
    }

    /// The inverse MDCT of `input` (read with `stride`) into `out[..]`: `out` starts (N2 - overlap)/2 before
    /// the first windowed sample, as the reference lays it out; the overlap region is windowed for TDAC.
    fn backward(&self, input: &[f32], in_at: usize, out: &mut [f32], out_at: usize, shift: usize, stride: usize) {
        let n = self.n >> shift;
        let n2 = n >> 1;
        let n4 = n >> 2;
        let t = &self.trig;
        let sine = 2.0 * PI * 0.125 / n as f32;
        let mut f2 = vec![Cpx::default(); n4];
        let mut f = vec![Cpx::default(); n4];
        for i in 0..n4 {
            let x1 = input[in_at + 2 * stride * i];
            let x2 = input[in_at + stride * (n2 - 1) - 2 * stride * i];
            let yr = -(x2 * t[i << shift]) + x1 * t[(n4 - i) << shift];
            let yi = -(x2 * t[(n4 - i) << shift]) - x1 * t[i << shift];
            f2[i] = Cpx { r: yr - yi * sine, i: yi + yr * sine };
        }
        self.fft[shift].inverse(&f2, &mut f);
        for (i, c) in f.iter_mut().enumerate() {
            let (re, im) = (c.r, c.i);
            let yr = re * t[i << shift] - im * t[(n4 - i) << shift];
            let yi = im * t[i << shift] + re * t[(n4 - i) << shift];
            *c = Cpx { r: yr - yi * sine, i: yi + yr * sine };
        }
        // de-shuffle: flat view of f (re, im interleaved)
        let flat = |k: usize| -> f32 {
            let c = f[k >> 1];
            if k & 1 == 0 {
                c.r
            } else {
                c.i
            }
        };
        let mut g = vec![0f32; n2];
        for i in 0..n4 {
            g[2 * i] = -flat(2 * i);
            g[2 * i + 1] = flat(n2 - 1 - 2 * i);
        }
        let w = &WINDOW;
        // out pointer moved back by (N2 - overlap) / 2
        let base = out_at as isize - ((n2 - OVERLAP) >> 1) as isize;
        let o = |k: isize| (base + k) as usize;
        // mirror on both sides for TDAC
        {
            let mut fp1 = n4 as isize - 1;
            let mut xp1 = n2 as isize - 1;
            let mut yp1 = n4 as isize - (OVERLAP / 2) as isize;
            let mut wp1 = 0usize;
            let mut wp2 = OVERLAP - 1;
            let mut i = 0;
            while i < n4 - OVERLAP / 2 {
                out[o(xp1)] = g[fp1 as usize];
                xp1 -= 1;
                fp1 -= 1;
                i += 1;
            }
            while i < n4 {
                let x1 = g[fp1 as usize];
                fp1 -= 1;
                out[o(yp1)] += -(w[wp1] * x1);
                out[o(xp1)] += w[wp2] * x1;
                yp1 += 1;
                xp1 -= 1;
                wp1 += 1;
                wp2 = wp2.wrapping_sub(1);
                i += 1;
            }
        }
        {
            let mut fp2 = n4;
            let mut xp2 = n2 as isize;
            let mut yp2 = n as isize - 1 - (n4 - OVERLAP / 2) as isize;
            let mut wp1 = 0usize;
            let mut wp2 = OVERLAP - 1;
            let mut i = 0;
            while i < n4 - OVERLAP / 2 {
                out[o(xp2)] = g[fp2];
                xp2 += 1;
                fp2 += 1;
                i += 1;
            }
            while i < n4 {
                let x2 = g[fp2];
                fp2 += 1;
                out[o(yp2)] = w[wp1] * x2;
                out[o(xp2)] = w[wp2] * x2;
                yp2 -= 1;
                xp2 += 1;
                wp1 += 1;
                wp2 = wp2.wrapping_sub(1);
                i += 1;
            }
        }
    }
}

// ---- the pulse cache and allocation (4.3.3) ----

fn cache_row(lm1: usize, band: usize) -> &'static [u8] {
    let i = CACHE_INDEX[lm1 * NB_EBANDS + band];
    &CACHE_BITS[i.max(0) as usize..]
}

fn get_pulses(i: i32) -> i32 {
    if i < 8 {
        i
    } else {
        (8 + (i & 7)) << ((i >> 3) - 1)
    }
}

fn bits2pulses(band: usize, lm: i32, bits: i32) -> i32 {
    let cache = cache_row((lm + 1) as usize, band);
    let mut lo = 0i32;
    let mut hi = cache[0] as i32;
    let bits = bits - 1;
    for _ in 0..6 {
        let mid = (lo + hi + 1) >> 1;
        if cache[mid as usize] as i32 >= bits {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    let lo_bits = if lo == 0 { -1 } else { cache[lo as usize] as i32 };
    if bits - lo_bits <= cache[hi as usize] as i32 - bits {
        lo
    } else {
        hi
    }
}

fn pulses2bits(band: usize, lm: i32, pulses: i32) -> i32 {
    let cache = cache_row((lm + 1) as usize, band);
    if pulses == 0 {
        0
    } else {
        cache[pulses as usize] as i32 + 1
    }
}

struct Alloc {
    pulses: [i32; NB_EBANDS],
    fine_quant: [i32; NB_EBANDS],
    fine_priority: [i32; NB_EBANDS],
    intensity: usize,
    dual_stereo: bool,
    balance: i32,
    coded_bands: usize,
}

#[allow(clippy::too_many_arguments)]
fn compute_allocation(start: usize, end: usize, offsets: &[i32; NB_EBANDS], cap: &[i32; NB_EBANDS], alloc_trim: i32, total: i32, c: i32, lm: i32, ec: &mut Ec) -> Alloc {
    let eb = &EBANDS;
    let mut total = total.max(0);
    let len = NB_EBANDS;
    let mut skip_start = start;
    let skip_rsv = if total >= 1 << BITRES { 1 << BITRES } else { 0 };
    total -= skip_rsv;
    let mut intensity_rsv = 0;
    let mut dual_stereo_rsv = 0;
    if c == 2 {
        intensity_rsv = LOG2_FRAC_TABLE[end - start];
        if intensity_rsv > total {
            intensity_rsv = 0;
        } else {
            total -= intensity_rsv;
            dual_stereo_rsv = if total >= 1 << BITRES { 1 << BITRES } else { 0 };
            total -= dual_stereo_rsv;
        }
    }
    let mut thresh = [0i32; NB_EBANDS];
    let mut trim_offset = [0i32; NB_EBANDS];
    for j in start..end {
        let w = eb[j + 1] - eb[j];
        thresh[j] = (c << BITRES).max(((3 * w) << lm << BITRES) >> 4);
        trim_offset[j] = (c * w * (alloc_trim - 5 - lm) * (end as i32 - j as i32 - 1) * (1 << (lm + BITRES))) >> 6;
        if w << lm == 1 {
            trim_offset[j] -= c << BITRES;
        }
    }
    let mut lo = 1i32;
    let mut hi = 11 - 1;
    loop {
        let mut done = false;
        let mut psum = 0;
        let mid = (lo + hi) >> 1;
        for j in (start..end).rev() {
            let n = eb[j + 1] - eb[j];
            let mut bitsj = ((c * n * BAND_ALLOCATION[mid as usize][j]) << lm) >> 2;
            if bitsj > 0 {
                bitsj = (bitsj + trim_offset[j]).max(0);
            }
            bitsj += offsets[j];
            if bitsj >= thresh[j] || done {
                done = true;
                psum += bitsj.min(cap[j]);
            } else if bitsj >= c << BITRES {
                psum += c << BITRES;
            }
        }
        if psum > total {
            hi = mid - 1;
        } else {
            lo = mid + 1;
        }
        if lo > hi {
            break;
        }
    }
    hi = lo;
    lo -= 1;
    let mut bits1 = [0i32; NB_EBANDS];
    let mut bits2 = [0i32; NB_EBANDS];
    for j in start..end {
        let n = eb[j + 1] - eb[j];
        let mut b1 = ((c * n * BAND_ALLOCATION[lo as usize][j]) << lm) >> 2;
        let mut b2 = if hi >= 11 { cap[j] } else { ((c * n * BAND_ALLOCATION[hi as usize][j]) << lm) >> 2 };
        if b1 > 0 {
            b1 = (b1 + trim_offset[j]).max(0);
        }
        if b2 > 0 {
            b2 = (b2 + trim_offset[j]).max(0);
        }
        if lo > 0 {
            b1 += offsets[j];
        }
        b2 += offsets[j];
        if offsets[j] > 0 {
            skip_start = j;
        }
        b2 = (b2 - b1).max(0);
        bits1[j] = b1;
        bits2[j] = b2;
    }
    let _ = len;
    interp_bits2pulses(start, end, skip_start, &bits1, &bits2, &thresh, cap, total, skip_rsv, intensity_rsv, dual_stereo_rsv, c, lm, ec)
}

#[allow(clippy::too_many_arguments)]
fn interp_bits2pulses(
    start: usize,
    end: usize,
    skip_start: usize,
    bits1: &[i32; NB_EBANDS],
    bits2: &[i32; NB_EBANDS],
    thresh: &[i32; NB_EBANDS],
    cap: &[i32; NB_EBANDS],
    mut total: i32,
    skip_rsv: i32,
    mut intensity_rsv: i32,
    mut dual_stereo_rsv: i32,
    c: i32,
    lm: i32,
    ec: &mut Ec,
) -> Alloc {
    let eb = &EBANDS;
    let alloc_floor = c << BITRES;
    let stereo = (c > 1) as i32;
    let log_m = lm << BITRES;
    let mut lo = 0;
    let mut hi = 1 << 6;
    for _ in 0..6 {
        let mid = (lo + hi) >> 1;
        let mut psum = 0;
        let mut done = false;
        for j in (start..end).rev() {
            let tmp = bits1[j] + ((mid * bits2[j]) >> 6);
            if tmp >= thresh[j] || done {
                done = true;
                psum += tmp.min(cap[j]);
            } else if tmp >= alloc_floor {
                psum += alloc_floor;
            }
        }
        if psum > total {
            hi = mid;
        } else {
            lo = mid;
        }
    }
    let mut psum = 0;
    let mut done = false;
    let mut bits = [0i32; NB_EBANDS];
    for j in (start..end).rev() {
        let mut tmp = bits1[j] + ((lo * bits2[j]) >> 6);
        if tmp < thresh[j] && !done {
            tmp = if tmp >= alloc_floor { alloc_floor } else { 0 };
        } else {
            done = true;
        }
        tmp = tmp.min(cap[j]);
        bits[j] = tmp;
        psum += tmp;
    }
    let mut coded_bands = end;
    loop {
        let j = coded_bands - 1;
        if j <= skip_start {
            total += skip_rsv;
            break;
        }
        let mut left = total - psum;
        let percoeff = left / (eb[coded_bands] - eb[start]);
        left -= (eb[coded_bands] - eb[start]) * percoeff;
        let rem = (left - (eb[j] - eb[start])).max(0);
        let band_width = eb[coded_bands] - eb[j];
        let mut band_bits = bits[j] + percoeff * band_width + rem;
        if band_bits >= thresh[j].max(alloc_floor + (1 << BITRES)) {
            if ec.bit_logp(1) {
                break;
            }
            psum += 1 << BITRES;
            band_bits -= 1 << BITRES;
        }
        psum -= bits[j] + intensity_rsv;
        if intensity_rsv > 0 {
            intensity_rsv = LOG2_FRAC_TABLE[j - start];
        }
        psum += intensity_rsv;
        if band_bits >= alloc_floor {
            psum += alloc_floor;
            bits[j] = alloc_floor;
        } else {
            bits[j] = 0;
        }
        coded_bands -= 1;
    }
    let mut intensity = 0usize;
    if intensity_rsv > 0 {
        intensity = start + ec.uint((coded_bands + 1 - start) as u32) as usize;
    }
    if intensity <= start {
        total += dual_stereo_rsv;
        dual_stereo_rsv = 0;
    }
    let dual_stereo = if dual_stereo_rsv > 0 { ec.bit_logp(1) } else { false };
    let mut left = total - psum;
    let percoeff = left / (eb[coded_bands] - eb[start]);
    left -= (eb[coded_bands] - eb[start]) * percoeff;
    for j in start..coded_bands {
        bits[j] += percoeff * (eb[j + 1] - eb[j]);
    }
    for j in start..coded_bands {
        let tmp = left.min(eb[j + 1] - eb[j]);
        bits[j] += tmp;
        left -= tmp;
    }
    let mut ebits = [0i32; NB_EBANDS];
    let mut fine_priority = [0i32; NB_EBANDS];
    let mut balance = 0;
    let mut j = start;
    while j < coded_bands {
        let n0 = eb[j + 1] - eb[j];
        let n = n0 << lm;
        bits[j] += balance;
        let mut excess;
        if n > 1 {
            excess = (bits[j] - cap[j]).max(0);
            bits[j] -= excess;
            let den = c * n + if c == 2 && n > 2 && !dual_stereo && j < intensity { 1 } else { 0 };
            let nclogn = den * (LOG_N[j] + log_m);
            let mut offset = (nclogn >> 1) - den * FINE_OFFSET;
            if n == 2 {
                offset += den << BITRES >> 2;
            }
            if bits[j] + offset < (den * 2) << BITRES {
                offset += nclogn >> 2;
            } else if bits[j] + offset < (den * 3) << BITRES {
                offset += nclogn >> 3;
            }
            ebits[j] = ((bits[j] + offset + (den << (BITRES - 1))) / (den << BITRES)).max(0);
            if c * ebits[j] > (bits[j] >> BITRES) {
                ebits[j] = bits[j] >> stereo >> BITRES;
            }
            ebits[j] = ebits[j].min(MAX_FINE_BITS);
            fine_priority[j] = (ebits[j] * (den << BITRES) >= bits[j] + offset) as i32;
            bits[j] -= (c * ebits[j]) << BITRES;
        } else {
            excess = (bits[j] - (c << BITRES)).max(0);
            bits[j] -= excess;
            ebits[j] = 0;
            fine_priority[j] = 1;
        }
        if excess > 0 {
            let extra_fine = (excess >> (stereo + BITRES)).min(MAX_FINE_BITS - ebits[j]);
            ebits[j] += extra_fine;
            let extra_bits = (extra_fine * c) << BITRES;
            fine_priority[j] = (extra_bits >= excess - balance) as i32;
            excess -= extra_bits;
        }
        balance = excess;
        j += 1;
    }
    while j < end {
        ebits[j] = bits[j] >> stereo >> BITRES;
        bits[j] = 0;
        fine_priority[j] = (ebits[j] < 1) as i32;
        j += 1;
    }
    Alloc { pulses: bits, fine_quant: ebits, fine_priority, intensity, dual_stereo, balance, coded_bands }
}

// ---- PVQ (4.3.4) ----

fn decode_pulses(y: &mut [i32], n: usize, k: i32, ec: &mut Ec) {
    let k = k as usize;
    let mut u = vec![0u32; k + 2];
    // U(n, 0..k+1) and V(n, k)
    u[0] = 0;
    u[1] = 1;
    for (kk, v) in u.iter_mut().enumerate().skip(2) {
        *v = ((kk as u32) << 1) - 1;
    }
    for _ in 2..n {
        // next row: u[j] = u[j] + u[j-1] + u0, starting with u0 = 1
        let len = k + 1;
        let row = &mut u[1..];
        let mut ui0 = 1u32;
        let mut j = 1;
        while j < len {
            let ui1 = row[j].wrapping_add(row[j - 1]).wrapping_add(ui0);
            row[j - 1] = ui0;
            ui0 = ui1;
            j += 1;
        }
        row[j - 1] = ui0;
    }
    let total = u[k].wrapping_add(u[k + 1]);
    let mut i = ec.uint(total.max(2));
    let mut kk = k;
    for v in y.iter_mut().take(n) {
        let mut p = u[kk + 1];
        let s = if i >= p { -1i32 } else { 0 };
        if s != 0 {
            i -= p;
        }
        let yj = kk as i32;
        p = u[kk];
        while p > i && kk > 0 {
            kk -= 1;
            p = u[kk];
        }
        i -= p;
        let yj = yj - kk as i32;
        *v = (yj + s) ^ s;
        // previous row: u[j-1] = u[j] - u[j-1] - u0 (u0 = 0)
        let len = kk + 2;
        let mut ui0 = 0u32;
        let mut j = 1;
        while j < len {
            let ui1 = u[j].wrapping_sub(u[j - 1]).wrapping_sub(ui0);
            u[j - 1] = ui0;
            ui0 = ui1;
            j += 1;
        }
        u[j - 1] = ui0;
    }
}

fn exp_rotation1(x: &mut [f32], len: usize, stride: usize, c: f32, s: f32) {
    if len <= stride {
        return;
    }
    for i in 0..len - stride {
        let x1 = x[i];
        let x2 = x[i + stride];
        x[i + stride] = c * x2 + s * x1;
        x[i] = c * x1 - s * x2;
    }
    if len < 2 * stride + 1 {
        return;
    }
    for i in (0..=len - 2 * stride - 1).rev() {
        let x1 = x[i];
        let x2 = x[i + stride];
        x[i + stride] = c * x2 + s * x1;
        x[i] = c * x1 - s * x2;
    }
}

fn exp_rotation(x: &mut [f32], len: usize, dir: i32, stride: usize, k: i32, spread: i32) {
    const FACTOR: [i32; 3] = [15, 10, 5];
    if 2 * k >= len as i32 || spread == SPREAD_NONE {
        return;
    }
    let factor = FACTOR[(spread - 1) as usize];
    let gain = len as f32 / (len as i32 + factor * k) as f32;
    let theta = 0.5 * (gain * gain);
    let c = ((0.5 * PI * theta) as f64).cos() as f32;
    let s = ((0.5 * PI * (1.0 - theta)) as f64).cos() as f32;
    let mut stride2 = 0;
    if len >= 8 * stride {
        stride2 = 1;
        while (stride2 * stride2 + stride2) * stride + (stride >> 2) < len {
            stride2 += 1;
        }
    }
    let l = len / stride;
    for i in 0..stride {
        let xs = &mut x[i * l..(i + 1) * l];
        if dir < 0 {
            if stride2 > 0 {
                exp_rotation1(xs, l, stride2, s, c);
            }
            exp_rotation1(xs, l, 1, c, s);
        } else {
            exp_rotation1(xs, l, 1, c, -s);
            if stride2 > 0 {
                exp_rotation1(xs, l, stride2, s, -c);
            }
        }
    }
}

fn renormalise(x: &mut [f32], gain: f32) {
    // summed from the epsilon up, in the reference's order
    let e = x.iter().fold(1e-15f32, |e, v| e + v * v);
    let g = (1.0 / (e as f64).sqrt() as f32) * gain;
    for v in x.iter_mut() {
        *v *= g;
    }
}

fn alg_unquant(x: &mut [f32], n: usize, k: i32, spread: i32, b: usize, ec: &mut Ec, gain: f32) -> u32 {
    let mut iy = [0i32; 176];
    decode_pulses(&mut iy, n, k, ec);
    let mut ryy = 0f32;
    for &v in &iy[..n] {
        ryy += (v * v) as f32;
    }
    let g = (1.0 / (ryy as f64).sqrt() as f32) * gain;
    for i in 0..n {
        x[i] = g * iy[i] as f32;
    }
    exp_rotation(x, n, -1, b, k, spread);
    if b <= 1 {
        return 1;
    }
    let n0 = n / b;
    let mut mask = 0u32;
    for i in 0..b {
        if iy[i * n0..(i + 1) * n0].iter().any(|&v| v != 0) {
            mask |= 1 << i;
        }
    }
    mask
}

fn haar1(x: &mut [f32], n0: usize, stride: usize) {
    let n0 = n0 >> 1;
    let r = std::f32::consts::FRAC_1_SQRT_2;
    for i in 0..stride {
        for j in 0..n0 {
            let t1 = r * x[stride * 2 * j + i];
            let t2 = r * x[stride * (2 * j + 1) + i];
            x[stride * 2 * j + i] = t1 + t2;
            x[stride * (2 * j + 1) + i] = t1 - t2;
        }
    }
}

fn deinterleave_hadamard(x: &mut [f32], n0: usize, stride: usize, hadamard: bool) {
    let n = n0 * stride;
    let mut tmp = [0f32; 176];
    if hadamard {
        let ord = &ORDERY[stride - 2..];
        for i in 0..stride {
            for j in 0..n0 {
                tmp[ord[i] * n0 + j] = x[j * stride + i];
            }
        }
    } else {
        for i in 0..stride {
            for j in 0..n0 {
                tmp[i * n0 + j] = x[j * stride + i];
            }
        }
    }
    x[..n].copy_from_slice(&tmp[..n]);
}

fn interleave_hadamard(x: &mut [f32], n0: usize, stride: usize, hadamard: bool) {
    let n = n0 * stride;
    let mut tmp = [0f32; 176];
    if hadamard {
        let ord = &ORDERY[stride - 2..];
        for i in 0..stride {
            for j in 0..n0 {
                tmp[j * stride + i] = x[ord[i] * n0 + j];
            }
        }
    } else {
        for i in 0..stride {
            for j in 0..n0 {
                tmp[j * stride + i] = x[i * n0 + j];
            }
        }
    }
    x[..n].copy_from_slice(&tmp[..n]);
}

fn compute_qn(n: i32, b: i32, offset: i32, pulse_cap: i32, stereo: bool) -> i32 {
    const EXP2_TABLE8: [i32; 8] = [16384, 17866, 19483, 21247, 23170, 25267, 27554, 30048];
    let mut n2 = 2 * n - 1;
    if stereo && n == 2 {
        n2 -= 1;
    }
    let mut qb = (b - pulse_cap - (4 << BITRES)).min((b + n2 * offset) / n2);
    qb = qb.min(8 << BITRES);
    if qb < (1 << BITRES >> 1) {
        1
    } else {
        let qn = EXP2_TABLE8[(qb & 7) as usize] >> (14 - (qb >> BITRES));
        (qn + 1) >> 1 << 1
    }
}

fn stereo_merge(x: &mut [f32], y: &mut [f32], mid: f32, n: usize) {
    let mut xp = 0f32;
    let mut side = 0f32;
    for j in 0..n {
        xp += x[j] * y[j];
        side += y[j] * y[j];
    }
    xp *= mid;
    let mid2 = mid;
    let el = mid2 * mid2 + side - 2.0 * xp;
    let er = mid2 * mid2 + side + 2.0 * xp;
    if er < 6e-4 || el < 6e-4 {
        y[..n].copy_from_slice(&x[..n]);
        return;
    }
    let lgain = 1.0 / (el as f64).sqrt() as f32;
    let rgain = 1.0 / (er as f64).sqrt() as f32;
    for j in 0..n {
        let l = mid * x[j];
        let r = y[j];
        x[j] = lgain * (l - r);
        y[j] = rgain * (l + r);
    }
}

struct Bands<'a, 'b> {
    ec: &'a mut Ec<'b>,
    remaining_bits: i32,
    seed: u32,
    spread: i32,
    intensity: usize,
    tf_change: i32,
    band: usize,
    /// RFC 8251 section 10: the 180-degree phase shift of intensity stereo left out.
    no_inv: bool,
}

impl Bands<'_, '_> {
    /// One band (or part of one) of 4.3.4: split in two with an angle while the bits allow, else a PVQ
    /// shape, folded or noise when it gets no pulses. `y` is the second channel of a stereo band.
    #[allow(clippy::too_many_arguments)]
    fn quant_band(&mut self, x: &mut [f32], y: Option<&mut [f32]>, n: usize, mut b: i32, bb_in: usize, lowband: Option<&mut [f32]>, lm_in: i32, mut lowband_out: Option<&mut [f32]>, level: i32, gain: f32, fill_in: u32) -> u32 {
        let i = self.band;
        let stereo = y.is_some();
        if n == 1 {
            let sign = |s: &mut Self| {
                let mut v = 0;
                if s.remaining_bits >= 1 << BITRES {
                    v = s.ec.bits(1);
                    s.remaining_bits -= 1 << BITRES;
                }
                if v != 0 {
                    -1.0
                } else {
                    1.0
                }
            };
            x[0] = sign(self);
            if let Some(y) = y {
                y[0] = sign(self);
            }
            if let Some(lo) = lowband_out {
                lo[0] = x[0];
            }
            return 1;
        }
        let n0 = n;
        let long_blocks = bb_in == 1;
        let mut bb = bb_in;
        let mut n_b = n / bb;
        let mut fill = fill_in;
        let mut lowband = lowband;
        let mut recombine = 0usize;
        let mut time_divide = 0;
        let mut tf_change = self.tf_change;
        if !stereo && level == 0 {
            if tf_change > 0 {
                recombine = tf_change as usize;
            }
            for k in 0..recombine {
                const BIT_INTERLEAVE: [u32; 16] = [0, 1, 1, 1, 2, 3, 3, 3, 2, 3, 3, 3, 2, 3, 3, 3];
                if let Some(lb) = lowband.as_deref_mut() {
                    haar1(lb, n >> k, 1 << k);
                }
                fill = BIT_INTERLEAVE[(fill & 0xF) as usize] | BIT_INTERLEAVE[((fill >> 4) & 0xF) as usize] << 2;
            }
            bb >>= recombine;
            n_b <<= recombine;
            while n_b & 1 == 0 && tf_change < 0 {
                if let Some(lb) = lowband.as_deref_mut() {
                    haar1(lb, n_b, bb);
                }
                fill |= fill << bb;
                bb <<= 1;
                n_b >>= 1;
                time_divide += 1;
                tf_change += 1;
            }
            if bb > 1 {
                if let Some(lb) = lowband.as_deref_mut() {
                    deinterleave_hadamard(lb, n_b >> recombine, bb << recombine, long_blocks);
                }
            }
        }
        let b0 = bb;
        let n_b0 = n_b;
        let cache = cache_row((lm_in + 1) as usize, i);
        let mono_split = !stereo && lm_in != -1 && b > cache[cache[0] as usize] as i32 + 12 && n > 2;
        let mut cm: u32;
        if stereo || mono_split {
            let mut n = n;
            let mut lm = lm_in;
            if mono_split {
                n >>= 1;
                lm -= 1;
                if bb == 1 {
                    fill = (fill & 1) | (fill << 1);
                }
                bb = (bb + 1) >> 1;
            }
            let (xa, ya): (&mut [f32], &mut [f32]) = match y {
                Some(y) => (&mut *x, y),
                None => x.split_at_mut(n),
            };
            let pulse_cap = LOG_N[i] + lm * (1 << BITRES);
            let offset = (pulse_cap >> 1) - if stereo && n == 2 { QTHETA_OFFSET_TWOPHASE } else { QTHETA_OFFSET };
            let mut qn = compute_qn(n as i32, b, offset, pulse_cap, stereo);
            if stereo && i >= self.intensity {
                qn = 1;
            }
            let tell = self.ec.tell_frac();
            let mut itheta: i32 = 0;
            let mut inv = false;
            if qn != 1 {
                if stereo && n > 2 {
                    let p0 = 3;
                    let x0 = qn / 2;
                    let ft = p0 * (x0 + 1) + x0;
                    let fs = self.ec.decode(ft as u32) as i32;
                    let xv = if fs < (x0 + 1) * p0 { fs / p0 } else { x0 + 1 + (fs - (x0 + 1) * p0) };
                    let (fl, fh) = if xv <= x0 { (p0 * xv, p0 * (xv + 1)) } else { ((xv - 1 - x0) + (x0 + 1) * p0, (xv - x0) + (x0 + 1) * p0) };
                    self.ec.update(fl as u32, fh as u32, ft as u32);
                    itheta = xv;
                } else if b0 > 1 || stereo {
                    itheta = self.ec.uint((qn + 1) as u32) as i32;
                } else {
                    let ft = ((qn >> 1) + 1) * ((qn >> 1) + 1);
                    let fm = self.ec.decode(ft as u32) as i32;
                    let (fl, fs);
                    if fm < (((qn >> 1) * ((qn >> 1) + 1)) >> 1) {
                        itheta = (isqrt32(8 * fm as u32 + 1) as i32 - 1) >> 1;
                        fs = itheta + 1;
                        fl = (itheta * (itheta + 1)) >> 1;
                    } else {
                        itheta = (2 * (qn + 1) - isqrt32(8 * (ft - fm - 1) as u32 + 1) as i32) >> 1;
                        fs = qn + 1 - itheta;
                        fl = ft - (((qn + 1 - itheta) * (qn + 2 - itheta)) >> 1);
                    }
                    self.ec.update(fl as u32, (fl + fs) as u32, ft as u32);
                }
                itheta = itheta * 16384 / qn;
            } else if stereo {
                inv = if b > 2 << BITRES && self.remaining_bits > 2 << BITRES { self.ec.bit_logp(2) } else { false };
                itheta = 0;
            }
            let qalloc = self.ec.tell_frac() - tell;
            b -= qalloc;
            let orig_fill = fill;
            let (imid, iside, mut delta);
            if itheta == 0 {
                imid = 32767;
                iside = 0;
                fill &= (1 << bb) - 1;
                delta = -16384;
            } else if itheta == 16384 {
                imid = 0;
                iside = 32767;
                fill &= ((1 << bb) - 1) << bb;
                delta = 16384;
            } else {
                imid = bitexact_cos(itheta);
                iside = bitexact_cos(16384 - itheta);
                delta = frac_mul16(((n as i32) - 1) << 7, bitexact_log2tan(iside, imid));
            }
            let mid = (1.0 / 32768.0) * imid as f32;
            let side = (1.0 / 32768.0) * iside as f32;
            if n == 2 && stereo {
                let mut mbits = b;
                let mut sbits = 0;
                if itheta != 0 && itheta != 16384 {
                    sbits = 1 << BITRES;
                }
                mbits -= sbits;
                let c = itheta > 8192;
                self.remaining_bits -= qalloc + sbits;
                let mut sign = 0;
                if sbits != 0 {
                    sign = self.ec.bits(1) as i32;
                }
                let sign = (1 - 2 * sign) as f32;
                {
                    let (x2, y2): (&mut [f32], &mut [f32]) = if c { (&mut *ya, &mut *xa) } else { (&mut *xa, &mut *ya) };
                    cm = self.quant_band(x2, None, n, mbits, bb, lowband, lm, lowband_out.take(), level, gain, orig_fill);
                    y2[0] = -sign * x2[1];
                    y2[1] = sign * x2[0];
                }
                xa[0] *= mid;
                xa[1] *= mid;
                ya[0] *= side;
                ya[1] *= side;
                let t = xa[0];
                xa[0] = t - ya[0];
                ya[0] += t;
                let t = xa[1];
                xa[1] = t - ya[1];
                ya[1] += t;
            } else {
                if b0 > 1 && !stereo && (itheta & 0x3fff) != 0 {
                    if itheta > 8192 {
                        delta -= delta >> (4 - lm);
                    } else {
                        delta = 0.min(delta + ((n as i32) << BITRES >> (5 - lm)));
                    }
                }
                let mut mbits = 0.max(b.min((b - delta) / 2));
                let mut sbits = b - mbits;
                self.remaining_bits -= qalloc;
                let (lb1, lb2): (Option<&mut [f32]>, Option<&mut [f32]>) = match lowband {
                    Some(lb) if !stereo => {
                        let (a, c) = lb.split_at_mut(n);
                        (Some(a), Some(c))
                    }
                    other => (other, None),
                };
                let (next_out, next_level) = if stereo { (lowband_out.take(), 0) } else { (None, level + 1) };
                let shift = if stereo { 0 } else { (b0 >> 1) as u32 };
                let g_mid = if stereo { 1.0 } else { gain * mid };
                let mut rebalance = self.remaining_bits;
                if mbits >= sbits {
                    cm = self.quant_band(xa, None, n, mbits, bb, lb1, lm, next_out, next_level, g_mid, fill);
                    rebalance = mbits - (rebalance - self.remaining_bits);
                    if rebalance > 3 << BITRES && itheta != 0 {
                        sbits += rebalance - (3 << BITRES);
                    }
                    cm |= self.quant_band(ya, None, n, sbits, bb, lb2, lm, None, next_level, gain * side, fill >> bb) << shift;
                } else {
                    cm = self.quant_band(ya, None, n, sbits, bb, lb2, lm, None, next_level, gain * side, fill >> bb) << shift;
                    rebalance = sbits - (rebalance - self.remaining_bits);
                    if rebalance > 3 << BITRES && itheta != 16384 {
                        mbits += rebalance - (3 << BITRES);
                    }
                    cm |= self.quant_band(xa, None, n, mbits, bb, lb1, lm, next_out, next_level, g_mid, fill);
                }
            }
            if stereo {
                if n != 2 {
                    stereo_merge(xa, ya, mid, n);
                }
                if inv && !self.no_inv {
                    for v in ya[..n].iter_mut() {
                        *v = -*v;
                    }
                }
                return cm;
            }
        } else {
            // the basic no-split case
            let mut q = bits2pulses(i, lm_in, b);
            let mut curr_bits = pulses2bits(i, lm_in, q);
            self.remaining_bits -= curr_bits;
            while self.remaining_bits < 0 && q > 0 {
                self.remaining_bits += curr_bits;
                q -= 1;
                curr_bits = pulses2bits(i, lm_in, q);
                self.remaining_bits -= curr_bits;
            }
            cm = 0;
            if q != 0 {
                let k = get_pulses(q);
                cm = alg_unquant(x, n, k, self.spread, bb, self.ec, gain);
            } else {
                let cm_mask = ((1u64 << bb) - 1) as u32;
                fill &= cm_mask;
                if fill == 0 {
                    x[..n].fill(0.0);
                } else {
                    match lowband.as_deref() {
                        None => {
                            for v in x[..n].iter_mut() {
                                self.seed = lcg_rand(self.seed);
                                *v = ((self.seed as i32) >> 20) as f32;
                            }
                            cm = cm_mask;
                        }
                        Some(lb) => {
                            for j in 0..n {
                                self.seed = lcg_rand(self.seed);
                                let tmp = if self.seed & 0x8000 != 0 { 1.0 / 256.0 } else { -1.0 / 256.0 };
                                x[j] = lb[j] + tmp;
                            }
                            cm = fill;
                        }
                    }
                    renormalise(&mut x[..n], gain);
                }
            }
        }
        if level != 0 {
            return cm;
        }
        // mono, level 0: undo the reorganisation, then keep the result as a folding source
        if b0 > 1 {
            interleave_hadamard(x, n_b0 >> recombine, b0 << recombine, long_blocks);
        }
        let mut n_b = n_b0;
        let mut bb = b0;
        for _ in 0..time_divide {
            bb >>= 1;
            n_b <<= 1;
            cm |= cm >> bb;
            haar1(x, n_b, bb);
        }
        for k in 0..recombine {
            const BIT_DEINTERLEAVE: [u32; 16] = [0x00, 0x03, 0x0C, 0x0F, 0x30, 0x33, 0x3C, 0x3F, 0xC0, 0xC3, 0xCC, 0xCF, 0xF0, 0xF3, 0xFC, 0xFF];
            cm = BIT_DEINTERLEAVE[(cm & 0xF) as usize];
            haar1(x, n0 >> k, 1 << k);
        }
        bb <<= recombine;
        if let Some(lo) = lowband_out {
            let g = (n0 as f64).sqrt() as f32;
            for j in 0..n0 {
                lo[j] = g * x[j];
            }
        }
        cm & ((1u64 << bb) - 1) as u32
    }
}

// ---- the decoder ----

pub struct Celt {
    mdct: Mdct,
    pub channels: usize,
    pub stream_channels: usize,
    pub start: usize,
    pub end: usize,
    rng: u32,
    loss_count: i32,
    postfilter_period: i32,
    postfilter_period_old: i32,
    postfilter_gain: f32,
    postfilter_gain_old: f32,
    postfilter_tapset: i32,
    postfilter_tapset_old: i32,
    preemph_mem: [f32; 2],
    decode_mem: [Vec<f32>; 2],
    old_band_e: [f32; 2 * NB_EBANDS],
    old_log_e: [f32; 2 * NB_EBANDS],
    old_log_e2: [f32; 2 * NB_EBANDS],
    background_log_e: [f32; 2 * NB_EBANDS],
    /// Test-only: 1 leaves the inter-frame prediction out of the coarse energy (a control that must fail the
    /// comparison).
    pub broken: u8,
    /// RFC 8251 section 10: intensity stereo's 180-degree phase shift is not applied (it cancels in a mono
    /// downmix). Kept across resets.
    pub no_phase_inversion: bool,
}

impl Celt {
    pub fn new(channels: usize) -> Celt {
        let mut c = Celt {
            mdct: Mdct::new(),
            channels,
            stream_channels: channels,
            start: 0,
            end: NB_EBANDS,
            rng: 0,
            loss_count: 0,
            postfilter_period: 0,
            postfilter_period_old: 0,
            postfilter_gain: 0.0,
            postfilter_gain_old: 0.0,
            postfilter_tapset: 0,
            postfilter_tapset_old: 0,
            preemph_mem: [0.0; 2],
            decode_mem: [vec![0.0; DECODE_BUFFER + OVERLAP], vec![0.0; DECODE_BUFFER + OVERLAP]],
            old_band_e: [0.0; 2 * NB_EBANDS],
            old_log_e: [0.0; 2 * NB_EBANDS],
            old_log_e2: [0.0; 2 * NB_EBANDS],
            background_log_e: [0.0; 2 * NB_EBANDS],
            broken: 0,
            no_phase_inversion: false,
        };
        c.reset();
        c
    }

    /// OPUS_RESET_STATE: everything from the range state on is cleared; the log energies start at -28.
    pub fn reset(&mut self) {
        self.rng = 0;
        self.loss_count = 0;
        self.postfilter_period = 0;
        self.postfilter_period_old = 0;
        self.postfilter_gain = 0.0;
        self.postfilter_gain_old = 0.0;
        self.postfilter_tapset = 0;
        self.postfilter_tapset_old = 0;
        self.preemph_mem = [0.0; 2];
        for m in self.decode_mem.iter_mut() {
            m.fill(0.0);
        }
        self.old_band_e = [0.0; 2 * NB_EBANDS];
        self.old_log_e = [-28.0; 2 * NB_EBANDS];
        self.old_log_e2 = [-28.0; 2 * NB_EBANDS];
        self.background_log_e = [0.0; 2 * NB_EBANDS];
    }

    pub fn final_range(&self) -> u32 {
        self.rng
    }

    fn deemphasis(&mut self, pcm: &mut [f32], n: usize) {
        let cc = self.channels;
        for c in 0..cc {
            let mut m = self.preemph_mem[c];
            let x = &self.decode_mem[c][DECODE_BUFFER - n..DECODE_BUFFER];
            for j in 0..n {
                let tmp = x[j] + m;
                m = PREEMPH * tmp;
                pcm[j * cc + c] = tmp * (1.0 / 32768.0);
            }
            self.preemph_mem[c] = m;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn comb_filter(buf: &mut [f32], at: usize, t0: i32, t1: i32, n: usize, g0: f32, g1: f32, tapset0: i32, tapset1: i32, overlap: usize) {
        #[allow(clippy::excessive_precision)]
        const GAINS: [[f32; 3]; 3] = [[0.306_640_63, 0.217_041_02, 0.129_638_67], [0.463_867_19, 0.268_066_4, 0.0], [0.799_804_7, 0.100_097_656, 0.0]];
        let (t0, t1) = (t0 as usize, t1 as usize);
        let g00 = g0 * GAINS[tapset0 as usize][0];
        let g01 = g0 * GAINS[tapset0 as usize][1];
        let g02 = g0 * GAINS[tapset0 as usize][2];
        let g10 = g1 * GAINS[tapset1 as usize][0];
        let g11 = g1 * GAINS[tapset1 as usize][1];
        let g12 = g1 * GAINS[tapset1 as usize][2];
        let w = &WINDOW;
        // in place: earlier output samples feed later ones (an IIR comb)
        for i in 0..overlap.min(n) {
            let f = w[i] * w[i];
            let k = at + i;
            let v = buf[k]
                + ((1.0 - f) * g00) * buf[k - t0]
                + ((1.0 - f) * g01) * buf[k - t0 - 1]
                + ((1.0 - f) * g01) * buf[k - t0 + 1]
                + ((1.0 - f) * g02) * buf[k - t0 - 2]
                + ((1.0 - f) * g02) * buf[k - t0 + 2]
                + (f * g10) * buf[k - t1]
                + (f * g11) * buf[k - t1 - 1]
                + (f * g11) * buf[k - t1 + 1]
                + (f * g12) * buf[k - t1 - 2]
                + (f * g12) * buf[k - t1 + 2];
            buf[k] = v;
        }
        for i in overlap.min(n)..n {
            let k = at + i;
            let v = buf[k] + g10 * buf[k - t1] + g11 * buf[k - t1 - 1] + g11 * buf[k - t1 + 1] + g12 * buf[k - t1 - 2] + g12 * buf[k - t1 + 2];
            buf[k] = v;
        }
    }

    fn denormalise(x: &[f32], freq: &mut [f32], band_e: &[f32], end: usize, m: usize, n: usize) {
        for i in 0..end {
            let g = band_e[i];
            for j in m * EBANDS[i] as usize..m * EBANDS[i + 1] as usize {
                freq[j] = x[j] * g;
            }
        }
        for v in freq[m * EBANDS[end] as usize..n].iter_mut() {
            *v = 0.0;
        }
    }

    fn log2amp(&self, band_e: &mut [f32], log_e: &[f32], c: usize) {
        for ch in 0..c {
            for i in 0..NB_EBANDS {
                band_e[ch * NB_EBANDS + i] = if i >= self.start && i < self.end {
                    // RFC 8251 section 8: the log energy is capped before the exponential
                    let lg = (log_e[ch * NB_EBANDS + i] + E_MEANS[i]).min(32.0);
                    exp2(lg)
                } else {
                    0.0
                };
            }
        }
    }

    /// The inverse MDCTs of `freq` (C*N) into each channel's buffer, ending at DECODE_BUFFER, plus overlap.
    fn inv_mdcts(&mut self, freq: &[f32], short_blocks: usize, lm: usize, n: usize) {
        let (n2, b) = if short_blocks > 0 { (SHORT_MDCT, short_blocks) } else { (n, 1) };
        let shift = if short_blocks > 0 { MAX_LM } else { MAX_LM - lm };
        let mut x = vec![0f32; n + OVERLAP];
        for c in 0..self.channels {
            // each block writes [N2*b, N2*(b+1) + overlap) and adds into its first `overlap` samples
            x.fill(0.0);
            for bi in 0..b {
                self.mdct.backward(freq, bi + c * n2 * b, &mut x, n2 * bi, shift, b);
            }
            let mem = &mut self.decode_mem[c];
            let out = DECODE_BUFFER - n;
            for j in 0..OVERLAP {
                mem[out + j] = x[j] + mem[DECODE_BUFFER + j];
            }
            mem[out + OVERLAP..out + n].copy_from_slice(&x[OVERLAP..n]);
            mem[DECODE_BUFFER..DECODE_BUFFER + OVERLAP].copy_from_slice(&x[n..n + OVERLAP]);
        }
    }

    /// A lost frame: shaped noise at the last (decaying) band energies, or the background level after
    /// five losses.
    fn decode_lost(&mut self, pcm: &mut [f32], n: usize, lm: usize) {
        let c = self.channels;
        let m = 1 << lm;
        let mut band_e = [0f32; 2 * NB_EBANDS];
        if self.loss_count >= 5 {
            let bg = self.background_log_e;
            self.log2amp(&mut band_e, &bg, c);
        } else {
            let decay = if self.loss_count == 0 { 1.5 } else { 0.5 };
            for ch in 0..c {
                for i in self.start..self.end {
                    self.old_band_e[ch * NB_EBANDS + i] -= decay;
                }
            }
            let e = self.old_band_e;
            self.log2amp(&mut band_e, &e, c);
        }
        let mut seed = self.rng;
        let mut x = vec![0f32; c * n];
        for ch in 0..c {
            for i in self.start..NB_EBANDS {
                let boffs = n * ch + ((EBANDS[i] as usize) << lm);
                let blen = ((EBANDS[i + 1] - EBANDS[i]) as usize) << lm;
                for j in 0..blen {
                    seed = lcg_rand(seed);
                    x[boffs + j] = ((seed as i32) >> 20) as f32;
                }
                renormalise(&mut x[boffs..boffs + blen], 1.0);
            }
            for v in x[ch * n + ((EBANDS[self.end] as usize) << lm)..(ch + 1) * n].iter_mut() {
                *v = 0.0;
            }
        }
        self.rng = seed;
        let mut freq = vec![0f32; c * n];
        for ch in 0..c {
            Self::denormalise(&x[ch * n..], &mut freq[ch * n..(ch + 1) * n], &band_e[ch * NB_EBANDS..], NB_EBANDS, m, n);
            for v in freq[ch * n..ch * n + ((EBANDS[self.start] as usize) << lm)].iter_mut() {
                *v = 0.0;
            }
            for v in freq[ch * n + ((EBANDS[self.end.min(NB_EBANDS)] as usize) << lm)..(ch + 1) * n].iter_mut() {
                *v = 0.0;
            }
        }
        for mem in self.decode_mem.iter_mut().take(c) {
            mem.copy_within(n..DECODE_BUFFER, 0);
        }
        self.inv_mdcts(&freq, 0, lm, n);
        self.deemphasis(pcm, n);
        self.loss_count += 1;
    }

    /// Decodes one CELT frame of `n` samples (120 << LM) into `pcm` (interleaved, `channels` wide).
    /// `ec` is None for a lost frame; `len` is the frame's length in octets. Err: a frame that cannot be decoded
    /// (the caller puts silence or concealment in its place).
    #[allow(clippy::result_unit_err)]
    pub fn decode(&mut self, ec: Option<&mut Ec>, len: usize, pcm: &mut [f32], n: usize) -> Result<(), ()> {
        let lm = match n {
            120 => 0,
            240 => 1,
            480 => 2,
            960 => 3,
            _ => return Err(()),
        };
        let m = 1usize << lm;
        let cc = self.channels;
        let c = self.stream_channels;
        let ec = match ec {
            Some(e) if len > 1 => e,
            _ => {
                self.decode_lost(pcm, n, lm);
                return Ok(());
            }
        };
        if len > 1275 {
            return Err(());
        }
        let start = self.start;
        let end = self.end;
        let eff_end = end.min(NB_EBANDS);
        if c == 1 {
            for i in 0..NB_EBANDS {
                self.old_band_e[i] = self.old_band_e[i].max(self.old_band_e[NB_EBANDS + i]);
            }
        }
        let total_bits = (len * 8) as i32;
        let mut tell = ec.tell();
        let silence = if tell >= total_bits {
            true
        } else if tell == 1 {
            ec.bit_logp(15)
        } else {
            false
        };
        if silence {
            tell = total_bits;
            ec.nbits_total += tell - ec.tell();
        }
        let mut postfilter_gain = 0f32;
        let mut postfilter_pitch = 0i32;
        let mut postfilter_tapset = 0i32;
        if start == 0 && tell + 16 <= total_bits {
            if ec.bit_logp(1) {
                let octave = ec.uint(6) as i32;
                postfilter_pitch = (16 << octave) + ec.bits((4 + octave) as u32) as i32 - 1;
                let qg = ec.bits(3) as i32;
                if ec.tell() + 2 <= total_bits {
                    postfilter_tapset = ec.icdf(&TAPSET_ICDF, 2) as i32;
                }
                postfilter_gain = 0.09375 * (qg + 1) as f32;
            }
            tell = ec.tell();
        }
        let is_transient = if lm > 0 && tell + 3 <= total_bits {
            let t = ec.bit_logp(3);
            tell = ec.tell();
            t
        } else {
            false
        };
        let short_blocks = if is_transient { m } else { 0 };
        let intra = if tell + 3 <= total_bits { ec.bit_logp(3) } else { false };
        self.unquant_coarse_energy(start, end, intra, ec, c, lm);
        let tf_res = tf_decode(start, end, is_transient, lm, ec);
        tell = ec.tell();
        let spread = if tell + 4 <= total_bits { ec.icdf(&SPREAD_ICDF, 5) as i32 } else { SPREAD_NORMAL };
        let mut cap = [0i32; NB_EBANDS];
        for (i, cp) in cap.iter_mut().enumerate() {
            let nn = (EBANDS[i + 1] - EBANDS[i]) << lm;
            *cp = ((CACHE_CAPS[NB_EBANDS * (2 * lm + c - 1) + i] + 64) * c as i32 * nn) >> 2;
        }
        let mut offsets = [0i32; NB_EBANDS];
        let mut dynalloc_logp = 6;
        let mut total_bits8 = total_bits << BITRES;
        let mut tellf = ec.tell_frac();
        for i in start..end {
            let width = (c as i32 * (EBANDS[i + 1] - EBANDS[i])) << lm;
            let quanta = (width << BITRES).min((6 << BITRES).max(width));
            let mut loop_logp = dynalloc_logp;
            let mut boost = 0;
            while tellf + (loop_logp << BITRES) < total_bits8 && boost < cap[i] {
                let flag = ec.bit_logp(loop_logp as u32);
                tellf = ec.tell_frac();
                if !flag {
                    break;
                }
                boost += quanta;
                total_bits8 -= quanta;
                loop_logp = 1;
            }
            offsets[i] = boost;
            if boost > 0 {
                dynalloc_logp = 2.max(dynalloc_logp - 1);
            }
        }
        let alloc_trim = if tellf + (6 << BITRES) <= total_bits8 { ec.icdf(&TRIM_ICDF, 7) as i32 } else { 5 };
        let mut bits = (((len * 8) as i32) << BITRES) - ec.tell_frac() - 1;
        let anti_collapse_rsv = if is_transient && lm >= 2 && bits >= ((lm as i32 + 2) << BITRES) { 1 << BITRES } else { 0 };
        bits -= anti_collapse_rsv;
        let alloc = compute_allocation(start, end, &offsets, &cap, alloc_trim, bits, c as i32, lm as i32, ec);
        self.unquant_fine_energy(start, end, &alloc.fine_quant, ec, c);
        let mut x = vec![0f32; c * n];
        let mut collapse = [0u8; 2 * NB_EBANDS];
        let mut seed = self.rng;
        quant_all_bands(start, end, &mut x, c, n, &mut collapse, &alloc, short_blocks, spread, &tf_res, ((len * 8) << BITRES) as i32 - anti_collapse_rsv, ec, lm, &mut seed, self.no_phase_inversion);
        self.rng = seed;
        let anti_collapse_on = anti_collapse_rsv > 0 && ec.bits(1) != 0;
        let left = (len * 8) as i32 - ec.tell();
        self.unquant_energy_finalise(start, end, &alloc.fine_quant, &alloc.fine_priority, left, ec, c);
        if anti_collapse_on {
            self.anti_collapse(&mut x, &collapse, lm, c, n, start, end, &alloc.pulses);
        }
        let mut band_e = [0f32; 2 * NB_EBANDS];
        let e = self.old_band_e;
        self.log2amp(&mut band_e, &e, c);
        if silence {
            band_e = [0.0; 2 * NB_EBANDS];
            for v in self.old_band_e[..c * NB_EBANDS].iter_mut() {
                *v = -28.0;
            }
        }
        let mut freq = vec![0f32; cc.max(c) * n];
        for ch in 0..c {
            Self::denormalise(&x[ch * n..], &mut freq[ch * n..(ch + 1) * n], &band_e[ch * NB_EBANDS..], eff_end, m, n);
        }
        for mem in self.decode_mem.iter_mut().take(cc) {
            mem.copy_within(n..DECODE_BUFFER, 0);
        }
        for ch in 0..c {
            for v in freq[ch * n..ch * n + m * EBANDS[start] as usize].iter_mut() {
                *v = 0.0;
            }
        }
        if cc == 2 && c == 1 {
            let (a, b) = freq.split_at_mut(n);
            b[..n].copy_from_slice(&a[..n]);
        }
        if cc == 1 && c == 2 {
            for i in 0..n {
                freq[i] = 0.5 * (freq[i] + freq[n + i]);
            }
        }
        self.inv_mdcts(&freq, short_blocks, lm, n);
        for ch in 0..cc {
            self.postfilter_period = self.postfilter_period.max(COMBFILTER_MINPERIOD);
            self.postfilter_period_old = self.postfilter_period_old.max(COMBFILTER_MINPERIOD);
            let at = DECODE_BUFFER - n;
            let mem = &mut self.decode_mem[ch];
            Self::comb_filter(mem, at, self.postfilter_period_old, self.postfilter_period, SHORT_MDCT, self.postfilter_gain_old, self.postfilter_gain, self.postfilter_tapset_old, self.postfilter_tapset, OVERLAP);
            if lm != 0 {
                Self::comb_filter(mem, at + SHORT_MDCT, self.postfilter_period, postfilter_pitch, n - SHORT_MDCT, self.postfilter_gain, postfilter_gain, self.postfilter_tapset, postfilter_tapset, OVERLAP);
            }
        }
        self.postfilter_period_old = self.postfilter_period;
        self.postfilter_gain_old = self.postfilter_gain;
        self.postfilter_tapset_old = self.postfilter_tapset;
        self.postfilter_period = postfilter_pitch;
        self.postfilter_gain = postfilter_gain;
        self.postfilter_tapset = postfilter_tapset;
        if lm != 0 {
            self.postfilter_period_old = self.postfilter_period;
            self.postfilter_gain_old = self.postfilter_gain;
            self.postfilter_tapset_old = self.postfilter_tapset;
        }
        if c == 1 {
            let (a, b) = self.old_band_e.split_at_mut(NB_EBANDS);
            b.copy_from_slice(a);
        }
        if !is_transient {
            self.old_log_e2 = self.old_log_e;
            self.old_log_e = self.old_band_e;
            for i in 0..2 * NB_EBANDS {
                self.background_log_e[i] = (self.background_log_e[i] + m as f32 * 0.001).min(self.old_band_e[i]);
            }
        } else {
            for i in 0..2 * NB_EBANDS {
                self.old_log_e[i] = self.old_log_e[i].min(self.old_band_e[i]);
            }
        }
        for ch in 0..2 {
            for i in (0..start).chain(end..NB_EBANDS) {
                self.old_band_e[ch * NB_EBANDS + i] = 0.0;
                self.old_log_e[ch * NB_EBANDS + i] = -28.0;
                self.old_log_e2[ch * NB_EBANDS + i] = -28.0;
            }
        }
        self.rng = ec.rng;
        self.deemphasis(pcm, n);
        self.loss_count = 0;
        if ec.tell() > 8 * len as i32 {
            return Err(());
        }
        Ok(())
    }

    fn unquant_coarse_energy(&mut self, start: usize, end: usize, intra: bool, ec: &mut Ec, c: usize, lm: usize) {
        let prob = &E_PROB_MODEL[lm * 2 + intra as usize];
        let mut prev = [0f32; 2];
        let (coef, beta) = if intra { (0.0, BETA_INTRA) } else { (PRED_COEF[lm], BETA_COEF[lm]) };
        let coef = if self.broken == 1 { 0.0 } else { coef };
        let budget = ec.storage as i32 * 8;
        for i in start..end {
            for ch in 0..c {
                let tell = ec.tell();
                let qi: i32 = if budget - tell >= 15 {
                    let pi = 2 * i.min(20);
                    laplace_decode(ec, (prob[pi] as u32) << 7, (prob[pi + 1] as i32) << 6)
                } else if budget - tell >= 2 {
                    let q = ec.icdf(&SMALL_ENERGY_ICDF, 2) as i32;
                    (q >> 1) ^ -(q & 1)
                } else if budget - tell >= 1 {
                    -(ec.bit_logp(1) as i32)
                } else {
                    -1
                };
                let q = qi as f32;
                let k = i + ch * NB_EBANDS;
                self.old_band_e[k] = self.old_band_e[k].max(-9.0);
                let tmp = coef * self.old_band_e[k] + prev[ch] + q;
                self.old_band_e[k] = tmp;
                prev[ch] = prev[ch] + q - beta * q;
            }
        }
    }

    fn unquant_fine_into(e: &mut [f32; 2 * NB_EBANDS], start: usize, end: usize, fine: &[i32; NB_EBANDS], ec: &mut Ec, c: usize) {
        for i in start..end {
            if fine[i] <= 0 {
                continue;
            }
            for ch in 0..c {
                let q2 = ec.bits(fine[i] as u32);
                let offset = (q2 as f32 + 0.5) * (1 << (14 - fine[i])) as f32 * (1.0 / 16384.0) - 0.5;
                e[i + ch * NB_EBANDS] += offset;
            }
        }
    }

    fn unquant_fine_energy(&mut self, start: usize, end: usize, fine: &[i32; NB_EBANDS], ec: &mut Ec, c: usize) {
        Self::unquant_fine_into(&mut self.old_band_e, start, end, fine, ec, c);
    }

    #[allow(clippy::too_many_arguments)]
    fn unquant_energy_finalise(&mut self, start: usize, end: usize, fine: &[i32; NB_EBANDS], prio: &[i32; NB_EBANDS], mut bits_left: i32, ec: &mut Ec, c: usize) {
        for p in 0..2 {
            let mut i = start;
            while i < end && bits_left >= c as i32 {
                if fine[i] >= MAX_FINE_BITS || prio[i] != p {
                    i += 1;
                    continue;
                }
                for ch in 0..c {
                    let q2 = ec.bits(1);
                    let offset = (q2 as f32 - 0.5) * (1 << (14 - fine[i] - 1)) as f32 * (1.0 / 16384.0);
                    self.old_band_e[i + ch * NB_EBANDS] += offset;
                    bits_left -= 1;
                }
                i += 1;
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn anti_collapse(&mut self, x: &mut [f32], masks: &[u8], lm: usize, c: usize, size: usize, start: usize, end: usize, pulses: &[i32; NB_EBANDS]) {
        let mut seed = self.rng;
        for i in start..end {
            let n0 = (EBANDS[i + 1] - EBANDS[i]) as usize;
            let depth = (1 + pulses[i]) / ((EBANDS[i + 1] - EBANDS[i]) << lm);
            let thresh = 0.5 * exp2(-0.125 * depth as f32);
            let sqrt_1 = 1.0 / (((n0 << lm) as f64).sqrt() as f32);
            for ch in 0..c {
                let mut prev1 = self.old_log_e[ch * NB_EBANDS + i];
                let mut prev2 = self.old_log_e2[ch * NB_EBANDS + i];
                if c == 1 {
                    prev1 = prev1.max(self.old_log_e[NB_EBANDS + i]);
                    prev2 = prev2.max(self.old_log_e2[NB_EBANDS + i]);
                }
                let ediff = (self.old_band_e[ch * NB_EBANDS + i] - prev1.min(prev2)).max(0.0);
                let mut r = 2.0 * exp2(-ediff);
                if lm == 3 {
                    r *= std::f32::consts::SQRT_2;
                }
                r = thresh.min(r);
                r *= sqrt_1;
                let xs = &mut x[ch * size + ((EBANDS[i] as usize) << lm)..];
                let mut renorm = false;
                for k in 0..(1 << lm) {
                    if masks[i * c + ch] & (1 << k) == 0 {
                        for j in 0..n0 {
                            seed = lcg_rand(seed);
                            xs[(j << lm) + k] = if seed & 0x8000 != 0 { r } else { -r };
                        }
                        renorm = true;
                    }
                }
                if renorm {
                    renormalise(&mut xs[..n0 << lm], 1.0);
                }
            }
        }
    }
}

fn laplace_decode(ec: &mut Ec, fs0: u32, decay: i32) -> i32 {
    let mut val = 0i32;
    let fm = ec.decode_bin(15);
    let mut fl = 0u32;
    let mut fs = fs0;
    if fm >= fs {
        val += 1;
        fl = fs;
        let ft = 32768 - 32 - fs;
        fs = ((ft as i64 * (16384 - decay) as i64) >> 15) as u32 + 1;
        while fs > 1 && fm >= fl + 2 * fs {
            fs *= 2;
            fl += fs;
            fs = (((fs - 2) as i64 * decay as i64) >> 15) as u32;
            fs += 1;
            val += 1;
        }
        if fs <= 1 {
            let di = (fm - fl) >> 1;
            val += di as i32;
            fl += 2 * di;
        }
        if fm < fl + fs {
            val = -val;
        } else {
            fl += fs;
        }
    }
    ec.update(fl, (fl + fs).min(32768), 32768);
    val
}

fn tf_decode(start: usize, end: usize, is_transient: bool, lm: usize, ec: &mut Ec) -> [i32; NB_EBANDS] {
    let mut tf_res = [0i32; NB_EBANDS];
    let mut budget = ec.storage * 8;
    let mut tell = ec.tell() as u32;
    let mut logp = if is_transient { 2 } else { 4 };
    let tf_select_rsv = lm > 0 && tell + logp < budget;
    budget -= tf_select_rsv as u32;
    let mut tf_changed = 0;
    let mut curr = 0;
    for r in tf_res.iter_mut().take(end).skip(start) {
        if tell + logp <= budget {
            curr ^= ec.bit_logp(logp) as i32;
            tell = ec.tell() as u32;
            tf_changed |= curr;
        }
        *r = curr;
        logp = if is_transient { 4 } else { 5 };
    }
    let t = 4 * is_transient as usize;
    let mut tf_select = 0;
    if tf_select_rsv && TF_SELECT_TABLE[lm][t + tf_changed as usize] != TF_SELECT_TABLE[lm][t + 2 + tf_changed as usize] {
        tf_select = ec.bit_logp(1) as usize;
    }
    for r in tf_res.iter_mut().take(end).skip(start) {
        *r = TF_SELECT_TABLE[lm][t + 2 * tf_select + *r as usize];
    }
    tf_res
}

#[allow(clippy::too_many_arguments)]
fn quant_all_bands(start: usize, end: usize, xy: &mut [f32], c: usize, n_all: usize, collapse: &mut [u8], alloc: &Alloc, short_blocks: usize, spread: i32, tf_res: &[i32; NB_EBANDS], total_bits: i32, ec: &mut Ec, lm: usize, seed: &mut u32, no_inv: bool) {
    let eb = &EBANDS;
    let m = 1usize << lm;
    let bb = if short_blocks > 0 { m } else { 1 };
    let norm_len = m * eb[NB_EBANDS] as usize;
    let mut norm = vec![0f32; c * norm_len];
    let mut lowband_offset = 0usize;
    let mut update_lowband = true;
    let mut balance = alloc.balance;
    let mut dual_stereo = alloc.dual_stereo;
    let mut bands = Bands { ec, remaining_bits: 0, seed: *seed, spread, intensity: alloc.intensity, tf_change: 0, band: 0, no_inv };
    let (xs, ys) = xy.split_at_mut(n_all);
    let mut lowband = vec![0f32; 176];
    let mut lowband2 = vec![0f32; 176];
    let mut out1 = vec![0f32; 176];
    let mut out2 = vec![0f32; 176];
    for i in start..end {
        let lo = m * eb[i] as usize;
        let n = m * eb[i + 1] as usize - lo;
        let tell = bands.ec.tell_frac();
        if i != start {
            balance -= tell;
        }
        bands.remaining_bits = total_bits - tell - 1;
        let b = if i < alloc.coded_bands {
            let curr_balance = balance / 3.min(alloc.coded_bands as i32 - i as i32);
            0.max(16383.min((bands.remaining_bits + 1).min(alloc.pulses[i] + curr_balance)))
        } else {
            0
        };
        // RFC 8251 section 9: the second band may always fold from the first
        if (lo as isize - n as isize >= (m * eb[start] as usize) as isize || i == start + 1) && (update_lowband || lowband_offset == 0) {
            lowband_offset = i;
        }
        if i == start + 1 {
            let n1 = m * (eb[start + 1] - eb[start]) as usize;
            let n2 = m * (eb[start + 2] - eb[start + 1]) as usize;
            let off = m * eb[start] as usize;
            if n2 > n1 {
                for ch in 0..c {
                    let nm = &mut norm[ch * norm_len..];
                    nm.copy_within(off + 2 * n1 - n2..off + n1, off + n1);
                }
            }
        }
        bands.tf_change = tf_res[i];
        bands.band = i;
        let mut effective_lowband: isize = -1;
        let (x_cm, y_cm);
        if lowband_offset != 0 && (spread != SPREAD_AGGRESSIVE || bb > 1 || bands.tf_change < 0) {
            effective_lowband = ((m * eb[start] as usize) as isize).max((m * eb[lowband_offset] as usize) as isize - n as isize);
            let mut fold_start = lowband_offset;
            loop {
                fold_start -= 1;
                if (m * eb[fold_start] as usize) as isize <= effective_lowband {
                    break;
                }
            }
            let mut fold_end = lowband_offset - 1;
            loop {
                fold_end += 1;
                if !(fold_end < i && ((m * eb[fold_end] as usize) as isize) < effective_lowband + n as isize) {
                    break;
                }
            }
            let mut xm = 0u32;
            let mut ym = 0u32;
            for f in fold_start..fold_end {
                xm |= collapse[f * c] as u32;
                ym |= collapse[f * c + c - 1] as u32;
            }
            x_cm = xm;
            y_cm = ym;
        } else {
            x_cm = (1u32 << bb) - 1;
            y_cm = x_cm;
        }
        if dual_stereo && i == alloc.intensity {
            dual_stereo = false;
            let (a, b2) = norm.split_at_mut(norm_len);
            for j in m * eb[start] as usize..lo {
                a[j] = 0.5 * (a[j] + b2[j]);
            }
        }
        let have_lb = effective_lowband >= 0;
        if have_lb {
            let e = effective_lowband as usize;
            lowband[..n].copy_from_slice(&norm[e..e + n]);
            if c == 2 {
                lowband2[..n].copy_from_slice(&norm[norm_len + e..norm_len + e + n]);
            }
        }
        let x = &mut xs[lo..lo + n];
        let (xc, yc);
        out1[..n].copy_from_slice(&norm[lo..lo + n]);
        if c == 2 {
            out2[..n].copy_from_slice(&norm[norm_len + lo..norm_len + lo + n]);
        }
        if dual_stereo {
            let y = &mut ys[lo..lo + n];
            xc = bands.quant_band(x, None, n, b / 2, bb, if have_lb { Some(&mut lowband[..n]) } else { None }, lm as i32, Some(&mut out1[..n]), 0, 1.0, x_cm);
            yc = bands.quant_band(y, None, n, b / 2, bb, if have_lb { Some(&mut lowband2[..n]) } else { None }, lm as i32, Some(&mut out2[..n]), 0, 1.0, y_cm);
            norm[lo..lo + n].copy_from_slice(&out1[..n]);
            norm[norm_len + lo..norm_len + lo + n].copy_from_slice(&out2[..n]);
        } else {
            let y = if c == 2 { Some(&mut ys[lo..lo + n]) } else { None };
            xc = bands.quant_band(x, y, n, b, bb, if have_lb { Some(&mut lowband[..n]) } else { None }, lm as i32, Some(&mut out1[..n]), 0, 1.0, x_cm | y_cm);
            yc = xc;
            // the stereo mid is the folding source (the second channel's is only used in dual stereo)
            norm[lo..lo + n].copy_from_slice(&out1[..n]);
        }
        collapse[i * c] = xc as u8;
        collapse[i * c + c - 1] = yc as u8;
        balance += alloc.pulses[i] + tell;
        update_lowband = b > (n as i32) << BITRES;
    }
    *seed = bands.seed;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_inverse_fft_matches_a_direct_dft() {
        for n in [60usize, 120, 240, 480] {
            let f = Fft::new(n);
            let input: Vec<Cpx> = (0..n).map(|k| Cpx { r: ((k * 7 % 13) as f32) - 6.0, i: ((k * 5 % 11) as f32) - 5.0 }).collect();
            let mut out = vec![Cpx::default(); n];
            f.inverse(&input, &mut out);
            for k in [0usize, 1, n / 3, n - 1] {
                let (mut re, mut im) = (0f64, 0f64);
                for (j, x) in input.iter().enumerate() {
                    let ph = 2.0 * std::f64::consts::PI * (j * k % n) as f64 / n as f64;
                    re += x.r as f64 * ph.cos() - x.i as f64 * ph.sin();
                    im += x.r as f64 * ph.sin() + x.i as f64 * ph.cos();
                }
                assert!((out[k].r as f64 - re).abs() < 1e-2 && (out[k].i as f64 - im).abs() < 1e-2, "n {n} k {k}");
            }
        }
    }

    #[test]
    fn pvq_indices_decode_to_k_pulses() {
        // every index of V(N, K) is a vector with sum |y| = K
        for (n, k) in [(2usize, 1i32), (3, 2), (4, 3), (8, 5), (16, 4)] {
            for s in 0..20u32 {
                let data: Vec<u8> = (0..8).map(|i| (s.wrapping_mul(97).wrapping_add(i * 31)) as u8).collect();
                let mut ec = Ec::new(&data);
                let mut y = [0i32; 176];
                decode_pulses(&mut y, n, k, &mut ec);
                assert_eq!(y[..n].iter().map(|v| v.abs()).sum::<i32>(), k, "n {n} k {k}");
            }
        }
    }

    #[test]
    fn bitexact_cos_ends() {
        // 1 + 32767 at 0 (the callers never pass the ends, which have their own cases)
        assert_eq!(bitexact_cos(0), 32768);
        // 32768 cos(pi/4) = 23170.5, worked by hand through the reference's arithmetic
        assert_eq!(bitexact_cos(8192), 23171);
    }
}
