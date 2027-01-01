//! ASS drawing commands (`\p1` shapes and `\clip(drawing)`): `m` move, `n` move without closing, `l` lines,
//! `b` cubic Béziers, `s` a cubic B-spline through the points that follow (with `p` extending it and `c` closing
//! it). Coordinates are kept as written (y down); the caller scales and places them.

use typeport::outline::{Point, Segment};

/// The path of a drawing in its own units (y down). Junk tokens are skipped; a command missing numbers ends.
pub fn parse(cmds: &str) -> Vec<Segment> {
    let mut out = Vec::new();
    let mut cmd = ' ';
    let mut nums: Vec<f32> = Vec::new();
    let mut open = false;
    let mut spline: Vec<Point> = Vec::new();
    let mut at = Point { x: 0.0, y: 0.0 };
    let pt = |x: f32, y: f32| Point { x, y };
    // B-spline control points -> Bézier pieces (uniform cubic B-spline, one piece per four points)
    let flush_spline = |spline: &mut Vec<Point>, out: &mut Vec<Segment>, closed: bool| {
        if spline.len() < 3 {
            spline.clear();
            return;
        }
        let mut p = spline.clone();
        if closed {
            p.extend_from_slice(&spline[..3]);
        }
        for w in p.windows(4) {
            let [a, b, c, d] = [w[0], w[1], w[2], w[3]];
            let mix = |k: [f32; 4]| pt((k[0] * a.x + k[1] * b.x + k[2] * c.x + k[3] * d.x) / 6.0,
                                       (k[0] * a.y + k[1] * b.y + k[2] * c.y + k[3] * d.y) / 6.0);
            let start = mix([1.0, 4.0, 1.0, 0.0]);
            if out.is_empty() || matches!(out.last(), Some(Segment::Close)) {
                out.push(Segment::Move(start));
            } else {
                out.push(Segment::Line(start));
            }
            out.push(Segment::Cubic(mix([0.0, 4.0, 2.0, 0.0]), mix([0.0, 2.0, 4.0, 0.0]), mix([0.0, 1.0, 4.0, 1.0])));
        }
        spline.clear();
    };
    let tokens = cmds.split(|c: char| c.is_whitespace() || c == ',').filter(|t| !t.is_empty());
    for tok in tokens.chain(std::iter::once("\0")) {
        let letter = tok.chars().next().filter(|c| c.is_ascii_alphabetic() || *c == '\0');
        if let Some(l) = letter {
            if tok.len() == 1 {
                if matches!(cmd, 's' | 'p') && !matches!(l, 'p') {
                    flush_spline(&mut spline, &mut out, l == 'c');
                }
                cmd = l.to_ascii_lowercase();
                nums.clear();
                if cmd == 's' {
                    spline.push(at);
                }
                continue;
            }
        }
        let Ok(v) = tok.parse::<f32>() else { continue };
        if !v.is_finite() {
            continue;
        }
        nums.push(v);
        match cmd {
            'm' | 'n' if nums.len() == 2 => {
                if open && cmd == 'm' {
                    out.push(Segment::Close);
                }
                at = pt(nums[0], nums[1]);
                out.push(Segment::Move(at));
                open = true;
                nums.clear();
            }
            'l' if nums.len() == 2 => {
                at = pt(nums[0], nums[1]);
                if !open {
                    out.push(Segment::Move(pt(0.0, 0.0)));
                    open = true;
                }
                out.push(Segment::Line(at));
                nums.clear();
            }
            'b' if nums.len() == 6 => {
                if !open {
                    out.push(Segment::Move(pt(0.0, 0.0)));
                    open = true;
                }
                at = pt(nums[4], nums[5]);
                out.push(Segment::Cubic(pt(nums[0], nums[1]), pt(nums[2], nums[3]), at));
                nums.clear();
            }
            's' | 'p' if nums.len() == 2 => {
                at = pt(nums[0], nums[1]);
                spline.push(at);
                nums.clear();
            }
            _ => {}
        }
    }
    if open && !matches!(out.last(), Some(Segment::Close)) {
        out.push(Segment::Close);
    }
    out
}

/// Every point of `path` through `f`.
pub fn map(path: &[Segment], f: impl Fn(Point) -> Point) -> Vec<Segment> {
    path.iter().map(|s| match *s {
        Segment::Move(a) => Segment::Move(f(a)),
        Segment::Line(a) => Segment::Line(f(a)),
        Segment::Quad(a, b) => Segment::Quad(f(a), f(b)),
        Segment::Cubic(a, b, c) => Segment::Cubic(f(a), f(b), f(c)),
        other => other,
    }).collect()
}

/// The box of the path's points, controls included (x0, y0, x1, y1); None when empty.
pub fn bounds(path: &[Segment]) -> Option<[f32; 4]> {
    let mut b: Option<[f32; 4]> = None;
    let mut take = |p: &Point| {
        b = Some(b.map_or([p.x, p.y, p.x, p.y], |b| [b[0].min(p.x), b[1].min(p.y), b[2].max(p.x), b[3].max(p.y)]));
    };
    for s in path {
        match s {
            Segment::Move(a) | Segment::Line(a) => take(a),
            Segment::Quad(a, c) => {
                take(a);
                take(c)
            }
            Segment::Cubic(a, c, d) => {
                take(a);
                take(c);
                take(d)
            }
            _ => {}
        }
    }
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_become_a_path() {
        let p = parse("m 0 0 l 200 0 200 100 0 100");
        assert_eq!(p.len(), 5);
        assert_eq!(bounds(&p), Some([0.0, 0.0, 200.0, 100.0]));
        let b = parse("m 0 0 b 100 -100 300 -100 400 0 l 200 300");
        assert!(matches!(b[1], Segment::Cubic(..)));
        assert_eq!(bounds(&b), Some([0.0, -100.0, 400.0, 300.0]));
        // two contours: the first is closed before the second starts
        let two = parse("m 0 0 l 10 0 10 10 m 20 20 l 30 20 30 30");
        assert_eq!(two.iter().filter(|s| matches!(s, Segment::Close)).count(), 2);
        // a spline gives curves; junk is skipped; nothing gives nothing
        assert!(parse("m 0 0 s 100 0 100 100 0 100 c").iter().any(|s| matches!(s, Segment::Cubic(..))));
        assert_eq!(bounds(&parse("m 0 0 x l 5 5 q")), Some([0.0, 0.0, 5.0, 5.0]));
        assert!(parse("").is_empty() && parse("l").is_empty());
    }
}
