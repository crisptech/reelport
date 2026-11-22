//! Sample rate conversion: a polyphase windowed-sinc filter (Kaiser window) for the ratio out/in reduced to
//! L/M. The pass band is flat to 90.7 % of the lower rate's Nyquist frequency (20 kHz between 44.1 and 48
//! kHz), the stop band starts at that Nyquist frequency. Ratios needing more than 1024 phases interpolate
//! linearly between 1024 phases. No delay: output sample k is the input at time k * M / L.

/// Kaiser window shape: beta 9.5 gives about 95 dB of stop band attenuation.
const BETA: f64 = 9.5;
/// Pass band edge as a fraction of the lower rate's Nyquist frequency.
const PASS: f64 = 0.907;
const MAX_PHASES: u64 = 1024;

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 {
        a
    } else {
        gcd(b, a % b)
    }
}

/// The modified Bessel function of the first kind, order 0 (series).
fn bessel_i0(x: f64) -> f64 {
    let (mut sum, mut term, mut k) = (1.0, 1.0, 1.0);
    while term > 1e-12 * sum {
        term *= (x / (2.0 * k)) * (x / (2.0 * k));
        sum += term;
        k += 1.0;
    }
    sum
}

pub struct Resampler {
    pub from: u32,
    pub to: u32,
    channels: usize,
    /// L, M: L output samples for every M input samples.
    l: u64,
    m: u64,
    /// Phases actually tabled (L, or MAX_PHASES when interpolating).
    phases: u64,
    interpolate: bool,
    /// Taps per phase (even), phase-major; one extra phase at the end when interpolating.
    taps: usize,
    table: Vec<f32>,
    /// Input frames kept (interleaved), starting `taps / 2 - 1` frames before input index `base`.
    hist: Vec<f32>,
    /// Input index of hist's first frame, plus taps/2 - 1 (so hist[0] is input base - taps/2 + 1).
    base: i64,
    /// The next output's time in input samples: whole part and phase (in 1/L).
    t_int: i64,
    t_phase: u64,
    pub passthrough: bool,
}

impl Resampler {
    pub fn new(from: u32, to: u32, channels: usize) -> Resampler {
        let g = gcd(from as u64, to as u64).max(1);
        let (l, m) = (to as u64 / g, from as u64 / g);
        let passthrough = from == to;
        let interpolate = l > MAX_PHASES;
        let phases = if interpolate { MAX_PHASES } else { l };
        // cutoff in cycles per input sample
        let low = from.min(to) as f64;
        let pass = PASS * low / 2.0;
        let stop = low / 2.0;
        let fc = (pass + stop) / 2.0 / from as f64;
        let df = (stop - pass) / from as f64;
        // Kaiser length for the attenuation BETA gives: (A - 8) / (2.285 * 2 pi df), A ~ 95 dB
        let mut taps = ((95.0 - 8.0) / (2.285 * 2.0 * std::f64::consts::PI * df)).ceil() as usize;
        taps = (taps + 1) & !1;
        taps = taps.clamp(8, 1024);
        let half = taps / 2;
        let rows = phases as usize + interpolate as usize;
        let mut table = vec![0f32; rows * taps];
        let i0b = bessel_i0(BETA);
        for p in 0..rows {
            let frac = p as f64 / phases as f64;
            let mut sum = 0.0;
            let mut row = vec![0f64; taps];
            for (k, w) in row.iter_mut().enumerate() {
                // input offset relative to the output time
                let x = (k as f64 - (half as f64 - 1.0)) - frac;
                let s = if x == 0.0 { 2.0 * fc } else { (2.0 * std::f64::consts::PI * fc * x).sin() / (std::f64::consts::PI * x) };
                let r = x / half as f64;
                let win = if r.abs() >= 1.0 { 0.0 } else { bessel_i0(BETA * (1.0 - r * r).sqrt()) / i0b };
                *w = s * win;
                sum += *w;
            }
            // unity gain at DC for every phase
            for (k, w) in row.iter().enumerate() {
                table[p * taps + k] = (w / sum) as f32;
            }
        }
        Resampler {
            from,
            to,
            channels,
            l,
            m,
            phases,
            interpolate,
            taps,
            table,
            hist: vec![0.0; (half - 1) * channels],
            base: 0,
            t_int: 0,
            t_phase: 0,
            passthrough,
        }
    }

    /// Taps per output sample (for the record).
    pub fn taps(&self) -> usize {
        self.taps
    }

    /// Starts over (after a seek): the history is silence.
    pub fn reset(&mut self) {
        let half = self.taps / 2;
        self.hist.clear();
        self.hist.resize((half - 1) * self.channels, 0.0);
        self.base = 0;
        self.t_int = 0;
        self.t_phase = 0;
    }

    /// Takes interleaved input frames and appends the output frames they complete.
    pub fn run(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.passthrough {
            out.extend_from_slice(input);
            return;
        }
        let ch = self.channels;
        self.hist.extend_from_slice(input);
        let have = (self.hist.len() / ch) as i64;
        let taps = self.taps as i64;
        loop {
            // output at input time t needs hist frames (t - base) .. (t - base) + taps
            let start = self.t_int - self.base;
            if start + taps > have {
                break;
            }
            let s = start as usize * ch;
            let frames = &self.hist[s..s + self.taps * ch];
            let o = out.len();
            out.resize(o + ch, 0.0);
            if self.interpolate {
                let pos = self.t_phase as f64 * self.phases as f64 / self.l as f64;
                let p = pos.floor() as usize;
                let a = (pos - p as f64) as f32;
                let r0 = &self.table[p * self.taps..(p + 1) * self.taps];
                let r1 = &self.table[(p + 1) * self.taps..(p + 2) * self.taps];
                for c in 0..ch {
                    let mut acc = 0f32;
                    for k in 0..self.taps {
                        acc += (r0[k] + a * (r1[k] - r0[k])) * frames[k * ch + c];
                    }
                    out[o + c] = acc;
                }
            } else {
                let row = &self.table[self.t_phase as usize * self.taps..(self.t_phase as usize + 1) * self.taps];
                match ch {
                    1 => out[o] = row.iter().zip(frames).map(|(w, x)| w * x).sum(),
                    2 => {
                        let (mut a, mut b) = (0f32, 0f32);
                        for (k, w) in row.iter().enumerate() {
                            a += w * frames[2 * k];
                            b += w * frames[2 * k + 1];
                        }
                        out[o] = a;
                        out[o + 1] = b;
                    }
                    _ => {
                        for c in 0..ch {
                            out[o + c] = row.iter().enumerate().map(|(k, w)| w * frames[k * ch + c]).sum();
                        }
                    }
                }
            }
            self.t_phase += self.m;
            self.t_int += (self.t_phase / self.l) as i64;
            self.t_phase %= self.l;
        }
        // drop history no longer needed
        let keep_from = (self.t_int - self.base).clamp(0, have) as usize;
        if keep_from > 4096 {
            self.hist.drain(..keep_from * ch);
            self.base += keep_from as i64;
        }
    }

    /// Pushes silence through so that the last input samples come out (end of the track).
    pub fn flush(&mut self, out: &mut Vec<f32>) {
        if self.passthrough {
            return;
        }
        let zeros = vec![0f32; self.taps / 2 * self.channels];
        self.run(&zeros, out);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Amplitude of frequency `f` (Hz) in `x` at rate `rate`, by correlation over whole windows.
    pub fn level(x: &[f32], rate: f64, f: f64) -> f64 {
        let (mut re, mut im) = (0.0, 0.0);
        let n = x.len();
        for (i, &v) in x.iter().enumerate() {
            // Hann window against leakage
            let w = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / n as f64).cos();
            let a = 2.0 * std::f64::consts::PI * f * i as f64 / rate;
            re += v as f64 * w * a.cos();
            im += v as f64 * w * a.sin();
        }
        2.0 * (re * re + im * im).sqrt() / (n as f64 * 0.5)
    }

    pub fn sine(rate: f64, f: f64, n: usize, amp: f32) -> Vec<f32> {
        (0..n).map(|i| amp * (2.0 * std::f64::consts::PI * f * i as f64 / rate).sin() as f32).collect()
    }

    fn through(from: u32, to: u32, x: &[f32]) -> Vec<f32> {
        let mut r = Resampler::new(from, to, 1);
        let mut out = Vec::new();
        for chunk in x.chunks(1000) {
            r.run(chunk, &mut out);
        }
        r.flush(&mut out);
        out
    }

    #[test]
    fn pass_band_is_flat_and_images_are_gone() {
        let n = 1 << 15;
        for (from, to) in [(44100u32, 48000u32), (48000, 44100), (96000, 48000), (22050, 48000)] {
            let low = from.min(to) as f64;
            // pass band to 20 kHz (scaled to the lower rate): within 0.01 dB
            for f in [0.005, 0.05, 0.2, 0.5, 0.7, 0.9].map(|k| k * low / 2.0) {
                let y = through(from, to, &sine(from as f64, f, n, 0.5));
                let skip = 2000;
                let g = level(&y[skip..y.len() - skip], to as f64, f) / 0.5;
                let db = 20.0 * g.log10();
                assert!(db.abs() < 0.01, "{from}->{to} {f} Hz: {db:.4} dB");
            }
            // a tone in the stop band (above the lower Nyquist frequency) must not show up where it would alias
            if from > to {
                let f = (to as f64 / 2.0 + from as f64 / 2.0) / 2.0; // above the output Nyquist frequency
                let alias = (to as f64 - f).abs();
                let y = through(from, to, &sine(from as f64, f, n, 0.5));
                let g = level(&y[2000..y.len() - 2000], to as f64, alias) / 0.5;
                assert!(20.0 * g.log10() < -90.0, "{from}->{to}: alias {:.1} dB", 20.0 * g.log10());
            }
        }
    }

    #[test]
    fn timing_has_no_delay_and_lengths_are_right() {
        let x = sine(44100.0, 1000.0, 44100, 0.5);
        let y = through(44100, 48000, &x);
        assert!((y.len() as i64 - 48000).abs() <= 1, "{}", y.len());
        // the output at time t equals the input's sine at time t (no delay)
        let want = sine(48000.0, 1000.0, 48000, 0.5);
        let worst = y[1000..47000].iter().zip(&want[1000..47000]).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max);
        assert!(worst < 1e-4, "{worst}");
        // many phases: interpolated
        let r = Resampler::new(44056, 48000, 1);
        assert!(r.interpolate);
        let y = through(44056, 48000, &sine(44056.0, 1000.0, 44056, 0.5));
        let worst = y[1000..47000].iter().zip(&want[1000..47000]).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max);
        assert!(worst < 1e-4, "{worst}");
    }
}
