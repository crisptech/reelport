//! Playback speed with the pitch kept: time-scale modification by WSOLA (Verhelst and Roelands, ICASSP 1993).
//! The output is made of Hann frames of 2 x Hs samples laid down every Hs samples (overlap-add, the two
//! window halves sum to 1). Frame k is read from the input at `a_k`, which follows the nominal position (speed x
//! Hs further on per frame) but may move up to `tol` samples either way to the place whose first half best
//! continues the previous frame's second half (normalised cross-correlation, searched on a 4:1 decimated mono
//! sum, then refined at full rate), so the splices fall on similar waveforms and the pitch stays.
//!
//! Transients: an onset (an energy jump in 2.7 ms blocks) must not be cut by a splice or laid down twice.
//! When the previous frame's second half holds an onset, the next frame continues it exactly (contiguous frames
//! reproduce the input sample for sample); when an onset lies ahead, the next frame is kept short of it so it
//! falls into a second half; and no later frame may start at or before an onset already laid down (no
//! doubling at slow speeds). Each rule gives way when following it would take the frame more than
//! MAX_DRIFT_S from the nominal position (dense onsets at high speeds), so the time line never drifts.
//!
//! The time line: hop k of the output (Hs samples between the centres of frames k-1 and k) stands for the input
//! from `nominal(k-1) + Hs` on, at the hop's speed; the sound clock is fed these segments. At exactly 1x with
//! contiguous frames on their nominal positions the output equals the input sample for sample, and the pipeline
//! then leaves the stretcher out altogether (`in_step`, `hand_back`).

use std::collections::VecDeque;

pub const MIN_SPEED: f64 = 0.25;
pub const MAX_SPEED: f64 = 4.0;
/// Speeds are set in steps of this size.
pub const SPEED_STEP: f64 = 0.05;
/// The synthesis hop (frames are twice as long) and the search tolerance either way. Tried on the chord and click
/// tests (m6dsp.py): 24 or 32 ms hops lower the chord's spectral distance by 0.3 to 0.4 dB but give up on clicks
/// (3 to 9 of 22 missing at 2x and 0.25x) and move the marker bursts by up to 0.13 %; 12 ms raises it by 1.2 dB.
const HOP_S: f64 = 0.016;
const TOLERANCE_S: f64 = 0.010;
/// The decimation of the coarse search.
const DECIMATE: usize = 4;
/// Frames may stray this far (seconds of input) from the nominal position to keep an onset whole.
const MAX_DRIFT_S: f64 = 0.032;

/// A speed rounded to the 0.05 steps, or None outside 0.25 to 4 (or not a number).
pub fn round_speed(s: f64) -> Option<f64> {
    if !s.is_finite() {
        return None;
    }
    let r = ((s / SPEED_STEP).round() * SPEED_STEP * 100.0).round() / 100.0;
    (MIN_SPEED - 1e-9..=MAX_SPEED + 1e-9).contains(&r).then_some(r)
}

/// One hop of output: its length in frames, the input position (frames from the stream's start) its first
/// frame stands for, and the speed over it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Hop {
    pub frames: usize,
    pub at: f64,
    pub speed: f64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct StretchStats {
    pub hops: u64,
    pub contiguous: u64,
    pub onsets: u64,
    /// Onsets kept whole, and those given up (too far from the nominal position).
    pub kept: u64,
    pub given_up: u64,
}

pub struct Stretch {
    ch: usize,
    /// Synthesis hop; frames are 2 x hs long.
    hs: usize,
    tol: i64,
    max_drift: i64,
    /// Rising half of the Hann window (the falling half is 1 - rising).
    rise: Vec<f32>,
    block: usize,
    /// Interleaved input from absolute frame `base` on, and its mono sum.
    input: Vec<f32>,
    mono: Vec<f32>,
    base: i64,
    fed: i64,
    ended: bool,
    /// Start of the previous frame and its nominal start (absolute input frames).
    prev: i64,
    prev_nominal: f64,
    /// How far the frames are from their nominal positions, smoothed (the media time line follows it).
    drift: f64,
    speed: f64,
    /// Onsets found ahead: (first, last) input frame of the attack, oldest first; `scanned`: input looked at.
    onsets: VecDeque<(i64, i64)>,
    scanned: i64,
    energy: VecDeque<f64>,
    last_onset: i64,
    /// No frame may start at or before this (the end of the last onset laid down).
    floor: i64,
    /// The onset rule (on by default; off is a measurement control).
    pub transients: bool,
    pub stats: StretchStats,
    target: Vec<f32>,
    region: Vec<f32>,
}

const NONE: i64 = i64::MIN / 4;

impl Stretch {
    pub fn new(rate: u32, channels: usize) -> Stretch {
        let hs = ((rate as f64 * HOP_S).round() as usize).max(16) & !1;
        let n = 2 * hs;
        let rise = (0..hs).map(|i| (0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / n as f64).cos()) as f32).collect();
        Stretch {
            ch: channels.max(1),
            hs,
            tol: (rate as f64 * TOLERANCE_S).round() as i64,
            max_drift: (rate as f64 * MAX_DRIFT_S).round() as i64,
            rise,
            block: ((rate as f64 * 0.00267).round() as usize).max(8),
            input: Vec::new(),
            mono: Vec::new(),
            base: 0,
            fed: 0,
            ended: false,
            prev: -(hs as i64),
            prev_nominal: -(hs as f64),
            drift: 0.0,
            speed: 1.0,
            onsets: VecDeque::new(),
            scanned: 0,
            energy: VecDeque::new(),
            last_onset: NONE,
            floor: NONE,
            transients: true,
            stats: StretchStats::default(),
            target: Vec::new(),
            region: Vec::new(),
        }
    }

    pub fn hop_frames(&self) -> usize {
        self.hs
    }

    pub fn speed(&self) -> f64 {
        self.speed
    }

    /// The speed for the hops from the next one on.
    pub fn set_speed(&mut self, s: f64) {
        self.speed = s.clamp(MIN_SPEED, MAX_SPEED);
    }

    /// Starts at absolute input frame `at` (where the next input pushed begins): the first hop continues from
    /// there as if the frames before had been contiguous (no jump when the stretcher takes over from copying).
    pub fn start(&mut self, at: i64, speed: f64) {
        self.input.clear();
        self.mono.clear();
        self.base = at;
        self.fed = at;
        self.ended = false;
        self.prev = at - self.hs as i64;
        self.prev_nominal = self.prev as f64;
        self.drift = 0.0;
        self.speed = speed.clamp(MIN_SPEED, MAX_SPEED);
        self.onsets.clear();
        self.scanned = at;
        self.energy.clear();
        self.last_onset = NONE;
        self.floor = NONE;
    }

    /// Appends input (interleaved, the device's channels and rate).
    pub fn push(&mut self, data: &[f32]) {
        let ch = self.ch;
        self.input.extend_from_slice(data);
        let inv = 1.0 / ch as f32;
        self.mono.extend(data.chunks_exact(ch).map(|f| f.iter().sum::<f32>() * inv));
        self.fed += (data.len() / ch) as i64;
    }

    /// No more input: what is missing reads as silence.
    pub fn finish(&mut self) {
        self.ended = true;
    }

    pub fn ended(&self) -> bool {
        self.ended
    }

    /// The input position the output has reached (the centre of the previous frame): past the input's end,
    /// everything pushed has been played.
    pub fn reached(&self) -> f64 {
        self.prev_nominal + self.hs as f64
    }

    pub fn fed(&self) -> i64 {
        self.fed
    }

    fn nominal(&self) -> f64 {
        self.prev_nominal + self.speed * self.hs as f64
    }

    /// Input frames still needed before the next hop can be made (0: ready).
    pub fn wanted(&self) -> usize {
        if self.ended {
            return 0;
        }
        let hs = self.hs as i64;
        let reach = if self.fast_path() {
            self.prev + 4 * hs
        } else {
            self.nominal().ceil() as i64 + 2 * self.tol + self.max_drift + 4 * hs + 2 * self.block as i64
        };
        (reach - self.fed).max(0) as usize
    }

    /// The next hop is plain copying: 1x, and the previous frame on its nominal position.
    fn fast_path(&self) -> bool {
        self.speed == 1.0 && self.prev as f64 == self.prev_nominal
    }

    /// Whether the stretcher can hand over to plain copying (1x, the last frame contiguous and on its nominal
    /// position): from `hand_back`'s position on, the input plays as it is.
    pub fn in_step(&self) -> bool {
        self.fast_path()
    }

    /// Hands back the input pushed beyond the output so far (to `out`) and returns the input frame it starts at.
    pub fn hand_back(&mut self, out: &mut Vec<f32>) -> i64 {
        let from = self.prev + self.hs as i64;
        let i = ((from - self.base).max(0) as usize).min(self.mono.len());
        out.extend_from_slice(&self.input[i * self.ch..]);
        let at = self.base + i as i64;
        self.input.clear();
        self.mono.clear();
        self.base = self.fed;
        at
    }

    fn sample(&self, frame: i64, c: usize) -> f32 {
        let i = frame - self.base;
        if i < 0 || i >= self.mono.len() as i64 {
            return 0.0;
        }
        self.input[i as usize * self.ch + c]
    }

    fn mono_at(&self, frame: i64) -> f32 {
        let i = frame - self.base;
        if i < 0 || i >= self.mono.len() as i64 {
            return 0.0;
        }
        self.mono[i as usize]
    }

    /// Looks for onsets in the input up to `until`: a block 9 dB above the one before and above the mean of the
    /// eight before, and above -70 dBFS; at most one per 2.5 hops.
    fn scan(&mut self, until: i64) {
        let b = self.block as i64;
        let floor = b as f64 * 1e-7;
        while self.scanned + b <= until.min(self.fed) {
            let mut e = 0.0f64;
            for f in self.scanned..self.scanned + b {
                let v = self.mono_at(f) as f64;
                e += v * v;
            }
            let mean = if self.energy.is_empty() { 0.0 } else { self.energy.iter().sum::<f64>() / self.energy.len() as f64 };
            let last = self.energy.back().copied().unwrap_or(0.0);
            if e > floor && e > 8.0 * mean + floor && e > 8.0 * last && self.scanned - self.last_onset > (self.hs as i64 * 5) / 2 {
                self.onsets.push_back((self.scanned - b, self.scanned + 2 * b));
                self.last_onset = self.scanned;
                self.stats.onsets += 1;
            }
            self.energy.push_back(e);
            if self.energy.len() > 8 {
                self.energy.pop_front();
            }
            self.scanned += b;
        }
    }

    /// Where the next frame starts.
    fn place(&mut self) -> i64 {
        let hs = self.hs as i64;
        let n = 2 * hs;
        let natural = self.prev + hs;
        if self.fast_path() {
            return natural;
        }
        let nominal = self.nominal().round() as i64;
        let max_drift = self.max_drift;
        let (mut lo, mut hi) = (nominal - self.tol, nominal + self.tol);
        if self.transients {
            self.scan(nominal + 2 * self.tol + max_drift + 2 * n);
            // onsets the previous frame laid down in its first half (or skipped): done with
            while self.onsets.front().is_some_and(|&(_, p1)| p1 < self.prev + hs) {
                let (_, p1) = self.onsets.pop_front().unwrap();
                self.floor = self.floor.max(p1);
            }
            if let Some(&(p0, p1)) = self.onsets.front() {
                if p0 < self.prev + n {
                    // in (or reaching into) the previous frame's second half: continue that frame exactly (and the
                    // next one too when the onset reaches past this frame's first half)
                    if p1 < self.prev + n {
                        self.onsets.pop_front();
                    }
                    self.floor = self.floor.max(p1);
                    if (natural - nominal).abs() <= max_drift {
                        self.stats.kept += 1;
                        return natural;
                    }
                    self.stats.given_up += 1;
                } else if p0 - hs < hi {
                    // ahead, within this frame's reach: keep the frame short of it, so the onset falls into
                    // this frame's second half
                    let cap = p0 - hs;
                    if (cap - nominal).abs() <= max_drift {
                        hi = cap;
                        lo = lo.min(hi);
                    }
                }
            }
            // (the floor is at most a lock's drift plus a frame ahead of the nominal position when it is set, and the
            // nominal position catches up with it, so this bound only guards against the unexpected)
            if self.floor != NONE && self.floor + 1 > lo && self.floor + 1 - nominal <= max_drift + n {
                lo = self.floor + 1;
                if hi < lo {
                    hi = lo + self.tol;
                }
            }
        }
        if self.speed == 1.0 && (lo..=hi).contains(&natural) {
            // 1x: continuing exactly is the best match there is
            return natural;
        }
        self.search(natural, lo, hi)
    }

    /// The start in [lo, hi] whose first half best continues the input at `natural` (normalised correlation;
    /// coarse on 4:1 box-decimated mono, then refined around the best at full rate).
    fn search(&mut self, natural: i64, lo: i64, hi: i64) -> i64 {
        let hs = self.hs;
        let d = DECIMATE;
        let len = hs / d;
        // the target (the previous frame's second half) and the candidates' region, decimated
        self.target.clear();
        for j in 0..len {
            let at = natural + (j * d) as i64;
            self.target.push((0..d as i64).map(|q| self.mono_at(at + q)).sum());
        }
        let count = ((hi - lo) as usize) / d + 1;
        self.region.clear();
        for j in 0..count + len {
            let at = lo + (j * d) as i64;
            self.region.push((0..d as i64).map(|q| self.mono_at(at + q)).sum());
        }
        let mut energy: f64 = self.region[..len].iter().map(|&v| v as f64 * v as f64).sum();
        let mut best = (f64::NEG_INFINITY, lo);
        for m in 0..count {
            let c: f32 = self.region[m..m + len].iter().zip(&self.target).map(|(a, b)| a * b).sum();
            let s = c as f64 / (energy + 1e-12).sqrt();
            if s > best.0 {
                best = (s, lo + (m * d) as i64);
            }
            let (out, inn) = (self.region[m] as f64, self.region[m + len] as f64);
            energy = (energy - out * out + inn * inn).max(0.0);
        }
        let (rlo, rhi) = ((best.1 - d as i64).max(lo), (best.1 + d as i64).min(hi));
        let mut fine = (f64::NEG_INFINITY, best.1);
        for at in rlo..=rhi {
            let (mut c, mut e) = (0.0f64, 1e-12f64);
            for j in 0..hs as i64 {
                let v = self.mono_at(at + j) as f64;
                c += v * self.mono_at(natural + j) as f64;
                e += v * v;
            }
            let s = c / e.sqrt();
            if s > fine.0 {
                fine = (s, at);
            }
        }
        fine.1
    }

    /// Makes the next hop (`hop_frames` frames, interleaved) onto `out`; None until enough input is there.
    pub fn hop(&mut self, out: &mut Vec<f32>) -> Option<Hop> {
        if self.wanted() > 0 {
            return None;
        }
        let hs = self.hs as i64;
        let nominal = self.nominal();
        let a = self.place();
        let from = self.prev + hs;
        let ch = self.ch;
        if a == from {
            self.stats.contiguous += 1;
            for j in 0..hs {
                for c in 0..ch {
                    out.push(self.sample(a + j, c));
                }
            }
        } else {
            for j in 0..self.hs {
                let w = self.rise[j];
                for c in 0..ch {
                    out.push((1.0 - w) * self.sample(from + j as i64, c) + w * self.sample(a + j as i64, c));
                }
            }
        }
        // the time line: this hop starts at the previous frame's centre; the media time given for it follows where
        // the frames really are (`drift`, smoothed: it moves by at most 0.9 of a hop's media per hop, so the media
        // time never runs backwards nor faster than 1.9 x the speed)
        let at = self.prev_nominal + hs as f64 + self.drift;
        let step = 0.9 * self.speed * hs as f64;
        let drift = self.drift + ((a as f64 - nominal) - self.drift).clamp(-step, step);
        let next = nominal + hs as f64 + drift;
        let hop = Hop { frames: self.hs, at, speed: (next - at) / hs as f64 };
        self.prev = a;
        self.prev_nominal = nominal;
        self.drift = drift;
        if self.speed == 1.0 && a == from && a as f64 != nominal {
            // back at 1x and contiguous: the time line moves to where the input really is (a jump of at most the
            // search tolerance), so the hops from here on copy
            self.prev_nominal = a as f64;
            self.drift = 0.0;
        }
        self.stats.hops += 1;
        self.trim();
        Some(hop)
    }

    /// Drops input no frame can reach again.
    fn trim(&mut self) {
        let keep_from = self.prev.min(self.prev_nominal as i64) - self.tol - 4 * self.hs as i64;
        let drop = (keep_from - self.base).max(0) as usize;
        if drop > 1 << 15 && drop <= self.mono.len() {
            self.input.drain(..drop * self.ch);
            self.mono.drain(..drop);
            self.base += drop as i64;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub fn run(input: &[f32], ch: usize, speed: f64, transients: bool) -> (Vec<f32>, Vec<Hop>, StretchStats) {
        let mut s = Stretch::new(48000, ch);
        s.transients = transients;
        s.start(0, speed);
        let mut out = Vec::new();
        let mut hops = Vec::new();
        let mut fed = 0;
        loop {
            while s.wanted() > 0 && fed < input.len() {
                let n = (s.wanted() * ch).min(input.len() - fed).min(4096 * ch);
                s.push(&input[fed..fed + n]);
                fed += n;
            }
            if fed >= input.len() {
                s.finish();
            }
            match s.hop(&mut out) {
                Some(h) => hops.push(h),
                None => break,
            }
            if s.reached() >= (input.len() / ch) as f64 {
                break;
            }
        }
        (out, hops, s.stats)
    }

    #[test]
    fn speeds_round_to_steps() {
        assert_eq!(round_speed(1.0), Some(1.0));
        assert_eq!(round_speed(1.53), Some(1.55));
        assert_eq!(round_speed(0.25), Some(0.25));
        assert_eq!(round_speed(4.0), Some(4.0));
        assert_eq!(round_speed(0.2), None);
        assert_eq!(round_speed(4.1), None);
        assert_eq!(round_speed(f64::NAN), None);
    }

    #[test]
    fn one_x_copies_the_input_exactly() {
        let x: Vec<f32> = (0..96000).map(|i| (i as f32 * 0.013).sin() * 0.3 + ((i * 7919 % 1000) as f32 / 5000.0)).collect();
        let (out, hops, st) = run(&x, 2, 1.0, true);
        assert_eq!(st.contiguous, st.hops);
        let n = out.len().min(x.len());
        assert!(n > 90000);
        assert_eq!(&out[..n], &x[..n]);
        assert!(hops.windows(2).all(|w| (w[1].at - w[0].at - 768.0).abs() < 1e-9));
    }

    #[test]
    fn the_time_line_advances_at_the_speed() {
        let x: Vec<f32> = (0..48000 * 4).map(|i| (i as f32 * 0.057).sin() * 0.2).collect();
        for speed in [0.25, 0.5, 0.75, 1.5, 2.0, 4.0] {
            let (out, hops, _) = run(&x, 1, speed, true);
            for w in hops.windows(2) {
                let d = w[1].at - w[0].at;
                assert!(d > 0.0 && (d - speed * 768.0).abs() <= 0.9 * speed * 768.0 + 1e-6, "{speed}: {d}");
                assert!((w[0].at + w[0].speed * 768.0 - w[1].at).abs() < 1e-6, "{speed}: segments join");
            }
            let expect = (x.len() as f64 / speed) as usize;
            assert!(out.len() + 2 * 768 >= expect && out.len() <= expect + 3 * 768, "{speed}: {} vs {expect}", out.len());
        }
    }

    #[test]
    fn a_sine_keeps_its_pitch() {
        let x: Vec<f32> = (0..48000 * 3).map(|i| (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48000.0).sin() * 0.1).collect();
        for speed in [0.5, 2.0] {
            let (out, _, _) = run(&x, 1, speed, true);
            let mid = &out[out.len() / 4..out.len() * 3 / 4];
            let up = mid.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count() as f64;
            let hz = up / (mid.len() as f64 / 48000.0);
            assert!((hz - 440.0).abs() < 2.0, "{speed}: {hz}");
        }
    }

    #[test]
    fn clicks_are_laid_down_once() {
        // a click every 250 ms over quiet noise: at 0.5x and 2x every click comes out once, whole
        let mut x: Vec<f32> = (0..48000 * 3).map(|i| ((i * 7919 + 13) % 2001) as f32 / 2001.0 * 0.002 - 0.001).collect();
        for k in 0..12 {
            x[k * 12000 + 500] = 0.8;
            x[k * 12000 + 501] = -0.6;
        }
        for speed in [0.5, 2.0] {
            let (out, _, st) = run(&x, 1, speed, true);
            let peaks: Vec<usize> = (0..out.len()).filter(|&i| out[i] > 0.4).collect();
            let mut groups = 0;
            let mut last = usize::MAX / 2;
            for &p in &peaks {
                if p.abs_diff(last) > 100 {
                    groups += 1;
                }
                last = p;
            }
            assert_eq!(groups, 12, "{speed}: {st:?}");
            let bad: Vec<(usize, f32)> = peaks.iter().filter(|&&p| (out[p] - 0.8).abs() >= 1e-6).map(|&p| (p, out[p])).collect();
            assert!(bad.is_empty(), "{speed}: a click came out weighted {bad:?} {st:?}");
        }
    }
}
