//! The editor's time stretch: slower than the player's (stretch.rs) and better, since it needn't keep up with playing
//! and may look ahead. The output is worked out from absolute positions only, so neither the pushes, nor the pulls,
//! nor the number of threads change a sample of it.
//!
//! Music (`Fine::new(.., voice = false)`) is taken apart first: what lasts and what strikes. In a spectrogram a held
//! note is a line along time and a hit a line along frequency, so a median along each says how much of a bin is which
//! (Fitzgerald, "Harmonic/percussive separation using median filtering", DAFx 2010), and each part is stretched its
//! own way (after Driedger, Mueller and Ewert, "Improving time-scale modification of music signals using
//! harmonic-percussive separation", IEEE Signal Processing Letters 2014):
//!   - the tones by a phase vocoder with identity phase locking (Laroche and Dolson, IEEE Trans. Speech and Audio
//!     Processing 1999). Each spectral peak is turned by one rotation, which carries its phase on from the output before
//!     it; it is found from all channels together, so the stereo image stays. A peak that has just begun at an onset
//!     starts with its own phase instead, which keeps an attack's partials together;
//!   - the hits by copied pieces, each put where it fits best what is there (WSOLA: Verhelst and Roelands, ICASSP 1993).
//!
//! Both follow one time line that runs at speed 1 round every onset (30 ms before it to 60 ms after it, less where
//! onsets are close) and makes up for it in between, so an attack is laid down as it was, once, at its place.
//!
//! One voice (`voice = true`: speech, a solo) repeats itself at its pitch, and longer copied pieces alone keep that best.
//!
//! The sizes were chosen by scores against sounds whose stretched answer is known (drums, plucked notes, both, held
//! chords, a bass, glides, made speech).

use super::fft::RealFft;
use std::collections::VecDeque;

/// Output stays on the plain time line further than this from an onset (seconds of output).
const RETURN_S: f64 = 0.4;
const PRE_S: f64 = 0.030;
const HOLD_S: f64 = 0.060;
/// How much of the way to the next onset may run at speed 1.
const SHARE: f64 = 0.9;
/// An onset: the log energy's rise over 11 ms, the mean of the three bands that rise most.
const RISE: f32 = 2.2;
const BANDS: [usize; 9] = [1, 3, 6, 12, 24, 48, 96, 160, 257];
/// Medians over so many frames (time) and bins (frequency).
const ALONG_TIME: usize = 21;
const ALONG_FREQUENCY: usize = 61;
/// Bins whose medians are found together: 61 rows of them fit the fastest cache.
const COLUMNS: usize = 128;
/// A peak this many times louder than one hop before has just begun.
const BEGUN: f32 = 1.4;
/// Frames worked on at once (and shared out over the threads).
const BATCH: usize = 48;

/// Interleaved sound with a start that moves along; silence outside it.
struct Reel {
    ch: usize,
    base: i64,
    data: Vec<f32>,
}

impl Reel {
    fn new(ch: usize) -> Reel {
        Reel { ch, base: 0, data: Vec::new() }
    }

    fn end(&self) -> i64 {
        self.base + (self.data.len() / self.ch) as i64
    }

    /// Frames from `at` on of channel `c`, times `w`.
    fn windowed(&self, at: i64, c: usize, w: &[f32], out: &mut [f32]) {
        let (n, end) = (w.len() as i64, self.end());
        let (a, b) = ((self.base - at).clamp(0, n) as usize, (end - at).clamp(0, n) as usize);
        out.fill(0.0);
        if a < b {
            let from = (at + a as i64 - self.base) as usize * self.ch + c;
            for ((o, w), x) in out[a..b].iter_mut().zip(&w[a..b]).zip(self.data[from..].iter().step_by(self.ch)) {
                *o = x * w;
            }
        }
    }

    fn copied(&self, at: i64, c: usize, out: &mut [f32]) {
        let (n, end) = (out.len() as i64, self.end());
        let (a, b) = ((self.base - at).clamp(0, n) as usize, (end - at).clamp(0, n) as usize);
        out.fill(0.0);
        if a < b {
            let from = (at + a as i64 - self.base) as usize * self.ch + c;
            for (o, x) in out[a..b].iter_mut().zip(self.data[from..].iter().step_by(self.ch)) {
                *o = *x;
            }
        }
    }

    /// Room for frames up to `end`, silent where new.
    fn reach(&mut self, end: i64) {
        let n = (end - self.base).max(0) as usize * self.ch;
        if n > self.data.len() {
            self.data.resize(n, 0.0);
        }
    }

    /// Adds `x` times `g` to channel `c` from frame `at` on (what lies before the start is left out).
    fn add(&mut self, at: i64, c: usize, x: &[f32], g: &[f32], scale: f32) {
        self.reach(at + x.len() as i64);
        let skip = (self.base - at).clamp(0, x.len() as i64) as usize;
        let from = (at + skip as i64 - self.base) as usize * self.ch + c;
        let from = from.min(self.data.len());
        for ((d, x), g) in self.data[from..].iter_mut().step_by(self.ch).zip(&x[skip..]).zip(&g[skip..]) {
            *d += x * g * scale;
        }
    }

    /// Lets go of what lies before `to`, in big steps.
    fn forget(&mut self, to: i64) {
        let n = (to - self.base).min(self.data.len() as i64 / self.ch as i64);
        if n > 1 << 16 {
            self.data.drain(..n as usize * self.ch);
            self.base += n;
        }
    }
}

/// The min/max steps that leave the median of `n` rows in the middle one: Batcher's odd-even merge sort for the next
/// power of two, without the rows that aren't there and without the steps the middle row doesn't depend on.
fn median_steps(n: usize) -> Vec<(usize, usize)> {
    let full = n.next_power_of_two();
    let mut all = vec![];
    let mut p = 1;
    while p < full {
        let mut k = p;
        while k >= 1 {
            let mut j = k % p;
            while j + k < full {
                for i in 0..k.min(full - j - k) {
                    if (i + j) / (2 * p) == (i + j + k) / (2 * p) && i + j + k < n {
                        all.push((i + j, i + j + k));
                    }
                }
                j += 2 * k;
            }
            k /= 2;
        }
        p *= 2;
    }
    let mut needed = vec![false; n];
    needed[n / 2] = true;
    let mut out: Vec<(usize, usize)> = all
        .into_iter()
        .rev()
        .filter(|&(a, b)| {
            let on = needed[a] || needed[b];
            if on {
                needed[a] = true;
                needed[b] = true;
            }
            on
        })
        .collect();
    out.reverse();
    out
}

/// The median of the rows of `m` (each `w` long, one after the other), left in the middle row. No NaN.
fn median_rows(m: &mut [f32], w: usize, steps: &[(usize, usize)]) {
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx") {
        // SAFETY: the processor has AVX.
        return unsafe { median_rows_avx(m, w, steps) };
    }
    for &(a, b) in steps {
        let (lo, hi) = m.split_at_mut(b * w);
        for (x, y) in lo[a * w..(a + 1) * w].iter_mut().zip(&mut hi[..w]) {
            (*x, *y) = (x.min(*y), x.max(*y));
        }
    }
}

/// The compiler leaves the plain loop one bin at a time, 2.4 ns a step; this is eight.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx")]
fn median_rows_avx(m: &mut [f32], w: usize, steps: &[(usize, usize)]) {
    use std::arch::x86_64::{_mm256_loadu_ps, _mm256_max_ps, _mm256_min_ps, _mm256_storeu_ps};
    for &(a, b) in steps {
        let (lo, hi) = m.split_at_mut(b * w);
        let (x, y) = (lo[a * w..(a + 1) * w].as_chunks_mut::<8>(), hi[..w].as_chunks_mut::<8>());
        for (x, y) in x.0.iter_mut().zip(y.0) {
            // SAFETY: both point at eight floats.
            unsafe {
                let (p, q) = (_mm256_loadu_ps(x.as_ptr()), _mm256_loadu_ps(y.as_ptr()));
                _mm256_storeu_ps(x.as_mut_ptr(), _mm256_min_ps(p, q));
                _mm256_storeu_ps(y.as_mut_ptr(), _mm256_max_ps(p, q));
            }
        }
        for (x, y) in x.1.iter_mut().zip(y.1) {
            (*x, *y) = (x.min(*y), x.max(*y));
        }
    }
}

/// `f(i)` for every i below `n`, in order, made on up to `threads` threads; each has its own `S`.
fn shared<S, T: Send>(n: usize, threads: usize, init: impl Fn() -> S + Sync, f: impl Fn(&mut S, usize) -> T + Sync) -> Vec<T> {
    let t = threads.min(n.div_ceil(4)).max(1);
    if t == 1 {
        let mut s = init();
        return (0..n).map(|i| f(&mut s, i)).collect();
    }
    let each = n.div_ceil(t);
    std::thread::scope(|sc| {
        let (init, f) = (&init, &f);
        let jobs: Vec<_> = (0..n)
            .step_by(each)
            .map(|a| {
                sc.spawn(move || {
                    let mut s = init();
                    (a..(a + each).min(n)).map(|i| f(&mut s, i)).collect::<Vec<T>>()
                })
            })
            .collect();
        jobs.into_iter().flat_map(|j| j.join().expect("a stretcher's thread")).collect()
    })
}

fn hann(n: usize) -> Vec<f32> {
    (0..n).map(|i| (0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / n as f64).cos()) as f32).collect()
}

/// One frame's spectrum per channel, and how loud each bin is over all of them (squared).
struct Spectrum {
    re: Vec<Vec<f32>>,
    im: Vec<Vec<f32>>,
    loud: Vec<f32>,
}

fn spectrum(x: &Reel, at: i64, w: &[f32], fft: &mut RealFft, buf: &mut Vec<f32>) -> Spectrum {
    let bins = w.len() / 2 + 1;
    let mut s = Spectrum { re: vec![vec![0.0; bins]; x.ch], im: vec![vec![0.0; bins]; x.ch], loud: vec![0.0; bins] };
    buf.resize(w.len(), 0.0);
    for c in 0..x.ch {
        x.windowed(at, c, w, buf);
        fft.forward(buf, &mut s.re[c], &mut s.im[c]);
        for ((l, r), i) in s.loud.iter_mut().zip(&s.re[c]).zip(&s.im[c]) {
            *l += r * r + i * i;
        }
    }
    s
}

/// The time line: straight pieces between points (output frame, input frame), final up to the last one.
struct Line {
    speed: f64,
    points: VecDeque<(f64, f64)>,
}

impl Line {
    /// The input frame that output frame `q` stands for.
    fn at(&self, q: f64) -> f64 {
        if q <= 0.0 {
            return q;
        }
        let i = self.points.partition_point(|p| p.0 < q).clamp(1, self.points.len().max(2) - 1);
        match (self.points.get(i - 1), self.points.get(i)) {
            (Some(a), Some(b)) => a.1 + (q - a.0) * (b.1 - a.1) / (b.0 - a.0),
            _ => q * self.speed,
        }
    }

    fn known(&self) -> f64 {
        self.points.back().map_or(0.0, |p| p.0)
    }

    /// Goes on to (q, x); back on the plain time line in between when there is room.
    fn to(&mut self, q: f64, x: f64, back: f64) {
        if self.plain() {
            self.push(q - back, (q - back) * self.speed);
        } else if q - self.known() > 2.0 * back {
            let p = self.known() + back;
            self.push(p, p * self.speed);
            self.push(q - back, (q - back) * self.speed);
        }
        self.push(q, x);
    }

    /// Whether the last point is where the speed alone puts it.
    fn plain(&self) -> bool {
        self.points.back().is_none_or(|p| (p.1 - p.0 * self.speed).abs() < 1e-6)
    }

    fn push(&mut self, q: f64, x: f64) {
        let last = *self.points.back().expect("the line has a start");
        if q > last.0 + 1e-6 && x >= last.1 {
            self.points.push_back((q, x));
        }
    }

    fn forget(&mut self, q: f64) {
        while self.points.len() > 2 && self.points[1].0 < q {
            self.points.pop_front();
        }
    }
}

pub struct Fine {
    ch: usize,
    rate: f64,
    speed: f64,
    voice: bool,
    threads: usize,
    /// The windows' length, for the split and for the tones.
    n: usize,
    window: Vec<f32>,
    input: Reel,
    finished: bool,
    // the split
    kept: VecDeque<Spectrum>,
    /// The frame `kept` starts at, and the next to be split.
    kept_from: i64,
    split: i64,
    tones: Reel,
    hits: Reel,
    over_time: Vec<(usize, usize)>,
    over_frequency: Vec<(usize, usize)>,
    // onsets
    onset_window: Vec<f32>,
    /// Log energies of the last five frames, how much each frame rose, and the first of those.
    energies: VecDeque<[f32; 8]>,
    loudest: [f32; 8],
    waiting: VecDeque<[f32; 8]>,
    rose: VecDeque<f32>,
    rose_from: i64,
    listened: i64,
    /// Found and not yet in the time line; the last that is; no onset will be found before `searched`.
    onsets: VecDeque<i64>,
    last_onset: i64,
    searched: i64,
    line: Line,
    /// Onsets by their place in the output.
    placed: VecDeque<f64>,
    // the tones' vocoder
    made: i64,
    before: Option<(Spectrum, Vec<f32>)>,
    // the pieces
    piece: usize,
    reach: i64,
    laid: i64,
    laid_at: Option<i64>,
    piece_window: Vec<f32>,
    out: Reel,
    taken: i64,
}

impl Fine {
    pub fn new(rate: u32, ch: usize, speed: f64, voice: bool) -> Fine {
        let r = rate as f64;
        let n = 1usize << (r * 4096.0 / 48000.0).log2().round().max(8.0) as u32;
        let piece = (r * if voice { 0.015 } else { 0.010 }).round() as usize;
        Fine {
            ch,
            rate: r,
            speed,
            voice,
            threads: std::thread::available_parallelism().map_or(1, |n| n.get()).div_ceil(2).min(8),
            n,
            window: hann(n),
            input: Reel::new(ch),
            finished: false,
            kept: VecDeque::new(),
            kept_from: -4,
            split: -4,
            tones: Reel::new(ch),
            hits: Reel::new(ch),
            over_time: median_steps(ALONG_TIME),
            over_frequency: median_steps(ALONG_FREQUENCY),
            onset_window: hann(n / 8),
            energies: VecDeque::new(),
            loudest: [0.0; 8],
            waiting: VecDeque::new(),
            rose: VecDeque::new(),
            rose_from: 0,
            listened: 0,
            onsets: VecDeque::new(),
            last_onset: 0,
            searched: 0,
            line: Line { speed, points: VecDeque::from([(0.0, 0.0)]) },
            placed: VecDeque::new(),
            made: -1,
            before: None,
            piece,
            reach: (r * if voice { 0.007 } else { 0.006 }).round() as i64,
            laid: 0,
            laid_at: None,
            piece_window: hann(2 * piece),
            out: Reel::new(ch),
            taken: 0,
        }
    }

    pub fn push(&mut self, data: &[f32]) {
        self.input.data.extend_from_slice(data);
    }

    pub fn finish(&mut self) {
        self.finished = true;
    }

    /// The length of the whole output, known once the input has ended.
    fn total(&self) -> i64 {
        (self.input.end() as f64 / self.speed).round() as i64
    }

    pub fn ended(&self) -> bool {
        self.finished && self.taken >= self.total()
    }

    /// Input up to here can be used: all that came, and the silence after it once it has ended.
    fn here(&self) -> i64 {
        if self.finished { i64::MAX / 4 } else { self.input.end() }
    }

    /// Input frames needed before anything more can be worked out.
    pub fn wanted(&self) -> usize {
        if self.finished {
            return 0;
        }
        let need = if self.voice {
            (self.line.known() * self.speed) as i64 + self.rate as i64 / 4
        } else {
            (self.kept_from + self.kept.len() as i64 + BATCH as i64) * (self.n / 8) as i64 + self.n as i64 / 2
        };
        (need - self.input.end()).max(0) as usize
    }

    /// Works out more of the output and appends it to `out`. False when it needs more input, or has ended.
    pub fn more(&mut self, out: &mut Vec<f32>) -> bool {
        loop {
            let ready = self.ready();
            if ready > self.taken {
                let from = (self.taken - self.out.base) as usize * self.ch;
                let to = (ready - self.out.base) as usize * self.ch;
                self.out.reach(ready);
                out.extend_from_slice(&self.out.data[from..to]);
                self.taken = ready;
                self.out.forget(ready);
                return true;
            }
            if self.ended() || !self.step() {
                return false;
            }
        }
    }

    /// The output is whole up to here.
    fn ready(&self) -> i64 {
        let pieces = (self.laid - 1).max(0) * self.piece as i64;
        let whole = if self.voice { pieces } else { pieces.min(self.made * (self.n / 4) as i64 - self.n as i64 / 2) };
        if self.finished { whole.min(self.total()) } else { whole }.max(self.taken)
    }

    fn step(&mut self) -> bool {
        if self.voice {
            let known = if self.finished { self.total() + self.rate as i64 } else { (self.input.end() as f64 / self.speed) as i64 };
            let mut on = false;
            if known as f64 > self.line.known() {
                self.line.push(known as f64, known as f64 * self.speed);
                on = true;
            }
            return self.lay() || on;
        }
        // whichever is behind goes on
        let split = self.split_more();
        let heard = self.listen();
        let settled = self.settle();
        let sung = self.vocode();
        let laid = self.lay();
        split || heard || settled || sung || laid
    }

    // ---------------------------------------------------------------- tones and hits apart

    fn split_more(&mut self) -> bool {
        let (hop, half, ahead) = ((self.n / 8) as i64, self.n as i64 / 2, (ALONG_TIME / 2) as i64);
        if self.finished && self.split * hop > self.input.end() + self.n as i64 + self.rate as i64 {
            return false; // silence from here on
        }
        let next = self.kept_from + self.kept.len() as i64;
        let count = ((self.here() - half).div_euclid(hop) + 1 - next).min(BATCH as i64);
        if count < BATCH as i64 {
            return false;
        }
        let (n, w, input) = (self.n, &self.window, &self.input);
        let new = shared(count as usize, self.threads, || (RealFft::new(n), vec![]), |(fft, buf), i| {
            spectrum(input, (next + i as i64) * hop - half, w, fft, buf)
        });
        self.kept.extend(new);
        let to = next + count - ahead;
        let (bins, kept, kept_from) = (n / 2 + 1, &self.kept, self.kept_from);
        let first = self.split;
        let (over_time, over_frequency) = (&self.over_time, &self.over_frequency);
        // each frame's tones, back as sound; the squared window's overlaps sum to 3
        let sound = shared((to - first).max(0) as usize, self.threads, || (RealFft::new(n), vec![0f32; COLUMNS * ALONG_FREQUENCY], vec![0f32; bins], vec![0f32; bins + ALONG_FREQUENCY - 1]), |(fft, m, tone, long), i| {
            let k = first + i as i64 - kept_from;
            let s = &kept[k as usize];
            let side = ALONG_FREQUENCY / 2;
            // the spectrum with its ends mirrored, so that no bin is a special case below
            for (q, v) in long.iter_mut().enumerate() {
                let b = (q as i64 - side as i64).unsigned_abs() as usize;
                *v = s.loud[if b < bins { b } else { 2 * (bins - 1) - b }];
            }
            for from in (0..bins).step_by(COLUMNS) {
                let w = COLUMNS.min(bins - from);
                for (j, row) in m.as_chunks_mut::<COLUMNS>().0.iter_mut().take(ALONG_TIME).enumerate() {
                    match usize::try_from(k + j as i64 - ahead).ok().and_then(|q| kept.get(q)) {
                        Some(s) => row[..w].copy_from_slice(&s.loud[from..from + w]),
                        None => row.fill(0.0),
                    }
                }
                median_rows(m, COLUMNS, over_time);
                tone[from..from + w].copy_from_slice(&m[ALONG_TIME / 2 * COLUMNS..][..w]);
                for (j, row) in m.as_chunks_mut::<COLUMNS>().0.iter_mut().enumerate() {
                    row[..w].copy_from_slice(&long[from + j..from + j + w]);
                }
                median_rows(m, COLUMNS, over_frequency);
                for (t, h) in tone[from..].iter_mut().zip(&m[side * COLUMNS..][..w]) {
                    *t /= *t + h + 1e-20; // both are squares already
                }
            }
            (0..s.re.len())
                .map(|c| {
                    let re: Vec<f32> = s.re[c].iter().zip(&*tone).map(|(x, t)| x * t).collect();
                    let im: Vec<f32> = s.im[c].iter().zip(&*tone).map(|(x, t)| x * t).collect();
                    let mut x = vec![0f32; n];
                    fft.inverse(&re, &im, &mut x);
                    x
                })
                .collect::<Vec<_>>()
        });
        let old = self.split_done();
        for (i, frame) in sound.iter().enumerate() {
            for (c, x) in frame.iter().enumerate() {
                self.tones.add((first + i as i64) * hop - half, c, x, &self.window, 2.0 / n as f32 / 3.0);
            }
        }
        self.split = to.max(first);
        while self.kept_from < self.split - ahead {
            self.kept.pop_front();
            self.kept_from += 1;
        }
        // what isn't a tone is a hit
        let new = self.split_done();
        self.hits.reach(new);
        self.tones.reach(new);
        for f in old.max(0)..new {
            for c in 0..self.ch {
                let x = usize::try_from(f - self.input.base).ok().and_then(|i| self.input.data.get(i * self.ch + c)).copied().unwrap_or(0.0);
                self.hits.data[(f - self.hits.base) as usize * self.ch + c] = x - self.tones.data[(f - self.tones.base) as usize * self.ch + c];
            }
        }
        true
    }

    /// The split is whole up to this input frame.
    fn split_done(&self) -> i64 {
        ((self.split - 4) * (self.n / 8) as i64).max(0)
    }

    // ---------------------------------------------------------------- onsets

    fn listen(&mut self) -> bool {
        let (size, hop) = (self.n / 8, (self.n / 32) as i64);
        // how loud a band gets is known a third of a second ahead, so a loud part's start counts for the hiss before it
        let (ahead, gap) = ((self.rate / 3.0) as i64 / hop, (0.03 * self.rate) as i64 / hop);
        if self.finished && self.searched > self.input.end() + self.rate as i64 {
            self.searched = i64::MAX / 4;
            return false;
        }
        let count = (self.here() - size as i64 / 2).div_euclid(hop) - self.listened;
        let count = count.min(4 * BATCH as i64);
        if count < 4 * BATCH as i64 {
            return false;
        }
        let (from, w, input) = (self.listened, &self.onset_window, &self.input);
        let new = shared(count as usize, self.threads, || (RealFft::new(size), vec![]), |(fft, buf), i| {
            let s = spectrum(input, (from + i as i64) * hop - size as i64 / 2, w, fft, buf);
            std::array::from_fn::<f32, 8, _>(|b| s.loud[BANDS[b].min(size / 2)..BANDS[b + 1].min(size / 2 + 1)].iter().sum())
        });
        self.listened += count;
        let fade = (-(hop as f64) / (10.0 * self.rate)).exp() as f32; // a loud part is forgotten in some ten seconds
        for e in new {
            for (l, e) in self.loudest.iter_mut().zip(e) {
                *l = (*l * fade).max(e);
            }
            self.waiting.push_back(e);
            if self.waiting.len() as i64 > ahead {
                let e = self.waiting.pop_front().expect("one is there");
                let l: [f32; 8] = std::array::from_fn(|b| (e[b] + self.loudest[b] * 1e-4 + 1e-9).ln());
                let mut d = match self.energies.front() {
                    Some(old) if self.energies.len() == 4 => std::array::from_fn(|b| (l[b] - old[b]).max(0.0)),
                    _ => [0f32; 8],
                };
                self.energies.push_back(l);
                if self.energies.len() > 4 {
                    self.energies.pop_front();
                }
                d.sort_by(f32::total_cmp);
                self.rose.push_back(d[5..].iter().sum::<f32>() / 3.0);
            }
        }
        // a peak is the most in 30 ms either way
        while self.rose.len() as i64 > gap {
            let k = self.rose_from + gap; // looked at with `gap` known on each side
            let i = gap as usize;
            if self.rose.len() <= 2 * i {
                break;
            }
            let v = self.rose[i];
            if v >= RISE && self.rose.range(..i).all(|q| *q < v) && self.rose.range(i + 1..=2 * i).all(|q| *q <= v) {
                self.begin(k * hop);
            }
            self.rose.pop_front();
            self.rose_from += 1;
        }
        self.searched = ((self.rose_from + gap) * hop - (0.015 * self.rate) as i64).max(self.searched);
        true
    }

    /// Where near frame `k` a hit really begins: the first millisecond that reaches a quarter of the most.
    fn begin(&mut self, k: i64) {
        let ms = (self.rate / 1000.0).round().max(1.0) as i64;
        let (a, b) = (k - 146 * ms / 10, k + 104 * ms / 10);
        let mut e = vec![0f32; (b - a) as usize];
        let mut x = vec![0f32; (b - a + ms + 1) as usize];
        for c in 0..self.ch {
            self.input.copied(a - ms - 1, c, &mut x);
            let d: Vec<f32> = x.windows(2).map(|p| (p[1] - p[0]) * (p[1] - p[0])).collect();
            for (e, d) in e.iter_mut().zip(d.windows(ms as usize)) {
                *e += d.iter().sum::<f32>();
            }
        }
        let (lo, hi) = e.iter().fold((f32::MAX, 0f32), |(l, h), v| (l.min(*v), h.max(*v)));
        let i = e.iter().position(|v| *v > lo + 0.25 * (hi - lo)).unwrap_or(0) as i64;
        let t = a + i - ms / 2;
        let last = self.onsets.back().copied().unwrap_or(self.last_onset);
        if t > last + 10 * ms || t > 0 && last == 0 && self.onsets.is_empty() {
            self.onsets.push_back(t);
        }
    }

    /// Puts the onsets whose neighbours are known into the time line.
    fn settle(&mut self) -> bool {
        let (known, back) = (self.line.known(), RETURN_S * self.rate);
        let (pre, hold) = (PRE_S * self.rate, HOLD_S * self.rate);
        let part = SHARE * HOLD_S / (HOLD_S + PRE_S);
        let end = if self.finished { self.input.end() as f64 } else { f64::INFINITY };
        let faster = self.speed.max(1.0);
        while let Some(&t) = self.onsets.front() {
            let next = self.onsets.get(1).copied();
            if next.is_none() && self.searched as f64 <= t as f64 + hold / part * faster {
                break;
            }
            self.onsets.pop_front();
            let t = t as f64;
            if t >= end {
                continue;
            }
            let o = t / self.speed;
            let after = (next.map_or(end, |v| (v as f64).min(end)) - t) / faster;
            let since = (t - self.last_onset as f64) / faster;
            let s = pre.min((SHARE - part) * since);
            self.line.to(o - s, t - s, back);
            let h = hold.min(part * after);
            self.line.push(o + h, t + h);
            self.last_onset = t as i64;
            self.placed.push_back(o);
        }
        if self.onsets.is_empty() {
            if self.finished && self.searched > self.input.end() {
                let q = self.input.end() as f64 / self.speed;
                if self.line.known() < q {
                    self.line.to(q, self.input.end() as f64, back);
                }
                if self.line.known() < q + self.rate {
                    self.line.push(q + 4.0 * self.rate, self.input.end() as f64 + 4.0 * self.rate * self.speed);
                }
            } else {
                // no onset before `searched`: as far as the way back from the last and to the next one, the line is plain
                let q = self.searched as f64 / self.speed - pre - back;
                if q > self.line.known() + back {
                    let p = self.line.known() + back;
                    if !self.line.plain() {
                        self.line.push(p, p * self.speed);
                    }
                    self.line.push(q, q * self.speed);
                }
            }
        }
        self.line.known() > known
    }

    // ---------------------------------------------------------------- the tones

    fn vocode(&mut self) -> bool {
        let (n, hop, half) = (self.n, (self.n / 4) as i64, self.n as i64 / 2);
        let done = self.split_done();
        let end = if self.finished { self.total() + half } else { i64::MAX / 4 };
        let mut at = vec![];
        while at.len() < BATCH {
            let q = (self.made + at.len() as i64) * hop;
            let a = self.line.at(q as f64).round() as i64;
            if q as f64 > self.line.known() || q > end + hop || a + half > done {
                break;
            }
            at.push(a);
        }
        if at.is_empty() {
            return false;
        }
        let (tones, w) = (&self.tones, &self.window);
        // the sound there, and one output hop before it: how far each tone turns in a hop
        let mut all: VecDeque<(Spectrum, Spectrum)> = shared(at.len(), self.threads, || (RealFft::new(n), vec![]), |(fft, buf), i| {
            (spectrum(tones, at[i] - half, w, fft, buf), spectrum(tones, at[i] - half - hop, w, fft, buf))
        })
        .into();
        let bins = n / 2 + 1;
        let mut made = Vec::with_capacity(at.len());
        let (mut rr, mut ri) = (vec![1f32; bins], vec![0f32; bins]);
        for i in 0..at.len() {
            let (mut x, x2) = all.pop_front().expect("one for each");
            let q = ((self.made + i as i64) * hop) as f64;
            let mut loud = std::mem::take(&mut x.loud);
            for l in &mut loud {
                *l = l.sqrt();
            }
            if let Some((y, was)) = &self.before {
                let begins = self.placed.iter().any(|o| (o - q).abs() < hop as f64);
                let mut peak: Option<usize> = None;
                let mut from = 0;
                let turn = |p: usize| -> (f32, f32) {
                    let near = was[p].max(was[p.saturating_sub(1)]).max(was[(p + 1).min(bins - 1)]);
                    if begins && loud[p] > BEGUN * near {
                        return (1.0, 0.0);
                    }
                    let (mut a, mut b) = (0f32, 0f32);
                    for c in 0..y.re.len() {
                        let (yr, yi, xr, xi) = (y.re[c][p], y.im[c][p], x2.re[c][p], x2.im[c][p]);
                        a += yr * xr + yi * xi;
                        b += yi * xr - yr * xi;
                    }
                    let m = (a * a + b * b).sqrt();
                    if m > 1e-20 { (a / m, b / m) } else { (1.0, 0.0) }
                };
                for k in 1..bins {
                    let top = k + 1 < bins && loud[k] > loud[k - 1] && loud[k] >= loud[k + 1];
                    if !top && k + 1 < bins {
                        continue;
                    }
                    // the bins from halfway to the last peak to halfway to this one turn with the last
                    let to = if !top { bins } else { peak.map_or(0, |p| (p + k) / 2 + 1) };
                    if let Some(p) = peak {
                        let (a, b) = turn(p);
                        rr[from..to].fill(a);
                        ri[from..to].fill(b);
                    } else if !top {
                        rr.fill(1.0);
                        ri.fill(0.0);
                    }
                    if top {
                        from = to;
                        peak = Some(k);
                    }
                }
                for c in 0..x.re.len() {
                    for (((a, b), p), q) in x.re[c].iter_mut().zip(&mut x.im[c]).zip(&rr).zip(&ri) {
                        (*a, *b) = (*a * p - *b * q, *a * q + *b * p);
                    }
                }
            }
            if let Some((old, _)) = self.before.replace((x, loud)) {
                if i > 0 {
                    made.push(old);
                }
            }
        }
        let last = self.before.as_ref().map(|b| &b.0);
        let frames: Vec<&Spectrum> = made.iter().chain(last).collect();
        let sound = shared(frames.len(), self.threads, || RealFft::new(n), |fft, i| {
            let s = frames[i];
            (0..s.re.len())
                .map(|c| {
                    let mut x = vec![0f32; n];
                    fft.inverse(&s.re[c], &s.im[c], &mut x);
                    x
                })
                .collect::<Vec<_>>()
        });
        for (i, frame) in sound.iter().enumerate() {
            for (c, x) in frame.iter().enumerate() {
                self.out.add((self.made + i as i64) * hop - half, c, x, &self.window, 2.0 / n as f32 / 1.5);
            }
        }
        self.made += at.len() as i64;
        self.tidy();
        true
    }

    /// Lets go of what no stage looks at any more.
    fn tidy(&mut self) {
        let n = self.n as i64;
        let q = if self.voice { self.laid * self.piece as i64 } else { (self.made * n / 4).min(self.laid * self.piece as i64) } as f64;
        let x = self.line.at(q.max(0.0)) as i64 - 2 * n - 8 * self.piece as i64;
        self.line.forget(q - 4.0 * self.n as f64);
        self.tones.forget(x);
        self.hits.forget(x);
        self.input.forget(if self.voice { x } else { self.split_done().min(self.searched) - 2 * n });
        while self.placed.front().is_some_and(|o| *o < q - 4.0 * self.n as f64) {
            self.placed.pop_front();
        }
    }

    // ---------------------------------------------------------------- the pieces

    fn lay(&mut self) -> bool {
        let (h, reach) = (self.piece as i64, self.reach);
        let end = if self.finished { self.total() + 2 * h } else { i64::MAX / 4 };
        let done = if self.voice { self.here() } else { self.split_done() };
        let mut some = false;
        let mut piece = vec![0f32; 2 * self.piece];
        for _ in 0..4 * BATCH {
            let q = self.laid * h;
            if (q + h) as f64 > self.line.known() || q > end {
                break;
            }
            let from = if self.voice { &self.input } else { &self.hits };
            let mid = self.line.at(q as f64);
            let mut t = mid.round() as i64 - h;
            if t + reach + 4 * h > done {
                break;
            }
            if let Some(pre) = self.laid_at {
                let on = pre + h; // where the piece before goes on
                let whole = (self.line.at((q + h) as f64) - mid - h as f64).abs() < 1.0 && (mid - self.line.at((q - h) as f64) - h as f64).abs() < 1.0;
                if (on - t).abs() <= 2 || !whole && (on - t).abs() <= reach {
                    t = on;
                } else if !whole {
                    t = fits(from, on, t, reach, 2 * self.piece);
                }
            }
            for c in 0..self.ch {
                from.copied(t, c, &mut piece);
                self.out.add(q - h, c, &piece, &self.piece_window, 1.0);
            }
            self.laid_at = Some(t);
            self.laid += 1;
            some = true;
        }
        if some {
            self.tidy();
        }
        some
    }
}

/// The start within `reach` of `t` whose `n` frames are most like those at `like`.
fn fits(x: &Reel, like: i64, t: i64, reach: i64, n: usize) -> i64 {
    let m = 2 * reach as usize + 1;
    let (mut same, mut power) = (vec![0f32; m], vec![0f32; m]);
    let (mut a, mut b) = (vec![0f32; n], vec![0f32; n + m]);
    for c in 0..x.ch {
        x.copied(like, c, &mut a);
        x.copied(t - reach, c, &mut b);
        let mut e = b[..n].iter().map(|v| (*v as f64) * (*v as f64)).sum::<f64>();
        for i in 0..m {
            power[i] += e as f32;
            e += (b[i + n] as f64).powi(2) - (b[i] as f64).powi(2);
            let mut sums = [0f32; 16];
            for (p, q) in a.as_chunks::<16>().0.iter().zip(b[i..i + n].as_chunks::<16>().0) {
                for k in 0..16 {
                    sums[k] += p[k] * q[k];
                }
            }
            same[i] += sums.iter().sum::<f32>();
        }
    }
    let least = power.iter().fold(0f32, |p, q| p.max(*q)) * 1e-3 + 1e-9;
    let mut best = (f32::MIN, 0);
    for i in 0..m {
        let v = same[i] / (power[i].max(0.0) + least).sqrt();
        if v > best.0 {
            best = (v, i);
        }
    }
    t - reach + best.1 as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(x: &[f32], ch: usize, speed: f64, voice: bool, cut: usize, threads: usize) -> Vec<f32> {
        let mut f = Fine::new(48000, ch, speed, voice);
        f.threads = threads;
        let mut out = vec![];
        for p in x.chunks(cut * ch) {
            f.push(p);
            while f.more(&mut out) {}
        }
        f.finish();
        while f.more(&mut out) {}
        assert!(f.ended());
        out
    }

    fn noise(n: usize, seed: u32) -> Vec<f32> {
        let mut s = seed;
        (0..n)
            .map(|_| {
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (s >> 8) as f32 / (1 << 23) as f32 - 1.0
            })
            .collect()
    }

    fn tone(n: usize, hz: f64) -> Vec<f32> {
        (0..n).map(|i| (0.4 * (std::f64::consts::TAU * hz * i as f64 / 48000.0).sin()) as f32).collect()
    }

    #[test]
    fn the_network_finds_the_median() {
        for n in [1, 3, 21, 61] {
            let steps = median_steps(n);
            let w = 200;
            let m = noise(n * w, n as u32);
            let mut got = m.clone();
            median_rows(&mut got, w, &steps);
            for c in 0..w {
                let mut v: Vec<f32> = (0..n).map(|r| m[r * w + c]).collect();
                v.sort_by(f32::total_cmp);
                assert_eq!(got[n / 2 * w + c], v[n / 2], "{n} rows");
            }
        }
        assert!(median_steps(21).len() < 110 && median_steps(61).len() < 480);
    }

    #[test]
    fn neither_pushes_nor_threads_change_a_sample() {
        let mut x = noise(2 * 70_000, 3);
        for (i, v) in x.iter_mut().enumerate() {
            *v *= 0.3 * (-((i / 2 % 9000) as f32) / 900.0).exp();
        }
        for (i, t) in tone(70_000, 330.0).into_iter().enumerate() {
            x[2 * i] += t;
            x[2 * i + 1] -= t; // the two sides cancel each other in mono
        }
        for voice in [false, true] {
            for speed in [0.4, 1.7] {
                let a = run(&x, 2, speed, voice, 70_000, 1);
                assert_eq!(a.len() / 2, (70_000.0 / speed).round() as usize);
                for (cut, threads) in [(70_000, 6), (977, 1), (20_011, 3)] {
                    assert!(run(&x, 2, speed, voice, cut, threads) == a, "{voice} {speed} {cut} {threads}");
                }
            }
        }
    }

    #[test]
    fn tones_keep_their_pitch_and_level_even_with_the_sides_against_each_other() {
        let t = tone(96_000, 440.0);
        let x: Vec<f32> = t.iter().flat_map(|v| [*v, -v]).collect();
        for speed in [0.5, 0.93, 1.6, 3.0] {
            let y = run(&x, 2, speed, false, 48_000, 4);
            let n = y.len() / 2;
            let mid: Vec<f32> = y[2 * (n / 4)..2 * (3 * n / 4)].iter().step_by(2).copied().collect();
            let crossings = mid.windows(2).filter(|p| p[0] <= 0.0 && p[1] > 0.0).count() as f64;
            let hz = crossings * 48000.0 / mid.len() as f64;
            assert!((hz - 440.0).abs() < 4.0, "{speed}: {hz}");
            let level = (mid.iter().map(|v| v * v).sum::<f32>() / mid.len() as f32).sqrt();
            assert!((level - 0.2828).abs() < 0.01, "{speed}: {level}");
            assert!(y.chunks(2).all(|p| (p[0] + p[1]).abs() < 1e-3));
        }
    }

    #[test]
    fn hits_are_laid_down_once_at_their_place() {
        // noise bursts over a chord
        let n = 48_000 * 3;
        let mut x: Vec<f32> = tone(n, 220.0).iter().zip(tone(n, 277.2)).map(|(a, b)| 0.3 * (a + b)).collect();
        let at: Vec<usize> = (0..11).map(|i| 6000 + i * 12_000).collect();
        for (i, a) in at.iter().enumerate() {
            for (k, v) in noise(2400, i as u32 + 9).into_iter().enumerate() {
                x[a + k] += 0.8 * v * (-(k as f32) / 500.0).exp();
            }
        }
        for speed in [0.5, 0.8, 1.5, 2.0] {
            let y = run(&x, 1, speed, false, 48_000, 4);
            let d: Vec<f32> = y.windows(3).map(|p| (p[2] - 2.0 * p[1] + p[0]).powi(2)).collect();
            let ms: Vec<f32> = d.chunks(48).map(|c| c.iter().sum::<f32>()).collect();
            let most = ms.iter().fold(0f32, |a, b| a.max(*b));
            let mut found = vec![];
            for (i, v) in ms.iter().enumerate() {
                if *v > most * 0.15 && found.last().is_none_or(|l| i - l > 30) {
                    found.push(i);
                }
            }
            assert_eq!(found.len(), at.len(), "{speed}: {found:?}");
            for (f, a) in found.iter().zip(&at) {
                let want = *a as f64 / speed / 48.0;
                assert!((*f as f64 - want).abs() <= 2.0, "{speed}: {f} ms, not {want}");
            }
            // and as it was: its first 40 ms (the chord taken out by differences) are the original's, within 1 ms
            let e: Vec<f32> = x.windows(3).map(|p| p[2] - 2.0 * p[1] + p[0]).collect();
            let g: Vec<f32> = y.windows(3).map(|p| p[2] - 2.0 * p[1] + p[0]).collect();
            for a in &at {
                let o = (*a as f64 / speed).round() as usize;
                let like = (o - 48..=o + 48)
                    .map(|o| {
                        let (p, q) = (&e[*a..a + 1920], &g[o..o + 1920]);
                        let dot = |u: &[f32], v: &[f32]| u.iter().zip(v).map(|(u, v)| u * v).sum::<f32>();
                        dot(p, q) / (dot(p, p) * dot(q, q)).sqrt()
                    })
                    .fold(0f32, f32::max);
                assert!(like > 0.95, "{speed}: the hit at {a} is {like} like the original");
            }
        }
    }

    #[test]
    fn short_and_silent_pieces() {
        for n in [0usize, 1, 7, 500, 5000] {
            for voice in [false, true] {
                for speed in [0.25, 0.7, 4.0] {
                    let y = run(&noise(n, 5), 1, speed, voice, 1000, 2);
                    assert_eq!(y.len(), (n as f64 / speed).round() as usize);
                    assert!(y.iter().all(|v| v.is_finite() && v.abs() < 4.0));
                    assert!(run(&vec![0.0; n], 1, speed, voice, 1000, 2).iter().all(|v| *v == 0.0));
                }
            }
        }
    }
}
