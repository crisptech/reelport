//! Which of a frame's two fields has the upper lines, told from the pictures themselves. Capture cards marked their Motion
//! JPEG both ways round (players read the mark differently), and wrongly placed fields make every edge jagged.
//!
//! In a part of the picture that stands still, line i of the second field lies between lines i and i + 1 of the first
//! when the first has the upper lines, between i - 1 and i when it has the lower ones: it is more like line i + 1 or more
//! like i - 1. Parts that move say nothing (a picture going up by lines looks like the other order), so only blocks
//! that are the same in the next frame are asked.

/// A block: 16 samples wide, 8 lines of a field high.
const WIDE: usize = 16;
const HIGH: usize = 8;

/// A field's lines: every other row of a woven plane.
#[derive(Clone, Copy)]
pub struct Field<'a> {
    pub data: &'a [u8],
    pub pitch: usize,
    /// The first line's row (0 or 1).
    pub first: usize,
}

impl<'a> Field<'a> {
    /// A woven plane's upper and lower field.
    pub fn both(data: &'a [u8], pitch: usize) -> [Field<'a>; 2] {
        [0, 1].map(|first| Field { data, pitch, first })
    }

    fn line(&self, i: usize, at: usize) -> &'a [u8] {
        let from = (2 * i + self.first) * self.pitch + at;
        &self.data[from..from + WIDE]
    }
}

fn apart(a: &[u8], b: &[u8]) -> u64 {
    a.iter().zip(b).map(|(a, b)| u64::from(a.abs_diff(*b))).sum()
}

/// The blocks asked so far and what they said.
#[derive(Clone, Copy, Debug, Default)]
pub struct Votes {
    /// How much nearer the second field's lines were to the first's next ones than to its last ones.
    lean: i64,
    /// All differences the lean was taken from.
    weight: u64,
    blocks: usize,
    still: usize,
}

impl Votes {
    /// Asks a frame (its first and its second field) with the frame after it; the picture is `width` x `lines` a field.
    pub fn add(&mut self, now: [Field; 2], after: [Field; 2], width: usize, lines: usize) {
        let ([a, b], [c, d]) = (now, after);
        for top in (1..lines.saturating_sub(HIGH)).step_by(HIGH) {
            for at in (0..(width + 1).saturating_sub(WIDE)).step_by(WIDE) {
                let (mut moved, mut detail, mut above, mut below) = (0, 0, 0, 0);
                for i in top..top + HIGH {
                    let (last, next, second) = (a.line(i - 1, at), a.line(i + 1, at), b.line(i, at));
                    moved += apart(a.line(i, at), c.line(i, at)) + apart(second, d.line(i, at));
                    detail += apart(last, next);
                    above += apart(second, last);
                    below += apart(second, next);
                }
                self.blocks += 1;
                if 2 * moved < detail {
                    self.still += 1;
                    self.lean += above as i64 - below as i64;
                    self.weight += above + below;
                }
            }
        }
    }

    /// Whether the first field has the upper lines; None when too little stood still to say.
    pub fn first_on_top(&self) -> Option<bool> {
        let sure = self.still * 25 >= self.blocks && self.lean.unsigned_abs() * 33 > self.weight;
        (sure && self.still > 0).then_some(self.lean > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const W: usize = 160;
    const H: usize = 128;

    /// A smooth pattern of shapes at line `y` (halves are between lines).
    fn film(x: usize, y: f64) -> f64 {
        128.0 + 60.0 * ((x as f64) * 0.11 + y * 0.23).sin() + 40.0 * (y * 0.41 - (x as f64) * 0.05).cos()
    }

    /// Frame k of a film going up by `speed` lines a field, woven with the first field on top or not, with `noise`.
    fn frame(k: usize, top: bool, speed: f64, noise: u32) -> Vec<u8> {
        let mut seed = 7 + k as u32 * 977;
        let mut out = vec![0u8; W * H];
        for y in 0..H {
            let second = (y % 2 == 0) != top;
            let time = (2 * k + usize::from(second)) as f64;
            for x in 0..W {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let grain = if noise == 0 { 0.0 } else { f64::from((seed >> 16) % (2 * noise + 1)) - f64::from(noise) };
                out[y * W + x] = (film(x, y as f64 + time * speed) + grain).clamp(0.0, 255.0) as u8;
            }
        }
        out
    }

    fn said(top: bool, speed: f64, noise: u32) -> Option<bool> {
        let frames: Vec<_> = (0..4).map(|k| frame(k, top, speed, noise)).collect();
        // the first field in time is the one on top, or the other
        let of = |f: usize| [usize::from(!top), usize::from(top)].map(|first| Field { data: &frames[f], pitch: W, first });
        let mut v = Votes::default();
        for k in 0..3 {
            v.add(of(k), of(k + 1), W, H / 2);
        }
        v.first_on_top()
    }

    #[test]
    fn a_still_picture_tells_which_field_is_on_top() {
        for noise in [0, 4, 8] {
            assert_eq!((said(true, 0.0, noise), said(false, 0.0, noise)), (Some(true), Some(false)), "noise {noise}");
        }
    }

    #[test]
    fn a_picture_going_up_or_down_says_nothing_wrong() {
        for speed in [-5.0, -3.0, -2.0, 1.0, 2.0, 3.0, 5.0, 7.5] {
            for top in [true, false] {
                assert_ne!(said(top, speed, 0), Some(!top), "{speed} lines a field, first on top: {top}");
            }
        }
    }

    #[test]
    fn flat_and_tiny_pictures_say_nothing() {
        let flat = vec![90u8; W * H];
        let f = |first| Field { data: &flat, pitch: W, first };
        let mut v = Votes::default();
        v.add([f(0), f(1)], [f(0), f(1)], W, H / 2);
        assert_eq!(v.first_on_top(), None);
        for (w, h) in [(0, 0), (15, 9), (16, 8), (16, 1)] {
            let mut v = Votes::default();
            v.add([f(0), f(1)], [f(0), f(1)], w, h);
            assert_eq!(v.first_on_top(), None);
        }
    }
}
