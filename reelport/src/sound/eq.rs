//! The equalizer: 10 peaking biquads (RBJ Audio EQ Cookbook) at VLC's band centres, a preamp, named presets,
//! all in 64-bit float. A graphic equalizer's bands overlap, so setting each filter to its band's gain misses
//! the target at the centres (two neighbours at +6 dB read well above 6 dB between them, and each centre picks up
//! its neighbours' skirts). The filter gains are therefore solved for: Newton steps on the cascade's exact
//! response at the 10 centres (in dB) put it on the target within 0.001 dB (the idea of an interaction matrix,
//! Valimaki and Liski 2017; here the Jacobian is the exact response's). Bandwidths: 1.2 x the mean octave distance
//! to the neighbouring centres.
//!
//! Changes glide: the filter gains (and the preamp) move from the old to the new solution over 30 ms along a
//! raised cosine, the coefficients remade every sample of the glide (only A = 10^(gain/40) changes in a band's
//! coefficients), so a preset change or turning the equalizer on or off does not click. (Remaking them every 32
//! samples instead left steps that read 41 dB below the tone above 3 kHz: measured, m6dsp.py.)
//! Off and settled, the samples pass untouched.

pub const BANDS: usize = 10;
/// Band centres (Hz).
pub const FREQS: [f64; BANDS] = [60.0, 170.0, 310.0, 600.0, 1000.0, 3000.0, 6000.0, 12000.0, 14000.0, 16000.0];
/// Band and preamp gains are limited to this (dB, either way).
pub const RANGE_DB: f64 = 20.0;
/// Filter gains the solution may use (dB, either way).
const FILTER_LIMIT_DB: f64 = 36.0;
const GLIDE_S: f64 = 0.030;
const STEP: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Settings {
    pub enabled: bool,
    pub preamp: f64,
    pub bands: [f64; BANDS],
}

impl Default for Settings {
    fn default() -> Self {
        Settings { enabled: false, preamp: 0.0, bands: [0.0; BANDS] }
    }
}

impl Settings {
    /// Gains limited to +-20 dB (not-a-number as 0).
    pub fn clamped(mut self) -> Settings {
        let c = |v: f64| if v.is_finite() { v.clamp(-RANGE_DB, RANGE_DB) } else { 0.0 };
        self.preamp = c(self.preamp);
        for b in &mut self.bands {
            *b = c(*b);
        }
        self
    }
}

pub struct Preset {
    pub name: &'static str,
    pub preamp: f64,
    pub bands: [f64; BANDS],
}

/// Presets (reelport's own curves).
pub const PRESETS: [Preset; 14] = [
    Preset { name: "flat", preamp: 0.0, bands: [0.0; BANDS] },
    Preset { name: "bass", preamp: -4.0, bands: [7.0, 6.0, 4.0, 2.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0] },
    Preset { name: "treble", preamp: -4.0, bands: [0.0, 0.0, 0.0, 0.0, 0.0, 2.0, 4.0, 6.0, 7.0, 7.0] },
    Preset { name: "bass and treble", preamp: -4.0, bands: [6.0, 5.0, 2.0, 0.0, -1.0, 0.0, 2.0, 5.0, 6.0, 6.0] },
    Preset { name: "vocal", preamp: -2.0, bands: [-3.0, -2.0, 0.0, 2.0, 4.0, 4.0, 3.0, 1.0, 0.0, 0.0] },
    Preset { name: "speech", preamp: -1.0, bands: [-8.0, -5.0, -2.0, 1.0, 3.0, 3.0, 2.0, 0.0, -2.0, -4.0] },
    Preset { name: "rock", preamp: -3.0, bands: [5.0, 4.0, 2.0, -1.0, -2.0, -1.0, 2.0, 4.0, 5.0, 5.0] },
    Preset { name: "pop", preamp: -2.0, bands: [-1.0, 1.0, 3.0, 4.0, 3.0, 0.0, -1.0, -1.0, -1.0, -1.0] },
    Preset { name: "dance", preamp: -4.0, bands: [7.0, 5.0, 2.0, 0.0, 0.0, -2.0, -2.0, 0.0, 2.0, 3.0] },
    Preset { name: "jazz", preamp: -2.0, bands: [3.0, 2.0, 1.0, 2.0, -1.0, -1.0, 0.0, 1.0, 2.0, 3.0] },
    Preset { name: "classical", preamp: 0.0, bands: [0.0, 0.0, 0.0, 0.0, 0.0, 0.0, -2.0, -4.0, -4.0, -5.0] },
    Preset { name: "soft", preamp: 0.0, bands: [2.0, 1.0, 0.0, -1.0, -2.0, -1.0, 1.0, 2.0, 3.0, 3.0] },
    Preset { name: "headphones", preamp: -3.0, bands: [4.0, 3.0, 1.0, 0.0, -1.0, 1.0, 3.0, 4.0, 5.0, 5.0] },
    Preset { name: "loudness", preamp: -5.0, bands: [8.0, 6.0, 3.0, 0.0, 0.0, 0.0, 1.0, 3.0, 4.0, 4.0] },
];

pub fn preset(name: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|p| p.name.eq_ignore_ascii_case(name))
}

/// Bandwidths in octaves.
pub fn bandwidths() -> [f64; BANDS] {
    let l: Vec<f64> = FREQS.iter().map(|f| f.log2()).collect();
    let mut bw = [0.0; BANDS];
    for i in 0..BANDS {
        let left = if i == 0 { l[1] - l[0] } else { l[i] - l[i - 1] };
        let right = if i == BANDS - 1 { l[i] - l[i - 1] } else { l[i + 1] - l[i] };
        bw[i] = 1.2 * (left + right) / 2.0;
    }
    bw
}

/// Normalised biquad coefficients [b0, b1, b2, a1, a2].
pub type Coef = [f64; 5];

/// The RBJ cookbook's peaking EQ at `f0` with `gain_db` and a bandwidth in octaves (between the -3 dB...
/// in the cookbook's sense: the BW form of alpha).
pub fn peaking(f0: f64, gain_db: f64, bw: f64, rate: f64) -> Coef {
    let a = 10f64.powf(gain_db / 40.0);
    let w0 = 2.0 * std::f64::consts::PI * (f0 / rate).min(0.49);
    let (s, c) = w0.sin_cos();
    let alpha = s * (std::f64::consts::LN_2 / 2.0 * bw * w0 / s).sinh();
    let a0 = 1.0 + alpha / a;
    [(1.0 + alpha * a) / a0, -2.0 * c / a0, (1.0 - alpha * a) / a0, -2.0 * c / a0, (1.0 - alpha / a) / a0]
}

/// |H| in dB at `f`.
pub fn response_db(k: &Coef, f: f64, rate: f64) -> f64 {
    let w = 2.0 * std::f64::consts::PI * f / rate;
    let (c1, s1) = (w.cos(), -w.sin());
    let (c2, s2) = ((2.0 * w).cos(), -(2.0 * w).sin());
    let nr = k[0] + k[1] * c1 + k[2] * c2;
    let ni = k[1] * s1 + k[2] * s2;
    let dr = 1.0 + k[3] * c1 + k[4] * c2;
    let di = k[3] * s1 + k[4] * s2;
    10.0 * ((nr * nr + ni * ni) / (dr * dr + di * di)).log10()
}

fn cascade_at_centres(gains: &[f64; BANDS], bw: &[f64; BANDS], rate: f64) -> [f64; BANDS] {
    let coefs: Vec<Coef> = (0..BANDS).map(|j| peaking(FREQS[j], gains[j], bw[j], rate)).collect();
    let mut r = [0.0; BANDS];
    for (i, ri) in r.iter_mut().enumerate() {
        *ri = coefs.iter().map(|k| response_db(k, FREQS[i], rate)).sum();
    }
    r
}

/// Solves A x = b (10 x 10, partial pivoting); None when singular.
#[allow(clippy::needless_range_loop)]
fn solve10(mut a: [[f64; BANDS]; BANDS], mut b: [f64; BANDS]) -> Option<[f64; BANDS]> {
    for col in 0..BANDS {
        let piv = (col..BANDS).max_by(|&i, &j| a[i][col].abs().total_cmp(&a[j][col].abs()))?;
        if a[piv][col].abs() < 1e-12 {
            return None;
        }
        a.swap(col, piv);
        b.swap(col, piv);
        for row in col + 1..BANDS {
            let f = a[row][col] / a[col][col];
            for k in col..BANDS {
                a[row][k] -= f * a[col][k];
            }
            b[row] -= f * b[col];
        }
    }
    let mut x = [0.0; BANDS];
    for row in (0..BANDS).rev() {
        let s: f64 = (row + 1..BANDS).map(|k| a[row][k] * x[k]).sum();
        x[row] = (b[row] - s) / a[row][row];
    }
    Some(x)
}

/// The filter gains whose cascade meets `target` (dB at the centres) at `rate`, and the worst miss left (dB).
/// Bands above 0.45 x the rate are left out (gain 0).
pub fn solve(target: &[f64; BANDS], rate: f64) -> ([f64; BANDS], f64) {
    let bw = bandwidths();
    let usable: Vec<bool> = FREQS.iter().map(|&f| f < 0.45 * rate).collect();
    let mut g = *target;
    for (j, ok) in usable.iter().enumerate() {
        if !ok {
            g[j] = 0.0;
        }
    }
    let miss = |g: &[f64; BANDS]| -> f64 {
        let r = cascade_at_centres(g, &bw, rate);
        (0..BANDS).filter(|&i| usable[i]).map(|i| (r[i] - target[i]).abs()).fold(0.0, f64::max)
    };
    for _ in 0..12 {
        let r = cascade_at_centres(&g, &bw, rate);
        let err: [f64; BANDS] = std::array::from_fn(|i| if usable[i] { target[i] - r[i] } else { 0.0 });
        if err.iter().all(|e| e.abs() < 1e-6) {
            break;
        }
        let mut jac = [[0.0; BANDS]; BANDS];
        for j in 0..BANDS {
            if !usable[j] {
                jac[j][j] = 1.0;
                continue;
            }
            let mut gg = g;
            gg[j] += 1e-4;
            let r2 = cascade_at_centres(&gg, &bw, rate);
            for i in 0..BANDS {
                jac[i][j] = if usable[i] { (r2[i] - r[i]) / 1e-4 } else { 0.0 };
            }
        }
        for (i, ok) in usable.iter().enumerate() {
            if !ok {
                jac[i] = [0.0; BANDS];
                jac[i][i] = 1.0;
            }
        }
        let Some(step) = solve10(jac, err) else { break };
        for j in 0..BANDS {
            if usable[j] {
                g[j] = (g[j] + step[j]).clamp(-FILTER_LIMIT_DB, FILTER_LIMIT_DB);
            }
        }
    }
    let m = miss(&g);
    (g, m)
}

/// The equalizer on a stream of interleaved frames.
pub struct Eq {
    rate: f64,
    ch: usize,
    /// Each band's cos(w0) and alpha (fixed; the gain only moves A).
    cw: [f64; BANDS],
    alpha: [f64; BANDS],
    /// Filter gains and preamp now, where they glide to and where the glide began; samples left of it.
    gains: [f64; BANDS],
    goal: [f64; BANDS],
    from: [f64; BANDS],
    preamp: f64,
    goal_preamp: f64,
    from_preamp: f64,
    left: usize,
    length: usize,
    coefs: [Coef; BANDS],
    /// Transposed direct form II state per channel and band.
    state: Vec<[[f64; 2]; BANDS]>,
    settings: Settings,
    /// The worst miss at the centres of the settings' solution (dB).
    pub miss: f64,
    /// Test switches: a wrong band gain (control), no glide (control).
    pub fault_band: Option<(usize, f64)>,
    pub no_glide: bool,
}

impl Eq {
    pub fn new(rate: u32, channels: usize) -> Eq {
        let bw = bandwidths();
        let rate = rate as f64;
        let coefs = std::array::from_fn(|j| peaking(FREQS[j], 0.0, bw[j], rate));
        let w0 = |j: usize| 2.0 * std::f64::consts::PI * (FREQS[j] / rate).min(0.49);
        Eq {
            rate,
            ch: channels.max(1),
            cw: std::array::from_fn(|j| w0(j).cos()),
            alpha: std::array::from_fn(|j| w0(j).sin() * (std::f64::consts::LN_2 / 2.0 * bw[j] * w0(j) / w0(j).sin()).sinh()),
            gains: [0.0; BANDS],
            goal: [0.0; BANDS],
            from: [0.0; BANDS],
            preamp: 0.0,
            goal_preamp: 0.0,
            from_preamp: 0.0,
            left: 0,
            length: 1,
            coefs,
            state: vec![[[0.0; 2]; BANDS]; channels.max(1)],
            settings: Settings::default(),
            miss: 0.0,
            fault_band: None,
            no_glide: false,
        }
    }

    pub fn settings(&self) -> Settings {
        self.settings
    }

    /// New settings: the filters glide there over 30 ms.
    pub fn set(&mut self, s: Settings) {
        let s = s.clamped();
        if s == self.settings {
            return;
        }
        self.settings = s;
        let (mut goal, mut preamp) = ([0.0; BANDS], 0.0);
        if s.enabled {
            let (g, miss) = solve(&s.bands, self.rate);
            goal = g;
            preamp = s.preamp;
            self.miss = miss;
            if let Some((band, wrong)) = self.fault_band {
                goal[band.min(BANDS - 1)] += wrong;
            }
        }
        self.goal = goal;
        self.goal_preamp = preamp;
        if self.no_glide {
            self.gains = goal;
            self.preamp = preamp;
            self.left = 0;
            self.update_coefs();
            self.state.fill([[0.0; 2]; BANDS]);
        } else {
            self.from = self.gains;
            self.from_preamp = self.preamp;
            self.length = ((GLIDE_S * self.rate) as usize).max(1);
            self.left = self.length;
        }
    }

    /// Whether samples pass untouched (off, settled).
    pub fn idle(&self) -> bool {
        self.left == 0 && !self.settings.enabled && self.gains.iter().all(|&g| g == 0.0) && self.preamp == 0.0
    }

    /// Whether the curve (now or where it glides to) lifts anything above 0 dB (the limiter's cue).
    pub fn boosts(&self) -> bool {
        !self.idle() && (self.settings.preamp > 0.0 || self.settings.bands.iter().any(|&b| b > 0.0) || self.goal.iter().any(|&g| g > 0.0) || self.gains.iter().any(|&g| g > 0.0))
    }

    /// Band j's coefficients at a gain: only A changes with the gain (w0 and alpha are the band's own).
    fn coef(&self, j: usize, gain_db: f64) -> Coef {
        let a = 10f64.powf(gain_db / 40.0);
        let (c, alpha) = (self.cw[j], self.alpha[j]);
        let a0 = 1.0 + alpha / a;
        [(1.0 + alpha * a) / a0, -2.0 * c / a0, (1.0 - alpha * a) / a0, -2.0 * c / a0, (1.0 - alpha / a) / a0]
    }

    fn update_coefs(&mut self) {
        for j in 0..BANDS {
            self.coefs[j] = self.coef(j, self.gains[j]);
        }
    }

    /// One glide step: gains and preamp along a raised-cosine path from where the glide began to its goal, the
    /// coefficients remade (every sample of a glide, so the gain moves smoothly).
    fn glide_step(&mut self) {
        self.left -= 1;
        let t = 1.0 - self.left as f64 / self.length as f64;
        let s = 0.5 - 0.5 * (std::f64::consts::PI * t).cos();
        for j in 0..BANDS {
            self.gains[j] = if self.left == 0 { self.goal[j] } else { self.from[j] + (self.goal[j] - self.from[j]) * s };
        }
        self.preamp = if self.left == 0 { self.goal_preamp } else { self.from_preamp + (self.goal_preamp - self.from_preamp) * s };
        self.update_coefs();
    }

    /// Filters interleaved frames in place.
    pub fn run(&mut self, buf: &mut [f32]) {
        if self.idle() {
            return;
        }
        let ch = self.ch;
        let frames = buf.len() / ch;
        let mut f = 0;
        while f < frames {
            if self.left > 0 {
                // gliding: one frame at a time
                self.glide_step();
                let pre = 10f64.powf(self.preamp / 20.0);
                for c in 0..ch {
                    let st = &mut self.state[c];
                    let mut x = buf[f * ch + c] as f64 * pre;
                    for (k, s) in self.coefs.iter().zip(st.iter_mut()) {
                        let y = k[0] * x + s[0];
                        s[0] = k[1] * x - k[3] * y + s[1];
                        s[1] = k[2] * x - k[4] * y;
                        x = y;
                    }
                    buf[f * ch + c] = x as f32;
                }
                f += 1;
                continue;
            }
            let n = STEP.min(frames - f);
            let pre = 10f64.powf(self.preamp / 20.0);
            for c in 0..ch {
                let st = &mut self.state[c];
                for i in f..f + n {
                    let mut x = buf[i * ch + c] as f64 * pre;
                    for (k, s) in self.coefs.iter().zip(st.iter_mut()) {
                        let y = k[0] * x + s[0];
                        s[0] = k[1] * x - k[3] * y + s[1];
                        s[1] = k[2] * x - k[4] * y;
                        x = y;
                    }
                    buf[i * ch + c] = x as f32;
                }
            }
            f += n;
        }
        if self.idle() {
            self.state.fill([[0.0; 2]; BANDS]);
        }
    }
}

/// Volume (0 to 2, glides over 10 ms; mute glides to 0) and a peak limiter that keeps every sample within full
/// scale when the chain can boost (instant attack, 60 ms release). Untouched at volume 1 with nothing boosting.
pub struct Gain {
    rate: f64,
    ch: usize,
    now: f64,
    goal: f64,
    step: f64,
    limit: f64,
    release: f64,
    /// Test switch: no limiter (control).
    pub no_limiter: bool,
    /// Samples the limiter turned down.
    pub limited: u64,
}

/// The limiter's ceiling.
pub const CEILING: f64 = 0.999;

impl Gain {
    pub fn new(rate: u32, channels: usize) -> Gain {
        let rate = rate as f64;
        Gain { rate, ch: channels.max(1), now: 1.0, goal: 1.0, step: 0.0, limit: 1.0, release: 1.0 - (-1.0 / (0.060 * rate)).exp(), no_limiter: false, limited: 0 }
    }

    pub fn set(&mut self, volume: f64) {
        let v = if volume.is_finite() { volume.clamp(0.0, 2.0) } else { 1.0 };
        if v != self.goal {
            self.goal = v;
            self.step = (v - self.now) / (0.010 * self.rate).max(1.0);
        }
    }

    /// To the volume set at once (no ramp).
    pub fn jump(&mut self) {
        self.now = self.goal;
        self.step = 0.0;
    }

    pub fn run(&mut self, buf: &mut [f32], boosting: bool) {
        let ch = self.ch;
        let gliding = self.now != self.goal;
        let limiting = !self.no_limiter && (boosting || self.goal > 1.0 || self.now > 1.0 || self.limit < 1.0);
        if !gliding && self.now == 1.0 && !limiting {
            return;
        }
        for frame in buf.chunks_exact_mut(ch) {
            if self.now != self.goal {
                self.now += self.step;
                if (self.step > 0.0 && self.now >= self.goal) || (self.step < 0.0 && self.now <= self.goal) || self.step == 0.0 {
                    self.now = self.goal;
                }
            }
            let g = self.now;
            if limiting {
                let peak = frame.iter().fold(0.0f64, |m, &v| m.max((v as f64 * g).abs()));
                let want = if peak > CEILING { CEILING / peak } else { 1.0 };
                if want < self.limit {
                    // attack: at once
                    self.limit = want;
                } else if self.limit < 1.0 {
                    // release: towards what this sample allows, never past it
                    self.limit += (want - self.limit) * self.release;
                    if self.limit > 0.999_999 && want == 1.0 {
                        self.limit = 1.0;
                    }
                }
                if self.limit < 1.0 {
                    self.limited += 1;
                }
                let k = g * self.limit;
                for v in frame.iter_mut() {
                    *v = (*v as f64 * k) as f32;
                }
            } else {
                for v in frame.iter_mut() {
                    *v = (*v as f64 * g) as f32;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The steady gain (dB) of the equalizer on a sine at `f` (rms ratio over the second half of 1 s).
    pub fn measure(eq: &mut Eq, f: f64, rate: u32) -> f64 {
        let n = rate as usize;
        let x: Vec<f32> = (0..n).map(|i| (2.0 * std::f64::consts::PI * f * i as f64 / rate as f64).sin() as f32 * 0.01).collect();
        let mut y = x.clone();
        eq.run(&mut y);
        let rms = |v: &[f32]| (v.iter().map(|&s| s as f64 * s as f64).sum::<f64>() / v.len() as f64).sqrt();
        20.0 * (rms(&y[n / 2..]) / rms(&x[n / 2..])).log10()
    }

    #[test]
    fn presets_and_single_bands_are_on_target_at_the_centres() {
        let mut cases: Vec<[f64; BANDS]> = PRESETS.iter().map(|p| p.bands).collect();
        for i in 0..BANDS {
            let mut b = [0.0; BANDS];
            b[i] = 12.0;
            cases.push(b);
            b[i] = -12.0;
            cases.push(b);
        }
        cases.push(std::array::from_fn(|i| if i % 2 == 0 { 12.0 } else { -12.0 }));
        for rate in [44100u32, 48000] {
            for bands in &cases {
                let (g, miss) = solve(bands, rate as f64);
                assert!(miss < 0.001, "{bands:?} at {rate}: {miss} {g:?}");
            }
        }
        // through the filters themselves (64-bit), preamp included
        let mut eq = Eq::new(48000, 1);
        eq.no_glide = true;
        eq.set(Settings { enabled: true, preamp: -3.0, bands: PRESETS[6].bands });
        for (i, &f) in FREQS.iter().enumerate() {
            let got = measure(&mut eq, f, 48000);
            assert!((got - (PRESETS[6].bands[i] - 3.0)).abs() < 0.02, "band {i}: {got}");
        }
    }

    #[test]
    fn off_passes_samples_untouched_and_the_limiter_holds_full_scale() {
        let mut eq = Eq::new(48000, 2);
        let x: Vec<f32> = (0..9600).map(|i| ((i * 31) % 97) as f32 / 97.0 - 0.5).collect();
        let mut y = x.clone();
        eq.run(&mut y);
        assert_eq!(x, y);
        let mut g = Gain::new(48000, 2);
        g.run(&mut y, false);
        assert_eq!(x, y);
        // +12 dB of bass on a full-scale 60 Hz sine: the limiter keeps it within the ceiling
        eq.no_glide = true;
        eq.set(Settings { enabled: true, preamp: 0.0, bands: [12.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0] });
        let mut s: Vec<f32> = (0..96000).flat_map(|i| { let v = (2.0 * std::f64::consts::PI * 60.0 * i as f64 / 48000.0).sin() as f32 * 0.99; [v, v] }).collect();
        eq.run(&mut s);
        let raw_peak = s.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        assert!(raw_peak > 3.0);
        let mut t = s.clone();
        g.run(&mut t, eq.boosts());
        assert!(t.iter().all(|v| v.abs() <= CEILING as f32 + 1e-6));
        g.no_limiter = true;
        let mut u = s.clone();
        g.run(&mut u, true);
        assert!(u.iter().any(|v| v.abs() > 1.0));
    }
}
