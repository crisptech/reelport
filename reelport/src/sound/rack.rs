//! An editor's effects: biquads in series, a compressor, a look-ahead limiter and a noise gate, run in place over interleaved
//! 64-bit floats. There are no handles: the caller keeps each effect's memory in an array of its own (zeros to
//! start), so blocks of any length give the samples one long call would.
//!
//! - Biquads: the caller's coefficients (b0, b1, b2, a1, a2, with a0 = 1), transposed direct form II.
//! - Compressor: Giannoulis, Massberg and Reiss, "Digital Dynamic Range Compressor Design" (JAES 60(6), 2012):
//!   level in dB, soft-knee curve, smoothing of the gain reduction in dB (decoupled or branching), make-up gain.
//! - Limiter: the same with no knee and no ratio, the attack replaced by a look-ahead of N frames: the reduction is
//!   held at its maximum over N + 1 frames, averaged over N + 1 frames, then let go with the decoupled release. The
//!   sound comes out N frames late, and no sample passes the ceiling.
//! - Gate: a peak follower over the loudest channel (fast attack, slow decay) opens it above a threshold and closes
//!   it after the follower has stayed under a lower one for the hold time; the gain moves one pole at a time between
//!   unity and the range. Every number the loop uses is made by the caller and handed over, and the loop is the same
//!   sums in the same order as the numpy one it replaces (dynamics.py), so the two agree to the last bit.
//!
//! The logarithm and power are made here from their series, without branches, so the compiler does several at a
//! time; both are within 1e-13 of the exact value over the whole range used.

use crate::session::{fail, RP_E_ARG, RP_OK};
use std::f64::consts::{LN_2, LOG2_10};

/// Frames worked on at a time (the passes over one block stay in the first cache).
const BLOCK: usize = 512;
/// Memory smaller than this is dropped: in silence a filter's memory would otherwise shrink into denormal
/// numbers, which the processor handles many times slower.
const TINY: f64 = 1e-30;
/// The quietest level told apart: -160 dB.
const FLOOR: f64 = 1e-8;
/// Keeps rounding in the limiter's average from ever touching the ceiling (dB).
const MARGIN_DB: f64 = 1e-6;
const DB_PER_LOG2: f64 = 20.0 / LOG2_10;

/// log2 of a normal positive number: the exponent, and the mantissa (in sqrt(1/2)..sqrt(2)) by the series of
/// artanh((m - 1) / (m + 1)).
#[inline(always)]
fn log2(x: f64) -> f64 {
    const HALF_ROOT: u64 = 0x3fe6_a09e_667f_3bcd; // sqrt(1/2)
    const ONE: u64 = 0x3ff0_0000_0000_0000;
    const TWO52: u64 = 0x4330_0000_0000_0000; // 2^52: a number ORed into its mantissa reads as 2^52 + it
    let bits = x.to_bits();
    let e = (bits.wrapping_add(ONE - HALF_ROOT)) >> 52; // exponent + 1023
    let m = f64::from_bits(bits.wrapping_sub(e << 52).wrapping_add(ONE));
    let exponent = f64::from_bits(TWO52 | e) - f64::from_bits(TWO52) - 1023.0;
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
    exponent + 2.0 / LN_2 * s * p
}

/// 2^x for |x| below 1000: the whole part into the exponent, the rest (-1/2..1/2) by the exponential's series.
#[inline(always)]
fn exp2(x: f64) -> f64 {
    const ROUND: f64 = 6755399441055744.0; // 1.5 * 2^52: adding it rounds to a whole number in the low bits
    let r = x + ROUND;
    let k = r - ROUND;
    let f = (x - k) * LN_2;
    let p = 1.0 / 479001600.0;
    let p = p * f + 1.0 / 39916800.0;
    let p = p * f + 1.0 / 3628800.0;
    let p = p * f + 1.0 / 362880.0;
    let p = p * f + 1.0 / 40320.0;
    let p = p * f + 1.0 / 5040.0;
    let p = p * f + 1.0 / 720.0;
    let p = p * f + 1.0 / 120.0;
    let p = p * f + 1.0 / 24.0;
    let p = p * f + 1.0 / 6.0;
    let p = p * f + 0.5;
    let p = p * f + 1.0;
    let p = p * f + 1.0;
    f64::from_bits(p.to_bits().wrapping_add(r.to_bits() << 52))
}

#[inline(always)]
fn level_db(a: f64) -> f64 {
    DB_PER_LOG2 * log2(if a > FLOOR { a } else { FLOOR })
}

#[inline(always)]
fn drop_tiny(v: &mut f64) {
    if v.abs() < TINY {
        *v = 0.0;
    }
}

/// Biquads in series over `N` channels at a time, starting at channel `first` of `channels`.
fn biquads_lanes<const N: usize>(x: &mut [f64], channels: usize, first: usize, coef: &[[f64; 5]], z: &mut [[[f64; N]; 2]]) {
    for block in x.chunks_mut(BLOCK * channels) {
        for frame in block.chunks_exact_mut(channels) {
            let mut v: [f64; N] = std::array::from_fn(|c| frame[first + c]);
            for (k, s) in coef.iter().zip(z.iter_mut()) {
                let mut y = [0.0; N];
                for c in 0..N {
                    y[c] = k[0] * v[c] + s[0][c];
                }
                for c in 0..N {
                    s[0][c] = k[1] * v[c] - k[3] * y[c] + s[1][c];
                }
                for c in 0..N {
                    s[1][c] = k[2] * v[c] - k[4] * y[c];
                }
                v = y;
            }
            frame[first..first + N].copy_from_slice(&v);
        }
        for s in z.iter_mut().flatten().flatten() {
            drop_tiny(s);
        }
    }
}

/// `state`: 2 numbers (z1, z2) for each channel of each band: state[(band * channels + channel) * 2 ..].
pub fn biquads(x: &mut [f64], channels: usize, coef: &[[f64; 5]], state: &mut [f64]) {
    let mut first = 0;
    while first < channels {
        if channels - first >= 2 {
            biquads_at::<2>(x, channels, first, coef, state);
            first += 2;
        } else {
            biquads_at::<1>(x, channels, first, coef, state);
            first += 1;
        }
    }
}

fn biquads_at<const N: usize>(x: &mut [f64], channels: usize, first: usize, coef: &[[f64; 5]], state: &mut [f64]) {
    let at = |band: usize, c: usize, i: usize| (band * channels + first + c) * 2 + i;
    let mut z: Vec<[[f64; N]; 2]> =
        (0..coef.len()).map(|b| std::array::from_fn(|i| std::array::from_fn(|c| state[at(b, c, i)]))).collect();
    biquads_lanes(x, channels, first, coef, &mut z);
    for (b, s) in z.iter().enumerate() {
        for (i, v) in s.iter().enumerate() {
            for (c, v) in v.iter().enumerate() {
                state[at(b, c, i)] = *v;
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Compress {
    /// dB
    pub threshold: f64,
    /// 1 / ratio: 0 for a limiter's flat top.
    pub slope: f64,
    /// Width of the soft knee (dB, 0 for none).
    pub knee: f64,
    /// Smoothing factors: exp(-1 / (time constant x rate)), 0 for at once.
    pub attack: f64,
    pub release: f64,
    pub makeup: f64,
    /// 1: every channel gets the loudest one's reduction; 0: each its own; between: a blend of the levels in dB.
    pub link: f64,
    pub branching: bool,
}

impl Compress {
    /// The reduction (dB, 0 or more) the static curve asks for at a level.
    #[inline(always)]
    fn over(&self, db: f64) -> f64 {
        let d = db - self.threshold;
        let half = self.knee / 2.0;
        let t = (d + half).max(0.0).min(self.knee);
        let soft = if self.knee > 0.0 { t * t / (2.0 * self.knee) } else { 0.0 };
        (1.0 - self.slope) * (soft + (d - half).max(0.0))
    }

    /// Levels in dB in, smoothed reductions out; `s` is (first stage, second stage).
    fn smooth(&self, v: &mut [f64], s: &mut [f64]) {
        let (a, r) = (self.attack, self.release);
        let (na, nr) = (1.0 - a, 1.0 - r);
        let (mut y1, mut y) = (s[0], s[1]);
        if self.branching {
            for v in v.iter_mut() {
                let x = *v;
                y = if x > y { a * y + na * x } else { r * y + nr * x };
                *v = y;
            }
        } else {
            for v in v.iter_mut() {
                let x = *v;
                let held = r * y1 + nr * x;
                y1 = if x > held { x } else { held };
                y = a * y + na * y1;
                *v = y;
            }
        }
        drop_tiny(&mut y1);
        drop_tiny(&mut y);
        (s[0], s[1]) = (y1, y);
    }

    /// `state`: 2 numbers for each channel (only the first 2 are used when every channel is linked).
    pub fn run(&self, x: &mut [f64], channels: usize, state: &mut [f64]) {
        let linked = self.link >= 1.0;
        let mut peak = [0.0f64; BLOCK];
        let mut own = [0.0f64; BLOCK];
        for block in x.chunks_mut(BLOCK * channels) {
            let n = block.len() / channels;
            loudest(block, channels, &mut peak[..n]);
            for p in &mut peak[..n] {
                *p = level_db(*p);
            }
            if linked {
                for p in &mut peak[..n] {
                    *p = self.over(*p);
                }
                self.smooth(&mut peak[..n], &mut state[..2]);
                for p in &mut peak[..n] {
                    *p = exp2((self.makeup - *p) / DB_PER_LOG2);
                }
                apply(block, channels, &peak[..n]);
                continue;
            }
            for c in 0..channels {
                for (o, f) in own[..n].iter_mut().zip(block.chunks_exact(channels)) {
                    *o = f[c].abs();
                }
                for (o, p) in own[..n].iter_mut().zip(&peak[..n]) {
                    *o = self.over(self.link * *p + (1.0 - self.link) * level_db(*o));
                }
                self.smooth(&mut own[..n], &mut state[2 * c..2 * c + 2]);
                for o in &mut own[..n] {
                    *o = exp2((self.makeup - *o) / DB_PER_LOG2);
                }
                for (f, g) in block.chunks_exact_mut(channels).zip(&own[..n]) {
                    f[c] *= g;
                }
            }
        }
    }
}

/// The largest absolute value of each frame.
fn loudest(x: &[f64], channels: usize, out: &mut [f64]) {
    #[inline(always)]
    fn top(a: f64, b: f64) -> f64 {
        if a > b { a } else { b }
    }
    match channels {
        1 => out.iter_mut().zip(x).for_each(|(o, v)| *o = v.abs()),
        2 => out.iter_mut().zip(x.as_chunks::<2>().0).for_each(|(o, f)| *o = top(f[0].abs(), f[1].abs())),
        _ => out.iter_mut().zip(x.chunks_exact(channels)).for_each(|(o, f)| *o = f.iter().fold(0.0, |m, v| top(v.abs(), m))),
    }
}

fn apply(x: &mut [f64], channels: usize, gain: &[f64]) {
    match channels {
        1 => x.iter_mut().zip(gain).for_each(|(v, g)| *v *= g),
        2 => x.as_chunks_mut::<2>().0.iter_mut().zip(gain).for_each(|(f, g)| {
            f[0] *= g;
            f[1] *= g;
        }),
        _ => x.chunks_exact_mut(channels).zip(gain).for_each(|(f, g)| f.iter_mut().for_each(|v| *v *= g)),
    }
}

/// out[i] = the largest of v[i .. i + w], for every i where that fits (van Herk's way: a running maximum from both
/// ends of pieces of w, so the cost doesn't grow with w).
fn sliding_max(v: &[f64], w: usize, back: &mut Vec<f64>, out: &mut [f64]) {
    back.clear();
    back.extend_from_slice(v);
    for piece in back.chunks_mut(w) {
        for i in (0..piece.len() - 1).rev() {
            piece[i] = piece[i].max(piece[i + 1]);
        }
    }
    let mut run = 0.0f64;
    for (j, &x) in v.iter().enumerate() {
        run = if j % w == 0 { x } else { run.max(x) };
        if j + 1 >= w {
            out[j + 1 - w] = back[j + 1 - w].max(run);
        }
    }
}

/// How many numbers of memory the limiter needs: the release, 2 N reductions and N frames of sound.
pub fn limit_state(channels: usize, lookahead: usize) -> usize {
    1 + 2 * lookahead + lookahead * channels
}

/// Limits to `ceiling` (dB) with a look-ahead of `n` frames, by which the sound comes out late.
pub fn limit(x: &mut [f64], channels: usize, ceiling: f64, release: f64, n: usize, state: &mut [f64]) {
    let (last, rest) = state.split_at_mut(1);
    let (past, delay) = rest.split_at_mut(2 * n);
    let step = BLOCK.max(2 * n);
    let w = n + 1;
    let mut v = vec![0.0f64; 2 * n + step];
    let mut held = vec![0.0f64; n + step];
    let mut gain = vec![0.0f64; step];
    let mut back = Vec::with_capacity(v.len());
    let mut late = vec![0.0f64; (n + step) * channels];
    let ceiling = ceiling - MARGIN_DB;
    let nr = 1.0 - release;
    for block in x.chunks_mut(step * channels) {
        let m = block.len() / channels;
        // the reduction each frame asks for, after the ones of the last 2 n frames
        v[..2 * n].copy_from_slice(past);
        loudest(block, channels, &mut v[2 * n..2 * n + m]);
        for r in &mut v[2 * n..2 * n + m] {
            *r = (level_db(*r) - ceiling).max(0.0);
        }
        let v = &v[..2 * n + m];
        past.copy_from_slice(&v[m..]);
        // the sound, n frames late
        late[..n * channels].copy_from_slice(delay);
        late[n * channels..(n + m) * channels].copy_from_slice(block);
        block.copy_from_slice(&late[..m * channels]);
        delay.copy_from_slice(&late[m * channels..(n + m) * channels]);
        if last[0] == 0.0 && v.iter().all(|&r| r == 0.0) {
            continue; // nothing near the ceiling: only the delay
        }
        sliding_max(v, w, &mut back, &mut held[..n + m]);
        let mut sum: f64 = held[..n].iter().sum();
        let mut y = last[0];
        for i in 0..m {
            sum += held[i + n];
            let a = sum / w as f64;
            sum -= held[i];
            let let_go = release * y + nr * a;
            y = if a > let_go { a } else { let_go };
            gain[i] = y;
        }
        drop_tiny(&mut y);
        last[0] = y;
        for g in &mut gain[..m] {
            *g = exp2(-*g / DB_PER_LOG2);
        }
        apply(block, channels, &gain[..m]);
    }
}

/// The gate's numbers, as the caller made them: the follower's open and close levels (linear), the hold in frames,
/// the follower's decay and the gain's attack and release factors (exp(-1 / (time constant x rate)), 0 for at
/// once) and the closed gain (linear).
pub struct Gate {
    pub open: f64,
    pub close: f64,
    pub hold: f64,
    pub decay: f64,
    pub attack: f64,
    pub release: f64,
    pub floor: f64,
}

/// What the gate keeps between calls (state: follower, open (0 or 1), frames below the close level, gain).
pub const GATE_STATE: usize = 4;

impl Gate {
    /// Gates `x` in place; `mask`, when given, gets 1 for each frame the gate is open.
    pub fn run(&self, x: &mut [f64], channels: usize, state: &mut [f64], mut mask: Option<&mut [u8]>) {
        let (mut env, mut open, mut below, mut g) = (state[0], state[1] != 0.0, state[2], state[3]);
        for (i, frame) in x.chunks_exact_mut(channels).enumerate() {
            let peak = frame.iter().fold(0.0f64, |m, v| if v.abs() > m { v.abs() } else { m });
            let d = env * self.decay;
            env = if peak > d { peak } else { d };
            if open {
                if env < self.close {
                    below += 1.0;
                    if below > self.hold {
                        open = false;
                    }
                } else {
                    below = 0.0;
                }
            } else if env > self.open {
                open = true;
                below = 0.0;
            }
            g = if open { 1.0 + (g - 1.0) * self.attack } else { self.floor + (g - self.floor) * self.release };
            for v in frame {
                *v *= g;
            }
            if let Some(m) = mask.as_deref_mut() {
                m[i] = open as u8;
            }
        }
        state.copy_from_slice(&[env, open as u8 as f64, below, g]);
    }
}

/// The checked arguments every effect shares; None (with the error set) when they can't be right.
unsafe fn sound<'a>(x: *mut f64, frames: u64, channels: u32) -> Option<&'a mut [f64]> {
    let n = (frames as usize).checked_mul(channels as usize).filter(|n| *n <= isize::MAX as usize / 8);
    match n {
        Some(n) if (1..=64).contains(&channels) && (n == 0 || !x.is_null()) => {
            Some(if n == 0 { &mut [] } else { std::slice::from_raw_parts_mut(x, n) })
        }
        _ => {
            fail(RP_E_ARG, "no samples, or not 1 to 64 channels");
            None
        }
    }
}

unsafe fn settings<'a>(p: *const f64, n: usize) -> Option<&'a [f64]> {
    if !p.is_null() {
        let s = std::slice::from_raw_parts(p, n);
        if s.iter().all(|v| v.is_finite()) {
            return Some(s);
        }
    }
    fail(RP_E_ARG, "settings missing or not finite");
    None
}

unsafe fn memory<'a>(p: *mut f64, n: usize, need: usize) -> Option<&'a mut [f64]> {
    if p.is_null() || n != need {
        fail(RP_E_ARG, &format!("{need} numbers of state needed, {n} given"));
        return None;
    }
    Some(std::slice::from_raw_parts_mut(p, n))
}

/// Biquads in series, in place. `coef`: b0, b1, b2, a1, a2 (a0 = 1) for each of `bands`; `state`: 2 x channels x
/// bands numbers, zeros to start, kept by the caller between calls.
///
/// # Safety
/// `x` holds `frames` x channels doubles, `coef` 5 x bands, `state` `state_len`.
#[no_mangle]
pub unsafe extern "C" fn rp_rack_biquads(
    x: *mut f64, frames: u64, channels: u32, coef: *const f64, bands: u32, state: *mut f64, state_len: usize,
) -> i32 {
    let Some(x) = sound(x, frames, channels) else { return RP_E_ARG };
    if !(1..=64).contains(&bands) {
        return fail(RP_E_ARG, "1 to 64 bands");
    }
    let Some(c) = settings(coef, 5 * bands as usize) else { return RP_E_ARG };
    let Some(s) = memory(state, state_len, 2 * channels as usize * bands as usize) else { return RP_E_ARG };
    let coef: Vec<[f64; 5]> = c.as_chunks::<5>().0.to_vec();
    biquads(x, channels as usize, &coef, s);
    RP_OK
}

/// A compressor, in place. `set`: threshold (dB), 1 / ratio, knee (dB), attack and release factors
/// (exp(-1 / (seconds x rate))), make-up (dB), link (0 to 1), detector (0 decoupled, 1 branching); `state`: 2 x
/// channels numbers, zeros to start, kept by the caller between calls.
///
/// # Safety
/// `x` holds `frames` x channels doubles, `set` 8, `state` `state_len`.
#[no_mangle]
pub unsafe extern "C" fn rp_rack_compress(
    x: *mut f64, frames: u64, channels: u32, set: *const f64, state: *mut f64, state_len: usize,
) -> i32 {
    let Some(x) = sound(x, frames, channels) else { return RP_E_ARG };
    let Some(v) = settings(set, 8) else { return RP_E_ARG };
    let unit = 0.0..=1.0;
    if !unit.contains(&v[1]) || v[2] < 0.0 || !unit.contains(&v[3]) || !unit.contains(&v[4]) || !unit.contains(&v[6]) {
        return fail(RP_E_ARG, "a compressor setting is out of range");
    }
    let Some(s) = memory(state, state_len, 2 * channels as usize) else { return RP_E_ARG };
    let c = Compress {
        threshold: v[0], slope: v[1], knee: v[2], attack: v[3], release: v[4], makeup: v[5], link: v[6],
        branching: v[7] != 0.0,
    };
    c.run(x, channels as usize, s);
    RP_OK
}

/// A look-ahead limiter, in place: no sample passes `ceiling` (dB), and the sound comes out `lookahead` frames late.
/// `release`: exp(-1 / (seconds x rate)); `state`: 1 + lookahead x (2 + channels) numbers, zeros to start, kept by
/// the caller between calls.
///
/// # Safety
/// `x` holds `frames` x channels doubles, `state` `state_len`.
#[no_mangle]
pub unsafe extern "C" fn rp_rack_limit(
    x: *mut f64, frames: u64, channels: u32, ceiling: f64, release: f64, lookahead: u32, state: *mut f64,
    state_len: usize,
) -> i32 {
    let Some(x) = sound(x, frames, channels) else { return RP_E_ARG };
    if !ceiling.is_finite() || !(0.0..=1.0).contains(&release) || lookahead > 1 << 20 {
        return fail(RP_E_ARG, "a limiter setting is out of range");
    }
    let need = limit_state(channels as usize, lookahead as usize);
    let Some(s) = memory(state, state_len, need) else { return RP_E_ARG };
    limit(x, channels as usize, ceiling, release, lookahead as usize, s);
    RP_OK
}

/// A noise gate, in place. `set`: open level and close level (linear amplitude), hold (frames), the follower's decay
/// and the gain's attack and release factors (exp(-1 / (seconds x rate)), 0 for at once), closed gain (linear);
/// `state`: 4 numbers (follower, open 0 or 1, frames below the close level, gain), the follower and open at 0 and the
/// gain at the closed gain to start, kept by the caller between calls. `mask`: null, or `frames` bytes that get 1
/// for each frame the gate is open.
///
/// # Safety
/// `x` holds `frames` x channels doubles, `set` 7, `state` `state_len`, `mask` `frames` bytes.
#[no_mangle]
pub unsafe extern "C" fn rp_rack_gate(
    x: *mut f64, frames: u64, channels: u32, set: *const f64, state: *mut f64, state_len: usize, mask: *mut u8,
) -> i32 {
    let Some(x) = sound(x, frames, channels) else { return RP_E_ARG };
    let Some(v) = settings(set, 7) else { return RP_E_ARG };
    let unit = 0.0..=1.0;
    if v[0] < 0.0 || v[1] < 0.0 || !unit.contains(&v[3]) || !unit.contains(&v[4]) || !unit.contains(&v[5]) || v[6] < 0.0 {
        return fail(RP_E_ARG, "a gate setting is out of range");
    }
    let Some(s) = memory(state, state_len, GATE_STATE) else { return RP_E_ARG };
    if !s.iter().all(|v| v.is_finite()) || !(s[1] == 0.0 || s[1] == 1.0) || s[2] < 0.0 {
        return fail(RP_E_ARG, "the gate's state is not one it made");
    }
    let n = frames as usize; // sound() has checked frames x channels
    let mask = if mask.is_null() || n == 0 { None } else { Some(std::slice::from_raw_parts_mut(mask, n)) };
    let g = Gate { open: v[0], close: v[1], hold: v[2], decay: v[3], attack: v[4], release: v[5], floor: v[6] };
    g.run(x, channels as usize, s, mask);
    RP_OK
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Noise with quiet and loud stretches, from a fixed seed.
    fn noise(frames: usize, channels: usize) -> Vec<f64> {
        let mut s = 0x9e37_79b9_7f4a_7c15u64;
        (0..frames * channels)
            .map(|i| {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                let loud = if (i / channels / 3000).is_multiple_of(2) { 0.05 } else { 1.5 };
                (s as f64 / u64::MAX as f64 * 2.0 - 1.0) * loud
            })
            .collect()
    }

    fn worst(a: &[f64], b: &[f64]) -> f64 {
        assert_eq!(a.len(), b.len());
        a.iter().zip(b).map(|(a, b)| (a - b).abs()).fold(0.0, f64::max)
    }

    #[test]
    fn the_logarithm_and_the_power_are_the_exact_ones_to_1e_13() {
        let mut x = 1e-9;
        while x < 1e6 {
            assert!((log2(x) - x.log2()).abs() < 1e-13 * x.log2().abs().max(1.0), "log2({x})");
            x *= 1.000_37;
        }
        for x in [1.0, 2.0, 0.5, 1024.0] {
            assert_eq!(log2(x), x.log2());
        }
        let mut e = -60.0;
        while e < 60.0 {
            assert!((exp2(e) / e.exp2() - 1.0).abs() < 1e-13, "exp2({e})");
            e += 0.001_7;
        }
        assert_eq!(exp2(0.0), 1.0); // no reduction leaves the samples as they are
    }

    /// The three effects one after the other over blocks of these lengths, `go` times round.
    fn all(x: &mut [f64], channels: usize, blocks: &[usize]) {
        let coef = [[1.1, -1.9, 0.85, -1.9, 0.95], [0.9, -0.3, 0.2, -0.4, 0.2], [1.2, -1.0, 0.3, -0.9, 0.4]];
        let c = Compress {
            threshold: -20.0, slope: 0.25, knee: 6.0, attack: 0.99, release: 0.9995, makeup: 3.0, link: 0.5, branching: false,
        };
        let (mut z, mut s) = (vec![0.0; 2 * 3 * channels], vec![0.0; 2 * channels]);
        let mut l = vec![0.0; limit_state(channels, 96)];
        let (mut at, mut k) = (0, 0);
        while at < x.len() {
            let n = (blocks[k % blocks.len()] * channels).min(x.len() - at);
            let b = &mut x[at..at + n];
            biquads(b, channels, &coef, &mut z);
            c.run(b, channels, &mut s);
            limit(b, channels, -1.0, 0.999, 96, &mut l);
            at += n;
            k += 1;
        }
    }

    #[test]
    fn blocks_of_any_length_give_one_calls_samples() {
        for channels in [1, 2, 3, 6] {
            let src = noise(20_000, channels);
            let mut one = src.clone();
            all(&mut one, channels, &[20_000]);
            assert!(worst(&one, &src) > 0.1); // they do something
            let mut many = src.clone();
            all(&mut many, channels, &[1, 7, 513, 64, 2000, 95, 96, 97]);
            assert!(worst(&one, &many) < 1e-9, "{channels} channels: {}", worst(&one, &many));
        }
    }

    #[test]
    fn no_sample_passes_the_limiters_ceiling_and_quiet_sound_is_only_late() {
        for n in [0usize, 1, 5, 96, 700] {
            let src = noise(30_000, 2);
            let mut x = src.clone();
            limit(&mut x, 2, -1.0, 0.9995, n, &mut vec![0.0; limit_state(2, n)]);
            let top = x.iter().fold(0.0f64, |m, v| m.max(v.abs()));
            assert!(top <= 10f64.powf(-0.05) && top > 0.85, "look-ahead {n}: {top}");
            let quiet: Vec<f64> = src.iter().map(|v| v * 0.1).collect();
            let mut y = quiet.clone();
            limit(&mut y, 2, -1.0, 0.9995, n, &mut vec![0.0; limit_state(2, n)]);
            assert_eq!(y[2 * n..], quiet[..quiet.len() - 2 * n]);
        }
    }

    #[test]
    fn silence_after_sound_leaves_no_denormal_memory() {
        let coef = [[1.1, -1.9, 0.85, -1.9, 0.95]];
        let (mut z, mut s) = (vec![0.0; 4], vec![0.0; 4]);
        let c = Compress {
            threshold: -40.0, slope: 0.25, knee: 6.0, attack: 0.9, release: 0.99, makeup: 0.0, link: 1.0, branching: false,
        };
        biquads(&mut noise(6000, 2), 2, &coef, &mut z);
        c.run(&mut noise(6000, 2), 2, &mut s);
        assert!(z.iter().any(|v| *v != 0.0) && s[1] > 1.0);
        biquads(&mut vec![0.0; 40_000], 2, &coef, &mut z);
        c.run(&mut vec![0.0; 40_000], 2, &mut s);
        assert!(z.iter().chain(&s).all(|v| *v == 0.0), "{z:?} {s:?}");
    }

    fn gate_set() -> Gate {
        Gate { open: 0.2, close: 0.1, hold: 1000.0, decay: 0.9958, attack: 0.9795, release: 0.99979, floor: 0.063 }
    }

    /// The gate's loop as dynamics.py writes it, one frame at a time.
    fn gate_reference(x: &mut [f64], channels: usize, g: &Gate, state: &mut [f64; 4], mask: &mut Vec<u8>) {
        let [mut env, open, mut below, mut gain] = *state;
        let mut is_open = open != 0.0;
        for frame in x.chunks_exact_mut(channels) {
            let p = frame.iter().map(|v| v.abs()).fold(f64::MIN, f64::max).max(0.0);
            env = (env * g.decay).max(p);
            if is_open {
                if env < g.close {
                    below += 1.0;
                    if below > g.hold {
                        is_open = false;
                    }
                } else {
                    below = 0.0;
                }
            } else if env > g.open {
                is_open = true;
                below = 0.0;
            }
            gain = if is_open { 1.0 + (gain - 1.0) * g.attack } else { g.floor + (gain - g.floor) * g.release };
            frame.iter_mut().for_each(|v| *v *= gain);
            mask.push(is_open as u8);
        }
        *state = [env, is_open as u8 as f64, below, gain];
    }

    #[test]
    fn the_gate_is_the_reference_loop_whatever_the_blocks() {
        let g = gate_set();
        for channels in [1, 2, 5] {
            let src = noise(40_000, channels);
            let (mut want, mut rs, mut rm) = (src.clone(), [0.0, 0.0, 0.0, g.floor], Vec::new());
            gate_reference(&mut want, channels, &g, &mut rs, &mut rm);
            assert!(rm.contains(&0) && rm.contains(&1), "the noise opens and closes the gate");
            for blocks in [vec![40_000usize], vec![1, 7, 513, 64, 2000, 95]] {
                let (mut x, mut st, mut mask) = (src.clone(), [0.0, 0.0, 0.0, g.floor], vec![9u8; 40_000]);
                let (mut at, mut k) = (0, 0);
                while at < 40_000 {
                    let n = blocks[k % blocks.len()].min(40_000 - at);
                    g.run(&mut x[at * channels..(at + n) * channels], channels, &mut st, Some(&mut mask[at..at + n]));
                    at += n;
                    k += 1;
                }
                assert!(x == want, "{channels} channels, blocks {blocks:?}: samples differ");
                assert!(mask == rm && st == rs, "{channels} channels, blocks {blocks:?}: mask or state differ");
            }
        }
    }

    #[test]
    fn wrong_gate_arguments_are_refused_before_anything_is_read() {
        let (mut x, mut s) = (vec![0.5f64; 8], [0.0, 0.0, 0.0, 0.1f64]);
        let mut mask = [0u8; 4];
        let set = [0.02, 0.01, 100.0, 0.99, 0.98, 0.999, 0.05];
        unsafe {
            let (xp, sp, mp) = (x.as_mut_ptr(), s.as_mut_ptr(), mask.as_mut_ptr());
            assert_eq!(rp_rack_gate(xp, 4, 2, set.as_ptr(), sp, 4, mp), RP_OK);
            assert_eq!(rp_rack_gate(xp, 4, 2, set.as_ptr(), sp, 4, std::ptr::null_mut()), RP_OK);
            assert_eq!(rp_rack_gate(xp, 0, 2, set.as_ptr(), sp, 4, std::ptr::null_mut()), RP_OK);
            assert_eq!(rp_rack_gate(xp, 4, 2, set.as_ptr(), sp, 3, mp), RP_E_ARG);
            assert_eq!(rp_rack_gate(xp, 4, 2, std::ptr::null(), sp, 4, mp), RP_E_ARG);
            assert_eq!(rp_rack_gate(std::ptr::null_mut(), 4, 2, set.as_ptr(), sp, 4, mp), RP_E_ARG);
            assert_eq!(rp_rack_gate(xp, u64::MAX, 2, set.as_ptr(), sp, 4, mp), RP_E_ARG);
            assert_eq!(rp_rack_gate(xp, 4, 0, set.as_ptr(), sp, 4, mp), RP_E_ARG);
            for (i, bad) in [(0, -1.0), (1, f64::NAN), (3, 1.5), (4, -0.1), (5, 2.0), (6, -1.0), (2, f64::INFINITY)] {
                let mut t = set;
                t[i] = bad;
                assert_eq!(rp_rack_gate(xp, 4, 2, t.as_ptr(), sp, 4, mp), RP_E_ARG, "setting {i}");
            }
            for (i, bad) in [(0, f64::NAN), (1, 0.5), (2, -1.0), (3, f64::INFINITY)] {
                let mut t = [0.0, 0.0, 0.0, 0.1];
                t[i] = bad;
                assert_eq!(rp_rack_gate(xp, 4, 2, set.as_ptr(), t.as_mut_ptr(), 4, mp), RP_E_ARG, "state {i}");
            }
        }
    }

    #[test]
    fn wrong_arguments_are_refused_before_anything_is_read() {
        let (mut x, mut s) = (vec![0.5f64; 8], vec![0.0f64; 4]);
        let k = [1.0, 0.0, 0.0, 0.0, 0.0];
        let set = [-20.0, 0.25, 6.0, 0.9, 0.99, 0.0, 1.0, 0.0];
        unsafe {
            let (x, s, k) = (x.as_mut_ptr(), s.as_mut_ptr(), k.as_ptr());
            assert_eq!(rp_rack_biquads(x, 4, 2, k, 1, s, 4), RP_OK);
            assert_eq!(rp_rack_biquads(x, 4, 2, k, 1, s, 3), RP_E_ARG);
            assert_eq!(rp_rack_biquads(std::ptr::null_mut(), 4, 2, k, 1, s, 4), RP_E_ARG);
            assert_eq!(rp_rack_biquads(x, u64::MAX, 2, k, 1, s, 4), RP_E_ARG);
            assert_eq!(rp_rack_biquads(x, 4, 0, k, 1, s, 0), RP_E_ARG);
            assert_eq!(rp_rack_compress(x, 4, 2, set.as_ptr(), s, 4), RP_OK);
            for (i, bad) in [(0, f64::NAN), (1, 2.0), (2, -1.0), (3, 1.5), (4, -0.1), (6, 2.0)] {
                let mut t = set;
                t[i] = bad;
                assert_eq!(rp_rack_compress(x, 4, 2, t.as_ptr(), s, 4), RP_E_ARG, "setting {i}");
            }
            assert_eq!(rp_rack_limit(x, 4, 2, -1.0, 0.99, 1, s, 4), RP_E_ARG); // 5 needed
            assert_eq!(rp_rack_limit(x, 4, 2, f64::INFINITY, 0.99, 0, s, 1), RP_E_ARG);
            assert_eq!(rp_rack_limit(x, 0, 2, -1.0, 0.99, 0, s, 1), RP_OK);
        }
    }
}
