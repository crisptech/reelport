//! Playback speed with the pitch kept: time-scale modification by a phase vocoder in an overlap-add frame
//! layout shared with WSOLA (Verhelst and Roelands, ICASSP 1993) for the frames that must be copied as they are.
//!
//! The output is made of frames of 2 x Hs samples laid down every Hs samples, each weighted by a Hann window
//! (the two halves that overlap sum to 1). Frame k stands for the input around `a_k`, which follows the nominal
//! position (speed x Hs further on per frame). Most frames are phase-vocoder frames: the input around the
//! frame's centre is analysed with a long Hann window (about 170 ms: the frequency resolution that keeps a bass
//! line and close chord notes apart), and every spectral peak's phase is carried on from the previous frame's
//! output by the peak's own frequency (measured from the phase it advanced between the two analyses) times Hs,
//! the bins around a peak keeping their phase relation to it (identity phase locking, Laroche and Dolson, "Improved
//! phase vocoder time-scale modification of audio", IEEE Trans. Speech and Audio Processing 1999). One rotation
//! per peak, found on the channels' mean, turns every channel alike, so the stereo image stays. Each stationary
//! tone keeps its frequency exactly, whatever else plays with it.
//!
//! Raw frames copy the input as it is. Transients: an onset (an energy jump in 2.7 ms blocks) must not be
//! smeared by the vocoder, cut by a splice or laid down twice. A frame that would hold an onset is a raw frame
//! placed so the onset falls in its second half (its place found by the best normalised correlation with what
//! the previous frame left, searched on a 4:1 decimated mono sum, then refined at full rate), and the next
//! frame continues it exactly (contiguous raw frames reproduce the input sample for sample); no later frame may
//! start at or before an onset already laid down (no doubling at slow speeds); and a vocoder frame near an onset
//! is analysed with a window short enough to leave the onset out. Each rule gives way when following it would take
//! the frame more than MAX_DRIFT_S from the nominal position (dense onsets at high speeds), so the time line never
//! drifts.
//!
//! The time line: hop k of the output (Hs samples between the centres of frames k-1 and k) stands for the input
//! from `nominal(k-1) + Hs` on, at the hop's speed; the sound clock is fed these segments. At the end of the input
//! the last hop is cut where its time line reaches the end, so the output is the input's length over the speed.
//! At exactly 1x with contiguous frames on their nominal positions the output equals the input sample for sample,
//! and the pipeline then leaves the stretcher out altogether (`in_step`, `hand_back`).

use super::fft::RealFft;
use std::collections::VecDeque;

pub const MIN_SPEED: f64 = 0.25;
pub const MAX_SPEED: f64 = 4.0;
/// Speeds are set in steps of this size.
pub const SPEED_STEP: f64 = 0.05;
/// The synthesis hop (frames are twice as long) and, for raw frames, the search tolerance either way. With the
/// vocoder (stage 8b) 21.3 ms hops measure as well as 16 ms ones (chord distance 1.49 to 1.89 dB against 1.57 to
/// 1.97, every click and marker kept) for three quarters of the work; WSOLA alone had lost clicks and time scale
/// with hops over 16 ms.
const HOP_S: f64 = 1024.0 / 48000.0;
const TOLERANCE_S: f64 = 0.010;
/// The decimation of the coarse search.
const DECIMATE: usize = 4;
/// Frames may stray this far (seconds of input) from the nominal position to keep an onset whole.
const MAX_DRIFT_S: f64 = 0.032;
/// The vocoder's longest analysis window (seconds, made a power of two in samples). Measured on the chord and
/// pitch-mix tests (stage 8b): 43 ms windows leave the chord's spectral distance at 2.8 to 3.1 dB and close notes
/// (131/165/196 Hz) up to 67 cents off; 85 ms 1.9 to 2.3 dB; 170 ms 1.5 to 2.1 dB and every note within 0.5 cent.
const ANALYSIS_S: f64 = 0.16;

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
    /// Phase-vocoder frames (the others are raw).
    pub vocoder: u64,
    pub onsets: u64,
    /// Onsets kept whole, and those given up (too far from the nominal position).
    pub kept: u64,
    pub given_up: u64,
}

/// What the previous frame was, for the vocoder's next frame.
#[derive(Clone, Copy, PartialEq)]
enum Prev {
    /// A raw frame starting at this input frame (its analysis is made when a vocoder frame follows).
    Raw(i64),
    /// A vocoder frame: its analysis and output spectra are in `Vocoder::pr/pi` and `yr/yi`.
    Vocoder,
}

/// The phase vocoder's state and buffers.
struct Vocoder {
    fft: RealFft,
    m: usize,
    /// Analysis window lengths, longest first, each with its Hann window and the synthesis weights over the
    /// frame (Hann of the frame over the analysis window there, so a frame left as it is equals a raw one).
    ladder: Vec<(usize, Vec<f32>, Vec<f32>)>,
    buf: Vec<f32>,
    /// Per channel analysis spectra (turned into the output spectra in place).
    xr: Vec<Vec<f32>>,
    xi: Vec<Vec<f32>>,
    /// The channels' mean: this frame's analysis, the previous frame's analysis and output.
    mr: Vec<f32>,
    mi: Vec<f32>,
    pr: Vec<f32>,
    pi: Vec<f32>,
    yr: Vec<f32>,
    yi: Vec<f32>,
    mag: Vec<f32>,
    peaks: Vec<usize>,
    /// The rotation of each bin (its peak's).
    rr: Vec<f32>,
    ri: Vec<f32>,
    prev: Prev,
    /// Centre of the previous frame (absolute input frames).
    prev_centre: i64,
}

impl Vocoder {
    fn new(rate: u32, hs: usize, ch: usize) -> Vocoder {
        let n = 2 * hs;
        let m = ((rate as f64 * ANALYSIS_S).round() as usize).next_power_of_two().max((2 * n).next_power_of_two()).max(16);
        let hann = |len: usize, i: usize| 0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / len as f64).cos();
        let mut lens = vec![];
        let mut na = m;
        while na >= 2 * n {
            lens.push(na);
            na /= 2;
        }
        if lens.last() != Some(&n) {
            lens.push(n);
        }
        let ladder = lens
            .into_iter()
            .map(|na| {
                let w: Vec<f32> = (0..na).map(|i| hann(na, i) as f32).collect();
                let syn = (0..n)
                    .map(|j| {
                        let d = hann(na, na / 2 - hs + j);
                        if d < 1e-9 {
                            1.0
                        } else {
                            (hann(n, j) / d) as f32
                        }
                    })
                    .collect();
                (na, w, syn)
            })
            .collect();
        let h = m / 2 + 1;
        Vocoder {
            fft: RealFft::new(m),
            m,
            ladder,
            buf: vec![0.0; m],
            xr: vec![vec![0.0; h]; ch],
            xi: vec![vec![0.0; h]; ch],
            mr: vec![0.0; h],
            mi: vec![0.0; h],
            pr: vec![0.0; h],
            pi: vec![0.0; h],
            yr: vec![0.0; h],
            yi: vec![0.0; h],
            mag: vec![0.0; h],
            peaks: Vec::new(),
            rr: vec![1.0; h],
            ri: vec![0.0; h],
            prev: Prev::Raw(0),
            prev_centre: 0,
        }
    }
}

/// atan2 to within 1e-6 rad (Abramowitz and Stegun 4.4.49 on the smaller ratio, then the octant).
fn atan2(y: f32, x: f32) -> f32 {
    let (ax, ay) = (x.abs(), y.abs());
    let (num, den) = if ay > ax { (ax, ay) } else { (ay, ax) };
    if den == 0.0 {
        return 0.0;
    }
    let t = num / den;
    let t2 = t * t;
    let mut a = 0.002_866_225_7f32;
    for c in [-0.016_165_737, 0.042_909_614, -0.075_289_64, 0.106_562_64, -0.142_089, 0.199_935_51, -0.333_331_45, 1.0] {
        a = a * t2 + c;
    }
    let mut r = a * t;
    if ay > ax {
        r = std::f32::consts::FRAC_PI_2 - r;
    }
    if x < 0.0 {
        r = std::f32::consts::PI - r;
    }
    if y < 0.0 {
        -r
    } else {
        r
    }
}

/// sin and cos to within 4e-7 (a quarter turn taken off, then Taylor series on [-pi/4, pi/4]).
fn sin_cos(x: f32) -> (f32, f32) {
    let q = (x * std::f32::consts::FRAC_2_PI).round();
    let r = x - q * std::f32::consts::FRAC_PI_2;
    let r2 = r * r;
    let s = r * (1.0 + r2 * (-1.0 / 6.0 + r2 * (1.0 / 120.0 + r2 * (-1.0 / 5040.0))));
    let c = 1.0 + r2 * (-0.5 + r2 * (1.0 / 24.0 + r2 * (-1.0 / 720.0 + r2 * (1.0 / 40320.0))));
    match (q as i64).rem_euclid(4) {
        0 => (s, c),
        1 => (c, -s),
        2 => (-s, -c),
        _ => (-c, s),
    }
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
    /// The input copied while the stretcher was out (the last frames before it takes over), interleaved.
    history: VecDeque<f32>,
    /// Start of the previous frame and its nominal start (absolute input frames).
    prev: i64,
    prev_nominal: f64,
    /// Whether the previous frame was raw (its second half is the input from `prev + hs`); else its second half,
    /// windowed, is `tail` (interleaved) and, as it is, `tail_mono`.
    prev_raw: bool,
    tail: Vec<f32>,
    tail_mono: Vec<f32>,
    /// How far the frames are from their nominal positions, smoothed (the media time line follows it).
    drift: f64,
    speed: f64,
    /// Onsets found ahead: (first, loudest, last) input frame of the attack, oldest first; `past`: those behind
    /// (kept for the analysis windows); `scanned`: input looked at.
    onsets: VecDeque<(i64, i64, i64)>,
    past: VecDeque<(i64, i64, i64)>,
    /// The previous frame was placed for an onset on the nominal time line (its continuation is on it too).
    anchored: bool,
    scanned: i64,
    energy: VecDeque<f64>,
    last_onset: i64,
    /// No frame may start at or before this (the end of the last onset laid down).
    floor: i64,
    /// The onset rule (on by default; off is a measurement control).
    pub transients: bool,
    /// The last hop cut where the input ends (on by default; off, the stage 8 behaviour, is a test control: whole
    /// hops to the end, up to a hop of the last frame's fade after it).
    pub cut_end: bool,
    /// Test control (the stage 8b time line): the drift smoothed at onset frames too, so the clock catches up
    /// with an onset frame over several hops.
    pub smooth_onsets: bool,
    /// Test control (stage 8b): the first block after a start counts as an onset.
    pub start_onset: bool,
    pub stats: StretchStats,
    target: Vec<f32>,
    region: Vec<f32>,
    frame: Vec<f32>,
    pv: Vocoder,
}

const NONE: i64 = i64::MIN / 4;

impl Stretch {
    pub fn new(rate: u32, channels: usize) -> Stretch {
        let hs = ((rate as f64 * HOP_S).round() as usize).max(16) & !1;
        let n = 2 * hs;
        let rise = (0..hs).map(|i| (0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / n as f64).cos()) as f32).collect();
        let ch = channels.max(1);
        Stretch {
            ch,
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
            history: VecDeque::new(),
            prev: -(hs as i64),
            prev_nominal: -(hs as f64),
            prev_raw: true,
            tail: vec![0.0; hs * ch],
            tail_mono: vec![0.0; hs],
            drift: 0.0,
            speed: 1.0,
            onsets: VecDeque::new(),
            past: VecDeque::new(),
            anchored: false,
            scanned: 0,
            energy: VecDeque::new(),
            last_onset: NONE,
            floor: NONE,
            transients: true,
            cut_end: true,
            smooth_onsets: false,
            start_onset: false,
            stats: StretchStats::default(),
            target: Vec::new(),
            region: Vec::new(),
            frame: vec![0.0; n * ch],
            pv: Vocoder::new(rate, hs, ch),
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

    /// Input copied past the stretcher while it is out (interleaved): the last of it is kept, so the analysis
    /// windows reach back across the moment it takes over.
    pub fn remember(&mut self, data: &[f32]) {
        let keep = (self.pv.m / 2 + 2 * self.hs) * self.ch;
        if data.len() >= keep {
            self.history.clear();
            self.history.extend(&data[data.len() - keep..]);
        } else {
            self.history.extend(data);
            let extra = self.history.len().saturating_sub(keep);
            self.history.drain(..extra);
        }
    }

    /// Forgets the input remembered (a seek).
    pub fn forget(&mut self) {
        self.history.clear();
    }

    /// Starts at absolute input frame `at` (where the next input pushed begins): the first hop continues from
    /// there as if the frames before had been contiguous (no jump when the stretcher takes over from copying).
    pub fn start(&mut self, at: i64, speed: f64) {
        self.input.clear();
        self.mono.clear();
        let ch = self.ch;
        let kept = self.history.len() / ch;
        self.input.extend(self.history.iter());
        self.history.clear();
        let inv = 1.0 / ch as f32;
        self.mono.extend(self.input.chunks_exact(ch).map(|f| f.iter().sum::<f32>() * inv));
        self.base = at - kept as i64;
        self.fed = at;
        self.ended = false;
        self.prev = at - self.hs as i64;
        self.prev_nominal = self.prev as f64;
        self.prev_raw = true;
        self.pv.prev = Prev::Raw(self.prev);
        self.drift = 0.0;
        self.speed = speed.clamp(MIN_SPEED, MAX_SPEED);
        self.onsets.clear();
        self.past.clear();
        self.anchored = false;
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

    /// The input position the output has reached (where the next hop's time line starts): past the input's
    /// end, everything pushed has been played.
    pub fn reached(&self) -> f64 {
        self.prev_nominal + self.hs as f64 + self.drift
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
            let nominal = self.nominal().ceil() as i64;
            (nominal + 2 * self.tol + self.max_drift + 4 * hs + 2 * self.block as i64).max(nominal + hs + (self.pv.m / 2) as i64 + self.max_drift + 2 * self.block as i64)
        };
        (reach - self.fed).max(0) as usize
    }

    /// The next hop is plain copying: 1x, and the previous frame on its nominal position.
    fn fast_path(&self) -> bool {
        self.speed == 1.0 && self.prev as f64 == self.prev_nominal && self.prev_raw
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
            // an onset is a jump from the blocks before it: the first block after a start or a seek has none, so it
            // is not one (stage 8b took it for one: the first frame then played at 1x and the next hop at 3x at
            // 2x, which dropped a picture at the start of every 2x video; `start_onset` is that control)
            let before = !self.energy.is_empty() || self.start_onset;
            if before && e > floor && e > 8.0 * mean + floor && e > 8.0 * last && self.scanned - self.last_onset > (self.hs as i64 * 5) / 2 {
                let mut loud = self.scanned;
                for f in self.scanned..self.scanned + b {
                    if self.mono_at(f).abs() > self.mono_at(loud).abs() {
                        loud = f;
                    }
                }
                self.onsets.push_back((self.scanned - b, loud, self.scanned + 2 * b));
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

    /// An onset passed: kept for the analysis windows behind.
    fn pass(&mut self, o: (i64, i64, i64)) {
        self.past.push_back(o);
    }

    /// Where the next frame starts, whether it is a raw one, and whether it stands on the nominal time line
    /// (an onset frame placed on it, or its continuation).
    fn place(&mut self) -> (i64, bool, bool) {
        let hs = self.hs as i64;
        let n = 2 * hs;
        let natural = self.prev + hs;
        if self.fast_path() {
            return (natural, true, false);
        }
        let nominal = self.nominal().round() as i64;
        let max_drift = self.max_drift;
        let (mut lo, mut hi) = (nominal - self.tol, nominal + self.tol);
        if self.transients {
            self.scan(nominal + hs + (self.pv.m / 2) as i64 + 2 * self.tol + max_drift + 2 * n);
            // onsets the previous frame laid down in its first half (or skipped): done with
            while self.onsets.front().is_some_and(|&(_, _, p1)| p1 < self.prev + hs) {
                let o = self.onsets.pop_front().unwrap();
                self.floor = self.floor.max(o.2);
                self.pass(o);
            }
            let keep_from = self.prev + hs - (self.pv.m / 2) as i64 - self.tol - max_drift;
            while self.past.front().is_some_and(|&(_, _, p1)| p1 < keep_from) {
                self.past.pop_front();
            }
            if let Some(&(p0, pk, p1)) = self.onsets.front() {
                // how far a frame may stray for an onset: the drift allowed, or what the speed takes (the onset frame
                // and its continuation stand (speed - 1) hops apart on the nominal line)
                let limit = max_drift.max((((self.speed - 1.0).abs() + 0.5) * (hs + self.block as i64) as f64) as i64);
                if p0 < self.prev + n {
                    // in (or reaching into) the previous frame's second half: continue that frame exactly (and the
                    // next one too when the onset reaches past this frame's first half)
                    if p1 < self.prev + n {
                        let o = self.onsets.pop_front().unwrap();
                        self.pass(o);
                    }
                    self.floor = self.floor.max(p1);
                    if self.prev_raw && (natural - nominal).abs() <= limit {
                        self.stats.kept += 1;
                        return (natural, true, self.anchored);
                    }
                    self.stats.given_up += 1;
                } else {
                    // the onset's time on the nominal line, in output frames from this frame's centre
                    let xs = (pk - (nominal + hs)) as f64 / self.speed;
                    let g = (self.block / 2) as i64;
                    if xs < (hs + g) as f64 {
                        // the onset frame: the first whose second half reaches the onset (from half a block before its
                        // loudest sample), placed so the onset is heard when the nominal time line says; the frames
                        // after continue it exactly. Searched a little (half a millisecond) for the splice before it.
                        let want = pk - hs - xs.round() as i64;
                        let floor = if self.floor == NONE { i64::MIN } else { self.floor + 1 };
                        let (alo, ahi) = ((pk - g - n + 1).max(floor), pk - g - hs);
                        let a0 = want.clamp(alo.min(ahi), ahi);
                        let r = (self.tol / 20).max(1);
                        let (lo2, hi2) = ((a0 - r).max(alo), (a0 + r).min(ahi));
                        if lo2 <= hi2 && (a0 - nominal).abs() <= limit {
                            return (self.search(lo2, hi2), true, true);
                        }
                        // too far: given up, this frame goes on as usual
                    } else {
                        // the onset lies beyond this frame: keep the frame clear of it
                        hi = hi.min(p0 - n);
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
        if self.speed == 1.0 && self.prev_raw && (lo..=hi).contains(&natural) {
            // 1x: continuing exactly is the best match there is
            return (natural, true, false);
        }
        if self.speed == 1.0 {
            return (self.search(lo, hi), true, false);
        }
        (nominal.clamp(lo, hi), false, false)
    }

    /// The start in [lo, hi] whose first half best continues what the previous frame left (its second half:
    /// the input at `prev + hs` after a raw frame, the vocoder's output after a vocoder frame); normalised
    /// correlation, coarse on 4:1 box-decimated mono, then refined around the best at full rate.
    fn search(&mut self, lo: i64, hi: i64) -> i64 {
        let hs = self.hs;
        let d = DECIMATE;
        let len = hs / d;
        let natural = self.prev + hs as i64;
        let tgt = |s: &Stretch, j: usize| if s.prev_raw { s.mono_at(natural + j as i64) } else { s.tail_mono[j] };
        // the target (the previous frame's second half) and the candidates' region, decimated
        self.target.clear();
        for j in 0..len {
            let t = (0..d).map(|q| tgt(self, j * d + q)).sum();
            self.target.push(t);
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
            for j in 0..hs {
                let v = self.mono_at(at + j as i64) as f64;
                c += v * tgt(self, j) as f64;
                e += v * v;
            }
            let s = c / e.sqrt();
            if s > fine.0 {
                fine = (s, at);
            }
        }
        fine.1
    }

    /// The longest analysis window (index into the ladder) around `centre` that leaves every onset out.
    fn window_for(&self, centre: i64) -> usize {
        let ladder = &self.pv.ladder;
        for (i, (na, _, _)) in ladder.iter().enumerate() {
            let (lo, hi) = (centre - (*na / 2) as i64, centre + (*na / 2) as i64);
            if !self.past.iter().chain(self.onsets.iter()).any(|&(p0, _, p1)| p1 >= lo && p0 < hi) {
                return i;
            }
        }
        ladder.len() - 1
    }

    /// The input around a frame (channel `c`, or the mono sum), windowed by ladder window `w` from `first` on, into
    /// the vocoder's zero-phase buffer (the window's centre at index 0).
    fn fill(&self, buf: &mut [f32], first: i64, w: usize, c: Option<usize>) {
        let m = self.pv.m;
        let (na, win, _) = &self.pv.ladder[w];
        let (na, half) = (*na, *na / 2);
        if na < m {
            buf[half..m - half].fill(0.0);
        }
        let off = first - self.base;
        let (lo, hi) = buf.split_at_mut(half);
        let (hi, top) = hi.split_at_mut(m - na);
        let _ = hi;
        // buf[m - half..] takes the window's first half, buf[..half] its second
        if off >= 0 && off as usize + na <= self.mono.len() {
            let off = off as usize;
            match c {
                None => {
                    let src = &self.mono[off..off + na];
                    for ((d, s), w) in top.iter_mut().zip(&src[..half]).zip(&win[..half]) {
                        *d = s * w;
                    }
                    for ((d, s), w) in lo.iter_mut().zip(&src[half..]).zip(&win[half..]) {
                        *d = s * w;
                    }
                }
                Some(c) => {
                    let ch = self.ch;
                    let src = &self.input[off * ch..(off + na) * ch];
                    for ((d, s), w) in top.iter_mut().zip(src[..half * ch].chunks_exact(ch)).zip(&win[..half]) {
                        *d = s[c] * w;
                    }
                    for ((d, s), w) in lo.iter_mut().zip(src[half * ch..].chunks_exact(ch)).zip(&win[half..]) {
                        *d = s[c] * w;
                    }
                }
            }
        } else {
            let get = |i: usize| match c {
                None => self.mono_at(first + i as i64),
                Some(c) => self.sample(first + i as i64, c),
            };
            for i in 0..half {
                top[i] = get(i) * win[i];
                lo[i] = get(half + i) * win[half + i];
            }
        }
    }

    /// Analyses the mono input around `centre` into `pv.pr`/`pv.pi` (a raw frame's spectrum: also its output).
    fn analyse_mono(&mut self, centre: i64) {
        let w = self.window_for(centre);
        let na = self.pv.ladder[w].0;
        let mut buf = std::mem::take(&mut self.pv.buf);
        self.fill(&mut buf, centre - (na / 2) as i64, w, None);
        let pv = &mut self.pv;
        pv.fft.forward(&buf, &mut pv.pr, &mut pv.pi);
        pv.buf = buf;
        pv.yr.copy_from_slice(&pv.pr);
        pv.yi.copy_from_slice(&pv.pi);
    }

    /// A vocoder frame starting at input frame `a` into `self.frame` (2 x hs frames, interleaved, windowed), and its
    /// second half as it is into `tail_mono`.
    fn vocode(&mut self, a: i64) {
        let hs = self.hs;
        let ch = self.ch;
        let centre = a + hs as i64;
        if let Prev::Raw(p) = self.pv.prev {
            self.analyse_mono(p + hs as i64);
            self.pv.prev_centre = p + hs as i64;
        }
        let w = self.window_for(centre);
        let m = self.pv.m;
        let h = m / 2;
        let na = self.pv.ladder[w].0;
        let first = centre - (na / 2) as i64;
        let mut buf = std::mem::take(&mut self.pv.buf);
        for c in 0..ch {
            self.fill(&mut buf, first, w, Some(c));
            let pv = &mut self.pv;
            pv.fft.forward(&buf, &mut pv.xr[c], &mut pv.xi[c]);
        }
        let pv = &mut self.pv;
        let inv = 1.0 / ch as f32;
        pv.mr.copy_from_slice(&pv.xr[0]);
        pv.mi.copy_from_slice(&pv.xi[0]);
        for c in 1..ch {
            for (a, b) in pv.mr.iter_mut().zip(&pv.xr[c]) {
                *a += b;
            }
            for (a, b) in pv.mi.iter_mut().zip(&pv.xi[c]) {
                *a += b;
            }
        }
        for ((g, r), i) in pv.mag.iter_mut().zip(pv.mr.iter_mut()).zip(pv.mi.iter_mut()) {
            *r *= inv;
            *i *= inv;
            *g = *r * *r + *i * *i;
        }
        // peaks (above both neighbours either side) and their regions (split at the lowest bin between two peaks)
        pv.peaks.clear();
        for (k, w) in pv.mag.windows(5).enumerate() {
            let v = w[2];
            if v > 1e-24 && v > w[1] && v >= w[3] && v > w[0] && v >= w[4] {
                pv.peaks.push(k + 2);
            }
        }
        // phase advances as whole turns are taken off in integers (bin p advances 2 pi p d / m over d frames), so
        // the trigonometry runs on small angles in single precision
        let ha = centre - pv.prev_centre;
        let tau = std::f32::consts::TAU;
        let turn = tau / m as f32;
        let (mut start, mm) = (0, m as i64);
        let (hsf, haf) = (hs as f32, ha as f32);
        if pv.peaks.is_empty() {
            pv.rr.fill(1.0);
            pv.ri.fill(0.0);
        }
        for k in 0..pv.peaks.len() {
            let p = pv.peaks[k];
            let end = if k + 1 < pv.peaks.len() {
                let q = pv.peaks[k + 1];
                let mut lo = p;
                for b in p..=q {
                    if pv.mag[b] < pv.mag[lo] {
                        lo = b;
                    }
                }
                lo
            } else {
                h + 1
            };
            let (xr, xi) = (pv.mr[p], pv.mi[p]);
            let xm = (xr * xr + xi * xi).sqrt();
            // the peak's frequency from the phase it advanced since the previous analysis: the bin's own advance
            // over a hop of output, plus its deviation measured over ha and scaled to the hop
            let (qr, qi) = (pv.pr[p], pv.pi[p]);
            let mut adv = turn * ((p as i64 * hs as i64) % mm) as f32;
            if ha > 0 && qr * qr + qi * qi > 1e-30 {
                let d = atan2(xi * qr - xr * qi, xr * qr + xi * qi) - turn * ((p as i64 * ha) % mm) as f32;
                let d = d - tau * (d / tau).round();
                adv += d * hsf / haf;
            }
            // the output phase: the previous output's at this bin, carried on by that advance
            let (yr, yi) = (pv.yr[p], pv.yi[p]);
            let ym = (yr * yr + yi * yi).sqrt();
            let (ur, ui) = if ym > 1e-15 {
                let (s, co) = sin_cos(adv);
                ((yr * co - yi * s) / ym, (yr * s + yi * co) / ym)
            } else {
                (xr / xm, xi / xm)
            };
            // the rotation from the analysis phase to the output phase, for the peak's whole region
            pv.rr[start..end].fill((ur * xr + ui * xi) / xm);
            pv.ri[start..end].fill((ui * xr - ur * xi) / xm);
            start = end;
        }
        let rot = |re: &mut [f32], im: &mut [f32], rr: &[f32], ri: &[f32]| {
            for (((a, b), &r), &i) in re.iter_mut().zip(im.iter_mut()).zip(rr).zip(ri) {
                let (vr, vi) = (*a, *b);
                *a = vr * r - vi * i;
                *b = vr * i + vi * r;
            }
        };
        for c in 0..ch {
            rot(&mut pv.xr[c], &mut pv.xi[c], &pv.rr, &pv.ri);
        }
        pv.yr.copy_from_slice(&pv.mr);
        pv.yi.copy_from_slice(&pv.mi);
        rot(&mut pv.yr, &mut pv.yi, &pv.rr, &pv.ri);
        // this frame's analysis is the next one's previous
        std::mem::swap(&mut pv.pr, &mut pv.mr);
        std::mem::swap(&mut pv.pi, &mut pv.mi);
        pv.prev = Prev::Vocoder;
        pv.prev_centre = centre;
        // the frame, and its second half as it is (the vocoder's output over the analysis window)
        let scale = 1.0 / h as f32;
        self.tail_mono.fill(0.0);
        for c in 0..ch {
            let pv = &mut self.pv;
            pv.fft.inverse(&pv.xr[c], &pv.xi[c], &mut buf);
            let syn = &pv.ladder[w].2;
            let win = &pv.ladder[w].1[na / 2..na / 2 + hs];
            // the frame's first half is the end of the buffer, its second the start
            for ((f, &v), &sw) in self.frame.chunks_exact_mut(ch).zip(&buf[m - hs..]).zip(&syn[..hs]) {
                f[c] = v * scale * sw;
            }
            for (((f, t), &v), (&sw, &wv)) in self.frame[hs * ch..].chunks_exact_mut(ch).zip(self.tail_mono.iter_mut()).zip(&buf[..hs]).zip(syn[hs..].iter().zip(win)) {
                f[c] = v * scale * sw;
                *t += v * scale / wv.max(0.05) * inv;
            }
        }
        self.pv.buf = buf;
        self.stats.vocoder += 1;
    }

    /// Makes the next hop (`hop_frames` frames, interleaved; fewer for the last one) onto `out`; None until
    /// enough input is there, and after the end.
    pub fn hop(&mut self, out: &mut Vec<f32>) -> Option<Hop> {
        if self.wanted() > 0 {
            return None;
        }
        let hs = self.hs as i64;
        let nominal = self.nominal();
        let at = self.prev_nominal + hs as f64 + self.drift;
        if self.ended && at >= self.fed as f64 {
            return None;
        }
        let (a, raw, on_line) = self.place();
        self.anchored = on_line;
        let from = self.prev + hs;
        let ch = self.ch;
        let start = out.len();
        if raw {
            if self.prev_raw && a == from {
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
                        let before = if self.prev_raw { (1.0 - w) * self.sample(from + j as i64, c) } else { self.tail[j * ch + c] };
                        out.push(before + w * self.sample(a + j as i64, c));
                    }
                }
            }
            self.pv.prev = Prev::Raw(a);
        } else {
            self.vocode(a);
            for j in 0..self.hs {
                let w = self.rise[j];
                for c in 0..ch {
                    let before = if self.prev_raw { (1.0 - w) * self.sample(from + j as i64, c) } else { self.tail[j * ch + c] };
                    out.push(before + self.frame[j * ch + c]);
                }
            }
            self.tail.copy_from_slice(&self.frame[self.hs * ch..]);
        }
        self.prev_raw = raw;
        // the time line: this hop starts at the previous frame's centre; the media time given for it follows where
        // the frames really are (`drift`, smoothed: it moves by at most 0.9 of a hop's media per hop, so the media
        // time never runs backwards nor, off onsets, faster than 1.9 x the speed). A vocoder frame within a sample of its
        // nominal place is on it (it takes its phases from its own analysis, not its rounding).
        // A frame on the nominal line (an onset frame and its continuation) puts the time line back on it at once:
        // the onset is heard when the nominal line says, and the frames held clear of it before (up to a frame
        // behind) must not leave the clock catching up through the onset (at 0.25x that took 8 hops: clicks
        // heard 14 ms before the clock read their time). Only a jump forward is free; the media time still
        // never runs backwards.
        let off = a as f64 - nominal;
        let off = if on_line || (!raw && off.abs() < 1.0) { 0.0 } else { off };
        let step = 0.9 * self.speed * hs as f64;
        let up = if on_line && !self.smooth_onsets { f64::INFINITY } else { step };
        let drift = self.drift + (off - self.drift).clamp(-step, up);
        let next = nominal + hs as f64 + drift;
        let speed = (next - at) / hs as f64;
        let mut hop = Hop { frames: self.hs, at, speed };
        if self.ended && next > self.fed as f64 && self.cut_end {
            // the last hop: cut where its time line reaches the end of the input
            let keep = (((self.fed as f64 - at) / speed).round().max(0.0) as usize).min(self.hs);
            out.truncate(start + keep * ch);
            hop.frames = keep;
        }
        self.prev = a;
        self.prev_nominal = nominal;
        self.drift = drift;
        if self.speed == 1.0 && raw && a == from && a as f64 != nominal {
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
        let keep_from = self.prev.min(self.prev_nominal as i64) - self.tol - 4 * self.hs as i64 - (self.pv.m / 2) as i64;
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
        run_with(input, ch, speed, transients, true)
    }

    pub fn run_with(input: &[f32], ch: usize, speed: f64, transients: bool, cut_end: bool) -> (Vec<f32>, Vec<Hop>, StretchStats) {
        run_set(input, ch, speed, |s| {
            s.transients = transients;
            s.cut_end = cut_end;
        })
    }

    pub fn run_set(input: &[f32], ch: usize, speed: f64, set: impl Fn(&mut Stretch)) -> (Vec<f32>, Vec<Hop>, StretchStats) {
        let mut s = Stretch::new(48000, ch);
        set(&mut s);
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
        }
        (out, hops, s.stats)
    }

    /// cargo test --release -- --ignored --nocapture stretch_speed
    #[test]
    #[ignore]
    fn stretch_speed() {
        let tau = 2.0 * std::f64::consts::PI;
        let x: Vec<f32> = (0..48000 * 20)
            .flat_map(|i| {
                let t = i as f64 / 48000.0;
                let v = (0.05 * ((tau * 220.0 * t).sin() + (tau * 277.0 * t).sin() + (tau * 330.0 * t).sin()) + 0.01 * (((i * 7919 + 13) % 2001) as f64 / 1000.0 - 1.0)) as f32;
                [v, v]
            })
            .collect();
        for speed in [2.0, 0.5] {
            let t = std::time::Instant::now();
            let (out, _, st) = run(&x, 2, speed, true);
            let e = t.elapsed().as_secs_f64();
            println!("{speed}x: {:.1} x real time, {:.1} us a hop, {st:?}", out.len() as f64 / 2.0 / 48000.0 / e, e / st.hops as f64 * 1e6);
        }
    }

    #[test]
    fn the_quick_trigonometry_is_close() {
        let mut worst = (0.0f64, 0.0f64);
        for i in -20000..20000 {
            let x = i as f32 * 0.0007;
            let (s, c) = sin_cos(x);
            worst.0 = worst.0.max((s as f64 - (x as f64).sin()).abs()).max((c as f64 - (x as f64).cos()).abs());
            for j in [-3.0f32, -0.7, 0.0, 0.4, 2.5] {
                let (y, z) = (x, j + i as f32 * 1e-4);
                worst.1 = worst.1.max((atan2(y, z) as f64 - (y as f64).atan2(z as f64)).abs());
            }
        }
        assert!(worst.0 < 1e-6 && worst.1 < 2e-6, "{worst:?}");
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
        assert_eq!(out, x);
        let hs = Stretch::new(48000, 1).hop_frames() as f64;
        assert!(hops.windows(2).all(|w| (w[1].at - w[0].at - hs).abs() < 1e-9));
    }

    #[test]
    fn the_time_line_advances_at_the_speed() {
        let x: Vec<f32> = (0..48000 * 4).map(|i| (i as f32 * 0.057).sin() * 0.2).collect();
        let hs = Stretch::new(48000, 1).hop_frames() as f64;
        for speed in [0.25, 0.5, 0.75, 1.5, 2.0, 4.0] {
            let (_, hops, _) = run(&x, 1, speed, true);
            for w in hops.windows(2) {
                let d = w[1].at - w[0].at;
                assert!(d > 0.0 && (d - speed * hs).abs() <= 0.9 * speed * hs + 1e-6, "{speed}: {d}");
                assert!((w[0].at + w[0].speed * hs - w[1].at).abs() < 1e-6, "{speed}: segments join");
            }
        }
    }

    /// The output's length over every speed: the input's over the speed, to within a frame (the stage 8
    /// stretcher stopped on whole hops and left up to 7 ms of its last frame's fade after the end).
    #[test]
    fn the_output_ends_with_the_input() {
        let x: Vec<f32> = (0..2 * (48000 * 3 + 123)).map(|i| (i as f32 * 0.031).sin() * 0.2 + ((i as u64 * 7919 % 997) as f32 / 99700.0)).collect();
        let (mut s, mut control_off) = (0.25, 0);
        while s <= 4.0 + 1e-9 {
            let speed = round_speed(s).unwrap();
            let (out, hops, _) = run(&x, 2, speed, true);
            let expect = (x.len() / 2) as f64 / speed;
            let got = out.len() / 2;
            assert!((got as f64 - expect.round()).abs() <= 1.0, "{speed}: {got} frames, {expect:.1} expected");
            let frames: usize = hops.iter().map(|h| h.frames).sum();
            assert_eq!(frames, got, "{speed}");
            // the control: whole hops to the end (stage 8) must miss somewhere
            let (out, _, _) = run_with(&x, 2, speed, true, false);
            control_off += (((out.len() / 2) as f64 - expect.round()).abs() > 1.0) as usize;
            s += 0.05;
        }
        println!("the control missed the length at {control_off} of 76 speeds");
        assert!(control_off > 50, "the control missed the length at only {control_off} of 76 speeds");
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

    /// Two tones a frame's splice cannot both continue (110 and 2000 Hz): each keeps its frequency (by the phase
    /// it advances over the middle half, through a single-bin DFT on either side).
    #[test]
    fn every_tone_of_a_mix_keeps_its_pitch() {
        let tau = 2.0 * std::f64::consts::PI;
        let x: Vec<f32> = (0..48000 * 4).map(|i| (0.3 * (tau * 110.0 * i as f64 / 48000.0).sin() + 0.3 * (tau * 2000.0 * i as f64 / 48000.0).sin()) as f32).collect();
        for speed in [0.5, 1.5, 2.0] {
            let (out, _, st) = run(&x, 1, speed, true);
            assert!(st.vocoder > st.hops / 2, "{st:?}");
            for f in [110.0, 2000.0] {
                // the phase of f in two 0.25 s stretches 0.5 s apart: the frequency from the phase advanced
                let phase = |from: usize| {
                    let n = 12000;
                    let (mut re, mut im) = (0.0, 0.0);
                    for j in 0..n {
                        let w = 0.5 - 0.5 * (tau * j as f64 / n as f64).cos();
                        let a = tau * f * (from + j) as f64 / 48000.0;
                        re += out[from + j] as f64 * w * a.cos();
                        im -= out[from + j] as f64 * w * a.sin();
                    }
                    im.atan2(re)
                };
                let a = out.len() / 2 - 24000;
                let d = phase(a + 24000) - phase(a);
                let d = d - tau * (d / tau).round();
                let hz = f + d / tau / 0.5;
                let cents = 1200.0 * (hz / f).log2();
                assert!(cents.abs() < 1.0, "{speed}x {f} Hz: {cents:.2} cents");
            }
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

    /// Each click is heard when the time line (what the sound clock follows) reads its input time: within 2 ms at
    /// every speed. The control (the stage 8b smoothing at onset frames) must miss at 0.25x.
    #[test]
    fn clicks_are_heard_when_the_clock_reads_them() {
        let mut x: Vec<f32> = (0..48000 * 3).map(|i| ((i * 7919 + 13) % 2001) as f32 / 2001.0 * 0.002 - 0.001).collect();
        let clicks: Vec<usize> = (0..11).map(|k| k * 12000 + 9000).collect();
        for &c in &clicks {
            x[c] = 0.8;
            x[c + 1] = -0.6;
        }
        let worst = |speed: f64, smooth: bool| {
            let (out, hops, _) = run_set(&x, 1, speed, |s| s.smooth_onsets = smooth);
            let mut worst = 0.0f64;
            for &c in &clicks {
                // the output frame at which the time line reaches the click's input frame
                let (mut o, mut clock) = (0usize, None);
                for h in &hops {
                    let end = h.at + h.frames as f64 * h.speed;
                    if (h.at..end).contains(&(c as f64)) {
                        clock = Some(o as f64 + (c as f64 - h.at) / h.speed);
                        break;
                    }
                    o += h.frames;
                }
                let clock = clock.expect("the time line reaches every click");
                let heard = (0..out.len()).filter(|&i| out[i] > 0.4).min_by_key(|&i| (i as f64 - clock).abs() as i64).unwrap();
                let ms = (heard as f64 - clock) / 48.0;
                if ms.abs() > worst.abs() {
                    worst = ms;
                }
            }
            worst
        };
        for speed in [0.25, 0.5, 1.5, 2.0, 4.0] {
            let w = worst(speed, false);
            assert!(w.abs() <= 2.0, "{speed}x: a click {w:.2} ms from the clock");
        }
        let control = worst(0.25, true);
        println!("control (smoothed at onsets) at 0.25x: worst {control:.2} ms");
        assert!(control.abs() > 5.0, "the control did not miss: {control:.2} ms");
    }
}
