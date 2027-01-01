//! reelport's own decoder of MPEG audio, layers I, II and III (MP1, MP2, MP3) of MPEG-1, MPEG-2 and MPEG-2.5.
//!
//! The arithmetic is ISO/IEC 11172-3's and 13818-3's: subband samples (layers I and II) or a hybrid of 32 subbands
//! by 18 lines (layer III) go through one 32-band synthesis filter. The standard's two large tables were measured
//! from outside (`tables.rs`); no decoder's source was read. What the documents leave open was settled by what
//! FFmpeg's and Windows' decoders give for made-up frames (Latheport `work/m24/mp3`).
//!
//! A damaged frame never stops the sound: what can't be read is silent for that frame.

#![allow(clippy::needless_range_loop)]

mod tables;

use super::mpa::{mpa_header, Mp3Header};
use std::f64::consts::PI;
use std::sync::OnceLock;

const LINES: usize = 576;
/// The most main data a layer III frame may reach back for (9 bits).
const RESERVOIR: usize = 511;

// ---- bits ---------------------------------------------------------------------------------------------------------
/// MSB-first bits; zeros past the end.
#[derive(Clone)]
pub(super) struct Bits<'a> {
    d: &'a [u8],
    p: usize,
}

impl<'a> Bits<'a> {
    pub fn new(d: &'a [u8]) -> Bits<'a> {
        Bits { d, p: 0 }
    }

    /// The next 32 bits, left where they are.
    #[inline]
    pub fn peek(&self) -> u32 {
        let i = self.p >> 3;
        let mut b = [0u8; 8];
        if let Some(s) = self.d.get(i..i + 8) {
            b.copy_from_slice(s);
        } else if i < self.d.len() {
            b[..self.d.len() - i].copy_from_slice(&self.d[i..]);
        }
        ((u64::from_be_bytes(b) << (self.p & 7)) >> 32) as u32
    }

    /// The next `n` bits (0 to 25).
    #[inline]
    pub fn get(&mut self, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        let v = self.peek() >> (32 - n);
        self.p += n as usize;
        v
    }

    pub fn over(&self) -> bool {
        self.p > self.d.len() * 8
    }

    /// How many bits are read.
    pub fn at(&self) -> usize {
        self.p
    }

    #[inline]
    pub fn skip(&mut self, n: u32) {
        self.p += n as usize;
    }

    /// On to the next whole octet.
    pub fn align(&mut self) {
        self.p = self.p.next_multiple_of(8);
    }
}

// ---- layer III's codes --------------------------------------------------------------------------------------------
const FIRST: u32 = 8;

/// A code table to look up: the first 8 bits give an entry (length * 256 + pair) or, with the top bit set, where a
/// second table starts and how many bits more it takes.
struct Codes {
    side: usize,
    look: Vec<u16>,
}

fn codes(side: usize, list: &[u16]) -> Codes {
    let longest = |prefix: u32| {
        let (mut code, mut most) = (0u64, 0);
        for &e in list {
            let n = (e >> 8) as u32;
            if (code >> (32 - FIRST)) as u32 == prefix {
                most = most.max(n);
            }
            code += 1 << (32 - n);
        }
        most
    };
    let mut look = vec![0u16; 1 << FIRST];
    let mut code = 0u64;
    for &e in list {
        let n = (e >> 8) as u32;
        let top = (code >> (32 - FIRST)) as usize;
        if n <= FIRST {
            look[top..top + (1 << (FIRST - n))].fill(e);
        } else {
            if look[top] == 0 {
                let more = longest(top as u32) - FIRST;
                look[top] = 0x8000 | (more as u16) << 11 | (look.len() / 8) as u16;
                let to = look.len() + (1usize << more).next_multiple_of(8);
                look.resize(to, 0);
            }
            let more = (look[top] >> 11 & 15) as u32;
            let at = (look[top] & 0x7FF) as usize * 8 + ((code as u32) << FIRST >> (32 - more)) as usize;
            look[at..at + (1 << (FIRST + more - n))].fill(e);
        }
        code += 1 << (32 - n);
    }
    Codes { side, look }
}

impl Codes {
    #[inline]
    fn read(&self, b: &mut Bits) -> usize {
        let v = b.peek();
        let mut e = self.look[(v >> (32 - FIRST)) as usize];
        if e & 0x8000 != 0 {
            let more = (e >> 11 & 15) as u32;
            e = self.look[(e & 0x7FF) as usize * 8 + (v << FIRST >> (32 - more)) as usize];
        }
        b.p += (e >> 8) as usize;
        (e & 0xFF) as usize
    }
}

/// Which of `tables::CODES` a table number uses (none for 0, 4 and 14) and how many extra bits its 15 takes.
const TABLE: [(u8, u8); 32] = [
    (255, 0), (0, 0), (1, 0), (2, 0), (255, 0), (3, 0), (4, 0), (5, 0), (6, 0), (7, 0), (8, 0), (9, 0), (10, 0), (11, 0), (255, 0), (12, 0),
    (13, 1), (13, 2), (13, 3), (13, 4), (13, 6), (13, 8), (13, 10), (13, 13),
    (14, 4), (14, 5), (14, 6), (14, 7), (14, 8), (14, 9), (14, 11), (14, 13),
];

// ---- layer III's bands (lines where each starts) ------------------------------------------------------------------
type Long = [u16; 23];
type Short = [u16; 14];

const LONG: [Long; 6] = [
    [0, 4, 8, 12, 16, 20, 24, 30, 36, 44, 52, 62, 74, 90, 110, 134, 162, 196, 238, 288, 342, 418, 576],
    [0, 4, 8, 12, 16, 20, 24, 30, 36, 42, 50, 60, 72, 88, 106, 128, 156, 190, 230, 276, 330, 384, 576],
    [0, 4, 8, 12, 16, 20, 24, 30, 36, 44, 54, 66, 82, 102, 126, 156, 194, 240, 296, 364, 448, 550, 576],
    [0, 6, 12, 18, 24, 30, 36, 44, 54, 66, 80, 96, 116, 140, 168, 200, 238, 284, 336, 396, 464, 522, 576],
    [0, 6, 12, 18, 24, 30, 36, 44, 54, 66, 80, 96, 114, 136, 162, 194, 232, 278, 332, 394, 464, 540, 576],
    [0, 12, 24, 36, 48, 60, 72, 88, 108, 132, 160, 192, 232, 280, 336, 400, 476, 566, 568, 570, 572, 574, 576],
];
const SHORT: [Short; 7] = [
    [0, 4, 8, 12, 16, 22, 30, 40, 52, 66, 84, 106, 136, 192],
    [0, 4, 8, 12, 16, 22, 28, 38, 50, 64, 80, 100, 126, 192],
    [0, 4, 8, 12, 16, 22, 30, 42, 58, 78, 104, 138, 180, 192],
    [0, 4, 8, 12, 18, 24, 32, 42, 56, 74, 100, 132, 174, 192],
    [0, 4, 8, 12, 18, 26, 36, 48, 62, 80, 104, 136, 180, 192],
    [0, 4, 8, 12, 18, 26, 36, 48, 62, 80, 104, 134, 174, 192],
    [0, 8, 16, 24, 36, 52, 72, 96, 124, 160, 162, 164, 166, 192],
];

/// The bands of a rate: 16, 11.025 and 12 kHz have 22.05 kHz's long bands and their own short ones.
fn bands(rate: u32) -> (&'static Long, &'static Short) {
    let (l, s) = match rate {
        44100 => (0, 0),
        48000 => (1, 1),
        32000 => (2, 2),
        22050 => (3, 3),
        24000 => (4, 4),
        8000 => (5, 6),
        _ => (3, 5),
    };
    (&LONG[l], &SHORT[s])
}

/// What the preflag adds to each long band's scale factor.
const PRETAB: [u8; 22] = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 3, 3, 3, 2, 0];
const SLEN: [(u8, u8); 16] = [(0, 0), (0, 1), (0, 2), (0, 3), (3, 0), (1, 1), (1, 2), (1, 3), (2, 1), (2, 2), (2, 3), (3, 1), (3, 2), (3, 3), (4, 2), (4, 3)];
/// MPEG-2: how many scale factors each of the four lengths is for, by kind of lengths and long, short or mixed blocks.
const LSF_COUNTS: [[[u8; 4]; 3]; 6] = [
    [[6, 5, 5, 5], [9, 9, 9, 9], [6, 9, 9, 9]],
    [[6, 5, 7, 3], [9, 9, 12, 6], [6, 9, 12, 6]],
    [[11, 10, 0, 0], [18, 18, 0, 0], [15, 18, 0, 0]],
    [[7, 7, 7, 0], [12, 12, 12, 0], [6, 15, 12, 0]],
    [[6, 6, 6, 3], [12, 9, 9, 6], [6, 12, 9, 6]],
    [[8, 8, 5, 0], [15, 12, 9, 0], [6, 18, 9, 0]],
];

// ---- tables worked out once ---------------------------------------------------------------------------------------
struct Tables {
    codes: Vec<Codes>,
    fours: Codes,
    /// n to the power of 4/3.
    power: Vec<f32>,
    /// The synthesis filter's cosines, by subband, for places 0 to 15 and 48 to 63 of the 64 (j from 0 to 31): the odd
    /// ones, those of j = 4 n and those of j = 4 n + 2 (`Synth::run` folds the subbands that mirror each other).
    odd: [[f32; 16]; 16],
    fourth: [[f32; 8]; 8],
    second: [[f32; 8]; 8],
    window: [f32; 512],
    /// The 36-point transform by line: places 0 to 8 and 18 to 26 (the others mirror them), and the 12-point one's 12.
    long: [[f32; 18]; 18],
    short: [[f32; 12]; 6],
    /// The windows of block types 0, 1 and 3, and the short one.
    windows: [[f32; 36]; 4],
    /// MPEG-1's intensity stereo: what each place gives the left and the right channel.
    places: [(f32, f32); 7],
    /// The alias reduction's two factors.
    alias: [(f32, f32); 8],
}

fn tables() -> &'static Tables {
    static T: OnceLock<Box<Tables>> = OnceLock::new();
    T.get_or_init(|| {
        let mut window = [0f32; 512];
        for (i, w) in window.iter_mut().enumerate() {
            let v = if i <= 256 { tables::WINDOW[i] } else if i % 64 == 0 { tables::WINDOW[512 - i] } else { -tables::WINDOW[512 - i] };
            *w = v as f32 / 65536.0;
        }
        let place = |j: usize| if j < 16 { j } else { j + 32 };
        let cosine = |k: usize, j: usize| (((16 + place(j)) * (2 * k + 1)) as f64 * PI / 64.0).cos() as f32;
        let half = |j: usize| if j < 9 { j } else { j + 9 };
        let sine = |x: f64| (PI * x).sin() as f32;
        let mut windows = [[0f32; 36]; 4];
        for i in 0..36 {
            let at = i as f64 + 0.5;
            windows[0][i] = sine(at / 36.0);
            windows[1][i] = match i {
                0..=17 => sine(at / 36.0),
                18..=23 => 1.0,
                24..=29 => sine((at - 18.0) / 12.0),
                _ => 0.0,
            };
            windows[2][i] = match i {
                0..=5 => 0.0,
                6..=11 => sine((at - 6.0) / 12.0),
                12..=17 => 1.0,
                _ => sine(at / 36.0),
            };
            windows[3][i] = if i < 12 { sine(at / 12.0) } else { 0.0 };
        }
        let c = [-0.6f64, -0.535, -0.33, -0.185, -0.095, -0.041, -0.0142, -0.0037];
        Box::new(Tables {
            codes: tables::CODES.iter().map(|(n, list)| codes(*n, list)).collect(),
            fours: codes(2, &tables::FOURS),
            power: (0..8207).map(|n| (n as f64).powf(4.0 / 3.0) as f32).collect(),
            odd: std::array::from_fn(|k| std::array::from_fn(|j| cosine(k, 2 * j + 1))),
            fourth: std::array::from_fn(|k| std::array::from_fn(|j| cosine(k, 4 * j))),
            second: std::array::from_fn(|k| std::array::from_fn(|j| cosine(k, 4 * j + 2))),
            window,
            long: std::array::from_fn(|k| std::array::from_fn(|j| (((2 * half(j) + 19) * (2 * k + 1)) as f64 * PI / 72.0).cos() as f32)),
            short: std::array::from_fn(|k| std::array::from_fn(|i| (((2 * i + 7) * (2 * k + 1)) as f64 * PI / 24.0).cos() as f32)),
            windows,
            places: std::array::from_fn(|p| {
                let (s, c) = (PI * p as f64 / 12.0).sin_cos();
                if p == 6 { (1.0, 0.0) } else { ((s / (s + c)) as f32, (c / (s + c)) as f32) }
            }),
            alias: std::array::from_fn(|i| ((1.0 / (1.0 + c[i] * c[i]).sqrt()) as f32, (c[i] / (1.0 + c[i] * c[i]).sqrt()) as f32)),
        })
    })
}

// ---- the synthesis filter -----------------------------------------------------------------------------------------
struct Synth {
    /// The last 16 answers to 32 subband samples, 64 numbers each; `at` is the newest.
    v: Box<[[f32; 64]; 16]>,
    at: usize,
}

impl Synth {
    fn new() -> Synth {
        Synth { v: Box::new([[0.0; 64]; 16]), at: 0 }
    }

    /// 32 subband samples in, 32 samples of sound out, `step` apart.
    fn run(&mut self, t: &Tables, bands: &[f32; 32], out: &mut [f32], step: usize) {
        // the cosines of subband 31 - s are those of s, the odd places' with the other sign; once more for the even
        // places and subband 15 - s
        let more: [f32; 16] = std::array::from_fn(|s| bands[s] + bands[31 - s]);
        let less: [f32; 16] = std::array::from_fn(|s| bands[s] - bands[31 - s]);
        let (mut odd, mut fourth, mut second) = ([0f32; 16], [0f32; 8], [0f32; 8]);
        for (s, row) in less.iter().zip(&t.odd) {
            for (h, c) in odd.iter_mut().zip(row) {
                *h += s * c;
            }
        }
        for s in 0..8 {
            let (a, b) = (more[s] + more[15 - s], more[s] - more[15 - s]);
            for j in 0..8 {
                fourth[j] += a * t.fourth[s][j];
                second[j] += b * t.second[s][j];
            }
        }
        let mut half = [0f32; 32];
        for j in 0..8 {
            half[4 * j..4 * j + 4].copy_from_slice(&[fourth[j], odd[2 * j], second[j], odd[2 * j + 1]]);
        }
        self.at = (self.at + 15) % 16;
        let v = &mut self.v[self.at];
        // the other half by symmetry: v[32 - i] = -v[i], v[96 - i] = v[i]
        v[16] = 0.0;
        for i in 0..16 {
            v[i] = half[i];
            v[32 - i] = -half[i];
            v[48 + i] = half[16 + i];
            v[48 - i] = half[16 + i];
        }
        // v[32] is written by both runs: it belongs to the first (i = 0), and 48 - 15 = 33 ends the second
        let mut sum = [0f32; 32];
        for n in 0..16 {
            let v = &self.v[(self.at + n) % 16];
            let (v, w) = (if n % 2 == 0 { &v[..32] } else { &v[32..] }, &t.window[32 * n..32 * n + 32]);
            for i in 0..32 {
                sum[i] += v[i] * w[i];
            }
        }
        for (i, s) in sum.iter().enumerate() {
            out[i * step] = *s;
        }
    }
}

// ---- layers I and II ----------------------------------------------------------------------------------------------
/// The levels layer II's allocations stand for, by group of subbands (MPEG-1's two tables, then MPEG-2's).
const A0: [u16; 16] = [0, 3, 7, 15, 31, 63, 127, 255, 511, 1023, 2047, 4095, 8191, 16383, 32767, 65535];
const A1: [u16; 16] = [0, 3, 5, 7, 9, 15, 31, 63, 127, 255, 511, 1023, 2047, 4095, 8191, 65535];
const A2: [u16; 8] = [0, 3, 5, 7, 9, 15, 31, 65535];
const A3: [u16; 4] = [0, 3, 5, 65535];
const C0: [u16; 16] = [0, 3, 5, 9, 15, 31, 63, 127, 255, 511, 1023, 2047, 4095, 8191, 16383, 32767];
const C1: [u16; 8] = [0, 3, 5, 9, 15, 31, 63, 127];
const L0: [u16; 16] = [0, 3, 5, 7, 9, 15, 31, 63, 127, 255, 511, 1023, 2047, 4095, 8191, 16383];
const L2: [u16; 4] = [0, 3, 5, 9];

/// How many subbands a layer II frame has, and the levels a subband may take.
fn layer2(h: &Mp3Header) -> (usize, fn(usize) -> &'static [u16]) {
    let high: fn(usize) -> &'static [u16] = |sb| match sb {
        0..=2 => &A0,
        3..=10 => &A1,
        11..=22 => &A2,
        _ => &A3,
    };
    let low: fn(usize) -> &'static [u16] = |sb| if sb < 2 { &C0 } else { &C1 };
    if h.version != 1 {
        return (30, |sb| match sb {
            0..=3 => &L0,
            4..=10 => &C1,
            _ => &L2,
        });
    }
    match (h.rate, h.bitrate / h.channels) {
        (32000, ..=48) => (12, low),
        (_, ..=48) => (8, low),
        (48000, _) | (_, ..=80) => (27, high),
        _ => (30, high),
    }
}

/// Three samples of `levels` levels each, from 1 - levels to levels - 1 in steps of 2.
#[inline]
fn three(b: &mut Bits, levels: u16, n: usize, out: &mut [f32; 3]) {
    let of = |v: u32| (2 * v as i32 + 1 - levels as i32) as f32;
    let digits = |v: u32, l: u32| [of(v % l), of(v / l % l), of(v / (l * l) % l)];
    match levels {
        3 if n == 3 => *out = digits(b.get(5), 3),
        5 if n == 3 => *out = digits(b.get(7), 5),
        9 if n == 3 => *out = digits(b.get(10), 9),
        _ => {
            for o in &mut out[..n] {
                *o = of(b.get(16 - levels.leading_zeros()));
            }
        }
    }
}

/// 2 to the power of `n`, exactly (-126 to 127).
fn whole(n: i32) -> f32 {
    f32::from_bits(((n + 127).clamp(1, 254) as u32) << 23)
}

fn scale(i: u32) -> f32 {
    // the last number, 63, isn't one the standard has
    // (2 to the power of 0, 1/3 and 2/3 written out: the same numbers on every system)
    if i == 63 { 0.0 } else { whole(1 - (i as i32 + 2) / 3) * [1.0, 1.587_401, 1.259_921][i as usize % 3] }
}

// ---- layer III ----------------------------------------------------------------------------------------------------
#[derive(Clone, Copy, Default)]
struct Granule {
    length: usize,
    pairs: usize,
    gain: i32,
    compress: u32,
    /// 0: long blocks, 1: the first of a change, 2: short ones, 3: the last.
    block: usize,
    /// Short blocks whose two lowest subbands are long.
    mixed: bool,
    /// The two lowest subbands keep the plain window (a mixed block, or the start or end of a run of them).
    low: bool,
    tables: [usize; 3],
    window_gain: [i32; 3],
    /// Where the second and the third table take over (lines).
    from: [usize; 2],
    preflag: bool,
    coarse: bool,
    fours_plain: bool,
}

/// A granule's bands in the order they come: how many lines each has, and the window it is of (3: long).
struct Bands {
    list: [(u8, u8); 40],
    n: usize,
    /// How many of them are long.
    long: usize,
}

impl Bands {
    fn of(g: &Granule, rate: u32, version: u8) -> Bands {
        let (l, s) = bands(rate);
        let mut b = Bands { list: [(0, 0); 40], n: 0, long: 0 };
        let long = if g.block != 2 { 22 } else if !g.mixed { 0 } else if version == 1 { 8 } else { 6 };
        for i in 0..long {
            b.list[b.n] = ((l[i + 1] - l[i]) as u8, 3);
            b.n += 1;
        }
        b.long = long;
        if g.block == 2 {
            for i in if g.mixed { 3 } else { 0 }..13 {
                for w in 0..3 {
                    b.list[b.n] = ((s[i + 1] - s[i]) as u8, w);
                    b.n += 1;
                }
            }
        }
        b
    }
}

/// One channel of a granule: its lines and what its scale factors were (intensity stereo reads the right one's).
struct Lines {
    x: Box<[f32; LINES]>,
    /// The scale factors by place in `Bands` (kept over a frame: the second granule may use the first's).
    factors: [u8; 40],
    /// For intensity stereo: the number that means "none", by band.
    none: [u8; 40],
    /// The first line above which everything is 0.
    end: usize,
}

fn side_info(b: &mut Bits, h: &Mp3Header, rate: u32) -> (usize, [[bool; 4]; 2], [[Granule; 2]; 2]) {
    let (one, ch) = (h.version == 1, h.channels as usize);
    let back = b.get(if one { 9 } else { 8 }) as usize;
    b.get(match (one, ch) {
        (true, 1) => 5,
        (true, _) => 3,
        (false, 1) => 1,
        _ => 2,
    });
    let mut same = [[false; 4]; 2];
    if one {
        for c in &mut same[..ch] {
            c.iter_mut().for_each(|s| *s = b.get(1) == 1);
        }
    }
    let mut all = [[Granule::default(); 2]; 2];
    let (l, s) = bands(rate);
    for gr in &mut all[..if one { 2 } else { 1 }] {
        for g in &mut gr[..ch] {
            g.length = b.get(12) as usize;
            g.pairs = (b.get(9) as usize).min(LINES / 2);
            g.gain = b.get(8) as i32;
            g.compress = b.get(if one { 4 } else { 9 });
            if b.get(1) == 1 {
                g.block = b.get(2) as usize;
                g.low = b.get(1) == 1;
                g.mixed = g.low && g.block == 2;
                g.tables = [b.get(5) as usize, b.get(5) as usize, 0];
                g.window_gain = std::array::from_fn(|_| b.get(3) as i32);
                // (mixed blocks below 32 kHz: FFmpeg's place; Windows' decoder has another, and no encoder seen makes them)
                g.from = [if g.block == 2 { s[3] as usize * 3 } else { l[8] as usize }, LINES];
            } else {
                g.tables = std::array::from_fn(|_| b.get(5) as usize);
                let (r0, r1) = (b.get(4) as usize, b.get(3) as usize);
                g.from = [l[r0 + 1] as usize, l[(r0 + r1 + 2).min(22)] as usize];
            }
            g.preflag = one && b.get(1) == 1;
            g.coarse = b.get(1) == 1;
            g.fours_plain = b.get(1) == 1;
        }
    }
    (back, same, all)
}

/// The scale factors of one channel. `again`: which of the four groups are the last granule's (MPEG-1).
fn factors(b: &mut Bits, g: &mut Granule, h: &Mp3Header, right_of_intensity: bool, again: Option<&[bool; 4]>, to: &mut Lines) {
    let kind = if g.block != 2 { 0 } else if g.mixed { 2 } else { 1 };
    if h.version == 1 {
        let (a, z) = SLEN[g.compress as usize];
        to.none = [7; 40];
        if kind == 0 {
            for (n, (from, end, len)) in [(0, 6, a), (6, 11, a), (11, 16, z), (16, 21, z)].into_iter().enumerate() {
                if !again.is_some_and(|s| s[n]) {
                    to.factors[from..end].iter_mut().for_each(|f| *f = b.get(len as u32) as u8);
                }
            }
            to.factors[21..].fill(0);
        } else {
            // 6 bands of 3 windows each way; mixed: 8 long ones and 3 short bands first
            let first = if kind == 2 { 8 + 9 } else { 18 };
            to.factors[..first].iter_mut().for_each(|f| *f = b.get(a as u32) as u8);
            to.factors[first..first + 18].iter_mut().for_each(|f| *f = b.get(z as u32) as u8);
            to.factors[first + 18..].fill(0);
        }
        return;
    }
    let mut c = g.compress;
    let (which, lens) = if right_of_intensity {
        c >>= 1;
        match c {
            ..180 => (3, [c / 36, c % 36 / 6, c % 6, 0]),
            180..244 => (4, [(c - 180) >> 4, ((c - 180) & 15) >> 2, (c - 180) & 3, 0]),
            _ => (5, [(c - 244) / 3, (c - 244) % 3, 0, 0]),
        }
    } else {
        match c {
            ..400 => (0, [(c >> 4) / 5, (c >> 4) % 5, (c & 15) >> 2, c & 3]),
            400..500 => (1, [((c - 400) >> 2) / 5, ((c - 400) >> 2) % 5, (c - 400) & 3, 0]),
            _ => (2, [(c - 500) / 3, (c - 500) % 3, 0, 0]),
        }
    };
    g.preflag = which == 2;
    to.factors = [0; 40];
    to.none = [255; 40];
    let mut at = 0;
    for (len, n) in lens.into_iter().zip(LSF_COUNTS[which][kind]) {
        for _ in 0..n {
            to.factors[at] = b.get(len) as u8;
            to.none[at] = ((1u32 << len) - 1) as u8;
            at += 1;
        }
    }
}

/// The lines' numbers, as they come, each to the power of 4/3 with its sign.
fn numbers(t: &Tables, b: &mut Bits, g: &Granule, end: usize, x: &mut [f32; LINES]) -> usize {
    let mut i = 0;
    let stops = [g.from[0].min(g.pairs * 2), g.from[1].min(g.pairs * 2), g.pairs * 2];
    for (stop, &n) in stops.into_iter().zip(&g.tables) {
        let (table, extra) = TABLE[n];
        if table == 255 {
            x[i..stop.max(i)].fill(0.0);
            i = i.max(stop);
            continue;
        }
        let table = &t.codes[table as usize];
        debug_assert!(table.side <= 16);
        while i < stop {
            if b.p >= end {
                x[i..].fill(0.0);
                return i;
            }
            let xy = table.read(b);
            for v in [xy >> 4, xy & 15] {
                let v = if v == 15 && extra > 0 { 15 + b.get(extra as u32) as usize } else { v };
                let p = t.power[v];
                x[i] = if v != 0 && b.get(1) == 1 { -p } else { p };
                i += 1;
            }
        }
    }
    while i + 4 <= LINES && b.p < end {
        let four = if g.fours_plain { 15 - b.get(4) as usize } else { t.fours.read(b) };
        for k in 0..4 {
            x[i + k] = if four >> (3 - k) & 1 == 0 { 0.0 } else if b.get(1) == 1 { -1.0 } else { 1.0 };
        }
        // one that runs past the granule's end isn't there
        if b.p > end {
            break;
        }
        i += 4;
    }
    x[i..].fill(0.0);
    while i > 0 && x[i - 1] == 0.0 {
        i -= 1;
    }
    i
}

/// 2 to the power of `quarters` / 4.
fn two_to(quarters: i32) -> f32 {
    whole(quarters.div_euclid(4)) * [1.0, 1.189_207_1, std::f32::consts::SQRT_2, 1.681_792_9][quarters.rem_euclid(4) as usize]
}

impl Lines {
    fn new() -> Lines {
        Lines { x: Box::new([0.0; LINES]), factors: [0; 40], none: [0; 40], end: 0 }
    }

    /// Each band's numbers times what its gain and scale factor say.
    fn scale(&mut self, g: &Granule, b: &Bands) {
        let (mut at, step) = (0, if g.coarse { 4 } else { 2 });
        for (i, &(n, w)) in b.list[..b.n].iter().enumerate() {
            let to = at + n as usize;
            if at >= self.end {
                break;
            }
            let extra = if w == 3 && g.preflag { PRETAB[i] } else { 0 };
            let gain = g.gain - 210 - if w == 3 { 0 } else { 8 * g.window_gain[w as usize] } - step * (self.factors[i] + extra) as i32;
            let f = two_to(gain);
            self.x[at..to].iter_mut().for_each(|x| *x *= f);
            at = to;
        }
    }
}

/// Middle/side and intensity stereo, on the lines in the order they came.
fn stereo(t: &Tables, h: &Mp3Header, mode: u32, half_steps: bool, bands: &Bands, l: &mut Lines, r: &mut Lines) {
    let (middle, intensity) = (mode & 2 != 0, mode & 1 != 0);
    let mut kinds = [middle; 40];
    let mut place = [255u8; 40];
    if intensity {
        // bands above the right channel's last sound, for each window by itself, carry a place instead
        let (mut at, mut last) = (0, [0usize; 4]);
        for (i, &(n, w)) in bands.list[..bands.n].iter().enumerate() {
            if r.x[at..at + n as usize].iter().any(|v| *v != 0.0) {
                last[w as usize] = i + 1;
                if w != 3 {
                    last[3] = bands.long; // a short band with sound: every long band is below it
                }
            }
            at += n as usize;
        }
        let top = last[3];
        for (i, &(_, w)) in bands.list[..bands.n].iter().enumerate() {
            if i >= last[w as usize] && (w != 3 || i >= top) {
                // the top band has no scale factor: it takes the one below's
                let from = match w {
                    3 if i == 21 => 20,
                    3 => i,
                    _ if i + 3 >= bands.n => i - 3,
                    _ => i,
                };
                if r.factors[from] < r.none[from] {
                    (kinds[i], place[i]) = (false, r.factors[from]);
                }
            }
        }
    }
    let mut at = 0;
    for (i, &(n, _)) in bands.list[..bands.n].iter().enumerate() {
        let (x, y) = (&mut l.x[at..at + n as usize], &mut r.x[at..at + n as usize]);
        at += n as usize;
        if place[i] != 255 {
            let p = place[i] as i32;
            let (a, b) = if h.version == 1 {
                t.places[p as usize]
            } else {
                let down = two_to(-(p + 1) / 2 * if half_steps { 2 } else { 1 });
                if p % 2 == 1 { (down, 1.0) } else { (1.0, down) }
            };
            for (x, y) in x.iter_mut().zip(y) {
                (*x, *y) = (*x * a, *x * b);
            }
        } else if kinds[i] {
            for (x, y) in x.iter_mut().zip(y) {
                (*x, *y) = ((*x + *y) * std::f32::consts::FRAC_1_SQRT_2, (*x - *y) * std::f32::consts::FRAC_1_SQRT_2);
            }
        }
    }
    if middle || intensity {
        l.end = l.end.max(r.end);
        r.end = l.end;
        if bands.n > 22 {
            (l.end, r.end) = (LINES, LINES);
        }
    }
}

/// Short blocks: each band's three windows one after the other become line by line, three windows together.
fn weave(b: &Bands, x: &mut [f32; LINES]) {
    let mut at: usize = b.list[..b.long].iter().map(|b| b.0 as usize).sum();
    let mut t = [0f32; 3 * 256];
    for band in b.list[b.long..b.n].chunks(3) {
        let n = band[0].0 as usize;
        for i in 0..n {
            for w in 0..3 {
                t[i * 3 + w] = x[at + w * n + i];
            }
        }
        x[at..at + 3 * n].copy_from_slice(&t[..3 * n]);
        at += 3 * n;
    }
}

/// The lines to 18 times 32 subband samples, over the half left from the granule before.
fn hybrid(t: &Tables, g: &Granule, x: &mut [f32; LINES], end: usize, left: &mut [f32; LINES], out: &mut [[f32; 32]; 18]) {
    let joins = if g.block != 2 { 31 } else { g.mixed as usize };
    let used = end.div_ceil(18);
    for sb in 1..=joins.min(used) {
        for (i, (cs, ca)) in t.alias.iter().enumerate() {
            let (u, d) = (x[18 * sb - 1 - i], x[18 * sb + i]);
            x[18 * sb - 1 - i] = u * cs - d * ca;
            x[18 * sb + i] = d * cs + u * ca;
        }
    }
    let used = if g.block == 2 { 32 } else { (used + 1).min(32) };
    for sb in 0..32 {
        let (x, left) = (&x[18 * sb..18 * sb + 18], &mut left[18 * sb..18 * sb + 18]);
        let mut y = [0f32; 36];
        let block = if g.low && sb < 2 { 0 } else { g.block };
        if sb >= used {
            // nothing but what the last granule left
        } else if block == 2 {
            for w in 0..3 {
                let mut s = [0f32; 12];
                for (k, row) in t.short.iter().enumerate() {
                    let v = x[3 * k + w];
                    for i in 0..12 {
                        s[i] += v * row[i];
                    }
                }
                for i in 0..12 {
                    y[6 + 6 * w + i] += s[i] * t.windows[3][i];
                }
            }
        } else {
            let mut s = [0f32; 18];
            for (v, row) in x.iter().zip(&t.long) {
                for i in 0..18 {
                    s[i] += v * row[i];
                }
            }
            // the other half by symmetry: y[17 - i] = -y[i], y[53 - i] = y[i]
            let w = &t.windows[match block { 1 => 1, 3 => 2, _ => 0 }];
            for i in 0..9 {
                y[i] = s[i] * w[i];
                y[17 - i] = -s[i] * w[17 - i];
                y[18 + i] = s[9 + i] * w[18 + i];
                y[35 - i] = s[9 + i] * w[35 - i];
            }
        }
        for i in 0..18 {
            let v = y[i] + left[i];
            out[i][sb] = if sb & i & 1 == 1 { -v } else { v };
            left[i] = y[18 + i];
        }
    }
}

// ---- the decoder --------------------------------------------------------------------------------------------------
pub struct Decoder {
    channels: usize,
    synth: [Synth; 2],
    left: [Box<[f32; LINES]>; 2],
    lines: [Lines; 2],
    /// Layer III's main data not used up yet: at most what a later frame may reach back for.
    kept: Vec<u8>,
    data: Vec<u8>,
}

impl Decoder {
    /// A decoder giving `channels` channels, whatever a frame has.
    pub fn new(channels: u32) -> Decoder {
        let two = || [Box::new([0f32; LINES]), Box::new([0f32; LINES])];
        Decoder { channels: channels.clamp(1, 2) as usize, synth: [Synth::new(), Synth::new()], left: two(), lines: [Lines::new(), Lines::new()], kept: Vec::new(), data: Vec::new() }
    }

    /// Forgets everything (a jump).
    pub fn flush(&mut self) {
        *self = Decoder::new(self.channels as u32);
    }

    /// Decodes one frame (its header first), adding interleaved samples; how many a channel. None: no frame.
    pub fn decode(&mut self, frame: &[u8], out: &mut Vec<f32>) -> Option<usize> {
        let h = mpa_header(frame)?;
        let t = tables();
        let ch = h.channels as usize;
        let from = out.len();
        out.resize(from + h.samples as usize * self.channels, 0.0);
        let to = &mut out[from..];
        let body = frame.get(if h.crc { 6 } else { 4 }..).unwrap_or(&[]);
        let mode = (frame[3] >> 4) as u32;
        if h.layer == 3 {
            self.third(t, &h, mode, body, to);
        } else {
            self.first_two(t, &h, mode, body, to);
        }
        // a frame with fewer or more channels than the stream said
        if ch == 1 && self.channels == 2 {
            to.as_chunks_mut::<2>().0.iter_mut().for_each(|f| f[1] = f[0]);
        }
        Some(h.samples as usize)
    }

    fn sound(&mut self, t: &Tables, ch: usize, c: usize, bands: &[f32; 32], slot: usize, out: &mut [f32]) {
        let step = self.channels;
        if c < step {
            self.synth[c].run(t, bands, &mut out[slot * 32 * step + c..], step);
        } else {
            debug_assert!(ch > step);
            let mut other = [0f32; 32];
            self.synth[c].run(t, bands, &mut other, 1);
            for (i, v) in other.iter().enumerate() {
                let o = &mut out[(slot * 32 + i) * step];
                *o = (*o + v) / 2.0;
            }
        }
    }

    fn first_two(&mut self, t: &Tables, h: &Mp3Header, mode: u32, body: &[u8], out: &mut [f32]) {
        let (ch, one) = (h.channels as usize, h.layer == 1);
        let mut b = Bits::new(body);
        let (subbands, levels) = if one { (32, (|_| &[]) as fn(usize) -> &'static [u16]) } else { layer2(h) };
        // joint stereo: above this both channels share their samples
        let joint = if mode >> 2 == 1 { ((mode as usize & 3) + 1) * 4 } else { 32 }.min(subbands);
        let own = |sb: usize| if sb < joint { ch } else { 1 };
        let mut n = [[0u16; 32]; 2];
        for sb in 0..subbands {
            for c in 0..own(sb) {
                n[c][sb] = if one {
                    match b.get(4) {
                        0 | 15 => 0,
                        v => ((2u32 << v) - 1) as u16,
                    }
                } else {
                    let l = levels(sb);
                    l[b.get(l.len().ilog2()) as usize]
                };
            }
            if sb >= joint {
                n[1][sb] = n[0][sb];
            }
        }
        let parts = if one { 1 } else { 3 };
        let mut how = [[0u32; 32]; 2];
        if !one {
            for sb in 0..subbands {
                for c in 0..ch {
                    if n[c][sb] != 0 {
                        how[c][sb] = b.get(2);
                    }
                }
            }
        }
        let mut scales = [[[0f32; 32]; 3]; 2];
        for sb in 0..subbands {
            for c in 0..ch {
                if n[c][sb] == 0 {
                    continue;
                }
                let s = &mut scales[c];
                // (a scale factor is kept over the number of levels: what one of them is worth)
                let one_level = 1.0 / n[c][sb] as f32;
                let scale = |b: &mut Bits| scale(b.get(6)) * one_level;
                let first = scale(&mut b);
                (s[0][sb], s[1][sb], s[2][sb]) = match how[c][sb] {
                    _ if one => (first, first, first),
                    0 => (first, scale(&mut b), scale(&mut b)),
                    1 => (first, first, scale(&mut b)),
                    2 => (first, first, first),
                    _ => {
                        let last = scale(&mut b);
                        (first, last, last)
                    }
                };
            }
        }
        for part in 0..parts {
            for slot in 0..if one { 12 } else { 4 } {
                let many = if one { 1 } else { 3 };
                let mut s = [[[0f32; 32]; 3]; 2];
                for sb in 0..subbands {
                    for c in 0..own(sb) {
                        if n[c][sb] == 0 {
                            continue;
                        }
                        let mut v = [0f32; 3];
                        three(&mut b, n[c][sb], many, &mut v);
                        for k in 0..many {
                            s[c][k][sb] = v[k] * scales[c][part][sb];
                            if sb >= joint && ch == 2 {
                                s[1][k][sb] = v[k] * scales[1][part][sb];
                            }
                        }
                    }
                }
                if b.over() {
                    s = Default::default();
                }
                for k in 0..many {
                    for c in 0..ch {
                        self.sound(t, ch, c, &s[c][k], (part * 4 + slot) * many + k, out);
                    }
                }
            }
        }
    }

    fn third(&mut self, t: &Tables, h: &Mp3Header, mode: u32, body: &[u8], out: &mut [f32]) {
        let ch = h.channels as usize;
        let info = h.side_info().min(body.len());
        let (back, same, mut all) = side_info(&mut Bits::new(&body[..info]), h, h.rate);
        // the frame's main data starts `back` octets before its own part
        let mut data = std::mem::take(&mut self.data);
        data.clear();
        let there = back <= self.kept.len() && info == h.side_info();
        if there {
            data.extend_from_slice(&self.kept[self.kept.len() - back..]);
        }
        data.extend_from_slice(&body[info..]);
        self.kept.extend_from_slice(&body[info..]);
        let extra = self.kept.len().saturating_sub(RESERVOIR);
        self.kept.drain(..extra);

        let granules = if h.version == 1 { 2 } else { 1 };
        let stereo_mode = if ch == 2 && mode >> 2 == 1 { mode & 3 } else { 0 };
        let mut at = 0;
        for (n, granule) in all[..granules].iter_mut().enumerate() {
            for c in 0..ch {
                let g = &mut granule[c];
                let (lines, end) = (&mut self.lines[c], at + g.length);
                if there && end <= data.len() * 8 {
                    let mut b = Bits { d: &data, p: at };
                    factors(&mut b, g, h, c == 1 && stereo_mode & 1 == 1, (n == 1).then_some(&same[c]), lines);
                    lines.end = numbers(t, &mut b, g, end, &mut lines.x);
                    lines.scale(g, &Bands::of(g, h.rate, h.version));
                } else {
                    lines.x.fill(0.0);
                    lines.end = 0;
                }
                at = end;
            }
            if stereo_mode != 0 {
                let [l, r] = &mut self.lines;
                stereo(t, h, stereo_mode, granule[1].compress & 1 == 1, &Bands::of(&granule[1], h.rate, h.version), l, r);
            }
            for c in 0..ch {
                let (g, lines) = (&granule[c], &mut self.lines[c]);
                if g.block == 2 {
                    weave(&Bands::of(g, h.rate, h.version), &mut lines.x);
                }
                let mut slots = [[0f32; 32]; 18];
                hybrid(t, g, &mut lines.x, lines.end, &mut self.left[c], &mut slots);
                for (i, s) in slots.iter().enumerate() {
                    self.sound(t, ch, c, s, n * 18 + i, out);
                }
            }
        }
        self.data = data;
    }
}

#[cfg(test)]
mod tests;
