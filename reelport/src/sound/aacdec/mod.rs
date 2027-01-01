//! AAC-LC (ISO/IEC 13818-7 and 14496-3) without any library: every window sequence and shape, joint stereo (middle/side
//! and intensity), perceptual noise, temporal noise shaping, pulses, 1 to 8 channels (by the channel configuration or a
//! program config element), 7.35 to 96 kHz. The code tables, band edges and window shapes were measured (see `tables.rs`);
//! the noise is reelport's own, as the format leaves it to the decoder. HE-AAC: the high sound is built by `sbr.rs`
//! (spectral band replication), two channels from one by `ps.rs` (parametric stereo).

mod ps;
mod pstables;
mod sbr;
mod sbrtables;
mod tables;
#[cfg(test)]
mod tests;

use super::mpadec::Bits;
use sbr::two_ways;
use std::sync::OnceLock;

type Result<T> = std::result::Result<T, &'static str>;

pub const FRAME: usize = 1024;
/// Codebooks that stand for something else than numbers.
const NOISE: u8 = 13;
const AGAINST: u8 = 14;
const ALONG: u8 = 15;
/// The number of bands temporal noise shaping may reach, by sampling rate index (long and short windows).
const SHAPED: [(usize, usize); 13] = [(31, 9), (31, 9), (34, 10), (40, 14), (42, 14), (51, 14), (46, 14), (46, 14), (42, 14), (42, 14), (42, 14), (39, 14), (39, 14)];

// ---- codes --------------------------------------------------------------------------------------------------------
/// Louder than any sound: a frame this much above full volume (the squares of its lines, which are about 2 for noise as
/// loud as samples go) is damage.
const LOUDEST: f32 = 64.0;

const FIRST: u32 = 9;

/// A code table to look up: the first 9 bits give an entry (length * 65536 + place) or, with the top bit set, where a
/// second table starts and how many bits more it takes.
struct Codes(Vec<u32>);

fn codes(list: &[u16]) -> Codes {
    let mut starts = Vec::with_capacity(list.len());
    let mut code = 0u64;
    for &e in list {
        starts.push((code as u32, (e >> 9) as u32, (e & 511) as u32));
        code += 1 << (32 - (e >> 9));
    }
    let mut look = vec![0u32; 1 << FIRST];
    for &(code, n, place) in &starts {
        let (top, e) = ((code >> (32 - FIRST)) as usize, n << 16 | place);
        if n <= FIRST {
            look[top..top + (1 << (FIRST - n))].fill(e);
            continue;
        }
        if look[top] == 0 {
            let more = starts.iter().filter(|s| s.0 >> (32 - FIRST) == top as u32).map(|s| s.1).max().unwrap_or(n) - FIRST;
            look[top] = 1 << 31 | more << 24 | look.len() as u32;
            look.resize(look.len() + (1 << more), 0);
        }
        let more = look[top] >> 24 & 127;
        let at = (look[top] & 0xFF_FFFF) as usize + (code << FIRST >> (32 - more)) as usize;
        look[at..at + (1 << (FIRST + more - n))].fill(e);
    }
    Codes(look)
}

impl Codes {
    #[inline]
    fn read(&self, b: &mut Bits) -> usize {
        let v = b.peek();
        let mut e = self.0[(v >> (32 - FIRST)) as usize];
        if e >> 31 != 0 {
            e = self.0[(e & 0xFF_FFFF) as usize + (v << FIRST >> (32 - (e >> 24 & 127))) as usize];
        }
        b.skip(e >> 16);
        (e & 0xFFFF) as usize
    }
}

/// A spectral codebook: its codes, and by place the numbers (to the power of 4/3) and how many of them take a sign.
struct Book {
    codes: Codes,
    signed: bool,
    values: Vec<([f32; 4], u8)>,
}

/// 2 to the power of n / 4, the same on every system.
fn quarter(n: i32) -> f32 {
    const ROOTS: [f64; 4] = [1.0, 1.189_207_115_002_721, std::f64::consts::SQRT_2, 1.681_792_830_507_429];
    (ROOTS[n.rem_euclid(4) as usize] * 2f64.powi(n.div_euclid(4))) as f32
}

// ---- tables -------------------------------------------------------------------------------------------------------
struct Tables {
    scale: Codes,
    books: Vec<Book>,
    /// n to the power of 4/3.
    power: Vec<f32>,
    /// 2 to the power of a quarter of the scale factor, less what the transform takes: 256 of them.
    gain: Vec<f32>,
    /// The rising halves of the windows: sine and Kaiser-Bessel, long and short.
    long: [Vec<f32>; 2],
    short: [Vec<f32>; 2],
}

fn kaiser(n: usize, alpha: f64) -> Vec<f32> {
    use std::f64::consts::PI;
    let bessel = |x: f64| {
        let (mut sum, mut term) = (1.0, 1.0);
        for k in 1..50 {
            term *= (x / 2.0 / k as f64).powi(2);
            sum += term;
        }
        sum
    };
    let w: Vec<f64> = (0..=n / 2).map(|i| bessel(PI * alpha * (1.0 - (4.0 * i as f64 / n as f64 - 1.0).powi(2)).max(0.0).sqrt())).collect();
    let all: f64 = w.iter().sum();
    let mut sum = 0.0;
    w[..n / 2]
        .iter()
        .map(|v| {
            sum += v;
            (sum / all).sqrt() as f32
        })
        .collect()
}

fn tables() -> &'static Tables {
    static T: OnceLock<Box<Tables>> = OnceLock::new();
    T.get_or_init(|| {
        let power: Vec<f32> = (0..8192).map(|n| (n as f64).powf(4.0 / 3.0) as f32).collect();
        let lists: [&[u16]; 11] = [
            &tables::C1, &tables::C2, &tables::C3, &tables::C4, &tables::C5, &tables::C6, &tables::C7, &tables::C8, &tables::C9, &tables::C10,
            &tables::C11,
        ];
        let books = lists.iter().enumerate().map(|(i, list)| {
            let (n, four, signed) = match i + 1 {
                1 | 2 => (3, true, true),
                3 | 4 => (3, true, false),
                5 | 6 => (9, false, true),
                7 | 8 => (8, false, false),
                9 | 10 => (13, false, false),
                _ => (17, false, false),
            };
            let values = (0..list.len()).map(|place| {
                let mut v = [0f32; 4];
                let mut count = 0;
                for (k, v) in v[..if four { 4 } else { 2 }].iter_mut().enumerate() {
                    let q = (place / usize::pow(n, if four { 3 - k } else { 1 - k } as u32) % n) as i32 - if signed { n as i32 / 2 } else { 0 };
                    *v = power[q.unsigned_abs() as usize] * q.signum() as f32;
                    count += (q != 0 && !signed) as u8;
                }
                (v, count)
            });
            Book { codes: codes(list), signed, values: values.collect() }
        });
        let half = |n: usize| (0..n / 2).map(|i| (std::f64::consts::PI / n as f64 * (i as f64 + 0.5)).sin() as f32).collect::<Vec<f32>>();
        Box::new(Tables {
            scale: codes(&tables::SCALE),
            books: books.collect(),
            gain: (0..256).map(|sf| quarter(sf - 200)).collect(),
            power,
            long: [half(2048), kaiser(2048, 4.0)],
            short: [half(256), kaiser(256, 6.0)],
        })
    })
}

// ---- the transform ------------------------------------------------------------------------------------------------
/// The inverse MDCT of n/2 numbers into the middle half of its n: y[i] = sum X[k] cos(2 pi/n (i + 1/2 + n/4)(k + 1/2)), by a
/// complex transform of n/4. The halves mirror themselves: y[n/2 - 1 - i] = -y[i], y[n - 1 - i] = y[n/2 + i].
struct Imdct {
    q: usize,
    /// e^(-i pi (8 j + 1) / (4 n)), before and after.
    turn: Vec<(f32, f32)>,
    /// Each pass's factors, one pass after the other (for blocks of 8 numbers and more).
    factors: Vec<Factors>,
    order: Vec<u16>,
    re: Vec<f32>,
    im: Vec<f32>,
    wide: bool,
}

/// A pass's factors: the real parts and the imaginary ones.
type Factors = (Vec<f32>, Vec<f32>);

#[inline(always)]
fn times<const W: usize>(r: &[f32; W], i: &[f32; W], wr: &[f32], wi: &[f32]) -> [[f32; W]; 2] {
    let (wr, wi): (&[f32; W], &[f32; W]) = (wr.try_into().unwrap(), wi.try_into().unwrap());
    let mut y = [[0f32; W]; 2];
    for k in 0..W {
        y[0][k] = r[k] * wr[k] - i[k] * wi[k];
        y[1][k] = r[k] * wi[k] + i[k] * wr[k];
    }
    y
}

/// The pass that joins blocks of 4 numbers.
#[inline(always)]
fn pass(re: &mut [f32], im: &mut [f32], (wr, wi): &Factors) {
    for (r, i) in re.as_chunks_mut::<8>().0.iter_mut().zip(im.as_chunks_mut::<8>().0) {
        let part = |x: &[f32; 8], at: usize| -> [f32; 4] { std::array::from_fn(|k| x[at + k]) };
        let (ar, ai) = (part(r, 0), part(i, 0));
        let [tr, ti] = times::<4>(&part(r, 4), &part(i, 4), &wr[..4], &wi[..4]);
        for k in 0..4 {
            (r[k], r[4 + k]) = (ar[k] + tr[k], ar[k] - tr[k]);
            (i[k], i[4 + k]) = (ai[k] + ti[k], ai[k] - ti[k]);
        }
    }
}

/// Two passes at once, W numbers at a time (the first one's halves are W long or a multiple).
#[inline(always)]
fn passes<const W: usize>(re: &mut [f32], im: &mut [f32], first: &Factors, second: &Factors) {
    let h = first.0.len();
    let (w1, w2, w3) = ((&first.0[..h], &first.1[..h]), (&second.0[..h], &second.1[..h]), (&second.0[h..2 * h], &second.1[h..2 * h]));
    for (r, i) in re.chunks_exact_mut(4 * h).zip(im.chunks_exact_mut(4 * h)) {
        let mut k = 0;
        while k < h {
            let get = |x: &[f32], at: usize| -> [f32; W] { x[at..at + W].try_into().unwrap() };
            let (ar, ai) = (get(r, k), get(i, k));
            let (cr, ci) = (get(r, 2 * h + k), get(i, 2 * h + k));
            let [br, bi] = times::<W>(&get(r, h + k), &get(i, h + k), &w1.0[k..k + W], &w1.1[k..k + W]);
            let [dr, di] = times::<W>(&get(r, 3 * h + k), &get(i, 3 * h + k), &w1.0[k..k + W], &w1.1[k..k + W]);
            let add = |a: &[f32; W], b: &[f32; W]| -> [f32; W] { std::array::from_fn(|k| a[k] + b[k]) };
            let less = |a: &[f32; W], b: &[f32; W]| -> [f32; W] { std::array::from_fn(|k| a[k] - b[k]) };
            let [vr, vi] = times::<W>(&add(&cr, &dr), &add(&ci, &di), &w2.0[k..k + W], &w2.1[k..k + W]);
            let [ur, ui] = times::<W>(&less(&cr, &dr), &less(&ci, &di), &w3.0[k..k + W], &w3.1[k..k + W]);
            for (x, a, b, v, u) in [(&mut *r, &ar, &br, &vr, &ur), (&mut *i, &ai, &bi, &vi, &ui)] {
                let (sum, rest) = (add(a, b), less(a, b));
                x[k..k + W].copy_from_slice(&add(&sum, v));
                x[h + k..h + k + W].copy_from_slice(&add(&rest, u));
                x[2 * h + k..2 * h + k + W].copy_from_slice(&less(&sum, v));
                x[3 * h + k..3 * h + k + W].copy_from_slice(&less(&rest, u));
            }
            k += W;
        }
    }
}

two_ways!(run, run_wide, run_body, (t: &mut Imdct, x: &[f32], y: &mut [f32]));

#[inline(always)]
fn run_body(t: &mut Imdct, x: &[f32], y: &mut [f32]) {
    t.whole(x, y);
}

impl Imdct {
    fn new(n: usize) -> Imdct {
        use std::f64::consts::PI;
        let q = n / 4;
        let bits = q.trailing_zeros();
        let mut factors = Vec::new();
        let mut len = 8;
        while len <= q {
            let of = |k: usize| -2.0 * PI * k as f64 / len as f64;
            factors.push(((0..len / 2).map(|k| of(k).cos() as f32).collect(), (0..len / 2).map(|k| of(k).sin() as f32).collect()));
            len *= 2;
        }
        Imdct {
            q,
            turn: (0..q).map(|j| (-PI * (8 * j + 1) as f64 / (4 * n) as f64).sin_cos()).map(|(s, c)| (c as f32, s as f32)).collect(),
            factors,
            order: (0..q as u32).map(|i| (i.reverse_bits() >> (32 - bits)) as u16).collect(),
            re: vec![0.0; q],
            im: vec![0.0; q],
            wide: sbr::wide(),
        }
    }

    /// x: n/2 numbers; y: y[n/4..3n/4] of the result.
    fn run(&mut self, x: &[f32], y: &mut [f32]) {
        run(self.wide, self, x, y);
    }

    #[inline(always)]
    fn whole(&mut self, x: &[f32], y: &mut [f32]) {
        let q = self.q;
        let (x, y) = (&x[..2 * q], &mut y[..2 * q]);
        let (re, im) = (&mut self.re[..q], &mut self.im[..q]);
        for (j, (&(c, s), &at)) in self.turn.iter().zip(&self.order).enumerate() {
            let (a, b) = (x[2 * j], x[2 * q - 1 - 2 * j]);
            re[at as usize] = a * c - b * s;
            im[at as usize] = a * s + b * c;
        }
        // the first two passes together
        for (r, i) in re.as_chunks_mut::<4>().0.iter_mut().zip(im.as_chunks_mut::<4>().0.iter_mut()) {
            let (ar, ai, br, bi) = (r[0] + r[1], i[0] + i[1], r[0] - r[1], i[0] - i[1]);
            let (cr, ci, dr, di) = (r[2] + r[3], i[2] + i[3], r[2] - r[3], i[2] - i[3]);
            (r[0], i[0], r[2], i[2]) = (ar + cr, ai + ci, ar - cr, ai - ci);
            (r[1], i[1], r[3], i[3]) = (br + di, bi - dr, br - di, bi + dr);
        }
        // the others two at a time, which loads and stores every number half as often
        let odd = self.factors.len() % 2;
        if odd == 1 {
            pass(re, im, &self.factors[0]);
        }
        for two in self.factors[odd..].as_chunks::<2>().0.iter() {
            if two[0].0.len() == 4 {
                passes::<4>(re, im, &two[0], &two[1]);
            } else {
                passes::<8>(re, im, &two[0], &two[1]);
            }
        }
        // z[2 p] = Re d[p], z[n/2 - 1 - 2 p] = -Im d[p]; y[n/4 + i] = -z[n/2 - 1 - i]
        for (n, turn) in self.turn.as_chunks::<8>().0.iter().enumerate() {
            let (r, i) = (&re[8 * n..8 * n + 8], &im[8 * n..8 * n + 8]);
            let c: [f32; 8] = std::array::from_fn(|p| turn[p].0);
            let s: [f32; 8] = std::array::from_fn(|p| turn[p].1);
            let up: [f32; 8] = std::array::from_fn(|p| r[p] * s[p] + i[p] * c[p]);
            let down: [f32; 8] = std::array::from_fn(|p| i[p] * s[p] - r[p] * c[p]);
            for p in 0..8 {
                y[2 * (8 * n + p)] = up[p];
                y[2 * (q - 8 * n - p) - 1] = down[p];
            }
        }
    }
}

// ---- one channel's part of a frame --------------------------------------------------------------------------------
/// How a channel's 1,024 numbers are divided.
#[derive(Clone, Default)]
struct Layout {
    sequence: u8,
    shape: usize,
    bands: usize,
    /// The windows in each group (one group of one window but for eight short ones).
    groups: Vec<usize>,
}

const SHORT: u8 = 2;

impl Layout {
    fn read(b: &mut Bits, rate: usize) -> Result<Layout> {
        b.get(1);
        let sequence = b.get(2) as u8;
        let shape = b.get(1) as usize;
        let (bands, groups) = if sequence == SHORT {
            let bands = b.get(4) as usize;
            let same = b.get(7);
            let mut groups = vec![1];
            for i in (0..7).rev() {
                if same >> i & 1 == 1 {
                    *groups.last_mut().unwrap() += 1;
                } else {
                    groups.push(1);
                }
            }
            (bands, groups)
        } else {
            let bands = b.get(6) as usize;
            if b.get(1) == 1 {
                return Err("prediction, which AAC-LC has not");
            }
            (bands, vec![1])
        };
        let l = Layout { sequence, shape, bands, groups };
        if bands >= l.edges(rate).len() {
            return Err("more bands than the rate has");
        }
        Ok(l)
    }

    fn edges(&self, rate: usize) -> &'static [u16] {
        if self.sequence == SHORT { tables::SHORT[rate] } else { tables::LONG[rate] }
    }
}

/// A channel's codebooks and scale factors by group and band, 64 places a group.
struct Bands {
    book: [u8; 8 * 64],
    factor: [i16; 8 * 64],
}

#[derive(Clone, Copy, Default)]
struct Shaping {
    window: u8,
    /// The bands it spans, from the first to the one after the last.
    from: u8,
    to: u8,
    order: u8,
    down: bool,
    lpc: [f32; 12],
}

/// What a channel keeps from frame to frame.
struct Channel {
    spectrum: Box<[f32; FRAME]>,
    over: Box<[f32; FRAME]>,
    /// The last frame's window shape (none: this frame's own stands for it).
    shape: Option<usize>,
    shaping: Vec<Shaping>,
}

impl Channel {
    fn new() -> Channel {
        Channel { spectrum: Box::new([0.0; FRAME]), over: Box::new([0.0; FRAME]), shape: None, shaping: Vec::new() }
    }

    /// Everything but the joint stereo: the numbers times their gains.
    #[allow(clippy::too_many_arguments)]
    fn read(&mut self, t: &Tables, b: &mut Bits, rate: usize, layout: &mut Layout, shared: bool, bands: &mut Bands, noise: &mut u32) -> Result<()> {
        self.shaping.clear();
        self.spectrum.fill(0.0);
        let gain = b.get(8) as i32;
        if !shared {
            *layout = Layout::read(b, rate)?;
        }
        let l = &*layout;
        // which codebook each band has
        let step = if l.sequence == SHORT { 3 } else { 5 };
        for g in 0..l.groups.len() {
            let mut at = 0;
            while at < l.bands {
                let book = b.get(4) as u8;
                let mut n = 0;
                loop {
                    let more = b.get(step) as usize;
                    n += more;
                    if more != (1 << step) - 1 || n > l.bands {
                        break;
                    }
                }
                if book == 12 || at + n > l.bands || n == 0 || b.over() {
                    return Err("a run of bands that can't be");
                }
                bands.book[g * 64 + at..g * 64 + at + n].fill(book);
                at += n;
            }
        }
        // the scale factors: three counts, one for each kind
        let (mut loud, mut place, mut hiss) = (gain, 0, gain - 90);
        let mut first = true;
        for g in 0..l.groups.len() {
            for i in g * 64..g * 64 + l.bands {
                let mut step = || t.scale.read(b) as i32 - 60;
                bands.factor[i] = match bands.book[i] {
                    0 => 0,
                    ALONG | AGAINST => {
                        place += step();
                        place.clamp(-155, 100)
                    }
                    NOISE => {
                        hiss += if std::mem::take(&mut first) { b.get(9) as i32 - 256 } else { step() };
                        hiss.clamp(-100, 155)
                    }
                    _ => {
                        loud += step();
                        if !(0..256).contains(&loud) {
                            return Err("a scale factor out of range");
                        }
                        loud
                    }
                } as i16;
            }
        }
        let mut pulses = [(0usize, 0u32); 4];
        let mut pulsed = 0;
        if b.get(1) == 1 {
            if l.sequence == SHORT {
                return Err("pulses in short windows");
            }
            pulsed = b.get(2) as usize + 1;
            let edges = l.edges(rate);
            let mut at = *edges.get(b.get(6) as usize).ok_or("a pulse out of range")? as usize;
            for p in &mut pulses[..pulsed] {
                at += b.get(5) as usize;
                *p = (at, b.get(4));
                if at >= FRAME {
                    return Err("a pulse out of range");
                }
            }
        }
        if b.get(1) == 1 {
            self.read_shaping(b, rate, l)?;
        }
        if b.get(1) == 1 {
            return Err("gain control, which AAC-LC has not");
        }
        let edges = l.edges(rate);
        let mut window = 0;
        for (g, &many) in l.groups.iter().enumerate() {
            for i in 0..l.bands {
                let (from, to) = (edges[i] as usize, edges[i + 1] as usize);
                let book = bands.book[g * 64 + i];
                if book == 0 || book > 11 {
                    continue;
                }
                for w in window..window + many {
                    spectral(t, b, book, &mut self.spectrum[w * 128 + from..w * 128 + to]);
                }
            }
            window += many;
            if b.over() {
                return Err("the frame ends early");
            }
        }
        for &(at, more) in &pulses[..pulsed] {
            // (only a band with numbers of its own has a loudness for them)
            let band = edges.partition_point(|&e| e as usize <= at) - 1;
            if band >= l.bands || !(1..=11).contains(&bands.book[band]) {
                continue;
            }
            let v = &mut self.spectrum[at];
            let q = v.abs().powf(0.75).round() as usize + more as usize;
            *v = t.power[q.min(8191)] * if *v > 0.0 { 1.0 } else { -1.0 };
        }
        window = 0;
        for (g, &many) in l.groups.iter().enumerate() {
            for i in 0..l.bands {
                let (book, factor) = (bands.book[g * 64 + i], bands.factor[g * 64 + i]);
                for w in window..window + many {
                    let band = &mut self.spectrum[w * 128 + edges[i] as usize..w * 128 + edges[i + 1] as usize];
                    match book {
                        0 | AGAINST | ALONG => {}
                        NOISE => hush(band, factor, noise),
                        _ => band.iter_mut().for_each(|v| *v *= t.gain[factor as usize]),
                    }
                }
            }
            window += many;
        }
        Ok(())
    }

    fn read_shaping(&mut self, b: &mut Bits, rate: usize, l: &Layout) -> Result<()> {
        let short = l.sequence == SHORT;
        let all = l.edges(rate).len() - 1;
        let reach = if short { SHAPED[rate].1 } else { SHAPED[rate].0 }.min(l.bands);
        for window in 0..if short { 8 } else { 1 } {
            let filters = b.get(if short { 1 } else { 2 });
            let fine = if filters > 0 { b.get(1) } else { 0 };
            let mut to = all;
            for _ in 0..filters {
                let from = to.saturating_sub(b.get(if short { 4 } else { 6 }) as usize);
                let order = b.get(if short { 3 } else { 5 }) as usize;
                if order > 12 {
                    return Err("a noise shaping filter too long");
                }
                let mut s = Shaping { window: window as u8, from: from.min(reach) as u8, to: to.min(reach) as u8, order: order as u8, ..Default::default() };
                to = from;
                if order == 0 {
                    continue;
                }
                s.down = b.get(1) == 1;
                let bits = 3 + fine - b.get(1);
                let steps = (1 << (2 + fine)) as f64;
                for m in 0..order {
                    let c = ((b.get(bits) << (32 - bits)) as i32 >> (32 - bits)) as f64;
                    let k = (c * std::f64::consts::FRAC_PI_2 / if c >= 0.0 { steps - 0.5 } else { steps + 0.5 }).sin() as f32;
                    let old = s.lpc;
                    for i in 0..m {
                        s.lpc[i] += k * old[m - 1 - i];
                    }
                    s.lpc[m] = k;
                }
                if s.from < s.to {
                    self.shaping.push(s);
                }
            }
        }
        Ok(())
    }

    /// Whether the numbers can be sound (damage gives any, up to billions of times full volume).
    fn check(&self) -> Result<()> {
        if self.spectrum.as_chunks::<8>().0.iter().fold([0f32; 8], |s, v| std::array::from_fn(|i| s[i] + v[i] * v[i])).iter().sum::<f32>() > LOUDEST {
            return Err("louder than any sound");
        }
        Ok(())
    }

    /// Temporal noise shaping: each filter runs over its lines, up or down.
    fn shape_noise(&mut self, edges: &[u16]) {
        for s in &self.shaping {
            let at = s.window as usize * 128;
            let lines = &mut self.spectrum[at + edges[s.from as usize] as usize..at + edges[s.to as usize] as usize];
            let lpc = &s.lpc[..s.order as usize];
            let mut past = [0f32; 12];
            let mut one = |v: &mut f32| {
                for (a, p) in lpc.iter().zip(&past) {
                    *v -= a * p;
                }
                past.copy_within(0..11, 1);
                past[0] = *v;
            };
            if s.down {
                lines.iter_mut().rev().for_each(&mut one);
            } else {
                lines.iter_mut().for_each(&mut one);
            }
        }
    }

    /// The spectrum into 1,024 samples, `step` apart, and what the next frame overlaps.
    fn sound(&mut self, t: &Tables, big: &mut Imdct, small: &mut Imdct, l: &Layout, out: &mut [f32], step: usize) {
        // the middle half y of a transform of n: its first half is y[n/4 - 1 - i] mirrored with the other sign, its
        // second y[3 n/4 - 1 - i] mirrored
        let own = l.shape;
        let before = self.shape.replace(own).unwrap_or(own);
        if l.sequence == SHORT {
            // eight windows of 256, 128 apart, from 448 on
            let mut all = [0f32; 128 * 9];
            for w in 0..8 {
                let mut y = [0f32; 128];
                small.run(&self.spectrum[w * 128..w * 128 + 128], &mut y);
                y.iter_mut().for_each(|v| *v *= 8.0); // (a transform of n is worth 2 / n)
                let (rise, fall) = (&t.short[if w == 0 { before } else { own }][..128], &t.short[own][..128]);
                let to = &mut all[w * 128..w * 128 + 256];
                for i in 0..64 {
                    to[i] -= y[63 - i] * rise[i];
                    to[64 + i] += y[i] * rise[64 + i];
                    to[128 + i] += y[64 + i] * fall[127 - i];
                    to[192 + i] += y[127 - i] * fall[63 - i];
                }
            }
            for i in 0..448 {
                out[i * step] = self.over[i];
            }
            for i in 448..FRAME {
                out[i * step] = self.over[i] + all[i - 448];
            }
            self.over[..576].copy_from_slice(&all[576..]);
            self.over[576..].fill(0.0);
            return;
        }
        let mut y = [0f32; FRAME];
        big.run(&self.spectrum[..], &mut y);
        if l.sequence == 3 {
            // after short windows: nothing, then a short one's rise, then all of it
            let rise = &t.short[before][..128];
            let of = |i: usize| if i < 512 { -y[511 - i] } else { y[i - 512] };
            for i in 0..448 {
                out[i * step] = self.over[i];
            }
            for i in 0..128 {
                out[(448 + i) * step] = self.over[448 + i] + of(448 + i) * rise[i];
            }
            for i in 576..FRAME {
                out[i * step] = self.over[i] + of(i);
            }
        } else {
            let (over, rise) = (&self.over[..], &t.long[before][..FRAME]);
            for i in 0..512 {
                out[i * step] = over[i] - y[511 - i] * rise[i];
                out[(512 + i) * step] = over[512 + i] + y[i] * rise[512 + i];
            }
        }
        if l.sequence == 1 {
            let fall = &t.short[own][..128];
            let of = |i: usize| if i < 512 { y[512 + i] } else { y[1535 - i] };
            for i in 0..448 {
                self.over[i] = of(i);
            }
            for i in 0..128 {
                self.over[448 + i] = of(448 + i) * fall[127 - i];
            }
            self.over[576..].fill(0.0);
        } else {
            let fall = &t.long[own][..FRAME];
            for i in 0..512 {
                self.over[i] = y[512 + i] * fall[1023 - i];
                self.over[512 + i] = y[1023 - i] * fall[511 - i];
            }
        }
    }
}

/// A band's numbers (each to the power of 4/3, with its sign).
fn spectral(t: &Tables, b: &mut Bits, book: u8, out: &mut [f32]) {
    let k = &t.books[book as usize - 1];
    if book < 5 {
        for o in out.as_chunks_mut::<4>().0.iter_mut() {
            let (v, n) = &k.values[k.codes.read(b)];
            o.copy_from_slice(v);
            if *n > 0 {
                signs(b, *n, o);
            }
        }
        return;
    }
    for o in out.as_chunks_mut::<2>().0.iter_mut() {
        let (v, n) = &k.values[k.codes.read(b)];
        o.copy_from_slice(&v[..2]);
        if k.signed || *n == 0 {
            continue;
        }
        signs(b, *n, o);
        if book == 11 {
            for v in o {
                if v.abs() == t.power[16] {
                    // more than the table has: 4 bits and one more for each 1 before them
                    let more = b.peek().leading_ones().min(8);
                    b.skip(more + 1);
                    let q = (1 << (more + 4)) + b.get(more + 4) as usize;
                    *v = t.power[q.min(8191)].copysign(*v);
                }
            }
        }
    }
}

#[inline]
fn signs(b: &mut Bits, n: u8, out: &mut [f32]) {
    let mut s = b.get(n as u32) << (32 - n as u32);
    for v in out {
        if *v != 0.0 {
            *v = f32::from_bits(v.to_bits() ^ (s & 0x8000_0000));
            s <<= 1;
        }
    }
}

/// A band of noise as loud as its factor says (the sum of its squares is 2 to the power of half the factor).
fn hush(band: &mut [f32], factor: i16, seed: &mut u32) {
    let mut sum = 0f32;
    for v in band.iter_mut() {
        *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *v = (*seed as i32 >> 16) as f32;
        sum += *v * *v;
    }
    let by = quarter(factor as i32 - 100) / sum.sqrt().max(1.0);
    band.iter_mut().for_each(|v| *v *= by);
}

// ---- the speakers -------------------------------------------------------------------------------------------------
pub const LOW: u8 = 3;

/// One element of a program: a channel, a pair, or the low frequencies' own channel, its number, and the speakers it feeds
/// (as WAVEFORMATEXTENSIBLE's mask bits).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Element {
    pub kind: u8,
    pub tag: u8,
    pub speakers: [u32; 2],
}

const FRONT: [u32; 2] = [0x1, 0x2];
const INNER: [u32; 2] = [0x40, 0x80];
const SIDE: [u32; 2] = [0x200, 0x400];
const BACK: [u32; 2] = [0x10, 0x20];

/// The elements of channel configurations 1 to 7, 11 and 12 (none for another).
pub fn program(configuration: u32) -> Vec<Element> {
    let one = |speaker| Element { kind: 0, tag: 0, speakers: [speaker, 0] };
    let two = |tag, speakers| Element { kind: 1, tag, speakers };
    let low = Element { kind: LOW, tag: 0, speakers: [0x8, 0] };
    match configuration {
        1 => vec![one(0x4)],
        2 => vec![two(0, FRONT)],
        3 => vec![one(0x4), two(0, FRONT)],
        4 => vec![one(0x4), two(0, FRONT), Element { tag: 1, ..one(0x100) }],
        5 => vec![one(0x4), two(0, FRONT), two(1, BACK)],
        6 => vec![one(0x4), two(0, FRONT), two(1, BACK), low],
        7 | 12 => vec![one(0x4), two(0, FRONT), two(1, SIDE), two(2, BACK), low],
        11 => vec![one(0x4), two(0, FRONT), two(1, SIDE), Element { tag: 1, ..one(0x100) }, low],
        _ => Vec::new(),
    }
}

/// The elements a program config element names (from its number on, `bit` bits into `d`): None when it is cut short, or names speakers WAVE has
/// no two of.
pub fn program_at(d: &[u8], bit: u32) -> Option<Vec<Element>> {
    let mut b = Bits::new(d);
    b.skip(bit);
    read_program(&mut b)
}

fn read_program(b: &mut Bits) -> Option<Vec<Element>> {
    b.get(4 + 2 + 4);
    let counts = [b.get(4), b.get(4), b.get(4)];
    let low = b.get(2);
    b.get(3 + 4);
    for bits in [4, 4, 3] {
        // (how to mix it down)
        if b.get(1) == 1 {
            b.get(bits);
        }
    }
    let mut named = [Vec::new(), Vec::new(), Vec::new()];
    for (list, n) in named.iter_mut().zip(counts) {
        list.extend((0..n).map(|_| (b.get(1) as u8, b.get(4) as u8)));
    }
    let pairs = named.each_ref().map(|l| l.iter().filter(|e| e.0 == 1).count());
    let mut all = Vec::new();
    for (place, list) in named.iter().enumerate() {
        let mut pair = 0;
        for &(kind, tag) in list {
            let speakers = match (place, kind) {
                (0, 0) => [0x4, 0],
                (_, 0) => [0x100, 0],
                (0, _) if pairs[0] == 2 && pair == 0 => INNER,
                (0, _) => FRONT,
                (1, _) => SIDE,
                (_, _) if pairs[2] == 2 && pair == 0 => SIDE,
                _ => BACK,
            };
            pair += kind;
            all.push(Element { kind, tag, speakers });
        }
    }
    all.extend((0..low).map(|_| Element { kind: LOW, tag: b.get(4) as u8, speakers: [0x8, 0] }));
    let bits: Vec<u32> = all.iter().flat_map(|e| e.speakers).filter(|&s| s != 0).collect();
    (!b.over() && !bits.is_empty() && bits.len() <= 8 && bits.iter().fold(0, |a, s| a | s).count_ones() as usize == bits.len()).then_some(all)
}

/// The rates by index.
pub const RATES: [u32; 13] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];

/// The rate whose tables another rate uses.
pub fn rate_index(rate: u32) -> usize {
    const FROM: [u32; 12] = [92017, 75132, 55426, 46009, 37566, 27713, 23004, 18783, 13856, 11502, 9391, 7600];
    FROM.iter().position(|&f| rate >= f).unwrap_or(12)
}

// ---- the decoder --------------------------------------------------------------------------------------------------
pub struct Decoder {
    rate: usize,
    channels: usize,
    program: Vec<Element>,
    mask: u32,
    /// The elements this frame had, and the channels.
    done: [bool; 8],
    all: Vec<Channel>,
    big: Imdct,
    small: Imdct,
    bands: Box<[Bands; 2]>,
    noise: u32,
    /// SBR by element (none when the stream can't have it), whether it came, and what turns its bands into sound.
    sbr: Vec<sbr::Sbr>,
    twice: bool,
    /// The element read last, and whether it was a pair: SBR's data follows it.
    last: Option<(usize, bool)>,
    core: Vec<f32>,
    out: Vec<sbr::Synthesis>,
    /// What makes two sides from one channel, once the stream brought it.
    stereo: Option<Box<ps::Stereo>>,
    /// The rate and the channels are said: they stay.
    settled: bool,
}

impl Decoder {
    /// `rate`: the sampling rate's index; `program`: the elements each frame holds; `sbr`, `ps`: whether the stream says it
    /// has SBR and parametric stereo (at 24 kHz and below they may come unsaid).
    pub fn new(rate: usize, program: Vec<Element>, sbr: bool, ps: bool) -> Decoder {
        let bands = || Bands { book: [0; 512], factor: [0; 512] };
        let mask = program.iter().fold(0, |m, e| m | e.speakers[0] | e.speakers[1]);
        let channels = mask.count_ones() as usize;
        let after = 2 * RATES[rate.min(12)];
        let sbr = sbr && rate >= 3;
        let may = sbr || rate >= 6;
        Decoder {
            sbr: program.iter().filter(|_| may).map(|e| sbr::Sbr::new(after, 1 + (e.speakers[1] != 0) as usize)).collect(),
            twice: sbr,
            stereo: (sbr && ps && channels == 1).then(|| Box::new(ps::Stereo::new())),
            settled: false,
            last: None,
            core: Vec::new(),
            out: vec![sbr::Synthesis::new(); if may { channels } else { 0 }],
            rate: rate.min(12),
            channels,
            program,
            mask,
            done: [false; 8],
            all: (0..channels).map(|_| Channel::new()).collect(),
            big: Imdct::new(2048),
            small: Imdct::new(256),
            bands: Box::new([bands(), bands()]),
            noise: 1,
        }
    }

    /// The channels' places as WAVEFORMATEXTENSIBLE has them.
    pub fn mask(&self) -> u32 {
        if self.stereo.is_some() { 3 } else { self.mask }
    }

    /// (One becomes two with the first frame that has parametric stereo.)
    pub fn channels(&self) -> usize {
        if self.stereo.is_some() { 2 } else { self.channels }
    }

    /// The channel (in WAVE's order) of a speaker.
    fn of(&self, speaker: u32) -> usize {
        (self.mask & (speaker - 1)).count_ones() as usize
    }

    /// The next element of its kind in this frame: the one with its number, else the first not there yet.
    fn next(&self, kind: u8, tag: u8) -> Option<usize> {
        let free = |i: &usize| self.program[*i].kind == kind && !self.done[*i];
        let all = 0..self.program.len();
        all.clone().find(|i| free(i) && self.program[*i].tag == tag).or_else(|| all.clone().find(free))
    }

    /// Drops what the last frame left (a seek).
    pub fn flush(&mut self) {
        for c in &mut self.all {
            c.over.fill(0.0);
            c.shape = None;
        }
        self.sbr.iter_mut().for_each(sbr::Sbr::flush);
        self.out.iter_mut().for_each(sbr::Synthesis::flush);
        self.stereo.iter_mut().for_each(|s| s.flush());
    }

    /// Whether the next frames may still bring what doubles the rate or the channels.
    pub fn may_change(&self) -> bool {
        !self.settled && !self.sbr.is_empty() && (!self.twice || (self.channels == 1 && self.stereo.is_none()))
    }

    /// From here on the rate and the channels stay as they are: what comes later and would change them is left out. One
    /// channel with SBR whose header hasn't come yet (a radio stream joined midway) may be stereo: it plays on two.
    pub fn settle(&mut self) {
        if self.twice && self.channels == 1 && !self.sbr[0].known() {
            self.stereo.get_or_insert_with(|| Box::new(ps::Stereo::new()));
        }
        self.settled = true;
    }

    /// Whether SBR doubles the rate.
    pub fn twice(&self) -> bool {
        self.twice
    }

    /// One frame's 1,024 samples of each channel (2,048 with SBR), interleaved in WAVE's order. A channel the frame leaves out, or whose data
    /// is damaged, fades out.
    pub fn decode(&mut self, frame: &[u8], out: &mut Vec<f32>) -> usize {
        let from = out.len();
        out.resize(from + FRAME * self.channels, 0.0);
        self.done = [false; 8];
        self.last = None;
        // (damage ends the frame: what was read before it still plays)
        let _ = self.elements(&mut Bits::new(frame), &mut out[from..]);
        let quiet = Layout { bands: 0, groups: vec![1], ..Default::default() };
        for e in 0..self.program.len() {
            for speaker in self.program[e].speakers {
                if !self.done[e] && speaker != 0 {
                    let c = self.of(speaker);
                    self.all[c].spectrum.fill(0.0);
                    self.play(c, &quiet, &mut out[from..]);
                }
            }
        }
        if self.twice {
            self.double(from, out);
            return 2 * FRAME;
        }
        FRAME
    }

    /// The core's sound at twice the rate, with the high sound SBR builds.
    fn double(&mut self, from: usize, out: &mut Vec<f32>) {
        self.core.clear();
        self.core.extend_from_slice(&out[from..]);
        out.resize(from + 2 * FRAME * self.channels(), 0.0);
        let mut x = [[[0f32; 2]; 64]; sbr::SLOTS];
        let mut sound = [0f32; FRAME];
        for e in 0..self.program.len() {
            for (side, speaker) in self.program[e].speakers.into_iter().enumerate().filter(|s| s.1 != 0) {
                let c = self.of(speaker);
                sound.iter_mut().zip(self.core[c..].iter().step_by(self.channels)).for_each(|(s, v)| *s = *v);
                self.sbr[e].bands(side, &sound, &mut x);
                if let Some(s) = &mut self.stereo {
                    let mut right = [[[0f32; 2]; 64]; sbr::SLOTS];
                    let (ahead, top) = self.sbr[e].ahead(0);
                    s.apply(&mut x, ahead, top, &mut right);
                    if self.out.len() == 1 {
                        self.out.push(self.out[0].clone());
                    }
                    self.out[0].frame(&x, &mut out[from..], 2);
                    self.out[1].frame(&right, &mut out[from + 1..], 2);
                    continue;
                }
                self.out[c].frame(&x, &mut out[from + c..], self.channels);
            }
        }
    }

    fn play(&mut self, c: usize, l: &Layout, out: &mut [f32]) {
        self.all[c].sound(tables(), &mut self.big, &mut self.small, l, &mut out[c..], self.channels);
    }

    fn elements(&mut self, b: &mut Bits, out: &mut [f32]) -> Result<()> {
        loop {
            let kind = b.get(3);
            if b.over() {
                return Err("no end");
            }
            match kind {
                // one channel (3: the low frequencies' own)
                0 | 3 => {
                    let tag = b.get(4) as u8;
                    // (one channel in a stream of a pair goes to both sides)
                    let both = self.program.len() == 1 && self.program[0].kind == 1 && !self.done[0];
                    let e = if both { Some(0) } else { self.next(kind as u8, tag) }.ok_or("more channels than the stream said")?;
                    let c = self.of(self.program[e].speakers[0]);
                    let mut l = Layout::default();
                    let channel = &mut self.all[c];
                    channel.read(tables(), b, self.rate, &mut l, false, &mut self.bands[0], &mut self.noise)?;
                    channel.shape_noise(l.edges(self.rate));
                    channel.check()?;
                    self.done[e] = true;
                    self.last = Some((e, false));
                    self.play(c, &l, out);
                    if both {
                        let (a, z) = self.all.split_at_mut(1);
                        z[0].spectrum.copy_from_slice(&a[0].spectrum[..]);
                        self.play(1, &l, out);
                    }
                }
                1 => self.pair(b, out)?,
                // data that isn't sound, and room for more (HE-AAC's extension among it)
                4 => {
                    b.get(4);
                    let whole = b.get(1) == 1;
                    let mut n = b.get(8);
                    if n == 255 {
                        n += b.get(8);
                    }
                    if whole {
                        b.align();
                    }
                    b.skip(n * 8);
                }
                // the channels named again: the stream's configuration already said them
                5 => {
                    read_program(b).ok_or("channels that can't be")?;
                    b.align();
                    let n = b.get(8);
                    b.skip(n * 8);
                }
                6 => {
                    let mut n = b.get(4);
                    if n == 15 {
                        n += b.get(8).wrapping_sub(1);
                    }
                    let n = n.min(270);
                    if let (Some((e, pair)), 13 | 14) = (self.last.filter(|_| n > 0 && !self.sbr.is_empty() && (self.twice || !self.settled)), b.peek() >> 28) {
                        let mut p = b.clone();
                        let (check, end) = (p.get(4) == 14, b.at() + n as usize * 8);
                        // (stereo from one channel: only where that is all there is)
                        let (alone, stereo) = (self.channels == 1 && (self.stereo.is_some() || !self.settled), &mut self.stereo);
                        self.sbr[e].read(&mut p, end, check, pair, &mut |b, end| {
                            if alone {
                                stereo.get_or_insert_with(|| Box::new(ps::Stereo::new())).read(b, end);
                            }
                        });
                        // (from its first sign on: the header may come later)
                        self.twice = true;
                    }
                    b.skip(n * 8);
                }
                7 => return Ok(()),
                _ => return Err("an element that isn't in AAC-LC streams"),
            }
        }
    }

    fn pair(&mut self, b: &mut Bits, out: &mut [f32]) -> Result<()> {
        let t = tables();
        let tag = b.get(4) as u8;
        // (a pair in a stream of one channel is mixed)
        let one = self.channels == 1 && !self.done[0];
        let e = if one { Some(0) } else { self.next(1, tag) }.ok_or("more channels than the stream said")?;
        let at = self.of(self.program[e].speakers[0]);
        let shared = b.get(1) == 1;
        let mut l = Layout::default();
        let mut joint = 0;
        let mut used = [false; 8 * 64];
        if shared {
            l = Layout::read(b, self.rate)?;
            joint = b.get(2);
            if joint == 3 {
                return Err("a kind of joint stereo there is not");
            }
            for g in 0..l.groups.len() {
                for u in &mut used[g * 64..g * 64 + l.bands] {
                    *u = joint == 2 || (joint == 1 && b.get(1) == 1);
                }
            }
        }
        // (a pair's two speakers are neighbours in WAVE's order)
        let mut spare = one.then(Channel::new);
        let (first, rest) = self.all[at..].split_first_mut().unwrap();
        let second = spare.as_mut().unwrap_or_else(|| &mut rest[0]);
        let [one, two] = &mut *self.bands;
        let mut m = l.clone();
        first.read(t, b, self.rate, &mut l, shared, one, &mut self.noise)?;
        second.read(t, b, self.rate, &mut m, shared, two, &mut self.noise)?;
        if shared {
            let edges = l.edges(self.rate);
            let mut window = 0;
            for (g, &many) in l.groups.iter().enumerate() {
                for i in 0..l.bands {
                    let at = g * 64 + i;
                    let kind = two.book[at];
                    for w in window..window + many {
                        let lines = w * 128 + edges[i] as usize..w * 128 + edges[i + 1] as usize;
                        let (a, z) = (&mut first.spectrum[lines.clone()], &mut second.spectrum[lines]);
                        if kind == ALONG || kind == AGAINST {
                            let turned = (kind == AGAINST) != (joint == 1 && used[at]);
                            let by = quarter(-two.factor[at] as i32) * if turned { -1.0 } else { 1.0 };
                            z.iter_mut().zip(a.iter()).for_each(|(z, a)| *z = a * by);
                        } else if used[at] && kind == NOISE && one.book[at] == NOISE {
                            // the same noise on both sides, each as loud as it should be
                            let by = quarter((two.factor[at] - one.factor[at]) as i32);
                            z.iter_mut().zip(a.iter()).for_each(|(z, a)| *z = a * by);
                        } else if used[at] && kind < NOISE && one.book[at] < NOISE {
                            for (a, z) in a.iter_mut().zip(z.iter_mut()) {
                                (*a, *z) = (*a + *z, *a - *z);
                            }
                        }
                    }
                }
                window += many;
            }
        } else if (0..m.groups.len()).any(|g| two.book[g * 64..g * 64 + m.bands].iter().any(|&k| k == ALONG || k == AGAINST)) {
            return Err("intensity stereo between channels that share nothing");
        }
        first.shape_noise(l.edges(self.rate));
        second.shape_noise(m.edges(self.rate));
        first.check()?;
        second.check()?;
        if let Some(two) = spare {
            self.all[0].spectrum.iter_mut().zip(two.spectrum.iter()).for_each(|(a, b)| *a = (*a + b) / 2.0);
            self.done[e] = true;
            self.last = Some((e, true));
            self.play(0, &l, out);
            return Ok(());
        }
        self.done[e] = true;
        self.last = Some((e, true));
        self.play(at, &l, out);
        self.play(at + 1, &m, out);
        Ok(())
    }
}
