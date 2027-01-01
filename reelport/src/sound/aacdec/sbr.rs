//! SBR, the part of HE-AAC that builds the high sound from the low (ISO/IEC 14496-3, 4.6.18): the core's 1,024 samples
//! come in and 2,048 at twice the rate go out. The code tables, the filter's shape and the noise were measured (see
//! `sbrtables.rs`).

#![allow(clippy::needless_range_loop)]

use super::super::mpadec::Bits;
use super::sbrtables as T;
use super::{codes, Codes};
use std::sync::OnceLock;

type Result<T> = std::result::Result<T, &'static str>;
/// A complex number.
pub type C = [f32; 2];
/// The slots of 64 samples in a frame, and how many of the next frame's an envelope may reach into.
pub const SLOTS: usize = 32;
const LATER: usize = 6;
/// Slots of the low bands kept from the frame before.
const KEPT: usize = 8;
const NOISE_START: i32 = 6;

#[inline]
pub fn mul(a: C, b: C) -> C {
    [a[0] * b[0] - a[1] * b[1], a[0] * b[1] + a[1] * b[0]]
}

// ---- the filter banks ---------------------------------------------------------------------------------------------
/// Eight numbers of eight transforms that run side by side.
type Row = [f32; 8];

/// The cosine transform of kind IV of N numbers through N / 2 complex ones, eight at a time.
struct Cosine<const N: usize> {
    turn: Vec<C>,
    roots: Vec<C>,
    place: Vec<u8>,
}

impl<const N: usize> Cosine<N> {
    fn new() -> Self {
        let at = |a: f64| [a.cos() as f32, a.sin() as f32];
        let (h, bits) = (N / 2, (N / 2).trailing_zeros());
        Cosine {
            turn: (0..h).map(|n| at(-std::f64::consts::PI * (8 * n + 1) as f64 / (8 * N) as f64)).collect(),
            roots: (0..h / 2).map(|n| at(-2.0 * std::f64::consts::PI * n as f64 / h as f64)).collect(),
            place: (0..h as u32).map(|n| (n.reverse_bits() >> (32 - bits)) as u8).collect(),
        }
    }

    #[inline(always)]
    fn run(&self, x: &mut [Row; N]) {
        let h = N / 2;
        let turned = |re: &Row, im: &Row, w: C| -> [Row; 2] {
            let mut y = [[0f32; 8]; 2];
            for i in 0..8 {
                y[0][i] = re[i] * w[0] - im[i] * w[1];
                y[1][i] = re[i] * w[1] + im[i] * w[0];
            }
            y
        };
        let mut t = [[[0f32; 8]; 2]; 32];
        for n in 0..h {
            t[self.place[n] as usize & 31] = turned(&x[2 * n], &x[N - 1 - 2 * n], self.turn[n]);
        }
        // the first two rounds at once: their roots are 1 and -i
        for q in t[..h].as_chunks_mut::<4>().0.iter_mut() {
            let [a, b, c, d] = q;
            for i in 0..8 {
                let (s0, d0) = ([a[0][i] + b[0][i], a[1][i] + b[1][i]], [a[0][i] - b[0][i], a[1][i] - b[1][i]]);
                let (s1, d1) = ([c[0][i] + d[0][i], c[1][i] + d[1][i]], [c[0][i] - d[0][i], c[1][i] - d[1][i]]);
                (a[0][i], a[1][i]) = (s0[0] + s1[0], s0[1] + s1[1]);
                (c[0][i], c[1][i]) = (s0[0] - s1[0], s0[1] - s1[1]);
                (b[0][i], b[1][i]) = (d0[0] + d1[1], d0[1] - d1[0]);
                (d[0][i], d[1][i]) = (d0[0] - d1[1], d0[1] + d1[0]);
            }
        }
        // then the pass that joins blocks of 4 (if their number is odd), and the last two at once
        let less = |a: &Row, b: &Row| -> Row { std::array::from_fn(|i| a[i] - b[i]) };
        let more = |a: &Row, b: &Row| -> Row { std::array::from_fn(|i| a[i] + b[i]) };
        if h == 32 {
            for part in t.as_chunks_mut::<8>().0.iter_mut() {
                let (a, b) = part.split_at_mut(4);
                for (k, (a, b)) in a.iter_mut().zip(b).enumerate() {
                    let v = turned(&b[0], &b[1], self.roots[4 * k]);
                    (*a, *b) = ([more(&a[0], &v[0]), more(&a[1], &v[1])], [less(&a[0], &v[0]), less(&a[1], &v[1])]);
                }
            }
        }
        let q = h / 4;
        for k in 0..q {
            let (a, b, c, d) = (t[k], t[q + k], t[2 * q + k], t[3 * q + k]);
            let (b, d) = (turned(&b[0], &b[1], self.roots[2 * k]), turned(&d[0], &d[1], self.roots[2 * k]));
            let v = turned(&more(&c[0], &d[0]), &more(&c[1], &d[1]), self.roots[k]);
            let u = turned(&less(&c[0], &d[0]), &less(&c[1], &d[1]), self.roots[q + k]);
            for p in 0..2 {
                let (sum, rest) = (more(&a[p], &b[p]), less(&a[p], &b[p]));
                (t[k][p], t[2 * q + k][p]) = (more(&sum, &v[p]), less(&sum, &v[p]));
                (t[q + k][p], t[3 * q + k][p]) = (more(&rest, &u[p]), less(&rest, &u[p]));
            }
        }
        for k in 0..h {
            let y = turned(&t[k][0], &t[k][1], self.turn[k]);
            x[2 * k] = y[0];
            x[N - 1 - 2 * k] = y[1].map(|v| -v);
        }
    }
}

struct Banks {
    small: Cosine<32>,
    big: Cosine<64>,
    /// The filter's 640 values, and every second one.
    shape: [f32; 640],
    half: [f32; 320],
    turn: [C; 32],
    /// The processor takes eight numbers at once.
    wide: bool,
}

fn banks() -> &'static Banks {
    static B: OnceLock<Banks> = OnceLock::new();
    B.get_or_init(|| {
        // the second half mirrors the first; these runs are below zero
        let below = |i: usize| matches!(i, 1..=43 | 113..=127 | 215..=255 | 384..=425 | 512..=527 | 597..=639);
        let shape: [f32; 640] = std::array::from_fn(|i| T::SHAPE[i.min(640 - i)] * if below(i) { -1.0 } else { 1.0 });
        let turn = std::array::from_fn(|k| {
            let a = -1.5 * std::f64::consts::PI / 64.0 * (k as f64 + 0.5);
            [2.0 * a.cos() as f32, 2.0 * a.sin() as f32]
        });
        Banks { small: Cosine::new(), big: Cosine::new(), half: std::array::from_fn(|i| shape[2 * i]), shape, turn, wide: wide() }
    })
}

/// Whether the processor has AVX2: the same code is built for it too, with the same results.
pub fn wide() -> bool {
    #[cfg(target_arch = "x86_64")]
    return std::arch::is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    false
}

/// `$body` as a function, and as `$fast` built for AVX2.
macro_rules! two_ways {
    ($name:ident, $fast:ident, $body:ident, ($($arg:ident: $kind:ty),*)) => {
        fn $name(wide: bool, $($arg: $kind),*) {
            #[cfg(target_arch = "x86_64")]
            if wide {
                // SAFETY: only where the processor said it has AVX2 (`wide`)
                return unsafe { $fast($($arg),*) };
            }
            let _ = wide;
            $body($($arg),*)
        }

        #[cfg(target_arch = "x86_64")]
        #[target_feature(enable = "avx2")]
        fn $fast($($arg: $kind),*) {
            $body($($arg),*)
        }
    };
}
pub(super) use two_ways;

/// The last 320 samples, the newest first, moved every 32 slots.
type Past = [f32; 320 + 1024];

two_ways!(split, split_wide, split_body, (past: &mut Past, sound: &[f32], out: &mut [[C; 64]]));

#[inline(always)]
fn split_body(past: &mut Past, sound: &[f32], out: &mut [[C; 64]]) {
    let b = banks();
    past.copy_within(0..288, 1024 + 32);
    for (d, s) in past[32..1056].iter_mut().rev().zip(&sound[..1024]) {
        *d = s * 32768.0;
    }
    for (four, out) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        // four slots at once, the real and the imaginary part of each
        let mut rows = [[0f32; 8]; 32];
        for lane in 0..4 {
            let at = 1024 - 32 * (4 * four + lane);
            let x = &past[at..at + 320];
            let mut u = [0f32; 64];
            for (x, c) in x.as_chunks::<64>().0.iter().zip(b.half.as_chunks::<64>().0.iter()) {
                for i in 0..64 {
                    u[i] += x[i] * c[i];
                }
            }
            for n in 0..32 {
                rows[n][2 * lane] = u[n] - u[63 - n];
                // (a sine transform is a cosine one of the numbers backwards, every other result turned over)
                rows[n][2 * lane + 1] = u[31 - n] + u[32 + n];
            }
        }
        b.small.run(&mut rows);
        for (lane, o) in out.iter_mut().enumerate() {
            for k in 0..32 {
                let im = if k & 1 == 0 { rows[k][2 * lane + 1] } else { -rows[k][2 * lane + 1] };
                o[k] = mul([rows[k][2 * lane], im], b.turn[k]);
            }
        }
    }
    past.copy_within(32..320 + 32, 0);
}

/// Sound in: 32 samples give one slot of 32 low bands.
#[derive(Clone)]
struct Analysis {
    past: Box<Past>,
}

impl Analysis {
    fn frame(&mut self, sound: &[f32], out: &mut [[C; 64]]) {
        split(banks().wide, &mut self.past, sound, out);
    }
}

/// By place in a slot's 128 numbers: the last frame's last 16 slots, then this one's.
type Line = [[f32; 16 + SLOTS]; 128];

two_ways!(join, join_wide, join_body, (line: &mut Line, x: &[[C; 64]], out: &mut [f32], step: usize));

#[inline(always)]
fn join_body(line: &mut Line, x: &[[C; 64]], out: &mut [f32], step: usize) {
    let b = banks();
    line.iter_mut().for_each(|v| v.copy_within(SLOTS.., 0));
    for (four, x) in x.as_chunks::<4>().0.iter().enumerate() {
        // the real parts, and the imaginary ones from the last band down
        let mut rows = [[0f32; 8]; 64];
        let (up, down) = rows.split_at_mut(32);
        for k in 0..32 {
            let [a, b] = [k, 63 - k].map(|k| [x[0][k][0], x[0][k][1], x[1][k][0], x[1][k][1], x[2][k][0], x[2][k][1], x[3][k][0], x[3][k][1]]);
            up[k] = [a[0], b[1], a[2], b[3], a[4], b[5], a[6], b[7]];
            down[31 - k] = [b[0], a[1], b[2], a[3], b[4], a[5], b[6], a[7]];
        }
        b.big.run(&mut rows);
        let at = 16 + 4 * four;
        for (n, r) in rows.iter().enumerate() {
            let sign = if n & 1 == 0 { 1.0 } else { -1.0 };
            for lane in 0..4 {
                let (re, s) = (r[2 * lane], sign * r[2 * lane + 1]);
                line[n][at + lane] = s - re;
                line[127 - n][at + lane] = s + re;
            }
        }
    }
    for k in 0..64 {
        let mut sum = [0f32; SLOTS];
        for (j, c) in b.shape.as_chunks::<128>().0.iter().enumerate() {
            let (v, w) = (&line[k][16 - 2 * j..][..SLOTS], &line[64 + k][15 - 2 * j..][..SLOTS]);
            for i in 0..SLOTS {
                sum[i] += v[i] * c[k] + w[i] * c[64 + k];
            }
        }
        for (o, s) in out[k * step..].iter_mut().step_by(64 * step).zip(sum) {
            *o = s / (64.0 * 32768.0);
        }
    }
}

/// Slots of 64 bands in, 64 samples of sound each out.
#[derive(Clone)]
pub struct Synthesis {
    v: Box<Line>,
}

impl Synthesis {
    pub fn new() -> Synthesis {
        Synthesis { v: Box::new([[0.0; 16 + SLOTS]; 128]) }
    }

    pub fn flush(&mut self) {
        self.v.fill([0.0; 16 + SLOTS]);
    }

    pub fn frame(&mut self, x: &[[C; 64]], out: &mut [f32], step: usize) {
        join(banks().wide, &mut self.v, x, out, step);
    }
}

// ---- what a header says -------------------------------------------------------------------------------------------
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Header {
    coarse: bool,
    start: u8,
    stop: u8,
    cross: u8,
    scale: u8,
    alter: bool,
    noise: u8,
    limits: u8,
    gains: u8,
    each: bool,
    steady: bool,
}

impl Header {
    fn read(b: &mut Bits) -> Header {
        let mut h = Header {
            coarse: b.get(1) == 1,
            start: b.get(4) as u8,
            stop: b.get(4) as u8,
            cross: b.get(3) as u8,
            scale: 2,
            alter: true,
            noise: 2,
            limits: 2,
            gains: 2,
            each: true,
            steady: true,
        };
        b.get(2);
        let (one, two) = (b.get(1), b.get(1));
        if one == 1 {
            (h.scale, h.alter, h.noise) = (b.get(2) as u8, b.get(1) == 1, b.get(2) as u8);
        }
        if two == 1 {
            (h.limits, h.gains, h.each, h.steady) = (b.get(2) as u8, b.get(2) as u8, b.get(1) == 1, b.get(1) == 1);
        }
        h
    }

    /// Whether the bands stay as they are.
    fn same_bands(&self, o: &Header) -> bool {
        let of = |h: &Header| (h.start, h.stop, h.cross, h.scale, h.alter, h.noise);
        of(self) == of(o)
    }
}

/// The bands a header makes (borders in the 64 bands of the filter).
#[derive(Clone, Default, Debug)]
struct Bands {
    /// The first band SBR builds, and how many.
    first: usize,
    many: usize,
    high: Vec<usize>,
    low: Vec<usize>,
    noise: Vec<usize>,
    limits: Vec<usize>,
    /// Copies of low bands: from which, and how many.
    copies: Vec<(usize, usize)>,
}

fn near(v: f64) -> usize {
    (v + 0.5).floor() as usize
}

impl Bands {
    /// `rate`: the sound's rate after SBR.
    fn new(h: &Header, rate: u32) -> Result<Bands> {
        const BAD: &str = "bands that can't be";
        let (fs, tier) = (rate as f64, if rate < 32000 { 0 } else if rate < 64000 { 1 } else { 2 });
        let from = near([3000.0, 4000.0, 5000.0][tier] * 128.0 / fs) as i32;
        let steps: &[i32; 16] = match rate {
            0..=18999 => &[-8, -7, -6, -5, -4, -3, -2, -1, 0, 1, 2, 3, 4, 5, 6, 7],
            19000..=22999 => &[-5, -4, -3, -2, -1, 0, 1, 2, 3, 4, 5, 6, 7, 9, 11, 13],
            23000..=27999 => &[-5, -3, -2, -1, 0, 1, 2, 3, 4, 5, 6, 7, 9, 11, 13, 16],
            28000..=39999 => &[-6, -4, -2, -1, 0, 1, 2, 3, 4, 5, 6, 7, 9, 11, 13, 16],
            40000..=64000 => &[-4, -2, -1, 0, 1, 2, 3, 4, 5, 6, 7, 9, 11, 13, 16, 20],
            _ => &[-2, -1, 0, 1, 2, 3, 4, 5, 6, 7, 9, 11, 13, 16, 20, 24],
        };
        let k0 = usize::try_from(from + steps[h.start as usize]).map_err(|_| BAD)?;
        let k2 = match h.stop {
            14 => 2 * k0,
            15 => 3 * k0,
            n => {
                let low = near([6000.0, 8000.0, 10000.0][tier] * 128.0 / fs);
                let at = |p: usize| near(low as f64 * (64.0 / low as f64).powf(p as f64 / 13.0));
                let mut d: Vec<usize> = (0..13).map(|p| at(p + 1).saturating_sub(at(p))).collect();
                d.sort_unstable();
                low + d[..n as usize].iter().sum::<usize>()
            }
        }
        .min(64);
        let most = if rate <= 32000 { 48 } else if rate <= 44100 { 35 } else { 32 };
        if k0 == 0 || k2 <= k0 || k2 - k0 > most {
            return Err(BAD);
        }
        let all = master(h, k0, k2)?;
        let cross = h.cross as usize;
        if cross + 1 >= all.len() {
            return Err(BAD);
        }
        let high = all[cross..].to_vec();
        // (every second border; with an odd number of bands the first coarse one is a fine one)
        let odd = (high.len() - 1) & 1;
        let low: Vec<usize> = (0..=(high.len() - 1).div_ceil(2)).map(|k| high[(2 * k).saturating_sub(odd)]).collect();
        let (first, end) = (high[0], *high.last().unwrap());
        if first > 32 || end > 64 {
            return Err(BAD);
        }
        let many = end - first;
        let wide = (k2 as f64 / first as f64).log2();
        let nq = near(h.noise as f64 * wide).max(1);
        if nq > 5 {
            return Err(BAD);
        }
        let (mut noise, mut i) = (vec![low[0]], 0);
        for k in 1..=nq {
            i += (low.len() - 1 - i) / (nq + 1 - k);
            noise.push(low[i]);
        }
        let copies = copies(&all, k0, first, many, rate)?;
        let limits = limits(h, &low, first, &copies);
        Ok(Bands { first, many, high, low, noise, limits, copies })
    }

    fn of(&self, fine: bool) -> &[usize] {
        if fine { &self.high } else { &self.low }
    }
}

fn master(h: &Header, k0: usize, k2: usize) -> Result<Vec<usize>> {
    let mut widths: Vec<usize>;
    if h.scale == 0 {
        let dk = 1 + h.alter as usize;
        let n = if dk == 1 { (k2 - k0) / 2 * 2 } else { (k2 - k0 + 2) / 4 * 2 };
        widths = vec![dk; n];
        let reach = (k0 + n * dk) as i32;
        let mut off = k2 as i32 - reach;
        let mut k = if off < 0 { 0 } else { n.saturating_sub(1) };
        while off != 0 {
            let w = widths.get_mut(k).ok_or("bands that can't be")?;
            if off < 0 {
                *w = w.checked_sub(1).ok_or("bands that can't be")?;
                (k, off) = (k + 1, off + 1);
            } else {
                *w += 1;
                (k, off) = (k.wrapping_sub(1), off - 1);
            }
        }
    } else {
        let per = [12.0, 10.0, 8.0][h.scale as usize - 1];
        let squeeze = if h.alter { 1.3 } else { 1.0 };
        let part = |a: usize, b: usize, squeeze: f64| -> Vec<usize> {
            let r = b as f64 / a as f64;
            let n = 2 * near(per * r.ln() / (2.0 * std::f64::consts::LN_2 * squeeze));
            let at = |k: usize| near(a as f64 * r.powf(k as f64 / n as f64));
            let mut v: Vec<usize> = (0..n).map(|k| at(k + 1).saturating_sub(at(k))).collect();
            v.sort_unstable();
            v
        };
        let two = k2 as f64 / k0 as f64 > 2.2449;
        let k1 = if two { 2 * k0 } else { k2 };
        widths = part(k0, k1, 1.0);
        if two {
            let mut more = part(k1, k2, squeeze);
            let largest = widths.last().copied().unwrap_or(0);
            if more.first().is_some_and(|&m| m < largest) {
                let last = more.len() - 1;
                let change = (largest - more[0]).min((more[last] - more[0]) / 2);
                more[0] += change;
                more[last] -= change;
                more.sort_unstable();
            }
            widths.extend(more);
        }
    }
    if widths.is_empty() || widths.contains(&0) || widths.len() > 48 {
        return Err("bands that can't be");
    }
    let mut at = k0;
    Ok(std::iter::once(k0).chain(widths.iter().map(|w| { at += w; at })).collect())
}

/// Which low bands the high ones are copied from.
fn copies(all: &[usize], k0: usize, first: usize, many: usize, rate: u32) -> Result<Vec<(usize, usize)>> {
    let goal = near(2.048e6 / rate as f64);
    let end = first + many;
    let n = all.len() - 1;
    let mut k = if goal < end { all.iter().position(|&f| f >= goal).unwrap_or(n) } else { n };
    let (mut msb, mut usb, mut out) = (k0, first, Vec::new());
    loop {
        let mut j = k;
        let (sb, odd) = loop {
            let sb = all[j];
            let odd = (sb as i32 - 2 + k0 as i32).rem_euclid(2) as usize;
            if sb + odd <= k0 - 1 + msb || j == 0 {
                break (sb, odd);
            }
            j -= 1;
        };
        let n_here = sb.saturating_sub(usb);
        if n_here > 0 {
            out.push((k0.checked_sub(odd + n_here).ok_or("copies that can't be")?, n_here));
            (usb, msb) = (sb, sb);
        } else {
            msb = first;
        }
        if all[k].saturating_sub(sb) < 3 {
            k = n;
        }
        if sb == end {
            break;
        }
        if out.len() > 15 || (n_here == 0 && j == 0) {
            return Err("copies that can't be");
        }
    }
    if out.len() > 1 && out.last().unwrap().1 < 3 {
        out.pop();
    }
    Ok(out)
}

fn limits(h: &Header, low: &[usize], first: usize, copies: &[(usize, usize)]) -> Vec<usize> {
    if h.limits == 0 {
        return vec![low[0], *low.last().unwrap()];
    }
    let per = [1.2, 2.0, 3.0][h.limits as usize - 1];
    let mut borders = vec![first];
    for c in copies {
        borders.push(borders.last().unwrap() + c.1);
    }
    let mut l = low.to_vec();
    // (with the last copy left out its place stays a border below, but adds none: the bands from there up may be in no range,
    // and then make no sound)
    if copies.len() > 1 {
        l.extend(&borders[1..copies.len()]);
    }
    l.sort_unstable();
    let mut k = 1;
    while k < l.len() {
        if (l[k] as f64 / l[k - 1] as f64).log2() * per >= 0.49 {
            k += 1;
        } else if l[k] == l[k - 1] || !borders.contains(&l[k]) {
            l.remove(k);
        } else if !borders.contains(&l[k - 1]) {
            l.remove(k - 1);
        } else {
            k += 1;
        }
    }
    l
}

// ---- a frame's data -----------------------------------------------------------------------------------------------
struct Books {
    /// By [balance][coarse][by band].
    level: [[[Codes; 2]; 2]; 2],
    noise: [Codes; 2],
}

fn books() -> &'static Books {
    static B: OnceLock<Books> = OnceLock::new();
    B.get_or_init(|| Books {
        level: [
            [[codes(&T::LEVEL_TIME), codes(&T::LEVEL_BAND)], [codes(&T::COARSE_TIME), codes(&T::COARSE_BAND)]],
            [[codes(&T::PAN_TIME), codes(&T::PAN_BAND)], [codes(&T::COARSE_PAN_TIME), codes(&T::COARSE_PAN_BAND)]],
        ],
        noise: [codes(&T::NOISE_TIME), codes(&T::NOISE_PAN_TIME)],
    })
}

/// How a frame is cut in time: envelopes' borders (in units of two slots), which use the fine bands, the noise's
/// borders, and the envelope that starts with an attack.
#[derive(Clone, Default, Debug)]
struct Grid {
    at: Vec<usize>,
    fine: Vec<bool>,
    noise: Vec<usize>,
    attack: i32,
    alone: bool,
}

impl Grid {
    fn read(b: &mut Bits) -> Result<Grid> {
        let class = b.get(2);
        if class == 0 {
            let n = 1usize << b.get(2);
            let fine = b.get(1) == 1;
            let at: Vec<usize> = (0..=n).map(|i| i * 16 / n).collect();
            let noise = if n == 1 { vec![0, 16] } else { vec![0, 8, 16] };
            return Ok(Grid { at, fine: vec![fine; n], noise, attack: -1, alone: n == 1 });
        }
        let lead = if class >= 2 { b.get(2) as usize } else { 0 };
        let trail = 16 + if class & 1 == 1 { b.get(2) as usize } else { 0 };
        let n0 = if class >= 2 { b.get(2) } else { 0 };
        let n1 = if class & 1 == 1 { b.get(2) } else { 0 };
        let n = (n0 + n1 + 1) as usize;
        if n > 5 {
            return Err("more envelopes than there may be");
        }
        let mut at = vec![lead];
        for _ in 0..n0 {
            at.push(at.last().unwrap() + 2 * b.get(2) as usize + 2);
        }
        let mut back = vec![trail];
        for _ in 0..n1 {
            back.push(back.last().unwrap().checked_sub(2 * b.get(2) as usize + 2).ok_or("envelopes out of order")?);
        }
        at.extend(back.iter().rev());
        if at.windows(2).any(|w| w[0] >= w[1]) {
            return Err("envelopes out of order");
        }
        let p = b.get((n as u32 + 1).next_power_of_two().trailing_zeros()) as i32;
        if p > n as i32 + 1 {
            return Err("an attack outside the frame");
        }
        let mut fine: Vec<bool> = (0..n).map(|_| b.get(1) == 1).collect();
        let (attack, middle);
        if class == 2 {
            attack = if p > 1 { p - 1 } else { -1 };
            middle = match p { 0 => 1, 1 => n as i32 - 1, p => p - 1 };
        } else {
            if class == 1 {
                fine.reverse();
            }
            attack = if p > 0 { n as i32 + 1 - p } else { -1 };
            middle = if p > 1 { n as i32 + 1 - p } else { n as i32 - 1 };
        }
        let noise = if n == 1 { vec![at[0], at[1]] } else { vec![at[0], at[middle.clamp(0, n as i32) as usize], at[n]] };
        Ok(Grid { at, fine, noise, attack, alone: false })
    }
}

/// One channel of a frame as read, and what the next frame's codes refer to.
#[derive(Clone, Default)]
struct Data {
    grid: Grid,
    by_time: [Vec<bool>; 2],
    /// How strongly each noise band's copy is flattened (0 to 3).
    flat: [u8; 5],
    level: Vec<Vec<i32>>,
    noise: Vec<Vec<i32>>,
    sines: Vec<bool>,
    coarse: bool,
    last_level: Vec<i32>,
    last_fine: bool,
    last_noise: Vec<i32>,
}

impl Data {
    fn directions(&mut self, b: &mut Bits) {
        self.by_time[0] = (0..self.grid.fine.len()).map(|_| b.get(1) == 1).collect();
        self.by_time[1] = (1..self.grid.noise.len()).map(|_| b.get(1) == 1).collect();
    }

    fn flatness(&mut self, b: &mut Bits, bands: &Bands) {
        for f in &mut self.flat[..bands.noise.len() - 1] {
            *f = b.get(2) as u8;
        }
    }

    fn levels(&mut self, b: &mut Bits, bands: &Bands, pan: bool) -> Result<()> {
        let books = &books().level[pan as usize][self.coarse as usize];
        let (step, middle) = if pan { (2, if self.coarse { 12 } else { 24 }) } else { (1, if self.coarse { 31 } else { 60 }) };
        let start = 7 - self.coarse as u32 - pan as u32;
        self.level.clear();
        for (l, &fine) in self.grid.fine.iter().enumerate() {
            let edges = bands.of(fine);
            let n = edges.len() - 1;
            let mut v = Vec::with_capacity(n);
            if self.by_time[0][l] {
                let (last, last_fine) = if l == 0 { (&self.last_level, self.last_fine) } else { (&self.level[l - 1], self.grid.fine[l - 1]) };
                let before = bands.of(last_fine);
                if last.len() + 1 != before.len() {
                    return Err("a step from a frame that isn't there");
                }
                for k in 0..n {
                    let i = if fine == last_fine {
                        k
                    } else if fine {
                        // the coarse band this one lies in
                        before.iter().rposition(|&f| f <= edges[k]).unwrap_or(0).min(last.len() - 1)
                    } else {
                        before.iter().position(|&f| f == edges[k]).unwrap_or(0).min(last.len() - 1)
                    };
                    v.push(last[i] + step * (books[0].read(b) as i32 - middle));
                }
            } else {
                v.push(step * b.get(start) as i32);
                for k in 1..n {
                    v.push(v[k - 1] + step * (books[1].read(b) as i32 - middle));
                }
            }
            if v.iter().any(|x| !(0..=127).contains(x)) {
                return Err("a level out of range");
            }
            self.level.push(v);
        }
        self.last_level.clone_from(self.level.last().unwrap());
        self.last_fine = *self.grid.fine.last().unwrap();
        if b.over() { Err("cut short") } else { Ok(()) }
    }

    fn noises(&mut self, b: &mut Bits, bands: &Bands, pan: bool) -> Result<()> {
        // (by band, the noise uses the coarse levels' codes)
        let (by_time, by_band) = (&books().noise[pan as usize], &books().level[pan as usize][1][1]);
        let (step, middle) = if pan { (2, 12) } else { (1, 31) };
        let n = bands.noise.len() - 1;
        self.noise.clear();
        for l in 0..self.grid.noise.len() - 1 {
            let mut v: Vec<i32> = Vec::with_capacity(n);
            if self.by_time[1][l] {
                let last = if l == 0 { &self.last_noise } else { &self.noise[l - 1] };
                if last.len() != n {
                    return Err("a step from a frame that isn't there");
                }
                for x in last {
                    v.push(x + step * (by_time.read(b) as i32 - middle));
                }
            } else {
                v.push(step * b.get(5) as i32);
                for k in 1..n {
                    v.push(v[k - 1] + step * (by_band.read(b) as i32 - middle));
                }
            }
            if v.iter().any(|x| !(0..=30).contains(x)) {
                return Err("noise out of range");
            }
            self.noise.push(v);
        }
        self.last_noise.clone_from(self.noise.last().unwrap());
        if b.over() { Err("cut short") } else { Ok(()) }
    }

    fn sines(&mut self, b: &mut Bits, bands: &Bands) {
        let any = b.get(1) == 1;
        self.sines = (1..bands.high.len()).map(|_| any && b.get(1) == 1).collect();
    }
}

/// Louder than any sound: a frame's levels that add up to more (2^42 is noise at full volume) are damage.
const LOUDEST: f32 = 7.0e13;

/// The levels and noise shares of a frame in numbers, by envelope and band.
type Levels = (Vec<Vec<f32>>, Vec<Vec<f32>>);

fn alone(d: &Data) -> Levels {
    let a = if d.coarse { 1.0 } else { 2.0 };
    (d.level.iter().map(|v| v.iter().map(|&e| 64.0 * (e as f32 / a).exp2()).collect()).collect(), d.noise.iter().map(|v| v.iter().map(|&q| ((NOISE_START - q) as f32).exp2()).collect()).collect())
}

/// A pair's levels: the first channel holds both sides' loudness, the second how it is shared.
fn shared(d: &Data, pan: &Data) -> [Levels; 2] {
    let (a, middle) = if d.coarse { (1.0, 12) } else { (2.0, 24) };
    let split = |e: &[Vec<i32>], p: &[Vec<i32>], a: f32, middle: i32, by: &dyn Fn(i32) -> f32| -> [Vec<Vec<f32>>; 2] {
        [1f32, -1.0].map(|side| e.iter().zip(p).map(|(e, p)| e.iter().zip(p).map(|(&e, &p)| 2.0 * by(e) / (1.0 + (side * (middle - p) as f32 / a).exp2())).collect()).collect())
    };
    let [l, r] = split(&d.level, &pan.level, a, middle, &|e| 64.0 * (e as f32 / a).exp2());
    let [ln, rn] = split(&d.noise, &pan.noise, 1.0, 12, &|q| ((NOISE_START - q) as f32).exp2());
    [(l, ln), (r, rn)]
}

// ---- a channel's sound --------------------------------------------------------------------------------------------
type Slots = Box<[[C; 64]]>;

fn slots(n: usize) -> Slots {
    vec![[[0f32; 2]; 64]; n].into_boxed_slice()
}

struct Voice {
    analysis: Analysis,
    /// The low bands: 8 slots of the last frame, then this one's.
    low: Slots,
    /// The high bands built, and those the last frame built into this one.
    high: Slots,
    later: Slots,
    first: usize,
    many: usize,
    /// The first band above all sound of the frame.
    top: usize,
    /// How far into this frame the last one's envelopes reach (in slots).
    reach: usize,
    flat: [u8; 5],
    dull: [f32; 5],
    sines: [bool; 64],
    attack_next: bool,
    /// The gains and noise levels of the last 4 slots, for the smoothing.
    gains: [[f32; 64]; 4],
    hisses: [[f32; 64]; 4],
    noise_at: usize,
    sine_at: usize,
    data: Data,
}

impl Voice {
    fn new() -> Voice {
        Voice {
            analysis: Analysis { past: Box::new([0.0; 1344]) },
            low: slots(KEPT + SLOTS),
            high: slots(SLOTS + LATER),
            later: slots(LATER),
            first: 32,
            many: 0,
            top: 32,
            reach: 0,
            flat: [0; 5],
            dull: [0.0; 5],
            sines: [false; 64],
            attack_next: false,
            gains: [[0.0; 64]; 4],
            hisses: [[0.0; 64]; 4],
            noise_at: 0,
            sine_at: 0,
            data: Data::default(),
        }
    }

    /// The core's sound into the low bands.
    fn take(&mut self, sound: &[f32]) {
        self.low.copy_within(SLOTS.., 0);
        self.analysis.frame(sound, &mut self.low[KEPT..]);
    }

    /// This frame's 32 slots of 64 bands. `new`: the bands, with a header's change or not, and the levels; without them the
    /// low sound plays alone.
    fn put(&mut self, new: Option<(&Bands, &Header, bool, &Levels)>, out: &mut [[C; 64]]) {
        let (first0, many0, reach) = (self.first, self.many, self.reach);
        for h in self.high.iter_mut() {
            h.fill([0.0; 2]);
        }
        (self.first, self.many, self.reach) = (32, 0, 0);
        if let Some((bands, h, fresh, levels)) = new {
            (self.first, self.many) = (bands.first, bands.many);
            self.reach = 2 * self.data.grid.at.last().unwrap() - SLOTS;
            if fresh {
                self.noise_at = 0;
            }
            self.build(bands);
            self.adjust(bands, h, fresh, levels);
        }
        self.top = if reach > 0 { (first0 + many0).max(self.first + self.many) } else { self.first + self.many };
        for (i, o) in out.iter_mut().enumerate() {
            let (first, many, from) = if i < reach { (first0, many0, &self.later[i.min(LATER - 1)]) } else { (self.first, self.many, &self.high[i]) };
            o[..first].copy_from_slice(&self.low[i + 2][..first]);
            o[first..first + many].copy_from_slice(&from[first..first + many]);
            o[first + many..].fill([0.0; 2]);
        }
        self.later.copy_from_slice(&self.high[SLOTS..]);
    }

    /// Copies of low bands, each flattened by a filter found from the band itself.
    fn build(&mut self, bands: &Bands) {
        const STRENGTH: [f32; 4] = [0.0, 0.75, 0.9, 0.98];
        for (i, &mode) in self.data.flat[..bands.noise.len() - 1].iter().enumerate() {
            let mut v = STRENGTH[mode as usize];
            if mode + self.flat[i] == 1 {
                v = 0.6;
            }
            let old = self.dull[i];
            v = if v < old { 0.75 * v + 0.25 * old } else { 0.90625 * v + 0.09375 * old };
            self.dull[i] = if v < 0.015625 { 0.0 } else { v.min(0.99609375) };
        }
        self.flat = self.data.flat;
        let mut filters: [Option<[C; 2]>; 64] = [None; 64];
        let grid = &self.data.grid;
        let (from, to) = (2 * grid.at[0], 2 * grid.at.last().unwrap());
        let mut k = bands.first;
        for &(start, n) in &bands.copies {
            for p in start..start + n {
                let [a0, a1] = *filters[p].get_or_insert_with(|| predict(&self.low, p));
                let g = bands.noise[1..].iter().position(|&f| k < f).unwrap_or(0);
                let by = self.dull[g];
                let (a0, a1) = ([a0[0] * by, a0[1] * by], [a1[0] * by * by, a1[1] * by * by]);
                for i in from..to {
                    let x = self.low[i + 2][p];
                    self.high[i][k] = if by > 0.0 {
                        let (y, z) = (mul(a0, self.low[i + 1][p]), mul(a1, self.low[i][p]));
                        [x[0] + y[0] + z[0], x[1] + y[1] + z[1]]
                    } else {
                        x
                    };
                }
                k += 1;
            }
        }
    }

    /// The copies made as loud as the stream says, with its noise and sines.
    fn adjust(&mut self, bands: &Bands, h: &Header, fresh: bool, (levels, noises): &Levels) {
        let (first, many) = (bands.first, bands.many);
        let grid = &self.data.grid;
        let n = grid.fine.len();
        let before = if self.attack_next { 0 } else { -1 };
        const MOST: [f32; 4] = [0.70795, 1.0, 1.41254, 1e10];
        const SMOOTH: [f32; 5] = [0.333_333_34, 0.301_502_82, 0.218_169_5, 0.115_163_83, 0.031_830_5];
        for l in 0..n {
            let edges = bands.of(grid.fine[l]);
            let (from, to) = (2 * grid.at[l], 2 * grid.at[l + 1]);
            let sharp = l as i32 == grid.attack || l as i32 == before;
            // the level, noise share and sines of each band of the filter
            let (mut want, mut share) = ([0f32; 64], [0f32; 64]);
            for (e, &v) in edges.windows(2).zip(&levels[l]) {
                want[e[0]..e[1]].fill(v);
            }
            let q = grid.noise[1..].iter().position(|&t| grid.at[l] < t).unwrap_or(0).min(noises.len() - 1);
            for (e, &v) in bands.noise.windows(2).zip(&noises[q]) {
                share[e[0]..e[1]].fill(v);
            }
            let (mut sine, mut tonal) = ([false; 64], [false; 64]);
            for (e, &on) in bands.high.windows(2).zip(&self.data.sines) {
                let m = (e[0] + e[1]) / 2;
                sine[m] = on && (l as i32 >= grid.attack || self.sines[m]);
            }
            for e in edges.windows(2) {
                let any = sine[e[0]..e[1]].contains(&true);
                tonal[e[0]..e[1]].fill(any);
            }
            // how loud the copies are
            let mut have = [0f32; 64];
            for slot in &self.high[from..to] {
                for (h, x) in have[first..first + many].iter_mut().zip(&slot[first..]) {
                    *h += x[0] * x[0] + x[1] * x[1];
                }
            }
            let time = (to - from) as f32;
            if h.each {
                have.iter_mut().for_each(|h| *h /= time);
            } else {
                for e in edges.windows(2) {
                    let all = have[e[0]..e[1]].iter().sum::<f32>() / (time * (e[1] - e[0]) as f32);
                    have[e[0]..e[1]].fill(all);
                }
            }
            let (mut gain, mut hiss, mut tone) = ([0f32; 64], [0f32; 64], [0f32; 64]);
            for r in bands.limits.windows(2) {
                let r = r[0]..r[1];
                let (mut wanted, mut got) = (1e-12f64, 1e-12f64);
                for m in r.clone() {
                    let (e, q) = (want[m], share[m]);
                    let part = e / (1.0 + q);
                    hiss[m] = (part * q).sqrt();
                    tone[m] = if sine[m] { part.sqrt() } else { 0.0 };
                    gain[m] = if tonal[m] { (part * q / (1.0 + have[m])).sqrt() } else { ((if sharp { e } else { part }) / (1.0 + have[m])).sqrt() };
                    wanted += e as f64;
                    got += have[m] as f64;
                }
                let most = ((wanted / got).sqrt() as f32 * MOST[h.gains as usize]).min(1e5);
                let mut made = 1e-12f64;
                for m in r.clone() {
                    if gain[m] > most {
                        hiss[m] *= most / gain[m];
                        gain[m] = most;
                    }
                    made += (have[m] * gain[m] * gain[m] + tone[m] * tone[m]) as f64;
                    if !sine[m] && !sharp {
                        made += (hiss[m] * hiss[m]) as f64;
                    }
                }
                let by = ((wanted / made).sqrt() as f32).min(1.584_893_2);
                for m in r {
                    gain[m] *= by;
                    hiss[m] *= by;
                    tone[m] *= by;
                }
            }
            if fresh && l == 0 {
                self.gains = [gain; 4];
                self.hisses = [hiss; 4];
            }
            let smooth = !h.steady;
            for i in from..to {
                let (mut g, mut q) = (gain, hiss);
                if smooth && !sharp {
                    for m in first..first + many {
                        g[m] *= SMOOTH[0];
                        q[m] *= SMOOTH[0];
                    }
                    for (n, s) in SMOOTH[1..].iter().enumerate() {
                        for m in first..first + many {
                            g[m] += self.gains[n][m] * s;
                            q[m] += self.hisses[n][m] * s;
                        }
                    }
                }
                let turn = self.sine_at & 3;
                let side = [[1f32, 0.0], [0.0, 1.0], [-1.0, 0.0], [0.0, -1.0]][turn];
                let y = &mut self.high[i];
                for m in first..first + many {
                    self.noise_at = (self.noise_at + 1) & 511;
                    let mut v = [y[m][0] * g[m], y[m][1] * g[m]];
                    if sine[m] {
                        v[0] += tone[m] * side[0];
                        v[1] += tone[m] * if m & 1 == 0 { side[1] } else { -side[1] };
                    } else if !sharp {
                        let r = &T::NOISE[self.noise_at];
                        v[0] += q[m] * r[0];
                        v[1] += q[m] * r[1];
                    }
                    y[m] = v;
                }
                self.sine_at = (self.sine_at + 1) & 3;
                if smooth {
                    self.gains.rotate_right(1);
                    self.hisses.rotate_right(1);
                    self.gains[0] = gain;
                    self.hisses[0] = hiss;
                }
            }
            if l + 1 == n {
                self.sines = sine;
            }
        }
        self.attack_next = self.data.grid.attack == n as i32;
    }
}

/// The two factors that tell a band's sample from the two before it.
fn predict(low: &[[C; 64]], p: usize) -> [C; 2] {
    let of = |i: usize, j: usize| -> [f64; 2] {
        let mut s = [0f64; 2];
        for n in 0..SLOTS + LATER {
            let (a, b) = (low[n + 2 - i][p], low[n + 2 - j][p]);
            s[0] += (a[0] * b[0] + a[1] * b[1]) as f64;
            s[1] += (a[1] * b[0] - a[0] * b[1]) as f64;
        }
        s
    };
    let (p01, p02, p11, p12, p22) = (of(0, 1), of(0, 2), of(1, 1)[0], of(1, 2), of(2, 2)[0]);
    let m = |a: [f64; 2], b: [f64; 2]| [a[0] * b[0] - a[1] * b[1], a[0] * b[1] + a[1] * b[0]];
    let d = p22 * p11 - (p12[0] * p12[0] + p12[1] * p12[1]) / (1.0 + 1e-6);
    let mut a1 = [0f64; 2];
    if d != 0.0 {
        let x = m(p01, p12);
        a1 = [(x[0] - p02[0] * p11) / d, (x[1] - p02[1] * p11) / d];
    }
    let mut a0 = [0f64; 2];
    if p11 != 0.0 {
        let x = m(a1, [p12[0], -p12[1]]);
        a0 = [-(p01[0] + x[0]) / p11, -(p01[1] + x[1]) / p11];
    }
    let big = |a: [f64; 2]| a[0] * a[0] + a[1] * a[1] >= 16.0;
    if big(a0) || big(a1) {
        return [[0.0; 2]; 2];
    }
    [a0, a1].map(|a| [a[0] as f32, a[1] as f32])
}

// ---- an element ---------------------------------------------------------------------------------------------------
/// The SBR of one element of the program: a channel or a pair.
pub struct Sbr {
    rate: u32,
    header: Option<Header>,
    bands: Bands,
    fresh: bool,
    voices: Vec<Voice>,
    levels: Option<Vec<Levels>>,
}

impl Sbr {
    /// `rate`: after SBR; `channels`: 1 or 2.
    pub fn new(rate: u32, channels: usize) -> Sbr {
        Sbr { rate, header: None, bands: Bands::default(), fresh: false, voices: (0..channels).map(|_| Voice::new()).collect(), levels: None }
    }

    /// After a seek: nothing of the sound before is left, the header stays.
    pub fn flush(&mut self) {
        for v in &mut self.voices {
            *v = Voice::new();
        }
        self.levels = None;
        self.fresh = self.header.is_some();
    }

    /// One frame's payload (after its kind, up to bit `end`; `check`: a checksum stands first). `more`: what the extension of kind 2 holds, and the
    /// bit it ends at.
    pub fn read(&mut self, b: &mut Bits, end: usize, check: bool, pair: bool, more: &mut dyn FnMut(&mut Bits, usize)) {
        self.levels = None;
        match self.data(b, end, check, pair, more) {
            Ok(levels) => self.levels = Some(levels),
            Err(_) => {
                // what the next frames' steps refer to is gone
                for v in &mut self.voices {
                    v.data.last_level.clear();
                    v.data.last_noise.clear();
                }
            }
        }
    }

    fn data(&mut self, b: &mut Bits, end: usize, check: bool, pair: bool, more: &mut dyn FnMut(&mut Bits, usize)) -> Result<Vec<Levels>> {
        if check {
            b.get(10);
        }
        if b.get(1) == 1 {
            let h = Header::read(b);
            if !self.header.is_some_and(|o| o.same_bands(&h)) {
                self.header = None;
                self.bands = Bands::new(&h, self.rate)?;
                self.fresh = true;
            } else if self.header.is_some_and(|o| o.limits != h.limits) {
                self.bands = Bands::new(&h, self.rate)?;
            }
            self.header = Some(h);
        }
        let h = self.header.ok_or("no header yet")?;
        if pair != (self.voices.len() == 2) {
            return Err("another kind of element");
        }
        let bands = &self.bands;
        let two = pair;
        if b.get(1) == 1 {
            b.get(if two { 8 } else { 4 });
        }
        let joint = two && b.get(1) == 1;
        let (one, rest) = self.voices.split_first_mut().unwrap();
        let d = &mut one.data;
        let set = |d: &mut Data| d.coarse = h.coarse && !d.grid.alone;
        let out;
        if let Some(o) = rest.first_mut().map(|v| &mut v.data) {
            if joint {
                d.grid = Grid::read(b)?;
                set(d);
                (o.grid, o.coarse) = (d.grid.clone(), d.coarse);
                d.directions(b);
                o.directions(b);
                d.flatness(b, bands);
                o.flat = d.flat;
                d.levels(b, bands, false)?;
                d.noises(b, bands, false)?;
                o.levels(b, bands, true)?;
                o.noises(b, bands, true)?;
            } else {
                d.grid = Grid::read(b)?;
                set(d);
                o.grid = Grid::read(b)?;
                set(o);
                d.directions(b);
                o.directions(b);
                d.flatness(b, bands);
                o.flatness(b, bands);
                d.levels(b, bands, false)?;
                o.levels(b, bands, false)?;
                d.noises(b, bands, false)?;
                o.noises(b, bands, false)?;
            }
            d.sines(b, bands);
            o.sines(b, bands);
            out = if joint { shared(d, o).into() } else { vec![alone(d), alone(o)] };
        } else {
            d.grid = Grid::read(b)?;
            set(d);
            d.directions(b);
            d.flatness(b, bands);
            d.levels(b, bands, false)?;
            d.noises(b, bands, false)?;
            d.sines(b, bands);
            out = vec![alone(d)];
        }
        if b.over() || b.at() > end {
            return Err("cut short");
        }
        for ((levels, _), v) in out.iter().zip(&self.voices) {
            for (l, &fine) in levels.iter().zip(&v.data.grid.fine) {
                if bands.of(fine).windows(2).zip(l).map(|(e, v)| (e[1] - e[0]) as f32 * v).sum::<f32>() > LOUDEST {
                    return Err("louder than any sound");
                }
            }
        }
        if b.get(1) == 1 {
            let mut n = b.get(4);
            if n == 15 {
                n += b.get(8);
            }
            // (several may follow each other; the one there is, stereo, comes first)
            let end = end.min(b.at() + n as usize * 8);
            if n > 0 && b.get(2) == 2 {
                more(b, end);
            }
        }
        Ok(out)
    }

    /// Whether a header came.
    pub fn known(&self) -> bool {
        self.header.is_some()
    }

    /// After `bands`: the next frame's first slots as far as they are known (the low bands), and the first band above all
    /// this frame's sound.
    pub fn ahead(&self, c: usize) -> (&[[C; 64]], usize) {
        let v = &self.voices[c];
        (&v.low[SLOTS + 2..], v.top)
    }

    /// The frame's bands of channel `c` from the core's samples.
    pub fn bands(&mut self, c: usize, sound: &[f32], out: &mut [[C; 64]]) {
        let v = &mut self.voices[c];
        v.take(sound);
        let new = match (&self.levels, &self.header) {
            (Some(l), Some(h)) => Some((&self.bands, h, self.fresh, &l[c])),
            _ => None,
        };
        v.put(new, out);
        if c + 1 == self.voices.len() && self.levels.take().is_some() {
            self.fresh = false;
        }
    }
}

/// Three frames of `x` through both builds of the filter banks.
#[cfg(test)]
pub fn same_both_ways(x: &[f32]) {
    let run = |wide: bool| {
        let (mut past, mut line, mut out) = ([0f32; 1344], [[0f32; 16 + SLOTS]; 128], Vec::new());
        for x in x.as_chunks::<{ 2 * 64 * SLOTS }>().0 {
            let mut low = slots(SLOTS);
            split(wide, &mut past, &x[..1024], &mut low);
            out.extend(low.iter().flatten().flatten());
            let slots: Vec<[C; 64]> = x.as_chunks::<128>().0.iter().map(|x| std::array::from_fn(|k| [x[2 * k], x[2 * k + 1]])).collect();
            let mut sound = vec![0f32; 2 * 64 * SLOTS];
            join(wide, &mut line, &slots, &mut sound, 2);
            out.extend(sound);
        }
        out
    };
    let (a, b) = (run(true), run(false));
    assert!(a == b && a.iter().filter(|v| **v != 0.0).count() > a.len() / 3);
}
