//! Parametric stereo, the part of HE-AAC v2 that makes two sides from one channel (ISO/IEC 14496-3, 8.6.4): by band and
//! time the stream says how much louder one side is and how alike they are. This is the baseline decoder the standard
//! allows: 34 bands are brought to 20, and the phase data is stepped over. The code tables were measured (see
//! `pstables.rs`).

use super::super::mpadec::Bits;
use super::pstables as T;
use super::sbr::{two_ways, wide, C, SLOTS};
use super::{codes, Codes};
use std::f64::consts::PI;
use std::sync::OnceLock;

type Result<T> = std::result::Result<T, &'static str>;

/// The bands the numbers are given for, and the bands of sound: the filter's lowest 3 are cut into 10, the other 61 stay.
const GROUPS: usize = 20;
const NARROW: usize = 10;
const BANDS: usize = 71;
/// How far the narrow filters look ahead and back.
pub const AHEAD: usize = 6;
/// The bands up to here go through the all-pass filters, those up to the next only wait 14 slots, the rest 1.
const SPREAD: usize = 30;
const LONG: usize = 42;
const WAIT: usize = 14;
/// The all-pass filters' delays (in slots).
const LINKS: [usize; 3] = [3, 4, 5];

/// The real and the imaginary parts of many bands, which are worked on side by side: the ones the all-pass filters take
/// (and two to spare), or all.
type Pair<T> = [T; 2];
type Many = [f32; 32];
type All = [f32; BANDS + 1];

/// The group of each band.
fn group(k: usize) -> usize {
    match k {
        0 => 1,
        1 => 0,
        2..=15 => k - 2,
        16..=17 => 14,
        18..=20 => 15,
        21..=24 => 16,
        25..=29 => 17,
        30..=41 => 18,
        _ => 19,
    }
}

struct Tables {
    /// By [fine][by band].
    loud: [[Codes; 2]; 2],
    alike: [Codes; 2],
    /// The lowest band's 8 filters by value, and the 2 real ones of the next two bands (the centre in the middle).
    eight: [Pair<[f32; 8]>; 13],
    two: [f32; 13],
    /// Each band's turn, and its all-pass filters' turns and strengths.
    turn: Pair<Many>,
    links: [(Pair<Many>, Many); 3],
    group: [u8; BANDS],
    wide: bool,
}

fn tables() -> &'static Tables {
    static TABLES: OnceLock<Tables> = OnceLock::new();
    TABLES.get_or_init(|| {
        let at = |a: f64| [a.cos() as f32, a.sin() as f32];
        let many = |f: &dyn Fn(usize) -> C| std::array::from_fn(|p| std::array::from_fn(|k| if k < SPREAD { f(k)[p] } else { 0.0 }));
        // the middle of a band, in bands of the filter
        let middle = |k: usize| if k < 6 { (2 * k) as f64 / 8.0 - 0.375 } else if k < NARROW { 1.25 + 0.5 * (k - 6) as f64 } else { k as f64 - 6.5 };
        Tables {
            loud: [[codes(&T::LOUD_TIME), codes(&T::LOUD_BAND)], [codes(&T::FINE_TIME), codes(&T::FINE_BAND)]],
            alike: [codes(&T::ALIKE_TIME), codes(&T::ALIKE_BAND)],
            // (the values the filter meets first are its last)
            eight: std::array::from_fn(|n| {
                let e = |q: usize| at(PI / 4.0 * (q as f64 + 0.5) * (6.0 - n as f64));
                std::array::from_fn(|p| std::array::from_fn(|q| T::EIGHT[n.min(12 - n)] * e(q)[p]))
            }),
            two: std::array::from_fn(|n| T::TWO[n.min(12 - n)]),
            turn: many(&|k| at(-PI * 0.39 * middle(k))),
            links: std::array::from_fn(|m| {
                // (the higher the band, the weaker)
                let less = |k: usize| if k > NARROW { (1.0 - 0.05 * (k - NARROW) as f64).max(0.0) } else { 1.0 };
                let strong = (-(LINKS[m] as f64) / 7.0).exp();
                (many(&|k| at(-PI * [0.43, 0.75, 0.347][m] * middle(k))), std::array::from_fn(|k| if k < SPREAD { (strong * less(k)) as f32 } else { 0.0 }))
            }),
            group: std::array::from_fn(|k| group(k) as u8),
            wide: wide(),
        }
    })
}

/// What a band's two sides are made of: [left, right] of the sound, [left, right] of its unlike version.
type Mix = [f32; 4];
const PLAIN: Mix = [1.0, 1.0, 0.0, 0.0];

/// `loud`: the step of the loudness between the sides, `alike`: the step of how alike they are, `turned`: the second way
/// the standard has to share the unlike sound out.
fn mix(loud: i8, fine: bool, alike: i8, turned: bool) -> Mix {
    const COARSE: [f32; 8] = [0.0, 2.0, 4.0, 7.0, 10.0, 14.0, 18.0, 25.0];
    const FINE: [f32; 16] = [0.0, 2.0, 4.0, 6.0, 8.0, 10.0, 13.0, 16.0, 19.0, 22.0, 25.0, 30.0, 35.0, 40.0, 45.0, 50.0];
    const ALIKE: [f32; 8] = [1.0, 0.937, 0.84118, 0.60092, 0.36764, 0.0, -0.589, -1.0];
    let step = loud.unsigned_abs() as usize;
    let db = if fine { FINE[step] } else { COARSE[step] } * loud.signum() as f32;
    let c = 10f32.powf(db / 20.0);
    let rho = ALIKE[alike as usize];
    if turned {
        let rho = rho.max(0.05);
        let a = 0.5 * (2.0 * c * rho).atan2(c * c - 1.0);
        let m = c + 1.0 / c;
        let m = (1.0 + (4.0 * rho * rho - 4.0) / (m * m)).max(0.0).sqrt();
        let g = ((1.0 - m) / (1.0 + m)).max(0.0).sqrt().atan();
        let two = std::f32::consts::SQRT_2;
        [two * a.cos() * g.cos(), two * a.sin() * g.cos(), -two * a.sin() * g.sin(), two * a.cos() * g.sin()]
    } else {
        let right = (2.0 / (1.0 + c * c)).sqrt();
        let left = c * right;
        let a = 0.5 * rho.acos();
        let b = a * (right - left) / std::f32::consts::SQRT_2;
        [(b + a).cos() * left, (b - a).cos() * right, (b + a).sin() * left, (b - a).sin() * right]
    }
}

/// The numbers of one kind (loudness or likeness) at one time, one for each band the stream has.
type Steps = [i8; 34];

/// The numbers for the 20 groups.
fn twenty(v: &Steps, mode: u8) -> [i8; GROUPS] {
    let v = |i: usize| v[i] as i32;
    std::array::from_fn(|b| {
        (match mode % 3 {
            0 => v(b / 2),
            1 => v(b),
            _ => match b {
                0 => (2 * v(0) + v(1)) / 3,
                1 => (v(1) + 2 * v(2)) / 3,
                2 => (2 * v(3) + v(4)) / 3,
                3 => (v(4) + 2 * v(5)) / 3,
                4 | 5 => (v(2 * b - 2) + v(2 * b - 1)) / 2,
                6 | 7 => v(b + 4),
                8 | 9 => (v(2 * b - 4) + v(2 * b - 3)) / 2,
                10..=13 => v(b + 6),
                14..=17 => (v(2 * b - 8) + v(2 * b - 7)) / 2,
                18 => (v(28) + v(29) + v(30) + v(31)) / 4,
                _ => (v(32) + v(33)) / 2,
            },
        }) as i8
    })
}

pub struct Stereo {
    /// What the header said: how the loudness and the likeness are given (none: not at all).
    loud: Option<u8>,
    alike: Option<u8>,
    /// The last numbers, which the next may step from (none after damage).
    last_loud: Option<Steps>,
    last_alike: Option<Steps>,
    /// This frame's mixes and the slots they are reached in; the one the last frame ended with.
    new: Vec<(usize, [[f32; GROUPS]; 4])>,
    mix: [[f32; GROUPS]; 4],
    /// The lowest three bands around this frame.
    low: [[C; SLOTS + 2 * AHEAD]; 3],
    /// What the all-pass filters hold (the sound two slots back, each filter's own), and the sound the bands above wait
    /// with; `slot` counts the slots for their rings.
    before: [Pair<Many>; 2],
    held: [[Pair<Many>; 5]; 3],
    wait: [Pair<All>; WAIT],
    slot: usize,
    /// By group: the loudest lately, the loudness and how far it is below, for sudden sounds.
    peak: [f32; GROUPS],
    power: [f32; GROUPS],
    fall: [f32; GROUPS],
    /// The bands of this frame by slot, and the mixes by slot.
    sound: Box<[Pair<All>; SLOTS]>,
    mixes: Box<[[[f32; GROUPS]; 4]; SLOTS]>,
}

impl Stereo {
    pub fn new() -> Stereo {
        Stereo {
            loud: None,
            alike: None,
            last_loud: Some([0; 34]),
            last_alike: Some([0; 34]),
            new: Vec::new(),
            mix: PLAIN.map(|v| [v; GROUPS]),
            low: [[[0.0; 2]; SLOTS + 2 * AHEAD]; 3],
            before: [[[0.0; 32]; 2]; 2],
            held: [[[[0.0; 32]; 2]; 5]; 3],
            wait: [[[0.0; BANDS + 1]; 2]; WAIT],
            slot: 0,
            peak: [0.0; GROUPS],
            power: [0.0; GROUPS],
            fall: [0.0; GROUPS],
            sound: Box::new([[[0.0; BANDS + 1]; 2]; SLOTS]),
            mixes: Box::new([[[0.0; GROUPS]; 4]; SLOTS]),
        }
    }

    /// After a seek: only the header stays.
    pub fn flush(&mut self) {
        *self = Stereo { loud: self.loud, alike: self.alike, last_loud: None, last_alike: None, ..Stereo::new() };
    }

    /// One frame's numbers, up to bit `end`. Damaged ones are left out: the last mix stays.
    pub fn read(&mut self, b: &mut Bits, end: usize) {
        self.new.clear();
        if self.data(b, end).is_err() {
            self.new.clear();
            (self.last_loud, self.last_alike) = (None, None);
        }
    }

    fn data(&mut self, b: &mut Bits, end: usize) -> Result<()> {
        if b.get(1) == 1 {
            let mut mode = |what| match b.get(1) {
                0 => Ok(None),
                _ => match b.get(3) as u8 {
                    m @ 0..=5 => Ok(Some(m)),
                    _ => Err(what),
                },
            };
            (self.loud, self.alike) = (mode("a kind of loudness there is not")?, mode("a kind of likeness there is not")?);
            b.get(1);
        }
        let own = b.get(1) == 1;
        let n = b.get(2) as usize;
        let n = if own { n + 1 } else { [0, 1, 2, 4][n] };
        let mut at = [0usize; 4];
        for (e, at) in at[..n].iter_mut().enumerate() {
            *at = if own { b.get(5) as usize } else { SLOTS * (e + 1) / n - 1 };
        }
        if at[..n].windows(2).any(|w| w[0] > w[1]) {
            return Err("times out of order");
        }
        let t = tables();
        let mut loud = [[0i8; 34]; 4];
        let mut alike = [[0i8; 34]; 4];
        let fine = self.loud.is_some_and(|m| m >= 3);
        if let Some(mode) = self.loud {
            let most = if fine { 15 } else { 7 };
            steps(b, &t.loud[fine as usize], mode, (-most, most), &mut loud[..n], &self.last_loud)?;
        }
        if let Some(mode) = self.alike {
            steps(b, &t.alike, mode, (0, 7), &mut alike[..n], &self.last_alike)?;
        }
        if b.over() || b.at() > end {
            return Err("cut short");
        }
        if n > 0 {
            (self.last_loud, self.last_alike) = (Some(loud[n - 1]), Some(alike[n - 1]));
        }
        for e in 0..n {
            let (l, a) = (twenty(&loud[e], self.loud.unwrap_or(1)), twenty(&alike[e], self.alike.unwrap_or(1)));
            let turned = self.alike.is_some_and(|m| m >= 3);
            let all: [Mix; GROUPS] = std::array::from_fn(|g| mix(l[g], fine, a[g], turned));
            self.new.push((at[e], std::array::from_fn(|p| all.map(|m| m[p]))));
        }
        Ok(())
    }

    /// The two sides of a frame's bands. `ahead`: the slots after it (their lowest bands), `end`: the first band above all
    /// sound; `x` becomes the left side.
    pub fn apply(&mut self, x: &mut [[C; 64]; SLOTS], ahead: &[[C; 64]], end: usize, right: &mut [[C; 64]; SLOTS]) {
        let end = (end + NARROW - 3).clamp(NARROW, BANDS);
        both(tables().wide, self, x, ahead, end, right);
        self.new.clear();
    }

    #[inline(always)]
    fn both(&mut self, x: &mut [[C; 64]; SLOTS], ahead: &[[C; 64]], end: usize, right: &mut [[C; 64]; SLOTS]) {
        let t = tables();
        self.narrow(x, ahead);
        self.times();
        for i in 0..SLOTS {
            let [re, im] = &mut self.sound[i];
            for (k, x) in x[i][3..].iter().enumerate() {
                (re[NARROW + k], im[NARROW + k]) = if NARROW + k < end { (x[0], x[1]) } else { (0.0, 0.0) };
            }
            let calm = self.calm(i, end);
            let mut unlike = [[0f32; BANDS + 1]; 2];
            self.unlike(i, &mut unlike);
            // each band's mix
            let mut m = [[0f32; BANDS + 1]; 4];
            for (p, m) in m.iter_mut().enumerate() {
                let mut by = self.mixes[i][p];
                if p >= 2 {
                    by.iter_mut().zip(&calm).for_each(|(b, c)| *b *= c);
                }
                for (m, &g) in m.iter_mut().zip(&t.group) {
                    *m = by[g as usize];
                }
            }
            for (side, out) in [&mut x[i], &mut right[i]].into_iter().enumerate() {
                let mut y = [[0f32; BANDS + 1]; 2];
                for (p, y) in y.iter_mut().enumerate() {
                    let (s, u) = (&self.sound[i][p], &unlike[p]);
                    for k in 0..BANDS + 1 {
                        y[k] = m[side][k] * s[k] + m[side + 2][k] * u[k];
                    }
                }
                let sum = |r: std::ops::Range<usize>| [y[0][r.clone()].iter().sum::<f32>(), y[1][r].iter().sum::<f32>()];
                (out[0], out[1], out[2]) = (sum(0..6), sum(6..8), sum(8..10));
                for (k, o) in out[3..].iter_mut().enumerate() {
                    *o = if NARROW + k < end { [y[0][NARROW + k], y[1][NARROW + k]] } else { [0.0; 2] };
                }
            }
        }
    }

    /// A slot's unlike version: the lower bands through a wait of two slots and three all-pass filters, those above 14 slots
    /// later, the highest one slot later.
    #[inline(always)]
    fn unlike(&mut self, i: usize, out: &mut Pair<All>) {
        let t = tables();
        let s = &self.sound[i];
        let at = self.slot;
        self.slot += 1;
        let ring = &mut self.before[at % 2];
        let mut now = [[0f32; 32]; 2];
        for k in 0..32 {
            now[0][k] = ring[0][k] * t.turn[0][k] - ring[1][k] * t.turn[1][k];
            now[1][k] = ring[0][k] * t.turn[1][k] + ring[1][k] * t.turn[0][k];
        }
        for p in 0..2 {
            ring[p][..SPREAD].copy_from_slice(&s[p][..SPREAD]);
        }
        for ((turn, by), (held, d)) in t.links.iter().zip(self.held.iter_mut().zip(LINKS)) {
            let held = &mut held[at % d];
            for k in 0..32 {
                let (x, y) = (now[0][k], now[1][k]);
                let re = held[0][k] * turn[0][k] - held[1][k] * turn[1][k] - by[k] * x;
                let im = held[0][k] * turn[1][k] + held[1][k] * turn[0][k] - by[k] * y;
                (held[0][k], held[1][k]) = (x + by[k] * re, y + by[k] * im);
                (now[0][k], now[1][k]) = (re, im);
            }
        }
        for p in 0..2 {
            out[p][..SPREAD].copy_from_slice(&now[p][..SPREAD]);
            out[p][SPREAD..LONG].copy_from_slice(&self.wait[at % WAIT][p][SPREAD..LONG]);
            out[p][LONG..].copy_from_slice(&self.wait[(at + WAIT - 1) % WAIT][p][LONG..]);
        }
        self.wait[at % WAIT] = *s;
    }

    /// The lowest three bands cut into ten.
    #[inline(always)]
    fn narrow(&mut self, x: &[[C; 64]; SLOTS], ahead: &[[C; 64]]) {
        let t = tables();
        for (p, low) in self.low.iter_mut().enumerate() {
            low.copy_within(SLOTS.., 0);
            for (l, x) in low[2 * AHEAD..].iter_mut().zip(x[AHEAD..].iter().chain(ahead)) {
                *l = x[p];
            }
        }
        for i in 0..SLOTS {
            let x = &self.low[0][i..i + 13];
            let mut v = [[0f32; 8]; 2];
            for (x, f) in x.iter().zip(&t.eight) {
                for q in 0..8 {
                    v[0][q] += x[0] * f[0][q] - x[1] * f[1][q];
                    v[1][q] += x[0] * f[1][q] + x[1] * f[0][q];
                }
            }
            for (v, s) in v.iter().zip(&mut self.sound[i]) {
                s[..6].copy_from_slice(&[v[6], v[7], v[0], v[1], v[2] + v[5], v[3] + v[4]]);
            }
            for p in 1..3 {
                // (the filter's every second value but the middle one is 0)
                let x = &self.low[p][i..i + 13];
                let mut odd = [0f32; 2];
                for n in (1..13).step_by(2) {
                    odd = [odd[0] + x[n][0] * t.two[n], odd[1] + x[n][1] * t.two[n]];
                }
                let even = [x[6][0] * t.two[6], x[6][1] * t.two[6]];
                let (sum, less) = ([even[0] + odd[0], even[1] + odd[1]], [even[0] - odd[0], even[1] - odd[1]]);
                // (in the odd band high and low are swapped)
                let (first, second) = if p == 1 { (less, sum) } else { (sum, less) };
                for (q, s) in self.sound[i].iter_mut().enumerate() {
                    (s[4 + 2 * p], s[5 + 2 * p]) = (first[q], second[q]);
                }
            }
        }
    }

    /// How much of the unlike sound there is in each group of a slot: less right after a sudden sound, which would smear.
    #[inline(always)]
    fn calm(&mut self, i: usize, end: usize) -> [f32; GROUPS] {
        let [re, im] = &self.sound[i];
        let mut loud = [0f32; BANDS + 1];
        for k in 0..BANDS + 1 {
            loud[k] = re[k] * re[k] + im[k] * im[k];
        }
        let mut all = [0f32; GROUPS];
        for (v, &g) in loud[..end].iter().zip(&tables().group) {
            all[g as usize] += v;
        }
        for (g, v) in all.iter_mut().enumerate() {
            self.peak[g] = (0.765_928_3 * self.peak[g]).max(*v);
            self.power[g] += 0.25 * (*v - self.power[g]);
            self.fall[g] += 0.25 * (self.peak[g] - *v - self.fall[g]);
            let fall = 1.5 * self.fall[g];
            *v = if fall > self.power[g] { self.power[g] / fall } else { 1.0 };
        }
        all
    }

    /// The mix in every slot: from each to the next in a straight line.
    #[inline(always)]
    fn times(&mut self) {
        let mut from = 0;
        for (at, new) in &self.new {
            let to = at + 1;
            for i in from..to {
                let by = (i + 1 - from) as f32 / (to - from) as f32;
                for ((m, old), new) in self.mixes[i].iter_mut().zip(&self.mix).zip(new) {
                    for g in 0..GROUPS {
                        m[g] = old[g] + by * (new[g] - old[g]);
                    }
                }
            }
            (from, self.mix) = (to, *new);
        }
        self.mixes[from..].fill(self.mix);
    }
}

two_ways!(both, both_wide, both_body, (stereo: &mut Stereo, x: &mut [[C; 64]; SLOTS], ahead: &[[C; 64]], end: usize, right: &mut [[C; 64]; SLOTS]));

#[inline(always)]
fn both_body(stereo: &mut Stereo, x: &mut [[C; 64]; SLOTS], ahead: &[[C; 64]], end: usize, right: &mut [[C; 64]; SLOTS]) {
    stereo.both(x, ahead, end, right);
}

/// The numbers of one kind for a frame's times, each a step from the band below or from the time before.
fn steps(b: &mut Bits, books: &[Codes; 2], mode: u8, (least, most): (i32, i32), out: &mut [Steps], last: &Option<Steps>) -> Result<()> {
    let n = [10, 20, 34][mode as usize % 3];
    let middle = most - least;
    for e in 0..out.len() {
        let by_time = b.get(1) == 1;
        let before = if !by_time { None } else if e > 0 { Some(out[e - 1]) } else { Some(last.ok_or("a step from a frame that isn't there")?) };
        let mut v = 0;
        for k in 0..n {
            let from = before.map_or(v, |p| p[k] as i32);
            v = from + books[!by_time as usize].read(b) as i32 - middle;
            if !(least..=most).contains(&v) {
                return Err("a number out of range");
            }
            out[e][k] = v as i8;
        }
    }
    Ok(())
}

/// Three frames of `x` through both builds, with a mix that changes in each.
#[cfg(test)]
pub fn same_both_ways(x: &[f32]) {
    let run = |wide: bool| {
        let (mut s, mut out) = (Stereo::new(), Vec::<f32>::new());
        for (n, x) in x.as_chunks::<{ 2 * 2 * 64 * SLOTS }>().0.iter().enumerate() {
            let mut slots: Vec<[C; 64]> = x.as_chunks::<128>().0.iter().map(|x| std::array::from_fn(|k| [x[2 * k], x[2 * k + 1]])).collect();
            let ahead = slots.split_off(SLOTS);
            let mut left: [[C; 64]; SLOTS] = slots.try_into().unwrap();
            let mut right = [[[0f32; 2]; 64]; SLOTS];
            s.new = vec![(SLOTS / 2 - 1, std::array::from_fn(|p| std::array::from_fn(|g| ((p + 2 * g + n) % 5) as f32 / 4.0 - 0.3)))];
            both(wide, &mut s, &mut left, &ahead, 50 + NARROW, &mut right);
            s.new.clear();
            out.extend(left.iter().chain(&right).flatten().flatten());
        }
        out
    };
    let (a, b) = (run(true), run(false));
    assert!(a == b && a.iter().filter(|v| **v != 0.0).count() > a.len() / 2);
}
