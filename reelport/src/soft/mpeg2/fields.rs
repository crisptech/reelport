//! What is shown of a decoded frame, as planar 4:2:0: a progressive frame as it is, an interlaced one a field at a time
//! with the lines between made up. Such a line is taken from the fields just before and after it, which have it, as far
//! as nothing moves there, and from the lines above and below, along the edge they show, as far as something does: the
//! guess from the lines is held to the guess from the fields, give or take what changed between them. (4:2:2 colour
//! is brought to 4:2:0 by the mean of two lines, whose place that is.)

/// A frame's planes (Y, Cb, Cr), whole macroblocks.
pub type Planes<'a> = [&'a [u8]; 3];

/// The planes' sizes, and the part that is shown (from the top left).
#[derive(Clone, Copy, Debug)]
pub struct Shape {
    pub width: usize,
    pub height: usize,
    pub chroma_height: usize,
    pub visible: (usize, usize),
}

/// Samples kept around a row, so that edges can be followed to its ends.
const BORDER: usize = 4;

/// Two rows as far apart as can be, as long as the widest picture.
static DARK: [u8; 16384] = [0; 16384];
static LIGHT: [u8; 16384] = [255; 16384];

#[derive(Default)]
pub struct Out {
    /// The picture: `width` by `height` of Y, then Cb and Cr of half that, rounded up.
    pub data: Vec<u8>,
    pub width: usize,
    pub height: usize,
    /// One plane before it goes to `data` (4:2:2 colour).
    tall: Vec<u8>,
    rows: [Vec<u8>; 2],
    room: Room,
}

/// The rows a line is made up from: above and below it in the field shown (for luminance with BORDER samples more at both
/// ends); the line itself in the fields before and after; and above and below it in the frames before and after.
struct Around<'a> {
    up: &'a [u8],
    down: &'a [u8],
    before: &'a [u8],
    after: &'a [u8],
    before_up: &'a [u8],
    before_down: &'a [u8],
    after_up: &'a [u8],
    after_down: &'a [u8],
}

/// Room for a row's guess from the lines above and below and how unlike they are there; the same along the two slopes
/// being tried; and the lines' difference, sample by sample.
#[derive(Default)]
struct Room {
    guess: Vec<i16>,
    best: Vec<i16>,
    means: [Vec<i16>; 2],
    unlike: [Vec<i16>; 2],
    apart: Vec<u8>,
}

// The passes below do one small thing to a whole row each, with every row an argument of its own: the compiler takes
// arguments as apart from each other, and only so does it work on many samples at a time.

/// The mean of the lines `u` and `v`.
#[inline(always)]
fn mean(to: &mut [i16], u: &[u8], v: &[u8]) {
    for ((o, &u), &v) in to.iter_mut().zip(u).zip(v) {
        *o = (u as i16 + v as i16 + 1) >> 1;
    }
}

/// How unlike the lines `u` and `v` are, three samples wide (both begin a sample before the row and end one after it).
#[inline(always)]
fn unlike(to: &mut [i16], apart: &mut [u8], u: &[u8], v: &[u8]) {
    for ((o, &u), &v) in apart.iter_mut().zip(u).zip(v) {
        *o = u.abs_diff(v);
    }
    for (((o, &a), &b), &c) in to.iter_mut().zip(&apart[..]).zip(&apart[1..]).zip(&apart[2..]) {
        *o = a as i16 + b as i16 + c as i16;
    }
}

/// One side's two slopes tried against the best so far: one sample (`near`, and how `unlike` the lines are there: `one`),
/// and two (`far`, `two`), tried only where one is better already.
#[inline(always)]
fn slope(guess: &mut [i16], best: &mut [i16], near: &[i16], one: &[i16], far: &[i16], two: &[i16]) {
    let n = guess.len();
    let (best, near, one, far, two) = (&mut best[..n], &near[..n], &one[..n], &far[..n], &two[..n]);
    for x in 0..n {
        // (all read whether they are needed or not: a loop without branches)
        let (g, b, near, one, far, two) = (guess[x], best[x], near[x], one[x], far[x], two[x]);
        let side = if two < one { far } else { near };
        guess[x] = if one < b { side } else { g };
        best[x] = if one < b { one.min(two) } else { b };
    }
}

/// The guess from the lines above and below along the edge they show: of straight down, one and two samples to either
/// side, the slope along which they are the least unlike. Straight down wins a draw.
#[inline(always)]
fn along_edges(r: &mut Room, up: &[u8], down: &[u8], n: usize) {
    let Room { guess, best, means, unlike: costs, apart } = r;
    // the line above from sample `p` on and the one below from `q`, `more` samples
    let part = |p: usize, q: usize, more: usize| (&up[p..][..more], &down[q..][..more]);
    for v in [&mut *guess, &mut *best].into_iter().chain(means.iter_mut()).chain(costs.iter_mut()) {
        v.resize(n, 0);
    }
    apart.resize(n + 2, 0);
    let (u, v) = part(BORDER, BORDER, n);
    mean(guess, u, v);
    let (u, v) = part(BORDER - 1, BORDER - 1, n + 2);
    unlike(best, apart, u, v);
    for back in [true, false] {
        for k in [1, 2] {
            let (p, q) = if back { (BORDER - k, BORDER + k) } else { (BORDER + k, BORDER - k) };
            let (u, v) = part(p, q, n);
            mean(&mut means[k - 1], u, v);
            let (u, v) = part(p - 1, q - 1, n + 2);
            unlike(&mut costs[k - 1], apart, u, v);
        }
        slope(guess, best, &means[0], &costs[0], &means[1], &costs[1]);
    }
}

/// The line `out` from the lines around it. `edges`: along the edges the lines above and below show (luminance).
#[inline(always)]
fn made_up(out: &mut [u8], a: &Around, edges: bool, r: &mut Room) {
    let n = out.len();
    let mut skip = 0;
    if edges {
        along_edges(r, a.up, a.down, n);
        skip = BORDER;
    } else {
        r.guess.resize(n, 0);
        mean(&mut r.guess, &a.up[..n], &a.down[..n]);
    }
    let (up, down) = (&a.up[skip..][..n], &a.down[skip..][..n]);
    let (before, after) = (&a.before[..n], &a.after[..n]);
    let (bu, bd, au, ad) = (&a.before_up[..n], &a.before_down[..n], &a.after_up[..n], &a.after_down[..n]);
    let guess = &r.guess[..n];
    let apart = |p: u8, q: u8| p.abs_diff(q) as i16;
    for i in 0..n {
        // what changed here from a field before to a field after, and in the lines beside
        let still = (before[i] as i16 + after[i] as i16 + 1) >> 1;
        let d = (apart(before[i], after[i]) + 1) >> 1;
        let e = (apart(bu[i], up[i]) + apart(bd[i], down[i]) + 1) >> 1;
        let f = (apart(au[i], up[i]) + apart(ad[i], down[i]) + 1) >> 1;
        let d = d.max(e).max(f);
        // (between two samples or their mean and at most their distance off it: `min` and `max`, as `clamp` may panic)
        out[i] = guess[i].max(still - d).min(still + d).clamp(0, 255) as u8;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn made_up_avx2(out: &mut [u8], a: &Around, edges: bool, r: &mut Room) {
    made_up(out, a, edges, r)
}

fn line(out: &mut [u8], a: &Around, edges: bool, r: &mut Room) {
    #[cfg(target_arch = "x86_64")]
    if super::super::simd::current() == 3 {
        // SAFETY: the processor has AVX2 (level 3 is only given where it was found)
        return unsafe { made_up_avx2(out, a, edges, r) };
    }
    made_up(out, a, edges, r)
}

/// Row `r` with its ends repeated BORDER samples on.
fn bordered(to: &mut Vec<u8>, r: &[u8]) {
    let w = r.len();
    to.clear();
    to.resize(BORDER, r[0]);
    to.extend_from_slice(r);
    to.resize(w + 2 * BORDER, r[w - 1]);
}

impl Out {
    fn start(&mut self, s: &Shape) -> [(usize, usize, usize, usize); 3] {
        let (w, h) = s.visible;
        (self.width, self.height) = (w, h);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        self.data.resize(w * h + 2 * cw * ch, 0);
        // of each plane: its width shown, the rows shown of the frame's, the frame's row length, its place in `data`
        let rows = if s.chroma_height == s.height { h } else { ch };
        [(w, h, s.width, 0), (cw, rows, s.width / 2, w * h), (cw, rows, s.width / 2, w * h + cw * ch)]
    }

    /// A frame as it is.
    pub fn whole(&mut self, s: &Shape, now: Planes) {
        for (i, (w, h, stride, at)) in self.start(s).into_iter().enumerate() {
            let half = i > 0 && s.chroma_height == s.height;
            if half {
                let to = &mut self.data[at..at + w * h.div_ceil(2)];
                halve(to, w, h, |y| &now[i][y * stride..][..w]);
            } else {
                for (to, from) in self.data[at..at + w * h].chunks_exact_mut(w).zip(now[i].chunks_exact(stride)) {
                    to.copy_from_slice(&from[..w]);
                }
            }
        }
    }

    /// One field of `now` (`top`: its even lines; `first`: the one of the two that comes first) with the lines between
    /// made up, helped by the frames shown before and after it where there are any.
    pub fn field<'a>(&mut self, s: &Shape, past: Option<Planes<'a>>, now: Planes<'a>, next: Option<Planes<'a>>, top: bool, first: bool) {
        for (i, (w, h, stride, at)) in self.start(s).into_iter().enumerate() {
            let half = i > 0 && s.chroma_height == s.height;
            // the fields around the one shown: the other field of this frame, and of the one before or after it
            let (before, after) = if first { (past, Some(now)) } else { (Some(now), next) };
            let mut to = if half { std::mem::take(&mut self.tall) } else { Vec::new() };
            if half {
                to.resize(w * h, 0);
            }
            let out = if half { &mut to[..] } else { &mut self.data[at..at + w * h] };
            let (rows, room) = (&mut self.rows, &mut self.room);
            // (an odd last row of the field may lie below what is shown: rows of the frame, not of the part shown)
            let all = if i == 0 { s.height } else { s.chroma_height };
            for (y, o) in out.chunks_exact_mut(w).enumerate() {
                if (y & 1 == 0) == top {
                    o.copy_from_slice(&now[i][y * stride..][..w]);
                    continue;
                }
                let over = if y > 0 { y - 1 } else { y + 1 };
                let under = if y + 1 < all { y + 1 } else { y - 1 };
                let row = |f: &Planes<'a>, y: usize| -> &'a [u8] { &f[i][y * stride..][..w] };
                let (u, d) = (row(&now, over), row(&now, under));
                // the same field a frame before and a frame after
                let beside = |f: Option<Planes<'a>>| f.map_or((u, d), |f| (row(&f, over), row(&f, under)));
                let ((bu, bd), (au, ad)) = match (before, after) {
                    (Some(_), Some(_)) => (beside(past), beside(next)),
                    _ => ((u, d), (u, d)),
                };
                let (b, a) = match (before, after) {
                    (Some(b), Some(a)) => (row(&b, y), row(&a, y)),
                    // nothing to tell what moves: from the lines alone
                    _ => (&DARK[..w], &LIGHT[..w]),
                };
                let (mut up, mut down) = (u, d);
                if i == 0 {
                    bordered(&mut rows[0], u);
                    bordered(&mut rows[1], d);
                    (up, down) = (&rows[0], &rows[1]);
                }
                line(o, &Around { up, down, before: b, after: a, before_up: bu, before_down: bd, after_up: au, after_down: ad }, i == 0, room);
            }
            if half {
                halve(&mut self.data[at..at + w * h.div_ceil(2)], w, h, |y| &to[y * w..][..w]);
                self.tall = to;
            }
        }
    }
}

/// `h` rows brought to half as many (rounded up): the mean of each two.
fn halve<'a>(to: &mut [u8], w: usize, h: usize, row: impl Fn(usize) -> &'a [u8]) {
    for (y, o) in to.chunks_exact_mut(w).enumerate() {
        let (a, b) = (row(2 * y), row((2 * y + 1).min(h - 1)));
        for ((o, &a), &b) in o.iter_mut().zip(a).zip(b) {
            *o = ((a as u16 + b as u16 + 1) >> 1) as u8;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rule for one sample of a made-up line, said plainly (`x` counts from the first of BORDER samples more).
    fn plainly(a: &Around, edges: bool, x: usize) -> u8 {
        let i = if edges { x + BORDER } else { x };
        let (up, down) = (|k: isize| a.up[i.wrapping_add_signed(k)] as i32, |k: isize| a.down[i.wrapping_add_signed(k)] as i32);
        // (of slopes that are as good, the first: straight down, then one side's, then the other's)
        let mut guess = (up(0) + down(0) + 1) >> 1;
        if edges {
            let unlike = |k: isize| (-1..=1).map(|t| (up(k + t) - down(-k + t)).abs()).sum::<i32>();
            let mut best = unlike(0);
            for side in [-1, 1] {
                if unlike(side) < best {
                    let k = if unlike(2 * side) < unlike(side) { 2 * side } else { side };
                    (guess, best) = ((up(k) + down(-k) + 1) >> 1, unlike(k));
                }
            }
        }
        let of = |r: &[u8]| r[x] as i32;
        let still = (of(a.before) + of(a.after) + 1) >> 1;
        let moved = [
            ((of(a.before) - of(a.after)).abs() + 1) >> 1,
            ((of(a.before_up) - up(0)).abs() + (of(a.before_down) - down(0)).abs() + 1) >> 1,
            ((of(a.after_up) - up(0)).abs() + (of(a.after_down) - down(0)).abs() + 1) >> 1,
        ];
        let most = moved.into_iter().max().unwrap();
        guess.clamp(still - most, still + most).clamp(0, 255) as u8
    }

    #[test]
    fn a_line_made_many_samples_at_a_time_follows_the_rule_for_one() {
        let mut z = 7u32;
        let mut room = Room::default();
        let mut seen = 0;
        for case in 0..600 {
            let edges = case % 3 > 0;
            let n = 1 + case % 77;
            // rows of soft slopes, of noise a little apart, and of noise with everything in it
            let spread = [4u32, 24, 256][case / 3 % 3];
            let mut row = |more: usize| -> Vec<u8> {
                let mut v = 0u32;
                let mut next = || {
                    z = z.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    v = if spread == 256 { z >> 24 } else { (v + (z >> 24) % spread) % 256 };
                    v as u8
                };
                (0..n + more).map(|_| next()).collect()
            };
            let more = if edges { 2 * BORDER } else { 0 };
            let r: Vec<Vec<u8>> = (0..8).map(|k| row(if k < 2 { more } else { 0 })).collect();
            let a = Around { up: &r[0], down: &r[1], before: &r[2], after: &r[3], before_up: &r[4], before_down: &r[5], after_up: &r[6], after_down: &r[7] };
            let want: Vec<u8> = (0..n).map(|x| plainly(&a, edges, x)).collect();
            let mut got = vec![0; n];
            made_up(&mut got, &a, edges, &mut room);
            assert_eq!(got, want, "{n} samples, edges {edges}, spread {spread}");
            line(&mut got, &a, edges, &mut room);
            assert_eq!(got, want, "as built for this processor: {n} samples, edges {edges}, spread {spread}");
            // (some of them along an edge, or this proves little)
            seen += (0..n).filter(|&x| edges && want[x] != plainly(&Around { up: &r[0][BORDER..], down: &r[1][BORDER..], ..a }, false, x)).count();
        }
        assert!(seen > 1000, "{seen}");
    }

    const W: usize = 48;
    const H: usize = 32;

    /// A picture whose samples are `f(x, y)`, grey.
    fn made(f: impl Fn(i32, i32) -> i32) -> [Vec<u8>; 3] {
        let y = (0..W * H).map(|i| f((i % W) as i32, (i / W) as i32).clamp(0, 255) as u8).collect();
        [y, vec![128; W * H / 4], vec![128; W * H / 4]]
    }
    fn planes(p: &[Vec<u8>; 3]) -> Planes<'_> {
        [&p[0], &p[1], &p[2]]
    }
    const SHAPE: Shape = Shape { width: W, height: H, chroma_height: H / 2, visible: (W, H) };

    /// Two pictures of a frame's two times as one interlaced frame, the even lines from the first.
    fn woven(a: &[Vec<u8>; 3], b: &[Vec<u8>; 3]) -> [Vec<u8>; 3] {
        let mut o = a.clone();
        for y in (1..H).step_by(2) {
            o[0][y * W..][..W].copy_from_slice(&b[0][y * W..][..W]);
        }
        o
    }

    #[test]
    fn what_stands_still_keeps_every_line_and_what_moves_is_not_combed() {
        // thin level lines that stand still come out as they are, from either field
        let still = made(|x, y| if y % 4 == 1 { 220 } else { 40 + x });
        let mut o = Out::default();
        for (top, first) in [(true, true), (false, false), (false, true), (true, false)] {
            o.field(&SHAPE, Some(planes(&still)), planes(&still), Some(planes(&still)), top, first);
            assert_eq!(o.data[..W * H], still[0][..], "{top} {first}");
        }
        // a bar that moves by 6 samples a field: each field's lines all show it at that field's place
        let bar = |t: i32| made(move |x, _| if (8 + 6 * t..14 + 6 * t).contains(&x) { 200 } else { 50 });
        let frames: Vec<_> = (0..3).map(|f| woven(&bar(2 * f), &bar(2 * f + 1))).collect();
        for first in [true, false] {
            o.field(&SHAPE, Some(planes(&frames[0])), planes(&frames[1]), Some(planes(&frames[2])), first, first);
            assert_eq!(o.data[..W * H], bar(if first { 2 } else { 3 })[0][..], "{first}");
        }
        // (woven it would be combed)
        assert_ne!(frames[1][0], bar(2)[0]);
    }

    #[test]
    fn a_slanted_edge_is_followed_and_a_first_frame_needs_no_others() {
        // an edge that moves 2 samples a line, seen in one field only
        let edge = made(|x, y| if x > 2 * y - 8 { 210 } else { 30 });
        let mut o = Out::default();
        o.field(&SHAPE, None, planes(&edge), None, true, true);
        let far = |out: &[u8]| -> u32 { out.iter().zip(&edge[0]).map(|(a, b)| a.abs_diff(*b) as u32).sum() };
        let followed = far(&o.data[..W * H]);
        // the mean of the lines above and below, for comparison
        let mean: u32 = (1..H - 1).step_by(2).map(|y| (0..W).map(|x| (((edge[0][(y - 1) * W + x] as u32 + edge[0][(y + 1) * W + x] as u32).div_ceil(2)) as i32 - edge[0][y * W + x] as i32).unsigned_abs()).sum::<u32>()).sum();
        assert!(followed * 3 < mean, "{followed} {mean}");
    }

    #[test]
    fn tall_colour_is_the_mean_of_two_lines_and_odd_sizes_fit() {
        let s = Shape { width: W, height: H, chroma_height: H, visible: (W - 1, H - 1) };
        let y = vec![90u8; W * H];
        let c: Vec<u8> = (0..W / 2 * H).map(|i| (10 * (i / (W / 2))).min(255) as u8).collect();
        let mut o = Out::default();
        o.whole(&s, [&y, &c, &c]);
        let (w, h, cw, ch) = (W - 1, H - 1, W / 2, H / 2);
        assert_eq!(o.data.len(), w * h + 2 * cw * ch);
        assert_eq!((o.data[w * h], o.data[w * h + cw], o.data[w * h + cw * ch]), (5, 25, 5));
        // the last row stands alone
        assert_eq!(o.data[w * h + cw * (ch - 1)], c[W / 2 * (h - 1)]);
        o.field(&s, None, [&y, &c, &c], None, false, true);
        assert_eq!(o.data.len(), w * h + 2 * cw * ch);
    }
}
