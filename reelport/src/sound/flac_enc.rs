//! FLAC frames for the sound editor's export, from RFC 9639 alone: a run of whole frames coded in one call (the
//! caller writes the metadata, joins the runs and keeps the MD5).
//!
//! Each frame holds, per channel, the cheapest of: a constant, verbatim samples, a fixed predictor (orders 0 to 4)
//! or an LPC predictor, after taking off the low bits that are zero in every sample ("wasted bits"). Residuals are
//! Rice coded in 2^p partitions. Stereo is left/right, left/side, side/right or mid/side, whichever is smallest.
//!
//! The Python coder in latheport (sound/flac.py) makes the very same choices, byte for byte. Where a choice rests
//! on floating point the steps are done in one fixed order with plain adds, multiplies, divides and no library
//! functions (the window's cosine, the base 2 logarithms, the autocorrelation sums and the dot products of the
//! Levinson recursion are all defined below), so both give the same numbers. Keep the two in step.

use super::flac::{crc16, crc8};
use crate::session::{fail, RP_E_ARG, RP_E_BUFFER};
use std::f64::consts::{FRAC_1_SQRT_2, PI};

/// Numbers written to the statistics: the stereo modes (left/right, left/side, side/right, mid/side, independent
/// channels), then the subframe kinds (constant, verbatim, fixed, LPC).
pub const STATS: usize = 9;
const MODES: usize = 5;
/// A fixed block size stream numbers its frames up to 2^31 - 1 (RFC 9639, 9.1.5).
const MAX_FRAME_NUMBER: u64 = 1 << 31;

/// level -> (largest LPC order, deepest partition order, try two LPC orders)
const LEVELS: [(usize, u32, bool); 9] =
    [(0, 3, false), (0, 4, false), (0, 5, false), (6, 4, false), (8, 4, false), (8, 5, false), (8, 6, true), (12, 6, true), (12, 7, true)];
const RATE_CODES: [(u32, u8); 11] =
    [(88200, 1), (176400, 2), (192000, 3), (8000, 4), (16000, 5), (22050, 6), (24000, 7), (32000, 8), (44100, 9), (48000, 10), (96000, 11)];
const BPS_CODES: [(u32, u8); 6] = [(8, 1), (12, 2), (16, 4), (20, 5), (24, 6), (32, 7)];
/// 1 / (2k)! for the cosine's series, k = 0 to 8.
const COS_FACT: [f64; 9] = [1.0, 2.0, 24.0, 720.0, 40320.0, 3628800.0, 479001600.0, 87178291200.0, 20922789888000.0];

// ---- the fixed-order arithmetic both coders share ----

/// cos(t) for |t| below 0.5 by its Taylor series in Horner form.
fn cos_series(t: f64) -> f64 {
    let u = t * t;
    let coef = |k: usize| if k.is_multiple_of(2) { 1.0 / COS_FACT[k] } else { -1.0 / COS_FACT[k] };
    let mut p = coef(8);
    for k in (0..8).rev() {
        p = p * u + coef(k);
    }
    p
}

/// Tukey window with alpha 0.5. The ramp is cos(pi i / edge) by the Chebyshev recurrence from the series' cos(pi /
/// edge), so no library cosine is involved.
fn window(n: usize) -> Vec<f64> {
    let mut w = vec![1.0; n];
    let edge = n / 4;
    if edge > 0 {
        let mut c = vec![1.0; edge];
        if edge > 1 {
            c[1] = cos_series(PI / edge as f64);
            let two = 2.0 * c[1];
            for i in 2..edge {
                c[i] = two * c[i - 1] - c[i - 2];
            }
        }
        for (i, ci) in c.iter().enumerate() {
            let ramp = 0.5 - 0.5 * ci;
            w[i] = ramp;
            w[n - 1 - i] = ramp;
        }
    }
    w
}

/// x = m * 2^e with m in sqrt(1/2) to sqrt(2), for a positive normal x.
fn split(x: f64) -> (f64, i64) {
    let bits = x.to_bits();
    let mut e = ((bits >> 52) & 0x7ff) as i64 - 1022; // x = m * 2^e with m in 0.5 to 1
    let mut m = f64::from_bits((bits & 0x000f_ffff_ffff_ffff) | 0x3fe0_0000_0000_0000);
    if m < FRAC_1_SQRT_2 {
        m *= 2.0;
        e -= 1;
    }
    (m, e)
}

/// log2 of a positive normal number: the exponent and a series of artanh((m - 1) / (m + 1)) for the mantissa.
fn log2(x: f64) -> f64 {
    let (m, e) = split(x);
    let s = (m - 1.0) / (m + 1.0);
    let z = s * s;
    let p = 1.0 / 17.0;
    let p = p * z + 1.0 / 15.0;
    let p = p * z + 1.0 / 13.0;
    let p = p * z + 1.0 / 11.0;
    let p = p * z + 1.0 / 9.0;
    let p = p * z + 1.0 / 7.0;
    let p = p * z + 1.0 / 5.0;
    let p = p * z + 1.0 / 3.0;
    let p = p * z + 1.0;
    e as f64 + 2.885_390_081_777_926_8 * s * p
}

/// log2(x) rounded to a whole number, for a positive normal x: the exponent that puts the mantissa in sqrt(1/2) to
/// sqrt(2).
fn round_log2(x: f64) -> i64 {
    split(x).1
}

/// The exponent e of x = m * 2^e with m in 0.5 to 1 (x finite and above 0).
fn frexp_exp(x: f64) -> i64 {
    let e = ((x.to_bits() >> 52) & 0x7ff) as i64;
    if e == 0 {
        frexp_exp(x * 18014398509481984.0) - 54 // 2^54
    } else {
        e - 1022
    }
}

/// Autocorrelation at lags 0 to `top`: each sum in 8 interleaved lanes (lane j takes the products at positions j,
/// j + 8, ...), each lane added in order, the lanes joined as ((0+4) + (2+6)) + ((1+5) + (3+7)).
fn autocorr(x: &[f64], top: usize) -> Vec<f64> {
    let n = x.len();
    (0..=top)
        .map(|k| {
            let mut lane = [0.0f64; 8];
            let (a, b) = (&x[..n - k], &x[k..]);
            let ((ac, ar), (bc, br)) = (a.as_chunks::<8>(), b.as_chunks::<8>());
            for (p, q) in ac.iter().zip(bc) {
                for ((l, a), b) in lane.iter_mut().zip(p).zip(q) {
                    *l += a * b;
                }
            }
            for (j, (p, q)) in ar.iter().zip(br).enumerate() {
                lane[j] += p * q;
            }
            let four: [f64; 4] = std::array::from_fn(|j| lane[j] + lane[j + 4]);
            let two = [four[0] + four[2], four[1] + four[3]];
            two[0] + two[1]
        })
        .collect()
}

/// Predictor coefficients (x[n] ~ sum c[j] x[n-j]) and the error, for every order up to `top`.
fn levinson(r: &[f64], top: usize) -> (Vec<Vec<f64>>, Vec<f64>) {
    let mut a = [0.0f64; 16];
    a[0] = 1.0;
    let mut err = r[0];
    let (mut coefs, mut errs) = (vec![Vec::new()], vec![err]);
    for m in 1..=top {
        if err <= 0.0 {
            break;
        }
        let mut dot = 0.0;
        for j in 1..m {
            dot += a[j] * r[m - j];
        }
        let k = -(r[m] + dot) / err;
        let old = a;
        for j in 1..m {
            a[j] = old[j] + k * old[m - j];
        }
        a[m] = k;
        err *= 1.0 - k * k;
        coefs.push((1..=m).map(|j| -a[j]).collect());
        errs.push(err);
    }
    (coefs, errs)
}

fn precision(n: usize) -> u32 {
    for (limit, p) in [(192, 7), (384, 8), (576, 9), (1152, 10), (2304, 11), (4608, 12)] {
        if n <= limit {
            return p;
        }
    }
    13
}

/// Integer coefficients and shift for float ones, with the rounding error carried to the next one.
fn quantise(c: &[f64], prec: u32) -> Option<(Vec<i64>, u32)> {
    if c.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let cmax = c.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    if cmax <= 0.0 {
        return None;
    }
    let shift = (prec as i64 - 1 - frexp_exp(cmax)).min(15);
    if shift < 0 {
        return None;
    }
    let scale = (1u64 << shift) as f64;
    let lim = (1i64 << (prec - 1)) as f64;
    let (mut q, mut err) = (Vec::with_capacity(c.len()), 0.0f64);
    for &cv in c {
        let v = cv * scale + err;
        let r = v.round_ties_even().max(-lim).min(lim - 1.0);
        err = v - r;
        q.push(r as i64);
    }
    Some((q, shift as u32))
}

// ---- Rice residuals ----

struct Rice {
    bits: i64,
    p: u32,
    ks: Vec<u32>,
    method: u32,
}

fn zigzag(v: i64) -> u64 {
    if v >= 0 {
        (v as u64) << 1
    } else {
        (((-v) as u64) << 1) - 1
    }
}

/// How many residual samples partition `i` of 2^p holds (the first holds `order` fewer than the rest).
fn part_len(n: usize, p: u32, order: usize, i: usize) -> usize {
    (n >> p) - if i == 0 { order } else { 0 }
}

/// Cheapest partitioning of a residual, or None if a value is too big.
fn rice_plan(res: &[i64], order: usize, max_p: u32) -> Option<Rice> {
    if res.iter().any(|v| v.unsigned_abs() >= 1 << 31) {
        return None;
    }
    let u: Vec<u64> = res.iter().map(|v| zigzag(*v)).collect();
    let n = res.len() + order;
    let mut best: Option<(i64, u32, Vec<u32>, u32)> = None;
    let mut worse = 0;
    for p in 0..=max_p {
        let size = n >> p;
        if !n.is_multiple_of(1 << p) || size <= order {
            continue;
        }
        let (mut ks, mut total, mut at) = (Vec::with_capacity(1 << p), 0i64, 0usize);
        for i in 0..1usize << p {
            let count = part_len(n, p, order, i);
            let sum: u64 = u[at..at + count].iter().sum();
            at += count;
            let mean = (sum as f64 / count as f64).max(1e-9);
            #[allow(clippy::approx_constant)] // flac.py's constant, not ln 2: the two coders must agree to the bit
            let k0 = round_log2(mean * 0.6931);
            let (mut pick, mut cost) = (0i64, i64::MAX);
            for d in [-1i64, 0, 1] {
                let k = (k0 + d).clamp(0, 30);
                let c = count as i64 * (k + 1) + (sum >> k) as i64;
                if c < cost {
                    cost = c;
                    pick = k;
                }
            }
            ks.push(pick as u32);
            total += cost;
        }
        let method = (ks.iter().max().copied().unwrap_or(0) > 14) as u32;
        total += (4 + method as i64) * ks.len() as i64;
        if best.as_ref().is_none_or(|b| total < b.0) {
            best = Some((total, p, ks, method));
            worse = 0;
        } else {
            worse += 1;
            if worse == 2 {
                break;
            }
        }
    }
    let (_, p, ks, method) = best?;
    let mut exact = (4 + method as i64) * ks.len() as i64;
    let mut at = 0;
    for (i, k) in ks.iter().enumerate() {
        let count = part_len(n, p, order, i);
        exact += u[at..at + count].iter().map(|v| (v >> k) as i64).sum::<i64>() + count as i64 * (*k as i64 + 1);
        at += count;
    }
    Some(Rice { bits: 6 + exact, p, ks, method })
}

// ---- bits ----

struct Bits {
    out: Vec<u8>,
    acc: u64,
    n: u32,
}

impl Bits {
    fn new() -> Bits {
        Bits { out: Vec::with_capacity(1 << 14), acc: 0, n: 0 }
    }

    /// The low `nbits` (0 to 32) of `v`, most significant first.
    fn put(&mut self, v: u64, nbits: u32) {
        if nbits == 0 {
            return;
        }
        self.acc = (self.acc << nbits) | (v & ((1u64 << nbits) - 1));
        self.n += nbits;
        while self.n >= 8 {
            self.n -= 8;
            self.out.push((self.acc >> self.n) as u8);
        }
        self.acc &= (1u64 << self.n) - 1;
    }

    fn put_signed(&mut self, v: i64, nbits: u32) {
        self.put(v as u64, nbits);
    }

    fn zeros(&mut self, mut count: u64) {
        while count > 0 {
            let step = count.min(32);
            self.put(0, step as u32);
            count -= step;
        }
    }

    fn align(&mut self) {
        if self.n > 0 {
            self.put(0, 8 - self.n);
        }
    }
}

// ---- subframes ----

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Constant,
    Verbatim,
    Fixed,
    Lpc,
}

/// The cheapest way found to code one channel.
struct Plan {
    bits: i64,
    kind: Kind,
    wasted: u32,
    bps: u32,
    /// The constant (one value), the samples (verbatim) or the warm-up samples, wasted bits already taken off.
    x: Vec<i64>,
    order: usize,
    res: Vec<i64>,
    rice: Option<Rice>,
    q: Vec<i64>,
    shift: u32,
    prec: u32,
}

/// Windows made so far, by length (a coder meets two: the block and a short last one).
#[derive(Default)]
struct Windows(Vec<(usize, Vec<f64>)>);

impl Windows {
    fn get(&mut self, n: usize) -> &[f64] {
        let at = match self.0.iter().position(|(len, _)| *len == n) {
            Some(i) => i,
            None => {
                self.0.push((n, window(n)));
                self.0.len() - 1
            }
        };
        &self.0[at].1
    }
}

type Config = (usize, u32, bool);

struct Candidate<'a> {
    base: i64,
    bps: u32,
    wasted: u32,
    x: &'a [i64],
    max_p: u32,
}

impl Candidate<'_> {
    /// Replaces `best` with this residual's coding when it is smaller.
    fn consider(&self, best: &mut Plan, order: usize, kind: Kind, extra: i64, res: Vec<i64>, lpc: Option<(Vec<i64>, u32, u32)>) {
        let Some(rice) = rice_plan(&res, order, self.max_p) else { return };
        let bits = self.base + self.bps as i64 * order as i64 + extra + rice.bits;
        if bits < best.bits {
            let (q, shift, prec) = lpc.unwrap_or_default();
            *best = Plan {
                bits,
                kind,
                wasted: self.wasted,
                bps: self.bps,
                x: self.x[..order].to_vec(),
                order,
                res,
                rice: Some(rice),
                q,
                shift,
                prec,
            };
        }
    }
}

fn lpc_residual(x: &[i64], q: &[i64], shift: u32) -> Vec<i64> {
    let order = q.len();
    (order..x.len())
        .map(|i| {
            let mut acc = 0i64;
            for (j, c) in q.iter().enumerate() {
                acc = acc.wrapping_add(c.wrapping_mul(x[i - 1 - j]));
            }
            x[i].wrapping_sub(acc >> shift)
        })
        .collect()
}

/// When LPC is already the cheapest, whether a fixed predictor is still worth the exact count: its size estimate (the
/// sum of its residual's magnitudes, as bits over the block) is within LPC's own side information and 16 bits.
fn fixed_worth_trying(n: usize, fixed_sum: i64, lpc_sum: i64, overhead: i64) -> bool {
    n as f64 * log2((fixed_sum + 1) as f64 / (lpc_sum + 1) as f64) < (overhead + 16) as f64
}

/// Cheapest way to code one channel. Wasted bits are taken off first.
fn plan_channel(x: &[i64], bps: u32, cfg: Config, wins: &mut Windows) -> Plan {
    let n = x.len();
    if n > 0 && x.iter().all(|v| *v == x[0]) {
        return Plan { bits: 8 + bps as i64, kind: Kind::Constant, wasted: 0, bps, x: vec![x[0]], order: 0, res: Vec::new(), rice: None, q: Vec::new(), shift: 0, prec: 0 };
    }
    let orv = x.iter().fold(0i64, |a, v| a | v);
    let wasted = if orv != 0 { orv.trailing_zeros() } else { 0 };
    let shifted: Vec<i64>;
    let (x, bps) = if wasted > 0 {
        shifted = x.iter().map(|v| v >> wasted).collect();
        (&shifted[..], bps - wasted)
    } else {
        (x, bps)
    };
    let base = 8 + wasted as i64;
    let mut best = Plan { bits: base + n as i64 * bps as i64, kind: Kind::Verbatim, wasted, bps, x: x.to_vec(), order: 0, res: Vec::new(), rice: None, q: Vec::new(), shift: 0, prec: 0 };
    let (max_lpc, max_p, two) = cfg;
    let cand = Candidate { base, bps, wasted, x, max_p };

    // LPC
    let top = max_lpc.min(n.saturating_sub(1));
    if top >= 1 && n >= 32 {
        let xw: Vec<f64> = x.iter().zip(wins.get(n)).map(|(v, w)| *v as f64 * w).collect();
        let mut r = autocorr(&xw, top);
        if r[0] > 0.0 {
            r[0] *= 1.0 + 1e-9;
            let (coefs, errs) = levinson(&r, top);
            let prec = (precision(n) + if bps > 16 { 2 } else { 0 }).min(15);
            let score: Vec<f64> = (1..coefs.len())
                .map(|m| 0.5 * n as f64 * log2(errs[m].max(1e-9)) + (m as u32 * (bps + prec)) as f64)
                .collect();
            if !score.is_empty() {
                let mut pick = 0;
                for (i, s) in score.iter().enumerate() {
                    if *s < score[pick] {
                        pick = i;
                    }
                }
                let mut orders = vec![pick + 1];
                if two && top <= score.len() && top != pick + 1 {
                    orders.push(top);
                }
                for m in orders {
                    let Some((q, shift)) = quantise(&coefs[m], prec) else { continue };
                    let res = lpc_residual(x, &q, shift);
                    cand.consider(&mut best, m, Kind::Lpc, 9 + (prec as usize * m) as i64, res, Some((q, shift, prec)));
                }
            }
        }
    }
    // fixed predictors; when LPC is already cheaper by more than its own side information, skip the exact count
    let mut diffs: Vec<Vec<i64>> = Vec::new();
    let mut d = x.to_vec();
    for o in 0..5 {
        if n <= o {
            break;
        }
        let next: Vec<i64> = d.windows(2).map(|w| w[1] - w[0]).collect();
        diffs.push(std::mem::replace(&mut d, next));
    }
    if !diffs.is_empty() {
        let sums: Vec<i64> = diffs.iter().map(|df| df.iter().map(|v| v.abs()).sum()).collect();
        let mut o = 0;
        for (i, s) in sums.iter().enumerate() {
            if *s < sums[o] {
                o = i;
            }
        }
        let go = best.kind != Kind::Lpc || {
            let lpc_sum: i64 = best.res.iter().map(|v| v.abs()).sum();
            let overhead = best.order as i64 * (bps + best.prec) as i64 + 9;
            fixed_worth_trying(n, sums[o], lpc_sum, overhead)
        };
        if go {
            cand.consider(&mut best, o, Kind::Fixed, 0, std::mem::take(&mut diffs[o]), None);
        }
    }
    best
}

fn emit_channel(w: &mut Bits, p: &Plan) {
    let code: u64 = match p.kind {
        Kind::Constant => 0,
        Kind::Verbatim => 1,
        Kind::Fixed => 8 + p.order as u64,
        Kind::Lpc => 31 + p.order as u64,
    };
    w.put((code << 1) | (p.wasted > 0) as u64, 8); // pad bit 0, type, wasted flag
    if p.wasted > 0 {
        w.put(1, p.wasted); // wasted - 1 zeros, then a one
    }
    for v in &p.x {
        w.put_signed(*v, p.bps);
    }
    if p.kind == Kind::Lpc {
        w.put((p.prec - 1) as u64, 4);
        w.put(p.shift as u64, 5);
        for c in &p.q {
            w.put_signed(*c, p.prec);
        }
    }
    let Some(rice) = &p.rice else { return };
    w.put(rice.method as u64, 2);
    w.put(rice.p as u64, 4);
    let n = p.res.len() + p.order;
    let mut at = 0;
    for (i, k) in rice.ks.iter().enumerate() {
        w.put(*k as u64, 4 + rice.method);
        let count = part_len(n, rice.p, p.order, i);
        for v in &p.res[at..at + count] {
            let u = zigzag(*v);
            let q = u >> k;
            if q + 1 + *k as u64 <= 32 {
                w.put((1u64 << k) | (u & ((1u64 << k) - 1)), q as u32 + 1 + k);
            } else {
                w.zeros(q);
                w.put(1, 1);
                w.put(u & ((1u64 << k) - 1), *k);
            }
        }
        at += count;
    }
}

// ---- frames ----

/// RFC 9639's coded number: UTF-8 style, up to 7 bytes.
fn utf8_number(v: u64, out: &mut Vec<u8>) {
    if v < 0x80 {
        out.push(v as u8);
        return;
    }
    for (n, limit) in [(2u32, 1u64 << 11), (3, 1 << 16), (4, 1 << 21), (5, 1 << 26), (6, 1 << 31), (7, 1 << 36)] {
        if v < limit {
            out.push((((0xFFu32 << (8 - n)) & 0xFF) as u8) | (v >> (6 * (n - 1))) as u8);
            for i in (0..n - 1).rev() {
                out.push(0x80 | ((v >> (6 * i)) & 0x3F) as u8);
            }
            return;
        }
    }
}

fn frame_header(index: u64, n: usize, rate: u32, code: u8, bps: u32, out: &mut Vec<u8>) {
    let (bs_code, extra): (u8, Vec<u8>) = match n {
        192 => (1, vec![]),
        576 => (2, vec![]),
        1152 => (3, vec![]),
        2304 => (4, vec![]),
        4608 => (5, vec![]),
        _ if n >= 256 && n.is_power_of_two() && n <= 32768 => (8 + (usize::BITS - n.leading_zeros()) as u8 - 9, vec![]),
        _ if n <= 256 => (6, vec![(n - 1) as u8]),
        _ => (7, ((n - 1) as u16).to_be_bytes().to_vec()),
    };
    let rate_code = RATE_CODES.iter().find(|(r, _)| *r == rate).map_or(0, |(_, c)| *c);
    let bps_code = BPS_CODES.iter().find(|(b, _)| *b == bps).map_or(0, |(_, c)| *c);
    let start = out.len();
    out.extend_from_slice(&[0xFF, 0xF8, (bs_code << 4) | rate_code, (code << 4) | (bps_code << 1)]);
    utf8_number(index, out);
    out.extend_from_slice(&extra);
    let c = crc8(&out[start..]);
    out.push(c);
}

/// Sum of |second difference| (or of |sample| when there are fewer than 3), the quick measure of a signal's size.
fn guess(x: &[i64]) -> i64 {
    if x.len() > 2 {
        x.windows(3).map(|w| (w[2] - 2 * w[1] + w[0]).abs()).sum()
    } else {
        x.iter().map(|v| v.abs()).sum()
    }
}

struct Coder {
    channels: usize,
    bits: u32,
    rate: u32,
    level: usize,
    wins: Windows,
    stats: [u64; STATS],
}

impl Coder {
    /// One frame of `pcm` (n x channels interleaved), numbered `index`.
    fn frame(&mut self, index: u64, pcm: &[i32], n: usize) -> Vec<u8> {
        let (ch, bits, cfg) = (self.channels, self.bits, LEVELS[self.level]);
        let col = |c: usize| -> Vec<i64> { (0..n).map(|i| pcm[i * ch + c] as i64).collect() };
        let (code, chosen): (u8, Vec<Plan>) = if ch == 2 {
            let (left, right) = (col(0), col(1));
            let mid: Vec<i64> = left.iter().zip(&right).map(|(l, r)| (l + r) >> 1).collect();
            let side: Vec<i64> = left.iter().zip(&right).map(|(l, r)| l - r).collect();
            let sig: [(&[i64], u32); 4] = [(&left, bits), (&right, bits), (&mid, bits), (&side, bits + 1)];
            // left/right, left/side, side/right, mid/side
            const PAIRS: [([usize; 2], u8); 4] = [([0, 1], 1), ([0, 3], 8), ([3, 1], 9), ([2, 3], 10)];
            let mut plans: [Option<Plan>; 4] = [None, None, None, None];
            let cost: [i64; 4] = if self.level >= 6 {
                // every mode planned in full, the smallest kept
                for (i, (s, b)) in sig.iter().enumerate() {
                    plans[i] = Some(plan_channel(s, *b, cfg, &mut self.wins));
                }
                std::array::from_fn(|i| PAIRS[i].0.iter().map(|c| plans[*c].as_ref().map_or(0, |p| p.bits)).sum())
            } else {
                let g: [i64; 4] = std::array::from_fn(|i| guess(sig[i].0));
                std::array::from_fn(|i| PAIRS[i].0.iter().map(|c| g[*c]).sum())
            };
            let mut mode = 0;
            for i in 1..4 {
                if cost[i] < cost[mode] {
                    mode = i;
                }
            }
            let mut chosen = Vec::with_capacity(2);
            for c in PAIRS[mode].0 {
                chosen.push(plans[c].take().unwrap_or_else(|| plan_channel(sig[c].0, sig[c].1, cfg, &mut self.wins)));
            }
            self.stats[mode] += 1;
            (PAIRS[mode].1, chosen)
        } else {
            let chosen = (0..ch).map(|c| plan_channel(&col(c), bits, cfg, &mut self.wins)).collect();
            self.stats[4] += 1;
            ((ch - 1) as u8, chosen)
        };
        let mut w = Bits::new();
        frame_header(index, n, self.rate, code, bits, &mut w.out);
        for p in &chosen {
            emit_channel(&mut w, p);
            self.stats[MODES + p.kind as usize] += 1;
        }
        w.align();
        let c = crc16(&w.out);
        w.out.extend_from_slice(&c.to_be_bytes());
        w.out
    }
}

/// Codes `samples` (frames x `channels`, interleaved) as whole FLAC frames of `block` samples (the last may be
/// shorter), numbered from `first`. The frames go one after another into `out`, each one's size into `sizes`.
/// Returns the bytes written and the statistics (see `STATS`), or an error code.
#[allow(clippy::too_many_arguments)]
pub fn code_frames(
    samples: &[i32], channels: usize, bits: u32, rate: u32, first: u64, block: usize, level: usize, out: &mut [u8], sizes: &mut [u32],
) -> Result<(usize, [u64; STATS]), i32> {
    let bad = |msg: &str| Err(fail(RP_E_ARG, msg));
    if !(1..=8).contains(&channels) || !(4..=24).contains(&bits) || !(1..=655_350).contains(&rate) {
        return bad("1 to 8 channels, 4 to 24 bits, a rate of 1 to 655350");
    }
    if level >= LEVELS.len() || !(1..=65535).contains(&block) {
        return bad("level 0 to 8, block size 1 to 65535");
    }
    if !samples.len().is_multiple_of(channels) {
        return bad("the samples are not a whole number of frames");
    }
    let frames = samples.len() / channels;
    let blocks = frames.div_ceil(block);
    if first.checked_add(blocks as u64).is_none_or(|end| end > MAX_FRAME_NUMBER) {
        return bad("frame number too large");
    }
    if sizes.len() < blocks {
        return Err(fail(RP_E_BUFFER, "room for the frame sizes is too small"));
    }
    let (lo, hi) = (-(1i64 << (bits - 1)), 1i64 << (bits - 1));
    if samples.iter().any(|v| (*v as i64) < lo || *v as i64 >= hi) {
        return bad("a sample does not fit in the bits given");
    }
    let mut coder = Coder { channels, bits, rate, level, wins: Windows::default(), stats: [0; STATS] };
    let mut at = 0;
    for (k, part) in samples.chunks(block * channels).enumerate() {
        let frame = coder.frame(first + k as u64, part, part.len() / channels);
        let Some(room) = out.get_mut(at..at + frame.len()) else {
            return Err(fail(RP_E_BUFFER, "the output buffer is too small"));
        };
        room.copy_from_slice(&frame);
        sizes[k] = frame.len() as u32;
        at += frame.len();
    }
    Ok((at, coder.stats))
}

/// `p` as a slice of `n` items; None (error set) when it is null for n > 0 or not aligned.
unsafe fn input<'a, T>(p: *const T, n: usize, what: &str) -> Option<&'a [T]> {
    if n == 0 {
        return Some(&[]);
    }
    if p.is_null() || !(p as usize).is_multiple_of(std::mem::align_of::<T>()) || n.checked_mul(std::mem::size_of::<T>()).is_none_or(|b| b > isize::MAX as usize) {
        fail(RP_E_ARG, &format!("{what}: missing, misaligned or too long"));
        return None;
    }
    Some(std::slice::from_raw_parts(p, n))
}

unsafe fn output<'a, T>(p: *mut T, n: usize, what: &str) -> Option<&'a mut [T]> {
    if n == 0 {
        return Some(&mut []);
    }
    if p.is_null() || !(p as usize).is_multiple_of(std::mem::align_of::<T>()) || n.checked_mul(std::mem::size_of::<T>()).is_none_or(|b| b > isize::MAX as usize) {
        fail(RP_E_ARG, &format!("{what}: missing, misaligned or too long"));
        return None;
    }
    Some(std::slice::from_raw_parts_mut(p, n))
}

/// Codes `frames` x `channels` interleaved samples (`bits` 4 to 24, each one in range) as FLAC frames of `block`
/// samples (the last shorter when it must be), numbered from `first_frame`, at `level` 0 to 8. The frames go
/// one after another into `out` (`out_cap` bytes), each one's size into `sizes` (one for each frame, `sizes_cap` of
/// them), and `stats` (9 numbers, set) get how many frames used each stereo mode (left/right, left/side, side/right,
/// mid/side, independent) and then each kind of subframe (constant, verbatim, fixed, LPC). Returns the bytes written
/// or a negative error code (RP_E_BUFFER when `out` or `sizes` is too small). Any thread.
///
/// # Safety
/// `samples` holds `frames` x `channels` int32, `out` `out_cap` bytes, `sizes` `sizes_cap` uint32, `stats`
/// `stats_cap` uint64.
#[no_mangle]
pub unsafe extern "C" fn rp_flac_frames(
    samples: *const i32, frames: u64, channels: u32, bits: u32, rate: u32, first_frame: u64, block: u32, level: u32, out: *mut u8,
    out_cap: usize, sizes: *mut u32, sizes_cap: usize, stats: *mut u64, stats_cap: usize,
) -> i64 {
    if stats_cap < STATS {
        return fail(RP_E_ARG, "9 numbers of statistics needed") as i64;
    }
    let Some(n) = frames.checked_mul(channels as u64).and_then(|n| usize::try_from(n).ok()) else {
        return fail(RP_E_ARG, "too many samples") as i64;
    };
    let blocks = (frames as usize).div_ceil((block as usize).max(1));
    let (Some(s), Some(o), Some(z), Some(st)) =
        (input(samples, n, "samples"), output(out, out_cap, "out"), output(sizes, sizes_cap.min(blocks), "sizes"), output(stats, STATS, "stats"))
    else {
        return RP_E_ARG as i64;
    };
    match code_frames(s, channels as usize, bits, rate, first_frame, block as usize, level as usize, o, z) {
        Ok((bytes, counts)) => {
            st.copy_from_slice(&counts);
            bytes as i64
        }
        Err(code) => code as i64,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{RP_E_ARG, RP_E_BUFFER};
    use crate::sound::flac::{Decoder, StreamInfo};

    /// Integers from a fixed seed (xorshift).
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        /// -half to half - 1
        fn span(&mut self, half: i64) -> i64 {
            (self.next() % (2 * half as u64)) as i64 - half
        }
    }

    fn range(bits: u32) -> (i32, i32) {
        (-(1 << (bits - 1)), (1 << (bits - 1)) - 1)
    }

    /// A smooth sound with some noise (an AR(2) process, integers only so the Python tests can make the same).
    fn smooth(frames: usize, channels: usize, bits: u32, seed: u64) -> Vec<i32> {
        let mut rng = Rng(seed);
        let (lo, hi) = range(bits);
        let amp = 1i64 << bits.saturating_sub(6);
        let mut out = vec![0i32; frames * channels];
        for c in 0..channels {
            let (mut a, mut b) = (0i64, 0i64);
            for i in 0..frames {
                let x = (a * 1900 - b * 960) / 1024 + rng.span(amp / 16 + 1);
                b = a;
                a = x.clamp(lo as i64, hi as i64);
                out[i * channels + c] = a as i32;
            }
        }
        out
    }

    fn noise(frames: usize, channels: usize, bits: u32, seed: u64) -> Vec<i32> {
        let mut rng = Rng(seed);
        let (lo, hi) = range(bits);
        (0..frames * channels).map(|_| (lo as i64 + (rng.next() % (hi as i64 - lo as i64 + 1) as u64) as i64) as i32).collect()
    }

    struct Coded {
        data: Vec<u8>,
        sizes: Vec<u32>,
        stats: [u64; STATS],
    }

    fn code(x: &[i32], ch: usize, bits: u32, rate: u32, first: u64, block: usize, level: usize) -> Coded {
        let frames = x.len() / ch;
        let blocks = frames.div_ceil(block);
        let mut out = vec![0u8; x.len() * 4 + blocks * 64 + 64];
        let mut sizes = vec![0u32; blocks];
        let (n, stats) = code_frames(x, ch, bits, rate, first, block, level, &mut out, &mut sizes).expect("coded");
        out.truncate(n);
        assert_eq!(sizes.iter().map(|s| *s as usize).sum::<usize>(), n);
        Coded { data: out, sizes, stats }
    }

    /// CRC by the definition, bit at a time (not the table the module uses).
    fn crc_bitwise(data: &[u8], poly: u32, width: u32) -> u32 {
        let (top, mask) = (1u32 << (width - 1), (1u64 << width) as u32 - 1);
        let mut c = 0u32;
        for b in data {
            c ^= (*b as u32) << (width - 8);
            for _ in 0..8 {
                c = if c & top != 0 { ((c << 1) ^ poly) & mask } else { (c << 1) & mask };
            }
        }
        c
    }

    /// Decodes with reelport's own FLAC decoder; the CRC-8 and CRC-16 of every frame are also checked by the
    /// definition. Returns the samples and the frame numbers.
    fn decode(c: &Coded, ch: usize, bits: u32, rate: u32, block: usize) -> (Vec<i32>, Vec<u64>) {
        let info = StreamInfo { min_block: 16, max_block: block as u32, rate, channels: ch as u32, bits, ..Default::default() };
        let mut dec = Decoder::new(info);
        let (mut out, mut numbers, mut at) = (Vec::new(), Vec::new(), 0usize);
        for size in &c.sizes {
            let frame = &c.data[at..at + *size as usize];
            let (h, used) = dec.decode(frame, &mut out).expect("decodes");
            assert_eq!(used, frame.len());
            numbers.push(h.number);
            let (body, crc) = frame.split_at(frame.len() - 2);
            assert_eq!(crc_bitwise(body, 0x8005, 16), u16::from_be_bytes([crc[0], crc[1]]) as u32);
            assert_eq!(crc_bitwise(&frame[..h.len - 1], 0x07, 8), frame[h.len - 1] as u32);
            at += frame.len();
        }
        assert_eq!(at, c.data.len());
        (out.iter().map(|v| v >> (32 - bits)).collect(), numbers)
    }

    fn round_trip(x: &[i32], ch: usize, bits: u32, level: usize, block: usize) -> Coded {
        let c = code(x, ch, bits, 48000, 0, block, level);
        let (got, numbers) = decode(&c, ch, bits, 48000, block);
        assert_eq!(got, x, "{ch} channels, {bits} bits, level {level}, block {block}");
        assert_eq!(numbers, (0..c.sizes.len() as u64).collect::<Vec<_>>());
        c
    }

    fn fnv(data: &[u8]) -> u64 {
        data.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| (h ^ *b as u64).wrapping_mul(0x0100_0000_01b3))
    }

    #[test]
    fn the_crcs_are_the_standard_ones() {
        assert_eq!(crc8(b"123456789"), 0xF4); // CRC-8, polynomial 0x07
        assert_eq!(crc16(b"123456789"), 0xFEE8); // CRC-16/UMTS: 0x8005, start 0
        assert_eq!(crc_bitwise(b"123456789", 0x07, 8), 0xF4);
        assert_eq!(crc_bitwise(b"123456789", 0x8005, 16), 0xFEE8);
        let data: Vec<u8> = (0..=255u8).cycle().take(777).collect();
        assert_eq!(crc8(&data) as u32, crc_bitwise(&data, 0x07, 8));
        assert_eq!(crc16(&data) as u32, crc_bitwise(&data, 0x8005, 16));
    }

    #[test]
    fn a_constant_block_is_eleven_exact_bytes() {
        let x = vec![5i32; 4096];
        let c = code(&x, 1, 16, 48000, 0, 4096, 5);
        let mut want = vec![0xFF, 0xF8, 0xCA, 0x08, 0x00];
        want.push(crc_bitwise(&want, 0x07, 8) as u8);
        want.extend_from_slice(&[0x00, 0x00, 0x05]); // subframe: constant, no wasted bits; the value
        let crc = crc_bitwise(&want, 0x8005, 16) as u16;
        want.extend_from_slice(&crc.to_be_bytes());
        assert_eq!(c.data, want);
        assert_eq!(c.stats, [0, 0, 0, 0, 1, 1, 0, 0, 0]);
        round_trip(&x, 1, 16, 5, 4096);
        round_trip(&vec![-32768; 4096], 1, 16, 5, 4096);
        round_trip(&vec![-8388608; 4096], 1, 24, 5, 4096);
    }

    #[test]
    fn a_silent_block_is_two_constants_and_nothing_else() {
        for level in [0, 5, 8] {
            let c = round_trip(&vec![0i32; 16384], 2, 16, level, 4096);
            assert_eq!(c.sizes, [14, 14]); // 6 header, 3 + 3 subframes, 2 CRC
            assert_eq!(c.stats, [2, 0, 0, 0, 0, 4, 0, 0, 0]); // left/right, four constants
        }
        round_trip(&vec![0i32; 6 * 100], 6, 24, 5, 4096);
    }

    #[test]
    fn a_full_scale_square_wave_round_trips_at_every_level() {
        for (bits, ch) in [(16, 1), (16, 2), (24, 2), (24, 6)] {
            let (lo, hi) = range(bits);
            let x: Vec<i32> = (0..5000 * ch).map(|i| if (i / ch + 7 * (i % ch)) / 50 % 2 == 0 { hi } else { lo }).collect();
            for level in 0..9 {
                round_trip(&x, ch, bits, level, 4096);
            }
        }
    }

    #[test]
    fn wasted_bits_are_taken_off_and_the_flag_is_set() {
        let plain = noise(4096, 1, 16, 3);
        let shifted: Vec<i32> = plain.iter().map(|v| (v >> 8) << 8).collect(); // 8 low bits zero
        let a = round_trip(&plain, 1, 16, 5, 4096);
        let b = round_trip(&shifted, 1, 16, 5, 4096);
        assert_eq!(a.data[6] & 1, 0);
        assert_eq!(b.data[6] & 1, 1); // the subframe header's wasted flag
        assert_eq!(b.data[7], 0x01); // 8 wasted bits: seven zeros and a one, after the header's last bit
        assert!(b.sizes[0] as usize + 4096 / 2 < a.sizes[0] as usize, "{} {}", b.sizes[0], a.sizes[0]); // 8 bits fewer for each
        let odd: Vec<i32> = smooth(4096, 1, 24, 5).iter().map(|v| (v >> 3) << 3).collect(); // 3 wasted
        let c = round_trip(&odd, 1, 24, 5, 4096);
        assert_eq!((c.data[6] & 1, c.data[7] >> 5), (1, 0b001)); // two zeros and a one
        round_trip(&shifted.iter().map(|v| v + 1).collect::<Vec<_>>(), 1, 16, 5, 4096); // one low bit set: none wasted
    }

    #[test]
    fn every_channel_mode_and_subframe_kind_is_made_and_decodes() {
        let mut modes = [0u64; STATS];
        let mut rng = Rng(11);
        let n = 8192;
        let left = smooth(n, 1, 16, 1);
        let jitter = |rng: &mut Rng, d: i64| -> Vec<i32> { left.iter().map(|v| (*v as i64 + rng.span(d)) as i32).collect() };
        let random: Vec<i32> = (0..n).map(|_| rng.span(30000) as i32).collect();
        let near = jitter(&mut rng, 3);
        let ramp: Vec<i32> = (0..n as i32).map(|i| i % 5000).collect();
        let cases: Vec<Vec<i32>> = vec![
            left.iter().zip(&near).flat_map(|(a, b)| [*a, *b]).collect(), // near-identical: mid/side
            left.iter().zip(&random).flat_map(|(a, b)| [*a, *b]).collect(), // left smooth, right random
            random.iter().zip(&left).flat_map(|(a, b)| [*a, *b]).collect(), // left random, right smooth
            left.iter().zip(&ramp).flat_map(|(a, b)| [*a, *b]).collect(),
            ramp.iter().zip(&left).flat_map(|(a, b)| [*a, *b]).collect(),
            random.iter().zip(&noise(n, 1, 16, 8)).flat_map(|(a, b)| [*a, *b]).collect(), // both random
            left.iter().zip(&left).flat_map(|(a, b)| [*a, -*b + 1]).collect(), // opposite
            ramp.iter().flat_map(|a| [*a, 5 * *a % 30000]).collect(),
        ];
        for x in &cases {
            for level in [0, 5, 6, 8] {
                let c = round_trip(x, 2, 16, level, 4096);
                for (m, s) in modes.iter_mut().zip(c.stats) {
                    *m += s;
                }
            }
        }
        let mono = round_trip(&left, 1, 16, 8, 4096);
        modes[4] += mono.stats[4];
        assert!(modes[..5].iter().all(|m| *m > 0), "stereo modes used: {:?}", &modes[..5]);
        assert!(modes[5..].iter().all(|m| *m > 0), "subframe kinds used: {:?}", &modes[5..]);
    }

    #[test]
    fn short_last_blocks_and_odd_lengths_round_trip() {
        for frames in [1usize, 2, 3, 4, 5, 16, 17, 31, 32, 33, 191, 192, 193, 255, 256, 257, 4095, 4096, 4097, 8193] {
            for (ch, bits) in [(1usize, 16u32), (2, 16), (2, 24), (3, 24)] {
                for level in [0, 5, 8] {
                    round_trip(&smooth(frames, ch, bits, frames as u64), ch, bits, level, 4096);
                    round_trip(&noise(frames, ch, bits, frames as u64 + 1), ch, bits, level, 4096);
                }
            }
        }
    }

    #[test]
    fn every_channel_count_and_block_size_round_trips() {
        for ch in 1..=8 {
            round_trip(&smooth(5000, ch, 16, ch as u64), ch, 16, 5, 4096);
            round_trip(&smooth(2500, ch, 24, ch as u64), ch, 24, 8, 1000);
        }
        for block in [1usize, 7, 16, 192, 200, 256, 576, 1152, 2048, 2304, 4608, 5000, 8192, 32768, 40000, 65535] {
            round_trip(&smooth(block * 2 + 3, 2, 16, block as u64), 2, 16, 5, block);
        }
    }

    #[test]
    fn frame_numbers_and_rates_are_written_as_the_standard_says() {
        let x = smooth(4096 * 3, 1, 16, 2);
        for first in [0u64, 127, 128, 2047, 2048, 65535, 1 << 20, (1 << 26) - 2, (1 << 31) - 3] {
            let c = code(&x, 1, 16, 48000, first, 4096, 5);
            let (_, numbers) = decode(&c, 1, 16, 48000, 4096);
            assert_eq!(numbers, [first, first + 1, first + 2]);
        }
        for rate in [8000, 11025, 16000, 22050, 24000, 32000, 44100, 48000, 88200, 96000, 176400, 192000, 12345, 655350] {
            let c = code(&x[..5000], 1, 16, rate, 0, 4096, 5);
            let (got, _) = decode(&c, 1, 16, rate, 4096);
            assert_eq!(got, &x[..5000], "{rate}");
        }
    }

    #[test]
    fn a_noisy_and_a_smooth_sound_stay_in_the_sizes_they_should() {
        let loud = noise(4096, 2, 16, 4);
        let c = round_trip(&loud, 2, 16, 5, 4096);
        assert!(c.data.len() > 4096 * 2 * 2 && c.data.len() < 4096 * 2 * 2 + 64, "{}", c.data.len()); // verbatim
        let s = smooth(40960, 2, 16, 4);
        let sizes: Vec<usize> = (0..9).map(|l| code(&s, 2, 16, 48000, 0, 4096, l).data.len()).collect();
        assert!(sizes[8] <= sizes[3] && sizes[3] < sizes[0] && sizes[0] < s.len() * 2 / 2, "{sizes:?}");
    }

    #[test]
    fn random_sounds_of_random_shapes_round_trip() {
        let mut rng = Rng(77);
        for case in 0..160 {
            let ch = 1 + (rng.next() % 3) as usize;
            let bits = [8u32, 12, 16, 20, 24, 5][(rng.next() % 6) as usize];
            let frames = 1 + (rng.next() % 9000) as usize;
            let level = (rng.next() % 9) as usize;
            let mut x = if rng.next().is_multiple_of(2) { smooth(frames, ch, bits, case + 1) } else { noise(frames, ch, bits, case + 1) };
            let (lo, hi) = range(bits);
            match rng.next() % 4 {
                0 => x.iter_mut().for_each(|v| *v = (*v >> 3) << 3),
                1 => x.iter_mut().skip(3).step_by(7).for_each(|v| *v = lo),
                2 => x.iter_mut().skip(2).step_by(11).for_each(|v| *v = hi),
                _ => {}
            }
            round_trip(&x, ch, bits, level, 4096);
        }
    }

    #[test]
    #[allow(clippy::approx_constant)] // log2(0.1) is minus log2(10) to the last digit: that is the point
    fn the_arithmetic_both_coders_share_is_what_it_says() {
        // the window: a Tukey, symmetric, 0 at the ends and 1 in the middle, the cosine to 1e-9 (the recurrence drifts a little)
        for n in [32usize, 33, 192, 4096, 4097, 100] {
            let w = window(n);
            let edge = n / 4;
            for i in 0..edge {
                let exact = 0.5 - 0.5 * (PI * i as f64 / edge as f64).cos();
                assert!((w[i] - exact).abs() < 1e-9 && w[n - 1 - i] == w[i], "n {n} i {i}");
            }
            assert!(w[0] == 0.0 && w[edge..n - edge].iter().all(|v| *v == 1.0));
        }
        assert_eq!(window(3), [1.0, 1.0, 1.0]);
        assert_eq!(window(4), [0.0, 1.0, 1.0, 0.0]);
        // log2 to 1e-13 and round_log2 where the answers are known
        let mut v = 1e-9;
        while v < 1e12 {
            assert!((log2(v) - v.log2()).abs() < 1e-13 * v.log2().abs().max(1.0), "{v}");
            v *= 1.37;
        }
        assert_eq!((log2(1.0), log2(2.0), log2(0.5), log2(1024.0)), (0.0, 1.0, -1.0, 10.0));
        // exact values, the same ones latheport's tests have: the two coders must agree to the last bit
        assert_eq!([log2(3.0), log2(0.1), log2(1e6), log2(1.3)], [1.584962500721156, -3.321928094887362, 19.931568569324174, 0.3785116232537299]);
        assert_eq!(
            (round_log2(1.0), round_log2(1.4), round_log2(1.42), round_log2(2.0), round_log2(0.7), round_log2(0.71), round_log2(3.0)),
            (0, 0, 1, 1, -1, 0, 2)
        );
        // the autocorrelation by the plain sum, and the coefficients of a known process
        let mut rng = Rng(5);
        let x: Vec<f64> = (0..300).map(|_| rng.span(1000) as f64 * 0.37).collect();
        let r = autocorr(&x, 12);
        for (k, got) in r.iter().enumerate() {
            let plain: f64 = (0..x.len() - k).map(|i| x[i] * x[i + k]).sum();
            assert!((got - plain).abs() < 1e-9 * plain.abs().max(1.0), "lag {k}");
        }
        let rho = 0.9f64;
        let ar1: Vec<f64> = (0..8).map(|k| rho.powi(k)).collect();
        let (coefs, errs) = levinson(&ar1, 7);
        assert_eq!(coefs.len(), 8);
        assert!((coefs[1][0] - rho).abs() < 1e-12 && (errs[1] - (1.0 - rho * rho)).abs() < 1e-12);
        assert!((coefs[2][0] - rho).abs() < 1e-12 && coefs[2][1].abs() < 1e-12);
        // quantising: the error carries on, the shift keeps the biggest coefficient in range
        let (q, shift) = quantise(&[1.6, -0.55, 0.3], 12).unwrap();
        assert_eq!((q.clone(), shift), (vec![1638, -563, 307], 10));
        assert!(quantise(&[0.0, 0.0], 12).is_none() && quantise(&[f64::NAN], 12).is_none() && quantise(&[1e300], 12).is_none());
        assert_eq!(quantise(&[0.5], 7).unwrap(), (vec![32], 6)); // 0.5 = 0.5 * 2^0: shift 6, 0.5 * 64
        assert_eq!(precision(32), 7);
        assert_eq!((precision(192), precision(193), precision(4096), precision(4608), precision(4609)), (7, 8, 12, 12, 13));
    }

    #[test]
    fn the_levels_and_the_fixed_predictor_shortcut_are_the_ones_the_python_coder_has() {
        assert_eq!(
            LEVELS,
            [(0, 3, false), (0, 4, false), (0, 5, false), (6, 4, false), (8, 4, false), (8, 5, false), (8, 6, true), (12, 6, true), (12, 7, true)]
        );
        // 4096 samples, LPC's residual sums to 1000 and its side information is 100 bits: a fixed predictor is tried
        // while 4096 log2((s + 1) / 1001) stays under 116
        assert!(fixed_worth_trying(4096, 1000, 1000, 100) && fixed_worth_trying(4096, 1019, 1000, 100));
        assert!(!fixed_worth_trying(4096, 1020, 1000, 100) && !fixed_worth_trying(4096, 5000, 1000, 100));
        assert!(fixed_worth_trying(4096, 10, 1000, 100)); // a far smaller one always is
        assert!(!fixed_worth_trying(1152, 1020, 1000, 0) && fixed_worth_trying(1152, 1020, 1000, 100));
    }

    #[test]
    fn the_output_is_pinned_byte_for_byte() {
        // the same bytes as latheport's Python coder makes of the same integers (tests/test_sound_flac.py checks this
        // too, against the Python itself)
        let x = smooth(4096 * 3 + 700, 2, 16, 21);
        let c = code(&x, 2, 16, 48000, 0, 4096, 5);
        let d = smooth(4096 * 2 + 5, 1, 24, 22);
        let e = code(&d, 1, 24, 44100, 3, 4096, 8);
        assert_eq!((c.data.len(), fnv(&c.data), c.stats), PINNED_A);
        assert_eq!((e.data.len(), fnv(&e.data), e.stats), PINNED_B);
    }

    const PINNED_A: (usize, u64, [u64; STATS]) = (24552, 18078873430495490219, [4, 0, 0, 0, 0, 0, 0, 0, 8]);
    const PINNED_B: (usize, u64, [u64; STATS]) = (15922, 2444820904501511776, [0, 0, 0, 0, 3, 0, 0, 1, 2]);

    #[test]
    fn a_buffer_too_small_or_a_wrong_argument_is_an_error_not_a_crash() {
        let x = smooth(9000, 2, 16, 6);
        let c = code(&x, 2, 16, 48000, 0, 4096, 5);
        let mut sizes = vec![0u32; 3];
        let mut out = vec![0u8; c.data.len()];
        assert_eq!(code_frames(&x, 2, 16, 48000, 0, 4096, 5, &mut out, &mut sizes).map(|r| r.0), Ok(c.data.len()));
        assert_eq!(out, c.data);
        for cap in [0, 1, c.sizes[0] as usize - 1, c.data.len() - 1] {
            assert_eq!(code_frames(&x, 2, 16, 48000, 0, 4096, 5, &mut out[..cap], &mut sizes).map(|r| r.0), Err(RP_E_BUFFER), "cap {cap}");
        }
        assert_eq!(code_frames(&x, 2, 16, 48000, 0, 4096, 5, &mut out, &mut sizes[..2]).map(|r| r.0), Err(RP_E_BUFFER));
        let mut go = |ch: usize, bits: u32, rate: u32, first: u64, block: usize, level: usize, x: &[i32]| {
            code_frames(x, ch, bits, rate, first, block, level, &mut out, &mut sizes).map(|r| r.0)
        };
        assert!(go(2, 16, 48000, 0, 4096, 5, &x).is_ok());
        assert_eq!(go(0, 16, 48000, 0, 4096, 5, &x), Err(RP_E_ARG));
        assert_eq!(go(9, 16, 48000, 0, 4096, 5, &x), Err(RP_E_ARG));
        assert_eq!(go(2, 3, 48000, 0, 4096, 5, &[0; 8]), Err(RP_E_ARG)); // samples that would fit
        assert_eq!(go(2, 25, 48000, 0, 4096, 5, &[0; 8]), Err(RP_E_ARG));
        assert!(go(2, 4, 48000, 0, 4096, 5, &[0, 1, -8, 7]).is_ok() && go(2, 24, 48000, 0, 4096, 5, &[0; 8]).is_ok());
        assert_eq!(go(2, 16, 0, 0, 4096, 5, &x), Err(RP_E_ARG));
        assert_eq!(go(2, 16, 655351, 0, 4096, 5, &x), Err(RP_E_ARG));
        assert_eq!(go(2, 16, 48000, 0, 0, 5, &x), Err(RP_E_ARG));
        assert_eq!(go(2, 16, 48000, 0, 65536, 5, &x), Err(RP_E_ARG));
        assert_eq!(go(2, 16, 48000, 0, 4096, 9, &x), Err(RP_E_ARG));
        assert_eq!(go(2, 16, 48000, (1 << 31) - 2, 4096, 5, &x), Err(RP_E_ARG)); // 3 frames from there pass 2^31
        assert_eq!(go(2, 16, 48000, 0, 4096, 5, &x[..x.len() - 1]), Err(RP_E_ARG)); // half a frame
        let mut big = x.clone();
        big[77] = 32768;
        assert_eq!(go(2, 16, 48000, 0, 4096, 5, &big), Err(RP_E_ARG));
        big[77] = -32769;
        assert_eq!(go(2, 16, 48000, 0, 4096, 5, &big), Err(RP_E_ARG));
        big[77] = -32768;
        let mut roomy = vec![0u8; 80000];
        assert!(code_frames(&big, 2, 16, 48000, 0, 4096, 5, &mut roomy, &mut [0u32; 3]).is_ok());
        assert_eq!(go(2, 16, 48000, 0, 4096, 5, &[]), Ok(0));
    }

    #[test]
    fn the_c_function_checks_every_pointer_and_length() {
        let x = smooth(5000, 2, 16, 8);
        let want = code(&x, 2, 16, 48000, 0, 4096, 5);
        let (mut out, mut sizes, mut stats) = (vec![0u8; 40000], vec![0u32; 2], vec![0u64; STATS]);
        let (s, o, z, t) = (x.as_ptr(), out.as_mut_ptr(), sizes.as_mut_ptr(), stats.as_mut_ptr());
        unsafe {
            let call = |s, frames, ch, o, cap, z, zcap, t, tcap| rp_flac_frames(s, frames, ch, 16, 48000, 0, 4096, 5, o, cap, z, zcap, t, tcap);
            assert_eq!(call(s, 5000, 2, o, 40000, z, 2, t, STATS), want.data.len() as i64);
            assert_eq!(out[..want.data.len()], want.data[..]);
            assert_eq!((sizes.clone(), stats.clone()), (want.sizes.clone(), want.stats.to_vec()));
            let e = RP_E_ARG as i64;
            assert_eq!(call(std::ptr::null(), 5000, 2, o, 40000, z, 2, t, STATS), e);
            assert_eq!(call(s, 5000, 2, std::ptr::null_mut(), 40000, z, 2, t, STATS), e);
            assert_eq!(call(s, 5000, 2, o, 40000, std::ptr::null_mut(), 2, t, STATS), e);
            assert_eq!(call(s, 5000, 2, o, 40000, z, 2, std::ptr::null_mut(), STATS), e);
            assert_eq!(call(s, 5000, 2, o, 40000, z, 2, t, STATS - 1), e);
            assert_eq!(call((s as usize + 1) as *const i32, 5000, 2, o, 40000, z, 2, t, STATS), e); // misaligned
            assert_eq!(call(s, 5000, 2, o, 40000, (z as usize + 2) as *mut u32, 2, t, STATS), e);
            assert_eq!(call(s, 5000, 2, o, 40000, z, 2, (t as usize + 4) as *mut u64, STATS), e);
            assert_eq!(call(s, u64::MAX, 2, o, 40000, z, 2, t, STATS), e);
            assert_eq!(call(s, u64::MAX / 2, 2, o, 40000, z, 2, t, STATS), e);
            assert_eq!(call(s, 5000, 0, o, 40000, z, 2, t, STATS), e);
            assert_eq!(call(s, 5000, 2, o, 100, z, 2, t, STATS), RP_E_BUFFER as i64);
            assert_eq!(call(s, 5000, 2, o, 40000, z, 1, t, STATS), RP_E_BUFFER as i64);
            assert_eq!(call(std::ptr::null(), 0, 2, std::ptr::null_mut(), 0, std::ptr::null_mut(), 0, t, STATS), 0);
            assert_eq!(stats, vec![0u64; STATS]);
        }
    }
}
