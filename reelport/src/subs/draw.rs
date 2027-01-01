//! Drawing laid-out ASS events over a video picture (M11 stage 11e, step 3): each run's glyphs are rasterised by
//! typeport into one coverage bitmap; the border is that coverage grown by the border width, the shadow is the
//! border (or the fill when there is none) moved by the shadow offset; shadow, border and fill are then blended
//! over the picture in that order with their colours and alphas, as libass does.

use super::ass::Script;
use std::collections::HashMap;
use super::layout::{self, ClipShape, Fonts, Layout};
use super::tags::Karaoke;
use typeport::effects;
use typeport::outline::{Outline, Point, Segment};
use typeport::raster::{self, Bitmap};

/// What a renderer keeps from one picture to the next: its fonts, and how far each event on screen was moved
/// to keep clear of the others (libass keeps a line where it first appeared, so lines never jump).
#[derive(Default)]
pub struct Renderer {
    pub fonts: Fonts,
    shifts: HashMap<usize, f64>,
}

/// Whether two boxes (left, top, right, bottom) overlap.
fn overlap(a: &[f64; 4], b: &[f64; 4]) -> bool {
    a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
}

/// What events are drawn onto: a picture (RGB, 3 bytes a pixel) or an overlay for the graphics card to lay over
/// one (premultiplied BGRA, 4 bytes a pixel, clear where nothing is drawn). Drawing an overlay and laying it over
/// a picture gives the picture drawing on it directly would, within 2 levels (8-bit rounding through the layers).
pub struct Canvas<'a> {
    pub px: &'a mut [u8],
    pub w: usize,
    pub h: usize,
    pub overlay: bool,
    /// The box drawn into so far (left, top, right, bottom), None while nothing is.
    pub touched: Option<[i32; 4]>,
}

impl<'a> Canvas<'a> {
    pub fn rgb(px: &'a mut [u8], w: usize, h: usize) -> Canvas<'a> {
        Canvas { px, w, h, overlay: false, touched: None }
    }

    pub fn overlay(px: &'a mut [u8], w: usize, h: usize) -> Canvas<'a> {
        Canvas { px, w, h, overlay: true, touched: None }
    }

    pub fn touch(&mut self, b: [i32; 4]) {
        self.touched = Some(match self.touched {
            Some(t) => [t[0].min(b[0]), t[1].min(b[1]), t[2].max(b[2]), t[3].max(b[3])],
            None => b,
        });
    }
}

/// Draws every event of `script` showing at `t_ms` over `rgb` (`w` x `h`, 3 bytes a pixel), lowest layer first.
/// Events without \pos or \move that would overlap others in their layer are moved clear: up for bottom-aligned
/// lines, down for the rest; events already on screen keep their place and newcomers move around them.
pub fn draw_frame(r: &mut Renderer, script: &Script, t_ms: f64, rgb: &mut [u8], w: usize, h: usize) {
    draw_on(r, script, t_ms, &mut Canvas::rgb(rgb, w, h));
}

/// draw_frame onto any canvas.
pub fn draw_on(r: &mut Renderer, script: &Script, t_ms: f64, canvas: &mut Canvas) {
    let (w, h) = (canvas.w, canvas.h);
    let mut showing: Vec<(usize, &super::ass::Event)> =
        script.events.iter().enumerate().filter(|(_, e)| e.start_ms <= t_ms && t_ms < e.end_ms).collect();
    showing.sort_by_key(|(i, e)| (e.layer, *i));
    r.shifts.retain(|i, _| showing.iter().any(|(j, _)| i == j));
    let mut laid: Vec<(usize, &super::ass::Event, Layout)> = Vec::new();
    for &(i, e) in &showing {
        let Some(style) = script.style(&e.style).or_else(|| script.styles.first()) else { continue };
        let l = layout::layout(&mut r.fonts, script, style, &e.text, [e.margin_l, e.margin_r, e.margin_v], w as f64, h as f64,
                               t_ms - e.start_ms, e.end_ms - e.start_ms);
        laid.push((i, e, l));
    }
    // place the events already on screen first, then the new ones around them
    let mut used: Vec<(i32, [f64; 4])> = Vec::new();
    for pass in 0..2 {
        for (i, e, l) in laid.iter_mut() {
            let Some(b) = l.bounds() else { continue };
            // libass's boxes include the border (measured: three stacked Default lines are 54 px apart, not 48)
            let bord = l.runs.iter().map(|r| r.border_y).fold(0.0, f64::max);
            let b = [b[0] - bord, b[1] - bord, b[2] + bord, b[3] + bord];
            if l.positioned || (pass == 0) != r.shifts.contains_key(i) {
                continue;
            }
            let mut dy = r.shifts.get(i).copied().unwrap_or(0.0);
            if pass == 1 {
                let up = l.align <= 3;
                // move past every box it meets, nearest first, until it meets none
                for _ in 0..used.len() + 1 {
                    let moved = [b[0], b[1] + dy, b[2], b[3] + dy];
                    let Some(hit) = used.iter().filter(|(layer, u)| *layer == e.layer && overlap(&moved, u))
                        .map(|(_, u)| *u).reduce(|a, c| if up { if c[1] < a[1] { c } else { a } } else if c[3] > a[3] { c } else { a })
                    else { break };
                    dy = if up { hit[1] - b[3] } else { hit[3] - b[1] };
                }
                r.shifts.insert(*i, dy);
            }
            l.shift(dy);
            used.push((e.layer, [b[0], b[1] + dy, b[2], b[3] + dy]));
        }
    }
    for (_, e, l) in &laid {
        draw_event(l, t_ms - e.start_ms, e.end_ms - e.start_ms, canvas);
    }
}

/// How opaque `\fad` / `\fade` leave the event at `t` ms into it (1 = as styled).
fn fade_factor(l: &Layout, t: f64, dur: f64) -> f64 {
    if let Some((fin, fout)) = l.fad {
        let mut f: f64 = 1.0;
        if fin > 0.0 && t < fin {
            f = f.min(t / fin);
        }
        if fout > 0.0 && t > dur - fout {
            f = f.min((dur - t) / fout);
        }
        return f.clamp(0.0, 1.0);
    }
    if let Some([a1, a2, a3, t1, t2, t3, t4]) = l.fade {
        // alphas 0 opaque .. 255 clear between the four times
        let a = if t < t1 {
            a1
        } else if t < t2 {
            a1 + (a2 - a1) * (t - t1) / (t2 - t1).max(1e-9)
        } else if t < t3 {
            a2
        } else if t < t4 {
            a2 + (a3 - a2) * (t - t3) / (t4 - t3).max(1e-9)
        } else {
            a3
        };
        return (1.0 - a / 255.0).clamp(0.0, 1.0);
    }
    1.0
}

/// Maps points in pixels (x right, y up, picture y = -y) through a rotation about `origin` (picture pixels).
#[derive(Clone, Copy)]
struct Turn {
    z: (f64, f64),
    x: (f64, f64),
    y: (f64, f64),
    ox: f64,
    oy: f64,
    /// The camera's distance for \frx/\fry perspective, pixels (0: no 3D).
    dist: f64,
}

/// The camera's distance for \frx/\fry, in pixels of a 720-line picture. Measured on libass (work\m11\fit_3d.py):
/// \fry 45 and -60, at two sizes, centred and at a corner, and \fry with \frx, all within 1-3 px at 330; the
/// same lines in a 640x360 script on the same picture fit 330 picture pixels, not 330 script pixels.
const CAMERA: f64 = 330.0;

impl Turn {
    fn new(run: &layout::RunStyle, origin: (f64, f64), picture_h: f64) -> Turn {
        let cs = |d: f64| (d.to_radians().cos(), d.to_radians().sin());
        let three = run.rot_x != 0.0 || run.rot_y != 0.0;
        Turn { z: cs(run.rot_z), x: cs(run.rot_x), y: cs(run.rot_y), ox: origin.0, oy: -origin.1,
               dist: if three { CAMERA * picture_h / 720.0 } else { 0.0 } }
    }

    /// A point (pixels, y up) turned about the origin: about z (counter-clockwise); then \fry narrows x and \frx
    /// narrows y, each about its own axis, the two adding their depths (measured on libass: letters stay upright
    /// and baselines straight under both, where one rigid rotation after the other slants one or the other);
    /// then seen in perspective from `dist` in front.
    fn at(&self, x: f64, y: f64) -> Point {
        let (dx, dy) = (x - self.ox, y - self.oy);
        let (x1, y1) = (dx * self.z.0 - dy * self.z.1, dx * self.z.1 + dy * self.z.0);
        if self.dist == 0.0 {
            return Point { x: (self.ox + x1) as f32, y: (self.oy + y1) as f32 };
        }
        let (x3, y3, z3) = (x1 * self.y.0, y1 * self.x.0, -x1 * self.y.1 + y1 * self.x.1);
        let f = self.dist / (self.dist - z3).max(self.dist * 0.05);
        Point { x: (self.ox + x3 * f) as f32, y: (self.oy + y3 * f) as f32 }
    }
}

/// An outline with its bounds taken from its points.
fn bounded(segments: Vec<Segment>) -> Outline {
    let mut b = [f32::MAX, f32::MAX, f32::MIN, f32::MIN];
    let mut take = |p: &Point| {
        b = [b[0].min(p.x), b[1].min(p.y), b[2].max(p.x), b[3].max(p.y)];
    };
    for s in &segments {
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
    if b[0] > b[2] {
        b = [0.0; 4];
    }
    Outline { segments, bounds: b }
}

/// A glyph's outline (font units) placed in the picture: scaled by `s` pixels per unit and \fscx/\fscy, its pen
/// at (`x`, `y`) picture pixels, turned by `turn`.
fn placed_outline(o: &Outline, s: f64, sx: f64, sy: f64, x: f64, y: f64, turn: &Turn) -> Outline {
    let p = |p: Point| turn.at(x + p.x as f64 * s * sx, -y + p.y as f64 * s * sy);
    bounded(o.segments.iter().map(|seg| match *seg {
        Segment::Move(a) => Segment::Move(p(a)),
        Segment::Line(a) => Segment::Line(p(a)),
        Segment::Quad(a, b) => Segment::Quad(p(a), p(b)),
        Segment::Cubic(a, b, c) => Segment::Cubic(p(a), p(b), p(c)),
        other => other,
    }).collect())
}

/// A rectangle (picture pixels, y down) as an outline, turned.
fn rect_outline(x0: f64, y0: f64, x1: f64, y1: f64, turn: &Turn) -> Outline {
    let c = [(x0, -y0), (x1, -y0), (x1, -y1), (x0, -y1)].map(|(x, y)| turn.at(x, y));
    bounded(vec![Segment::Move(c[0]), Segment::Line(c[1]), Segment::Line(c[2]), Segment::Line(c[3]), Segment::Close])
}

/// Rasterises an outline in picture coordinates.
fn raster_at(o: &Outline) -> Option<Placed> {
    let b = raster::render(o, 1.0, 0.0, 0.0);
    (b.width > 0).then(|| Placed { x: b.left, y: -b.top, b })
}

/// A coverage bitmap placed in the picture: its top-left pixel at (x, y), y down.
struct Placed {
    x: i32,
    y: i32,
    b: Bitmap,
}

/// Adds glyph bitmaps into one (coverage sums, capped: touching glyphs join as one outline would).
fn union(parts: &[Placed]) -> Option<Placed> {
    let x0 = parts.iter().map(|p| p.x).min()?;
    let y0 = parts.iter().map(|p| p.y).min()?;
    let x1 = parts.iter().map(|p| p.x + p.b.width as i32).max()?;
    let y1 = parts.iter().map(|p| p.y + p.b.height as i32).max()?;
    let (w, h) = ((x1 - x0) as usize, (y1 - y0) as usize);
    let mut data = vec![0u8; w * h];
    for p in parts {
        let (ox, oy) = ((p.x - x0) as usize, (p.y - y0) as usize);
        for r in 0..p.b.height as usize {
            let src = &p.b.data[r * p.b.width as usize..(r + 1) * p.b.width as usize];
            let dst = &mut data[(oy + r) * w + ox..(oy + r) * w + ox + src.len()];
            for (d, s) in dst.iter_mut().zip(src) {
                *d = d.saturating_add(*s);
            }
        }
    }
    Some(Placed { x: x0, y: y0, b: Bitmap { width: w as u32, height: h as u32, left: 0, top: 0, data } })
}

/// A clip resolved to pixels.
enum Clip {
    Rect([i32; 4]),
    Cover(Placed),
}

/// `p` with what the clip removes taken out.
fn clipped(p: &Placed, clip: &Clip, inverse: bool) -> Placed {
    let mut out = Placed { x: p.x, y: p.y, b: p.b.clone() };
    let w = p.b.width as usize;
    for row in 0..p.b.height as usize {
        let y = p.y + row as i32;
        for col in 0..w {
            let x = p.x + col as i32;
            let inside = match clip {
                Clip::Rect(r) => if x >= r[0] && x < r[2] && y >= r[1] && y < r[3] { 255 } else { 0 },
                Clip::Cover(c) => {
                    let (cx, cy) = (x - c.x, y - c.y);
                    if cx >= 0 && cy >= 0 && (cx as u32) < c.b.width && (cy as u32) < c.b.height {
                        c.b.data[cy as usize * c.b.width as usize + cx as usize] as u32
                    } else {
                        0
                    }
                }
            };
            let keep = if inverse { 255 - inside } else { inside };
            let v = &mut out.b.data[row * w + col];
            *v = (*v as u32 * keep / 255) as u8;
        }
    }
    out
}

/// The coverage split at picture column `x`: the part left of it and the part from it on.
fn cut_at(p: &Placed, x: i32) -> (Placed, Placed) {
    let (mut l, mut r) = (p.b.clone(), p.b.clone());
    let w = p.b.width as usize;
    let k = (x - p.x).clamp(0, w as i32) as usize;
    for row in 0..p.b.height as usize {
        l.data[row * w + k..(row + 1) * w].fill(0);
        r.data[row * w..row * w + k].fill(0);
    }
    (Placed { x: p.x, y: p.y, b: l }, Placed { x: p.x, y: p.y, b: r })
}

/// `b` after an effect that grew it, kept in place (typeport moves left/top outwards by the growth).
fn grown(p: &Placed, f: impl Fn(&Bitmap) -> Bitmap) -> Placed {
    let g = f(&p.b);
    Placed { x: p.x + (g.left - p.b.left), y: p.y - (g.top - p.b.top), b: g }
}

/// Blends `colour` (0xBBGGRR) at `alpha` (0 opaque .. 255 clear, times `fade`) through `p`'s coverage.
fn blend(p: &Placed, colour: u32, alpha: u8, fade: f64, canvas: &mut Canvas) {
    let strength = (255.0 - alpha as f64) / 255.0 * fade;
    if strength <= 0.0 {
        return;
    }
    let (w, h) = (canvas.w, canvas.h);
    // 16.16 fixed point: the pixel's weight a = coverage x strength in 0..=65536
    let s16 = (strength.min(1.0) * 65536.0).round() as u32;
    let bw = p.b.width as usize;
    // the columns and rows of the bitmap that land on the picture
    let c0 = (-p.x).max(0) as usize;
    let c1 = ((w as i32 - p.x).max(0) as usize).min(bw);
    let r0 = (-p.y).max(0) as usize;
    let r1 = ((h as i32 - p.y).max(0) as usize).min(p.b.height as usize);
    if c0 >= c1 || r0 >= r1 {
        return;
    }
    canvas.touch([p.x + c0 as i32, p.y + r0 as i32, p.x + c1 as i32, p.y + r1 as i32]);
    let (r, g, b) = (colour & 0xFF, (colour >> 8) & 0xFF, (colour >> 16) & 0xFF);
    for row in r0..r1 {
        let y = (p.y + row as i32) as usize;
        let src = &p.b.data[row * bw + c0..row * bw + c1];
        let x = (p.x + c0 as i32) as usize;
        if canvas.overlay {
            // premultiplied "over": colour channels and alpha alike (alpha's colour is full)
            let c = [b, g, r, 255];
            let dst = &mut canvas.px[(y * w + x) * 4..][..src.len() * 4];
            for (&v, px) in src.iter().zip(dst.as_chunks_mut::<4>().0) {
                if v == 0 {
                    continue;
                }
                let a = (v as u32 * s16 + 127) / 255;
                for k in 0..4 {
                    px[k] = ((px[k] as u32 * (65536 - a) + c[k] * a + 32768) >> 16) as u8;
                }
            }
        } else {
            let c = [r, g, b];
            let dst = &mut canvas.px[(y * w + x) * 3..][..src.len() * 3];
            for (&v, px) in src.iter().zip(dst.as_chunks_mut::<3>().0) {
                if v == 0 {
                    continue;
                }
                let a = (v as u32 * s16 + 127) / 255;
                for k in 0..3 {
                    px[k] = ((px[k] as u32 * (65536 - a) + c[k] * a + 32768) >> 16) as u8;
                }
            }
        }
    }
}

/// Draws one laid-out event, `t` ms after its start, `dur` ms long.
pub fn draw_event(l: &Layout, t: f64, dur: f64, canvas: &mut Canvas) {
    let h = canvas.h;
    let fade = fade_factor(l, t, dur);
    if fade <= 0.0 {
        return;
    }
    let (mx, my) = match l.moving {
        Some((dx, dy, times)) => {
            let (t1, t2) = times.filter(|(a, b)| b > a).unwrap_or((0.0, dur));
            let k = ((t - t1) / (t2 - t1).max(1e-9)).clamp(0.0, 1.0);
            (dx * k, dy * k)
        }
        None => (0.0, 0.0),
    };
    let origin = if l.org_fixed { l.origin } else { (l.origin.0 + mx, l.origin.1 + my) };
    // (coverage, colour, alpha) in the order libass blends them: shadows, then borders, then fills
    let mut layers: [Vec<(Placed, u32, u8)>; 3] = Default::default();
    for (rect, ri) in &l.lines {
        let Some(run) = l.runs.get(*ri) else { continue };
        if run.border_style != 3 {
            continue;
        }
        let turn = Turn::new(run, origin, h as f64);
        let b = run.border_x.max(run.border_y);
        let [x, y, bw, bh] = [rect[0] + mx, rect[1] + my, rect[2], rect[3]];
        if let Some(bx) = raster_at(&rect_outline(x - b, y - b, x + bw + b, y + bh + b, &turn)) {
            if run.shadow_x != 0.0 || run.shadow_y != 0.0 {
                let s = Placed { x: bx.x + run.shadow_x.round() as i32, y: bx.y + run.shadow_y.round() as i32, b: bx.b.clone() };
                layers[0].push((s, run.colours[3], run.alphas[3]));
            }
            layers[1].push((bx, run.colours[2], run.alphas[2]));
        }
    }
    for (ri, run) in l.runs.iter().enumerate() {
        let turn = Turn::new(run, origin, h as f64);
        let mut parts = Vec::new();
        let mine: Vec<_> = l.glyphs.iter().filter(|g| g.run == ri).collect();
        for g in &mine {
            if let Some(shape) = &g.shape {
                parts.extend(raster_at(&placed_outline(shape, 1.0, 1.0, 1.0, g.x + mx, g.y + my, &turn)));
                continue;
            }
            let Ok(o) = g.font.outline(g.glyph) else { continue };
            if o.segments.is_empty() {
                continue;
            }
            let s = g.ppem / g.font.metrics.units_per_em as f64;
            parts.extend(raster_at(&placed_outline(&o, s, run.scale_x, run.scale_y, g.x + mx, g.y + my, &turn)));
        }
        // underline and strike-through: one bar per line of the run, from the font's post and OS/2 tables
        if run.underline || run.strike {
            let mut i = 0;
            while i < mine.len() {
                let mut j = i + 1;
                while j < mine.len() && mine[j].y == mine[i].y {
                    j += 1;
                }
                let (g0, gl) = (mine[i], mine[j - 1]);
                let m = &g0.font.metrics;
                let s = g0.ppem / m.units_per_em as f64 * run.scale_y;
                let (x0, x1, base) = (g0.x + mx, gl.x + gl.advance + mx, g0.y + my);
                let mut bar = |pos: i32, size: i32| {
                    let th = (size.max(1) as f64 * s).max(1.0);
                    let top = base - pos as f64 * s - th / 2.0;
                    parts.extend(raster_at(&rect_outline(x0, top, x1, top + th, &turn)));
                };
                if run.underline {
                    bar(m.underline_position, m.underline_thickness);
                }
                if run.strike {
                    bar(m.strikeout_position, m.strikeout_size);
                }
                i = j;
            }
        }
        let Some(fill) = union(&parts) else { continue };
        // karaoke: how much of the syllable is lit (0..1) and whether its border shows yet
        let (lit, border_shows) = match run.kara {
            Some((kind, start, len)) => {
                let k = match kind {
                    Karaoke::Fill => ((t - start) / len.max(1e-9)).clamp(0.0, 1.0),
                    _ => if t >= start { 1.0 } else { 0.0 },
                };
                (k, kind != Karaoke::Outline || t >= start)
            }
            None => (1.0, true),
        };
        let bord = run.border_x.max(run.border_y);
        let border = (run.border_style != 3 && bord > 0.0 && border_shows).then(|| grown(&fill, |b| effects::grow_xy(b, run.border_x as f32, run.border_y as f32)));
        let blur = |p: Placed| if run.blur > 0.0 { grown(&p, |b| effects::blur(b, run.blur as f32)) } else { p };
        let border = border.map(blur);
        if run.border_style != 3 && border_shows && (run.shadow_x != 0.0 || run.shadow_y != 0.0) {
            let base = border.as_ref().unwrap_or(&fill);
            let s = Placed { x: base.x + run.shadow_x.round() as i32, y: base.y + run.shadow_y.round() as i32, b: base.b.clone() };
            layers[0].push((s, run.colours[3], run.alphas[3]));
        }
        if let Some(b) = border {
            layers[1].push((b, run.colours[2], run.alphas[2]));
        }
        if lit >= 1.0 {
            layers[2].push((fill, run.colours[0], run.alphas[0]));
        } else if lit <= 0.0 {
            layers[2].push((fill, run.colours[1], run.alphas[1]));
        } else {
            // swept: lit up to a point between the syllable's first pen position and its last glyph's end
            let x0 = mine.first().map_or(0.0, |g| g.x + mx);
            let x1 = mine.last().map_or(0.0, |g| g.x + g.advance + mx);
            let split = (x0 + (x1 - x0) * lit).round() as i32;
            let (left, right) = cut_at(&fill, split);
            layers[2].push((left, run.colours[0], run.alphas[0]));
            layers[2].push((right, run.colours[1], run.alphas[1]));
        }
    }
    // the clip: a rectangle, or a drawing's coverage; what lies outside it (inside, for \iclip) is not drawn
    let clip = l.clip.as_ref().map(|(inverse, c)| match c {
        ClipShape::Rect(r) => (*inverse, Clip::Rect([r[0].round() as i32, r[1].round() as i32, r[2].round() as i32, r[3].round() as i32])),
        ClipShape::Shape(o) => (*inverse, raster_at(o).map_or(Clip::Rect([0; 4]), Clip::Cover)),
    });
    for layer in &layers {
        for (p, c, a) in layer {
            match &clip {
                Some((inverse, shape)) => blend(&clipped(p, shape, *inverse), *c, *a, fade, canvas),
                None => blend(p, *c, *a, fade, canvas),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCRIPT: &str = "[Script Info]\nScriptType: v4.00+\nPlayResX: 320\nPlayResY: 180\nWrapStyle: 0\n\n[V4+ Styles]\n\
        Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
        Style: Default,Arial,28,&H2000FFFF,&H00FF8000,&H40102030,&H80000000,0,0,0,0,100,100,0,0,1,2.5,2,2,10,10,10,1\n\n\
        [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
        Dialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,{\\kf80}Over{\\k60}lay {\\blur2\\c&H3060F0&}test\n\
        Dialogue: 1,0:00:00.00,0:00:05.00,Default,,0,0,0,,{\\an8\\alpha&H60&\\bord4}Top line\n";

    /// A busy picture: every channel changes along both axes.
    fn picture(w: usize, h: usize) -> Vec<u8> {
        (0..w * h * 3).map(|i| ((i % (w * 3)) * 7 + (i / (w * 3)) * 13 + i % 3 * 50) as u8).collect()
    }

    /// The graphics card's premultiplied blend (ONE, INV_SRC_ALPHA) of an overlay over an RGB picture.
    fn lay_over(pic: &mut [u8], ov: &[u8]) {
        for (p, o) in pic.as_chunks_mut::<3>().0.iter_mut().zip(ov.as_chunks::<4>().0) {
            let keep = 255 - o[3] as u32;
            let c = [o[2], o[1], o[0]];
            for k in 0..3 {
                p[k] = (c[k] as u32 + (p[k] as u32 * keep + 127) / 255).min(255) as u8;
            }
        }
    }

    #[test]
    fn an_overlay_laid_over_a_picture_matches_drawing_on_it() {
        let script = super::super::ass::parse_script(SCRIPT);
        let mut r = Renderer::default();
        if r.fonts.get("Arial", false, false).is_none() {
            return; // no Arial on this machine
        }
        let (w, h) = (320, 180);
        let mut direct = picture(w, h);
        draw_frame(&mut r, &script, 500.0, &mut direct, w, h);
        let mut ov = vec![0u8; w * h * 4];
        let mut canvas = Canvas::overlay(&mut ov, w, h);
        draw_on(&mut Renderer::default(), &script, 500.0, &mut canvas);
        let touched = canvas.touched.expect("something drawn");
        let mut laid = picture(w, h);
        lay_over(&mut laid, &ov);
        let worst = direct.iter().zip(&laid).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
        let changed = direct.iter().zip(picture(w, h)).filter(|(a, b)| a.abs_diff(*b) > 12).count();
        assert!(changed > 2000, "the events drew ({changed} channels changed)");
        let mut hist = [0usize; 4];
        for (a, b) in direct.iter().zip(&laid) {
            hist[(a.abs_diff(*b) as usize).min(3)] += 1;
        }
        eprintln!("overlay vs direct, channels off by 0 / 1 / 2 / more: {hist:?}");
        // 8-bit rounding through up to three layers (shadow, border, fill): at most 2 levels, seldom
        assert!(worst <= 2 && hist[2] * 1000 <= w * h * 3, "overlay vs direct: worst {worst}, {hist:?}");
        // nothing outside the touched box, and the box is tight (ink on each of its edges)
        let [x0, y0, x1, y1] = touched.map(|v| v as usize);
        for y in 0..h {
            for x in 0..w {
                let inside = (x0..x1).contains(&x) && (y0..y1).contains(&y);
                assert!(inside || ov[(y * w + x) * 4 + 3] == 0, "ink outside the box at {x},{y}");
            }
        }
        // and it is close around the ink (the bitmaps' own padding at most)
        let inked: Vec<(usize, usize)> = (0..w * h).filter(|i| ov[i * 4 + 3] > 0).map(|i| (i % w, i / w)).collect();
        let ink = [inked.iter().map(|p| p.0).min().unwrap(), inked.iter().map(|p| p.1).min().unwrap(),
                   inked.iter().map(|p| p.0).max().unwrap() + 1, inked.iter().map(|p| p.1).max().unwrap() + 1];
        eprintln!("touched {touched:?}, ink {ink:?}");
        assert!(x0 + 4 >= ink[0] && y0 + 4 >= ink[1] && x1 <= ink[2] + 4 && y1 <= ink[3] + 4, "{touched:?} vs ink {ink:?}");
        // the control: the same overlay laid over without its alpha (straight colour) is far off
        let mut wrong = picture(w, h);
        for (p, o) in wrong.as_chunks_mut::<3>().0.iter_mut().zip(ov.as_chunks::<4>().0) {
            if o[3] > 0 {
                *p = [o[2], o[1], o[0]];
            }
        }
        assert!(direct.iter().zip(&wrong).map(|(a, b)| a.abs_diff(*b)).max().unwrap() > 40);
    }
}
