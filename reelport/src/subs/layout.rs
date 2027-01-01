//! Laying out one ASS event (M11 stage 11e, step 2): its style and override tags give runs of text in fonts
//! and sizes; the runs are shaped (typeport), broken into lines (`\N`, wrap styles), and placed by alignment,
//! margins or `\pos`, in video pixels. Measured against libass (work\m11\progress-stage11e.md): a font of size
//! S is drawn at S * unitsPerEm / (usWinAscent + usWinDescent) pixels per em, unhinted, a line is that many
//! pixels tall (the win ascent above the baseline), and a bottom-aligned block ends at the bottom margin.

use super::ass::{Script, Style};
use super::scripts;
use super::tags::{self, Piece, Tag};
use std::collections::HashMap;
use std::sync::Arc;
use typeport::font::Font;
use typeport::outline::{Outline, Point};

/// The fonts used so far, by (family lower case, bold, italic).
#[derive(Default)]
pub struct Fonts {
    by_name: HashMap<(String, bool, bool), Option<Arc<Font>>>,
    by_path: HashMap<(std::path::PathBuf, u32), Arc<Font>>,
}

impl Fonts {
    pub fn get(&mut self, family: &str, bold: bool, italic: bool) -> Option<Arc<Font>> {
        let key = (family.to_lowercase(), bold, italic);
        if let Some(f) = self.by_name.get(&key) {
            return f.clone();
        }
        let found = typeport::system::find(family, bold, italic)
            .or_else(|| typeport::system::stand_in(family, bold, italic))
            .and_then(|f| self.open(f));
        self.by_name.insert(key, found.clone());
        found
    }

    /// A font that has `cp`, for a character the run's font lacks.
    pub fn fallback(&mut self, cp: u32, bold: bool, italic: bool) -> Option<Arc<Font>> {
        let f = typeport::system::fallback(cp, bold, italic, typeport::system::FALLBACK_FAMILIES)?;
        self.open(f)
    }

    fn open(&mut self, f: typeport::system::Found) -> Option<Arc<Font>> {
        let key = (f.path.clone(), f.index);
        if let Some(font) = self.by_path.get(&key) {
            return Some(font.clone());
        }
        let font = Arc::new(Font::open(&f.path, f.index).ok()?);
        self.by_path.insert(key, font.clone());
        Some(font)
    }
}

/// How a run of text is drawn (sizes in video pixels).
#[derive(Debug, Clone, PartialEq)]
pub struct RunStyle {
    pub family: String,
    /// The ASS font size, scaled to the video.
    pub size: f64,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub scale_x: f64,
    pub scale_y: f64,
    pub spacing: f64,
    /// Primary, secondary, outline, shadow: 0xBBGGRR.
    pub colours: [u32; 4],
    /// 0 opaque to 255 clear, the same four.
    pub alphas: [u8; 4],
    pub border_x: f64,
    pub border_y: f64,
    pub shadow_x: f64,
    pub shadow_y: f64,
    pub edge_blur: f64,
    pub blur: f64,
    /// Rotation about the z axis in degrees, counter-clockwise (style angle, \frz).
    pub rot_z: f64,
    /// Rotations about the x axis (\frx) and the y axis (\fry), degrees.
    pub rot_x: f64,
    pub rot_y: f64,
    /// 1 outline and shadow, 3 an opaque box (outline colour) behind each line.
    pub border_style: i32,
    /// A karaoke syllable: its kind, start and length in ms from the line's start.
    pub kara: Option<(tags::Karaoke, f64, f64)>,
}

impl RunStyle {
    fn from(s: &Style, scale: f64) -> RunStyle {
        let split = |c: u32| (c & 0xFF_FFFF, (c >> 24) as u8);
        let (c1, a1) = split(s.primary);
        let (c2, a2) = split(s.secondary);
        let (c3, a3) = split(s.outline_colour);
        let (c4, a4) = split(s.back);
        RunStyle {
            family: s.font.clone(), size: s.size * scale, bold: s.bold != 0, italic: s.italic, underline: s.underline,
            strike: s.strike, scale_x: s.scale_x / 100.0, scale_y: s.scale_y / 100.0, spacing: s.spacing * scale,
            colours: [c1, c2, c3, c4], alphas: [a1, a2, a3, a4], border_x: s.outline * scale, border_y: s.outline * scale,
            shadow_x: s.shadow * scale, shadow_y: s.shadow * scale, edge_blur: 0.0, blur: 0.0,
            rot_z: s.angle, rot_x: 0.0, rot_y: 0.0, border_style: s.border_style, kara: None,
        }
    }
}

/// One glyph where it is drawn: its pen position on the baseline in video pixels (y down).
#[derive(Clone)]
pub struct Placed {
    pub font: Arc<Font>,
    pub glyph: u16,
    pub x: f64,
    pub y: f64,
    /// Pixels per em, and the run (index into `Layout::runs`) it belongs to.
    pub ppem: f64,
    pub run: usize,
    /// How far the pen moves after it, pixels (spacing included).
    pub advance: f64,
    /// A `\p` drawing instead of a glyph: its path in pixels relative to the pen (y up), already scaled.
    pub shape: Option<Arc<Outline>>,
}

/// A `\clip` or `\iclip`: a rectangle (left, top, right, bottom) or a drawing, in picture pixels (y up as typeport,
/// so a picture row y is at -y).
#[derive(Clone)]
pub enum ClipShape {
    Rect([f64; 4]),
    Shape(Arc<Outline>),
}

/// A \move: how far (x, y) and when (ms from the line's start; None: all of it).
pub type Moving = (f64, f64, Option<(f64, f64)>);

/// A shaped glyph in a piece: font, glyph, x, pixels per em, run, advance, the drawing it is instead, and how far it is
/// raised over the baseline (marks of Thai, Hindi and the like).
type Shaped = (Arc<Font>, u16, f64, f64, usize, f64, Option<Arc<Outline>>, f64);

/// A laid-out event.
#[derive(Clone, Default)]
pub struct Layout {
    pub runs: Vec<RunStyle>,
    pub glyphs: Vec<Placed>,
    /// The numpad alignment used.
    pub align: i32,
    /// The ink box of the glyph outlines (left, top, right, bottom), without border or shadow; None when empty.
    pub ink: Option<[f64; 4]>,
    /// `\fad(in, out)` ms, or `\fade`'s seven values (the first of either in the line counts).
    pub fad: Option<(f64, f64)>,
    pub fade: Option<[f64; 7]>,
    /// `\move`: the end point in video pixels less the start, and its times (ms from the line's start; None: all of it).
    pub moving: Option<Moving>,
    /// The point rotations turn about (\org, else the \pos or alignment point), and whether \org fixed it.
    pub origin: (f64, f64),
    pub org_fixed: bool,
    /// Each line's box (left, top, width, height) and the run of its first glyph (BorderStyle 3 boxes).
    pub lines: Vec<([f64; 4], usize)>,
    /// Placed by \pos or \move: never moved for collisions.
    pub positioned: bool,
    /// The line's clip, and whether it is inverse (\iclip).
    pub clip: Option<(bool, ClipShape)>,
}

impl Layout {
    /// The box of all its lines (left, top, right, bottom), what collisions compare.
    pub fn bounds(&self) -> Option<[f64; 4]> {
        self.lines.iter().map(|(r, _)| [r[0], r[1], r[0] + r[2], r[1] + r[3]])
            .reduce(|a, b| [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])])
    }

    /// Moves everything down by `dy` pixels (up when negative).
    pub fn shift(&mut self, dy: f64) {
        if dy == 0.0 {
            return;
        }
        for g in &mut self.glyphs {
            g.y += dy;
        }
        for (r, _) in &mut self.lines {
            r[1] += dy;
        }
        if let Some(i) = &mut self.ink {
            i[1] += dy;
            i[3] += dy;
        }
        if !self.org_fixed {
            self.origin.1 += dy;
        }
    }
}

/// Pixels per em for an ASS font size (the libass measure: the size is the win ascent plus descent).
pub fn ppem(font: &Font, size: f64) -> f64 {
    let m = &font.metrics;
    let height = (m.win_ascent + m.win_descent) as f64;
    let height = if height > 0.0 { height } else { (m.ascender - m.descender) as f64 };
    size * m.units_per_em as f64 / height.max(1.0)
}

/// The font's ascent above the baseline for a size, pixels (the win ascent share of the size).
fn ascent(font: &Font, size: f64) -> f64 {
    let m = &font.metrics;
    let total = (m.win_ascent + m.win_descent) as f64;
    if total > 0.0 { size * m.win_ascent as f64 / total } else { size * 0.8 }
}

/// A shaped word or space: its glyphs with x relative to its start, its width, and whether it is a space.
struct Piece2 {
    glyphs: Vec<Shaped>,
    width: f64,
    space: bool,
    /// Its direction: Some(true) right to left, Some(false) left to right, None neutral (spaces, digits, signs).
    dir: Option<bool>,
    /// The tallest size in it (for the line's height) and its font's ascent.
    size: f64,
    ascent: f64,
    /// A line may start with it though no space comes before: a word of Thai, Lao, Khmer or Burmese.
    joint: bool,
}

/// Lays out `event_text` of an event in `style` on a `w` x `h` video, with the event's margins (0: the style's),
/// `t` ms after the event's start (`dur` ms long): \t animations are taken at that time.
#[allow(clippy::too_many_arguments)]
pub fn layout(fonts: &mut Fonts, script: &Script, style: &Style, event_text: &str, margins: [i32; 3], w: f64, h: f64,
              t: f64, dur: f64) -> Layout {
    let play_x = script.info("PlayResX").and_then(|v| v.trim().parse::<f64>().ok()).filter(|&v| v > 0.0);
    let play_y = script.info("PlayResY").and_then(|v| v.trim().parse::<f64>().ok()).filter(|&v| v > 0.0);
    // as libass: a missing PlayResY follows PlayResX at 4:3 (and the other way round), 288 without either
    let (px, py) = match (play_x, play_y) {
        (Some(x), Some(y)) => (x, y),
        (Some(x), None) => (x, if x == 1280.0 { 1024.0 } else { x * 3.0 / 4.0 }),
        (None, Some(y)) => (if y == 1024.0 { 1280.0 } else { y * 4.0 / 3.0 }, y),
        (None, None) => (384.0, 288.0),
    };
    let (sx, sy) = (w / px, h / py);
    let mut wrap = script.info("WrapStyle").and_then(|v| v.trim().parse::<i32>().ok()).unwrap_or(0);
    let base = RunStyle::from(style, sy);
    let mut cur = base.clone();
    let mut out = Layout { align: style.alignment, ..Default::default() };
    let mut align_set = false;
    let mut pos: Option<(f64, f64)> = None;
    let mut drawing = 0;
    let mut plain = String::new(); // the event's text without tags, for its direction
    let mut k_clock = 0.0; // where the next karaoke syllable starts, ms from the line's start
    // pieces per hard line
    let mut lines: Vec<Vec<Piece2>> = vec![Vec::new()];
    for piece in tags::parse(event_text) {
        match piece {
            Piece::Tags(ts) => {
                for tag in ts {
                    apply(&tag, &mut cur, &base, sy, sx);
                    match tag {
                        Tag::Transform(times, accel, inner) => {
                            // as libass: from t1 to t2 (the whole line by default), progress to the power accel
                            let (t1, t2) = times.unwrap_or((0.0, dur));
                            let k = if t <= t1 { 0.0 } else if t >= t2 || t2 <= t1 { 1.0 } else { ((t - t1) / (t2 - t1)).powf(accel.max(0.0)) };
                            let mut target = cur.clone();
                            for it in &inner {
                                apply(it, &mut target, &base, sy, sx);
                                if let (Tag::Clip(_, tags::Clip::Rect(a, b, c, d)), Some((_, ClipShape::Rect(r)))) = (it, out.clip.as_mut()) {
                                    let to = [a * sx, b * sy, c * sx, d * sy];
                                    for (v, e) in r.iter_mut().zip(to) {
                                        *v += (e - *v) * k;
                                    }
                                }
                            }
                            cur = mix(&cur, &target, k);
                        }
                        Tag::Clip(inverse, c) if out.clip.is_none() => {
                            out.clip = match c {
                                tags::Clip::Rect(a, b, c, d) => Some((inverse, ClipShape::Rect([a * sx, b * sy, c * sx, d * sy]))),
                                tags::Clip::Drawing(scale, cmds) => {
                                    let k = 1.0 / 2f64.powi(scale.max(1) - 1);
                                    let path = super::drawing::map(&super::drawing::parse(&cmds),
                                        |p| Point { x: (p.x as f64 * k * sx) as f32, y: (-(p.y as f64) * k * sy) as f32 });
                                    let b = super::drawing::bounds(&path).unwrap_or([0.0; 4]);
                                    Some((inverse, ClipShape::Shape(Arc::new(Outline { segments: path, bounds: b }))))
                                }
                            };
                        }
                        Tag::Align(a) if !align_set => {
                            out.align = a;
                            align_set = true;
                        }
                        Tag::Pos(x, y) if pos.is_none() => pos = Some((x * sx, y * sy)),
                        Tag::Move(x, y, x2, y2, times) if pos.is_none() => {
                            pos = Some((x * sx, y * sy));
                            out.moving = Some(((x2 - x) * sx, (y2 - y) * sy, times));
                        }
                        Tag::Org(x, y) if !out.org_fixed => {
                            out.origin = (x * sx, y * sy);
                            out.org_fixed = true;
                        }
                        Tag::Fad(a, b) if out.fad.is_none() && out.fade.is_none() => out.fad = Some((a, b)),
                        Tag::Fade(v) if out.fad.is_none() && out.fade.is_none() => out.fade = Some(v),
                        Tag::Wrap(q) => wrap = q.unwrap_or(wrap),
                        Tag::Karaoke(tags::Karaoke::Time, cs) => k_clock = cs * 10.0,
                        Tag::Karaoke(kind, cs) => {
                            cur.kara = Some((kind, k_clock, cs * 10.0));
                            k_clock += cs * 10.0;
                        }
                        Tag::Drawing(p) => drawing = p,
                        _ => {}
                    }
                }
            }
            Piece::Text(text) if drawing == 0 => {
                plain.push_str(&text);
                if out.runs.last() != Some(&cur) {
                    out.runs.push(cur.clone());
                }
                let run = out.runs.len() - 1;
                let mut word = String::new();
                let mut chars = text.chars().peekable();
                let flush = |word: &mut String, line: &mut Vec<Piece2>, fonts: &mut Fonts| {
                    if !word.is_empty() {
                        for (k, part) in unspaced_words(word).into_iter().enumerate() {
                            line.extend(shape(fonts, &cur, part, run).map(|p| Piece2 { joint: k > 0, ..p }));
                        }
                        word.clear();
                    }
                };
                while let Some(c) = chars.next() {
                    match (c, chars.peek()) {
                        ('\\', Some('N')) | ('\\', Some('n')) if c == '\\' => {
                            let hard = chars.next() == Some('N') || wrap == 2;
                            flush(&mut word, lines.last_mut().unwrap(), fonts);
                            if hard {
                                lines.push(Vec::new());
                            } else {
                                word.push(' ');
                                flush(&mut word, lines.last_mut().unwrap(), fonts);
                            }
                        }
                        ('\\', Some('h')) => {
                            chars.next();
                            word.push('\u{a0}');
                        }
                        (' ', _) => {
                            flush(&mut word, lines.last_mut().unwrap(), fonts);
                            word.push(' ');
                            flush(&mut word, lines.last_mut().unwrap(), fonts);
                        }
                        _ => word.push(c),
                    }
                }
                flush(&mut word, lines.last_mut().unwrap(), fonts);
            }
            Piece::Text(cmds) => {
                // a \p drawing: one glyph-like piece standing on the baseline, as tall as its lowest point
                // (measured on libass: the drawing's (0, 0) is its pen position, its y = 0 the line's top)
                let path = super::drawing::parse(&cmds);
                let (Some(b), Some(font)) = (super::drawing::bounds(&path), fonts.get(&cur.family, cur.bold, cur.italic)) else { continue };
                if out.runs.last() != Some(&cur) {
                    out.runs.push(cur.clone());
                }
                let run = out.runs.len() - 1;
                let k = 1.0 / 2f64.powi(drawing - 1);
                let (kx, ky) = (k * sx * cur.scale_x, k * sy * cur.scale_y);
                let ymax = b[3] as f64;
                let shape = super::drawing::map(&path, |p| Point { x: (p.x as f64 * kx) as f32, y: ((ymax - p.y as f64) * ky) as f32 });
                let sb = super::drawing::bounds(&shape).unwrap_or([0.0; 4]);
                let advance = b[2].max(0.0) as f64 * kx;
                let asc = ymax.max(0.0) * ky;
                lines.last_mut().unwrap().push(Piece2 {
                    glyphs: vec![(font, 0, 0.0, 0.0, run, advance, Some(Arc::new(Outline { segments: shape, bounds: sb })), 0.0)],
                    width: advance, space: false, dir: None, size: asc, ascent: asc, joint: false,
                });
            }
        }
    }
    let margin = |e: i32, s: i32| if e != 0 { e } else { s } as f64;
    let (ml, mr, mv) = (margin(margins[0], style.margin_l) * sx, margin(margins[1], style.margin_r) * sx, margin(margins[2], style.margin_v) * sy);
    // a \pos line wraps too, within its room to the margins on the side(s) it grows toward (libass: twelve
    // \an7\pos(40,..) karaoke lines 1221 px wide break in two, so the room is 1280 - 40 - 40, not the screen)
    let room = match (pos, (out.align - 1) % 3) {
        (Some((x, _)), 0) => w - mr - x,
        (Some((x, _)), 1) => 2.0 * (x - ml).min(w - mr - x),
        (Some((x, _)), _) => x - ml,
        (None, _) => w - ml - mr,
    }.max(1.0);
    let wrapped: Vec<Vec<Piece2>> = lines.into_iter().flat_map(|l| wrap_line(l, room, wrap)).collect();
    let rtl = scripts::paragraph_rtl(&plain);
    // place the lines
    let heights: Vec<(f64, f64)> = wrapped.iter().map(|l| {
        let size = l.iter().map(|p| p.size).fold(0.0, f64::max);
        let asc = l.iter().map(|p| p.ascent).fold(0.0, f64::max);
        if size > 0.0 { (size, asc) } else { (cur.size, cur.size * 0.8) } // an empty line keeps its height
    }).collect();
    let total: f64 = heights.iter().map(|x| x.0).sum();
    let (col, row) = ((out.align - 1) % 3, (out.align - 1) / 3); // col 0 left, 1 centre, 2 right; row 0 bottom, 2 top
    let top = match (pos, row) {
        (Some((_, y)), 0) => y - total,
        (Some((_, y)), 1) => y - total / 2.0,
        (Some((_, y)), _) => y,
        (None, 0) => h - mv - total,
        (None, 1) => (h - total) / 2.0,
        (None, _) => mv,
    };
    let mut y = top;
    let mut ink: Option<[f64; 4]> = None;
    for (line, (lh, asc)) in wrapped.iter().zip(&heights) {
        let width = line_width(line);
        let x0 = match (pos, col) {
            (Some((x, _)), 0) => x,
            (Some((x, _)), 1) => x - width / 2.0,
            (Some((x, _)), _) => x - width,
            (None, 0) => ml,
            (None, 1) => ml + (w - ml - mr - width) / 2.0,
            (None, _) => w - mr - width,
        };
        let baseline = y + asc;
        let first_run = line[trimmed(line).0..].iter().find_map(|p| p.glyphs.first().map(|g| g.4)).unwrap_or(0);
        // (a line of drawings only takes its height from them, not from the style's font)
        out.lines.push(([x0, y, width, *lh], first_run));
        let mut x = x0;
        let n = trimmed(line);
        let shown = &line[n.0..n.1];
        let order = scripts::visual_order(&shown.iter().map(|p| p.dir).collect::<Vec<_>>(), rtl);
        for p in order.iter().map(|&k| &shown[k]) {
            for (font, g, gx, pp, run, adv, shape, up) in &p.glyphs {
                let baseline = baseline - up;
                let placed = Placed { font: font.clone(), glyph: *g, x: x + gx, y: baseline, ppem: *pp, run: *run, advance: *adv, shape: shape.clone() };
                if let (None, Ok(o)) = (shape, font.outline(*g)) {
                    let s = *pp / font.metrics.units_per_em as f64;
                    let sxr = out.runs[*run].scale_x;
                    let [a, b, c, d] = o.bounds.map(|v| v as f64);
                    if c > a {
                        let r = [placed.x + a * s * sxr, baseline - d * s * out.runs[*run].scale_y, placed.x + c * s * sxr, baseline - b * s * out.runs[*run].scale_y];
                        ink = Some(ink.map_or(r, |i| [i[0].min(r[0]), i[1].min(r[1]), i[2].max(r[2]), i[3].max(r[3])]));
                    }
                }
                out.glyphs.push(placed);
            }
            x += p.width;
        }
        y += lh;
    }
    out.ink = ink;
    out.positioned = pos.is_some();
    if !out.org_fixed {
        out.origin = match pos {
            Some(p) => p,
            None => {
                let x = match col { 0 => ml, 1 => ml + (w - ml - mr) / 2.0, _ => w - mr };
                let y = match row { 0 => h - mv, 1 => h / 2.0, _ => mv };
                (x, y)
            }
        };
    }
    out
}

/// `a` moved `k` (0..1) of the way to `b`: what \t animates (sizes, scales, spacing, borders, shadows, blurs,
/// rotation, colours and alphas; switches such as bold or the font are not animated).
fn mix(a: &RunStyle, b: &RunStyle, k: f64) -> RunStyle {
    if k <= 0.0 {
        return a.clone();
    }
    let f = |x: f64, y: f64| x + (y - x) * k;
    let byte = |x: u32, y: u32| (x as f64 + (y as f64 - x as f64) * k).round().clamp(0.0, 255.0) as u32;
    let colour = |x: u32, y: u32| (0..3).map(|i| byte((x >> (8 * i)) & 0xFF, (y >> (8 * i)) & 0xFF) << (8 * i)).sum::<u32>();
    let mut m = a.clone();
    m.size = f(a.size, b.size);
    m.scale_x = f(a.scale_x, b.scale_x);
    m.scale_y = f(a.scale_y, b.scale_y);
    m.spacing = f(a.spacing, b.spacing);
    m.border_x = f(a.border_x, b.border_x);
    m.border_y = f(a.border_y, b.border_y);
    m.shadow_x = f(a.shadow_x, b.shadow_x);
    m.shadow_y = f(a.shadow_y, b.shadow_y);
    m.edge_blur = f(a.edge_blur, b.edge_blur);
    m.blur = f(a.blur, b.blur);
    m.rot_z = f(a.rot_z, b.rot_z);
    m.rot_x = f(a.rot_x, b.rot_x);
    m.rot_y = f(a.rot_y, b.rot_y);
    for i in 0..4 {
        m.colours[i] = colour(a.colours[i], b.colours[i]);
        m.alphas[i] = byte(a.alphas[i] as u32, b.alphas[i] as u32) as u8;
    }
    m
}

/// Applies a tag to the current run's style (`base` is the line's style, for resets and empty values).
fn apply(t: &Tag, cur: &mut RunStyle, base: &RunStyle, sy: f64, _sx: f64) {
    match t {
        Tag::Bold(v) => cur.bold = v.map_or(base.bold, |b| b != 0),
        Tag::Italic(v) => cur.italic = v.unwrap_or(base.italic),
        Tag::Underline(v) => cur.underline = v.unwrap_or(base.underline),
        Tag::Strike(v) => cur.strike = v.unwrap_or(base.strike),
        Tag::Font(v) => cur.family = v.clone().unwrap_or_else(|| base.family.clone()),
        Tag::Size(v) => cur.size = v.map_or(base.size, |s| s * sy),
        Tag::ScaleX(v) => cur.scale_x = v.map_or(base.scale_x, |s| s / 100.0),
        Tag::ScaleY(v) => cur.scale_y = v.map_or(base.scale_y, |s| s / 100.0),
        Tag::Spacing(v) => cur.spacing = v.map_or(base.spacing, |s| s * sy),
        Tag::Border(v) => {
            cur.border_x = v.map_or(base.border_x, |b| b * sy);
            cur.border_y = cur.border_x;
        }
        Tag::BorderX(v) => cur.border_x = v.map_or(base.border_x, |b| b * sy),
        Tag::BorderY(v) => cur.border_y = v.map_or(base.border_y, |b| b * sy),
        Tag::Shadow(v) => {
            cur.shadow_x = v.map_or(base.shadow_x, |b| b * sy);
            cur.shadow_y = cur.shadow_x;
        }
        Tag::ShadowX(v) => cur.shadow_x = v.map_or(base.shadow_x, |b| b * sy),
        Tag::ShadowY(v) => cur.shadow_y = v.map_or(base.shadow_y, |b| b * sy),
        Tag::EdgeBlur(v) => cur.edge_blur = v.unwrap_or(0.0),
        Tag::Blur(v) => cur.blur = v.map_or(0.0, |b| b * sy),
        Tag::Colour(i, v) => {
            let k = (*i as usize).clamp(1, 4) - 1;
            cur.colours[k] = v.unwrap_or(base.colours[k]);
        }
        Tag::Alpha(0, v) => cur.alphas = v.map_or(base.alphas, |a| [a; 4]),
        Tag::Alpha(i, v) => {
            let k = (*i as usize).clamp(1, 4) - 1;
            cur.alphas[k] = v.unwrap_or(base.alphas[k]);
        }
        Tag::RotZ(v) => cur.rot_z = v.unwrap_or(base.rot_z),
        Tag::RotX(v) => cur.rot_x = v.unwrap_or(base.rot_x),
        Tag::RotY(v) => cur.rot_y = v.unwrap_or(base.rot_y),
        Tag::Reset(None) => *cur = base.clone(),
        _ => {}
    }
}

/// Shapes `text` in the run's font (characters it lacks in a fallback font), as one piece.
fn shape(fonts: &mut Fonts, st: &RunStyle, text: &str, run: usize) -> Option<Piece2> {
    let font = fonts.get(&st.family, st.bold, st.italic)?;
    let mut cps: Vec<u32> = text.chars().map(|c| c as u32).collect();
    let dir = if cps.iter().any(|&c| scripts::is_rtl(c)) {
        Some(true)
    } else if cps.iter().any(|&c| scripts::is_ltr(c)) {
        Some(false)
    } else {
        None
    };
    if dir == Some(true) {
        // joined Arabic forms, then the word drawn from its end: letters (each with its marks after it) reversed
        let joined = scripts::arabic_forms(&cps);
        let mut clusters: Vec<Vec<u32>> = Vec::new();
        for c in joined {
            match clusters.last_mut() {
                Some(cl) if scripts::is_mark(c) => cl.push(c),
                _ => clusters.push(vec![c]),
            }
        }
        cps = clusters.into_iter().rev().flatten().collect();
    }
    let mut glyphs = Vec::new();
    // the last letter placed (font, glyph, x, pixels per em), for a combining mark to sit over
    let mut base: Option<(Arc<Font>, u16, f64, f64)> = None;
    let mut x = 0.0;
    // a line is as tall as its sizes stretched by \fscy
    let tall = st.size * st.scale_y;
    let (mut size, mut asc) = (tall, ascent(&font, tall));
    // split into spans by the font that has each character
    let mut i = 0;
    while i < cps.len() {
        let has = |f: &Font, cp: u32| f.glyph(cp) != 0 || cp == 0xA0 || cp == 0x20;
        let f = if has(&font, cps[i]) { font.clone() } else { fonts.fallback(cps[i], st.bold, st.italic).unwrap_or_else(|| font.clone()) };
        let mut j = i + 1;
        while j < cps.len() && (Arc::ptr_eq(&f, &font) == has(&font, cps[j])) && (Arc::ptr_eq(&f, &font) || has(&f, cps[j])) {
            j += 1;
        }
        let pp = ppem(&f, st.size);
        let unit = pp / f.metrics.units_per_em as f64 * st.scale_x;
        if dir != Some(true) && cps[i..j].iter().any(|&c| typeport::scripts::is_complex(c)) {
            // Hindi, Thai, Khmer...: letters that change with their neighbours, placed by the system's shaping engine
            if let Some(placed) = typeport::scripts::shape(&f, &cps[i..j]) {
                for (k, g) in placed.iter().enumerate() {
                    let last = placed.get(k + 1).is_none_or(|n| n.cluster != g.cluster); // \fsp goes between syllables
                    let adv = g.advance as f64 * unit + if last { st.spacing * st.scale_x } else { 0.0 };
                    let up = g.y as f64 * pp / f.metrics.units_per_em as f64 * st.scale_y;
                    glyphs.push((f.clone(), g.id, x + g.x as f64 * unit, pp, run, adv, None, up));
                    x += adv;
                }
                base = None;
                if !Arc::ptr_eq(&f, &font) {
                    asc = asc.max(ascent(&f, tall));
                    size = size.max(tall);
                }
                i = j;
                continue;
            }
        }
        for g in typeport::shape::shape(&f, &cps[i..j], typeport::shape::KERN) {
            let cp = cps.get(i + g.cluster as usize).copied().unwrap_or(0);
            if let (true, Some((bf, bg, bx, bpp))) = (scripts::is_mark(cp), &base) {
                // a combining mark: no advance, its ink centred over the letter's
                let centre = |font: &Font, id: u16, pp: f64| font.outline(id).ok().filter(|o| o.bounds[2] > o.bounds[0])
                    .map(|o| (o.bounds[0] + o.bounds[2]) as f64 / 2.0 * pp / font.metrics.units_per_em as f64 * st.scale_x);
                let mx = match (centre(bf, *bg, *bpp), centre(&f, g.id, pp)) {
                    (Some(b), Some(m)) => bx + b - m,
                    _ => x,
                };
                glyphs.push((f.clone(), g.id, mx, pp, run, 0.0, None, 0.0));
                continue;
            }
            // as libass, \fsp is stretched by \fscx like the letters (measured: "Wide 150% by 80%, spacing 4")
            let adv = g.advance as f64 * unit + st.spacing * st.scale_x;
            glyphs.push((f.clone(), g.id, x, pp, run, adv, None, 0.0));
            base = Some((f.clone(), g.id, x, pp));
            x += adv;
        }
        if !Arc::ptr_eq(&f, &font) {
            asc = asc.max(ascent(&f, tall));
            size = size.max(tall);
        }
        i = j;
    }
    Some(Piece2 { glyphs, width: x, space: text.chars().all(|c| c == ' '), dir, size, ascent: asc, joint: false })
}

/// `word` in the words it is made of when it is of a script written without spaces (Thai, Lao, Khmer, Burmese), else whole.
fn unspaced_words(word: &str) -> Vec<&str> {
    if !word.chars().any(|c| typeport::scripts::is_unspaced(c as u32)) {
        return vec![word];
    }
    let cps: Vec<u32> = word.chars().map(|c| c as u32).collect();
    let mut breaks = vec![typeport::linebreak::NO_BREAK; cps.len()];
    typeport::scripts::word_breaks(&cps, &mut breaks);
    let mut out = Vec::new();
    let mut from = 0;
    for ((at, c), b) in word.char_indices().zip(&breaks) {
        let to = at + c.len_utf8();
        if *b != typeport::linebreak::NO_BREAK && to < word.len() {
            out.push(&word[from..to]);
            from = to;
        }
    }
    out.push(&word[from..]);
    out
}

fn line_width(line: &[Piece2]) -> f64 {
    let (a, b) = trimmed(line);
    line[a..b].iter().map(|p| p.width).sum()
}

/// The pieces of a line without its leading and trailing spaces.
fn trimmed(line: &[Piece2]) -> (usize, usize) {
    let a = line.iter().position(|p| !p.space).unwrap_or(line.len());
    let b = line.iter().rposition(|p| !p.space).map_or(a, |i| i + 1);
    (a, b)
}

/// Breaks one hard line to `room` pixels: wrap style 1 fills each line in turn; 0 and 3 then even the lines
/// out (3 keeping the lower line the wider); 2 does not break.
fn wrap_line(line: Vec<Piece2>, room: f64, wrap: i32) -> Vec<Vec<Piece2>> {
    if wrap == 2 || line_width(&line) <= room {
        return vec![line];
    }
    // greedy: break before the word that would overflow
    let mut breaks = Vec::new(); // indexes where a new line starts
    let mut width = 0.0;
    for (i, p) in line.iter().enumerate() {
        if !p.space && width > 0.0 && width + p.width > room {
            breaks.push(i);
            width = 0.0;
        }
        if !(p.space && width == 0.0) {
            width += p.width;
        }
    }
    if wrap != 1 {
        // even out neighbouring lines as libass does (its ass_render.c, ISC licence): passes from the top until
        // one moves nothing; at each soft break the upper line's last word (never its only one) moves down when
        // that makes the two lines' widths, spaces at their ends left out, strictly closer. Styles 0 and 3 alike
        // (libass marks telling them apart as to do); no room check. Measured: heavy_karaoke's two-line \pos
        // events within 3 px of libass; ass_wrap's three-line line ends 800/793/836 px wide where libass gives
        // 919/803/718 (another local optimum of the same rule: logged as an accepted loss)
        for _ in 0..line.len() {
            let mut moved = false;
            for k in 0..breaks.len() {
                let start = if k == 0 { 0 } else { breaks[k - 1] };
                let end = breaks.get(k + 1).copied().unwrap_or(line.len());
                let Some(cand) = (start + 1..breaks[k]).rev().find(|&i| !line[i].space && (line[i - 1].space || line[i].joint)) else { continue };
                let w = |a: usize, b: usize| line_width(&line[a..b]);
                if (w(start, cand) - w(cand, end)).abs() < (w(start, breaks[k]) - w(breaks[k], end)).abs() {
                    breaks[k] = cand;
                    moved = true;
                }
            }
            if !moved {
                break;
            }
        }
    }
    let mut out = Vec::new();
    let mut rest = line;
    for &b in breaks.iter().rev() {
        let tail = rest.split_off(b);
        out.push(tail);
    }
    out.push(rest);
    out.reverse();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const STYLES: &str = "[Script Info]\nScriptType: v4.00+\nPlayResX: 1280\nPlayResY: 720\nWrapStyle: 0\n\n[V4+ Styles]\n\
        Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
        Style: Default,Arial,48,&H00FFFFFF,&H00FF8000,&H00000000,&H80000000,0,0,0,0,100,100,0,0,1,3,1,2,40,40,40,1\n";

    fn layout_now(fonts: &mut Fonts, s: &Script, st: &Style, text: &str, m: [i32; 3], w: f64, h: f64) -> Layout {
        layout(fonts, s, st, text, m, w, h, 0.0, 1000.0)
    }

    #[test]
    fn hindi_and_thai_are_shaped_and_thai_wraps_between_words() {
        let s = super::super::ass::parse_script(STYLES);
        let mut fonts = Fonts::default();
        for (family, text, glyphs) in [("Nirmala UI", "\u{915}\u{93f}", 2), ("Leelawadee UI", "\u{e17}\u{e35}\u{e48}", 3)] {
            let Some(font) = fonts.get(family, false, false) else { continue };
            if typeport::scripts::shape(&font, &[text.chars().next().unwrap() as u32]).is_none_or(|g| g[0].id == 0) {
                continue; // not installed here, or no shaping engine
            }
            let line = format!("{{\\fn{family}}}{text}");
            let l = layout_now(&mut fonts, &s, &s.styles[0], &line, [0, 0, 0], 1280.0, 720.0);
            assert_eq!(l.glyphs.len(), glyphs, "{family}");
            if family == "Nirmala UI" {
                // the vowel sign is written after its letter and drawn before it
                assert_eq!(l.glyphs[1].glyph, font.glyph(0x915));
            } else {
                // the tone mark is raised over the vowel sign, with no room of its own
                assert!(l.glyphs[2].y < l.glyphs[1].y - 3.0 && l.glyphs[2].advance == 0.0);
            }
        }
        let thai = "ภาษาไทยเป็นภาษาที่มีวรรณยุกต์และสระอยู่ด้านบนตัวอักษรหลายตัวจึงต้องใช้แบบอักษรที่รองรับการจัดวางอย่างถูกต้อง";
        if unspaced_words(thai).len() > 1 {
            assert_eq!(unspaced_words(thai).concat(), thai);
            assert_eq!(unspaced_words("ภาษาไทย"), ["ภาษา", "ไทย"]);
            let l = layout_now(&mut fonts, &s, &s.styles[0], thai, [0, 0, 0], 1280.0, 720.0);
            assert!(l.lines.len() >= 2 && l.lines.iter().all(|(b, _)| b[2] <= 1200.0), "{:?}", l.lines);
        }
        assert_eq!(unspaced_words("plain"), ["plain"]);
    }

    #[test]
    fn a_bottom_centre_line_lands_where_libass_puts_it() {
        let s = super::super::ass::parse_script(STYLES);
        let mut fonts = Fonts::default();
        if typeport::system::find("Arial", false, false).is_none() {
            return; // no Arial on this machine
        }
        let l = layout_now(&mut fonts, &s, &s.styles[0], "Default style, bottom centre", [0, 0, 0], 1280.0, 720.0);
        let ink = l.ink.unwrap();
        // libass (FFmpeg 9.0.1's subtitles filter, the M11 corpus): fill x 382-899, y 640-679 (pixels > 200)
        let want = [382.0, 640.0, 900.0, 680.0];
        for (got, want) in ink.iter().zip(want) {
            assert!((got - want).abs() <= 1.5, "ink {ink:?} against libass {want:?}");
        }
    }

    #[test]
    fn hard_breaks_soft_breaks_wrapping_and_pos() {
        let s = super::super::ass::parse_script(STYLES);
        let mut fonts = Fonts::default();
        if fonts.get("Arial", false, false).is_none() {
            return;
        }
        let lines = |l: &Layout| { let mut ys: Vec<i64> = l.glyphs.iter().map(|g| g.y.round() as i64).collect(); ys.dedup(); ys.len() };
        let two = layout_now(&mut fonts, &s, &s.styles[0], "One\\Ntwo", [0, 0, 0], 1280.0, 720.0);
        assert_eq!(lines(&two), 2);
        assert_eq!(lines(&layout_now(&mut fonts, &s, &s.styles[0], "One\\ntwo", [0, 0, 0], 1280.0, 720.0)), 1);
        assert_eq!(lines(&layout_now(&mut fonts, &s, &s.styles[0], "{\\q2}One\\ntwo", [0, 0, 0], 1280.0, 720.0)), 2);
        let long = "Smart wrapping of a long line that is wider than the screen can hold, so it breaks in two";
        let l = layout_now(&mut fonts, &s, &s.styles[0], long, [0, 0, 0], 1280.0, 720.0);
        assert_eq!(lines(&l), 2);
        // smart wrapping evens the two lines out: neither is more than a word wider than the other
        let ys: Vec<f64> = l.glyphs.iter().map(|g| g.y).collect();
        let span = |y: f64| { let xs: Vec<f64> = l.glyphs.iter().filter(|g| g.y == y).map(|g| g.x).collect(); xs.last().unwrap() - xs[0] };
        let (a, b) = (span(ys[0]), span(*ys.last().unwrap()));
        assert!((a - b).abs() < 160.0, "line widths {a} and {b}");
        // end-of-line wrapping fills the top line instead
        let eol = layout_now(&mut fonts, &s, &s.styles[0], &format!("{{\\q1}}{long}"), [0, 0, 0], 1280.0, 720.0);
        let first = |l: &Layout| l.glyphs.iter().filter(|g| g.y == l.glyphs[0].y).count();
        assert!(first(&eol) > first(&l), "wrap 1 puts more on the first line");
        let ink = l.ink.unwrap();
        assert!(ink[0] >= 40.0 && ink[2] <= 1240.0, "inside the margins: {ink:?}");
        assert_eq!(lines(&layout_now(&mut fonts, &s, &s.styles[0], &format!("{{\\q2}}{long}"), [0, 0, 0], 1280.0, 720.0)), 1);
        let p = layout_now(&mut fonts, &s, &s.styles[0], "{\\an7\\pos(100,200)}Hi", [0, 0, 0], 1280.0, 720.0);
        let ink = p.ink.unwrap();
        assert!((ink[0] - 100.0).abs() < 6.0 && ink[1] > 200.0 && ink[1] < 215.0, "{ink:?}");
    }
}
