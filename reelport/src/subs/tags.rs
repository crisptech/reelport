//! ASS override tags (M11 stage 11e), from the published tag list: an event's text as runs of text and
//! the tags in its `{...}` blocks, each tag typed. A tag without a value (`\b`, `\fs`, `\c`) is `None`: back
//! to the style's value. Text in a block that is not a tag is a comment and goes; damaged tags are skipped;
//! `\N`, `\n` and `\h` stay in the text for the layout. Nothing here panics on any input.

/// A clip's shape: a rectangle, or a drawing (with its scale, 1 = whole pixels, n = 1/2^(n-1)).
#[derive(Debug, Clone, PartialEq)]
pub enum Clip {
    Rect(f64, f64, f64, f64),
    Drawing(i32, String),
}

/// Karaoke kinds: `\k` (the syllable turns at once), `\kf`/`\K` (fills across), `\ko` (outline turns),
/// `\kt` (sets the syllable's start time).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Karaoke {
    Plain,
    Fill,
    Outline,
    Time,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Tag {
    /// 0 off, 1 on, or a weight (100-900).
    Bold(Option<i32>),
    Italic(Option<bool>),
    Underline(Option<bool>),
    Strike(Option<bool>),
    Border(Option<f64>),
    BorderX(Option<f64>),
    BorderY(Option<f64>),
    Shadow(Option<f64>),
    ShadowX(Option<f64>),
    ShadowY(Option<f64>),
    /// `\be`: edge blur passes.
    EdgeBlur(Option<f64>),
    /// `\blur`: Gaussian blur of the edges.
    Blur(Option<f64>),
    Font(Option<String>),
    Size(Option<f64>),
    ScaleX(Option<f64>),
    ScaleY(Option<f64>),
    Spacing(Option<f64>),
    RotX(Option<f64>),
    RotY(Option<f64>),
    /// `\frz` and `\fr`.
    RotZ(Option<f64>),
    ShearX(Option<f64>),
    ShearY(Option<f64>),
    Encoding(Option<i32>),
    /// `\c` and `\1c`-`\4c`: which colour (1 primary, 2 secondary, 3 outline, 4 shadow), 0xBBGGRR.
    Colour(u8, Option<u32>),
    /// `\alpha` (which 0: all four) and `\1a`-`\4a`: 0 opaque to 255 clear.
    Alpha(u8, Option<u8>),
    /// `\an` (numpad) and `\a` (SSA's numbering, given here as numpad). Only the first in a line counts.
    Align(i32),
    /// Karaoke with the syllable's length in centiseconds.
    Karaoke(Karaoke, f64),
    Wrap(Option<i32>),
    /// `\r` and `\rStyle`: back to the line's style, or to another style.
    Reset(Option<String>),
    Pos(f64, f64),
    /// `\move(x1, y1, x2, y2[, t1, t2])`, times in ms from the line's start.
    Move(f64, f64, f64, f64, Option<(f64, f64)>),
    Org(f64, f64),
    /// `\fad(in, out)` in ms.
    Fad(f64, f64),
    /// `\fade(a1, a2, a3, t1, t2, t3, t4)`.
    Fade([f64; 7]),
    /// `\t([t1, t2,] [accel,] tags)`: the tags animated from t1 to t2 (ms; None: the whole line).
    Transform(Option<(f64, f64)>, f64, Vec<Tag>),
    /// `\clip` and `\iclip` (inverse: true).
    Clip(bool, Clip),
    /// `\p`: drawing mode with its scale (0 off).
    Drawing(i32),
    /// `\pbo`: the drawing's baseline offset.
    Baseline(f64),
}

/// A piece of an event's text: text as written (with `\N`, `\n`, `\h`), or one override block's tags.
#[derive(Debug, Clone, PartialEq)]
pub enum Piece {
    Text(String),
    Tags(Vec<Tag>),
}

/// Splits an event's text into text and parsed override blocks. An unclosed `{` is text.
pub fn parse(text: &str) -> Vec<Piece> {
    let mut out = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        match rest.find('{') {
            Some(i) if rest[i..].contains('}') => {
                if i > 0 {
                    out.push(Piece::Text(rest[..i].to_owned()));
                }
                let end = i + rest[i..].find('}').unwrap_or(0);
                out.push(Piece::Tags(block(&rest[i + 1..end])));
                rest = &rest[end + 1..];
            }
            _ => {
                out.push(Piece::Text(rest.to_owned()));
                break;
            }
        }
    }
    out
}

/// The tags of one block's inside (between `{` and `}`).
pub fn block(s: &str) -> Vec<Tag> {
    let mut tags = Vec::new();
    let mut rest = s;
    while let Some(i) = rest.find('\\') {
        rest = &rest[i + 1..];
        let (tag, used) = one(rest);
        if let Some(t) = tag {
            tags.push(t);
        }
        rest = &rest[used.min(rest.len())..];
    }
    tags
}

/// Tag names, longest first where one starts another.
const NAMES: &[&str] = &["xshad", "yshad", "xbord", "ybord", "iclip", "alpha", "blur", "bord", "shad", "fscx", "fscy",
    "fsp", "frx", "fry", "frz", "fax", "fay", "fade", "fad", "clip", "move", "pos", "org", "pbo", "1c", "2c", "3c", "4c",
    "1a", "2a", "3a", "4a", "an", "be", "fn", "fs", "fr", "fe", "kf", "ko", "kt", "b", "i", "u", "s", "c", "a", "k", "K",
    "q", "r", "t", "p"];

/// One tag from just after its backslash: the tag (None when damaged or unknown) and the bytes it used.
fn one(s: &str) -> (Option<Tag>, usize) {
    let Some(name) = NAMES.iter().find(|n| s.starts_with(**n)) else {
        // unknown: skip to the next backslash
        return (None, s.find('\\').unwrap_or(s.len()));
    };
    let after = &s[name.len()..];
    if after.trim_start().starts_with('(') {
        let open = after.find('(').unwrap_or(0);
        let close = matching(&after[open..]).map_or(after.len(), |c| open + c);
        let inner = &after[open + 1..close.min(after.len()).max(open + 1)];
        let used = name.len() + (close + 1).min(after.len());
        return (with_args(name, inner), used);
    }
    // a value runs to the next backslash (a font or style name may hold spaces)
    let end = after.find('\\').unwrap_or(after.len());
    let v = after[..end].trim();
    (with_value(name, v), name.len() + end)
}

/// The index of the `)` that closes the `(` at the start of `s`.
fn matching(s: &str) -> Option<usize> {
    let mut depth = 0i32;
    for (i, c) in s.char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn float(v: &str) -> Option<f64> {
    // the leading number, as libass reads one ("12px" is 12; "abc" is none)
    let v = v.trim();
    let end = v.char_indices().find(|&(i, c)| !(c.is_ascii_digit() || c == '.' || ((c == '-' || c == '+') && i == 0)))
        .map_or(v.len(), |x| x.0);
    v[..end].parse::<f64>().ok().filter(|f| f.is_finite())
}

/// `&HBBGGRR&`, `&H...` or bare hex; the low 24 bits.
fn colour(v: &str) -> Option<u32> {
    let h = v.trim().trim_start_matches('&').trim_start_matches(['H', 'h']).trim_end_matches('&');
    let h: String = h.chars().take_while(char::is_ascii_hexdigit).collect();
    if h.is_empty() {
        return None;
    }
    u32::from_str_radix(&h[h.len().saturating_sub(8)..], 16).ok().map(|c| c & 0xFF_FFFF)
}

fn alpha(v: &str) -> Option<u8> {
    let h = v.trim().trim_start_matches('&').trim_start_matches(['H', 'h']).trim_end_matches('&');
    let h: String = h.chars().take_while(char::is_ascii_hexdigit).collect();
    if h.is_empty() {
        return None;
    }
    u32::from_str_radix(&h[h.len().saturating_sub(8)..], 16).ok().map(|a| (a & 0xFF) as u8)
}

/// SSA's `\a` numbering (1-3 bottom, 5-7 top, 9-11 middle) as numpad.
fn ssa_align(a: i32) -> i32 {
    let col = match a & 3 { 0 => 2, c => c };
    if a & 8 != 0 { 3 + col } else if a & 4 != 0 { 6 + col } else { col }
}

fn with_value(name: &str, v: &str) -> Option<Tag> {
    let f = || float(v);
    let flag = || float(v).map(|x| x != 0.0);
    let n = |which: &str| which.as_bytes()[0] - b'0';
    Some(match name {
        "b" => Tag::Bold(f().map(|x| x as i32)),
        "i" => Tag::Italic(flag()),
        "u" => Tag::Underline(flag()),
        "s" => Tag::Strike(flag()),
        "bord" => Tag::Border(f().map(|x| x.max(0.0))),
        "xbord" => Tag::BorderX(f().map(|x| x.max(0.0))),
        "ybord" => Tag::BorderY(f().map(|x| x.max(0.0))),
        "shad" => Tag::Shadow(f()),
        "xshad" => Tag::ShadowX(f()),
        "yshad" => Tag::ShadowY(f()),
        "be" => Tag::EdgeBlur(f().map(|x| x.max(0.0))),
        "blur" => Tag::Blur(f().map(|x| x.max(0.0))),
        "fn" => Tag::Font((!v.is_empty()).then(|| v.to_owned())),
        "fs" => Tag::Size(f().filter(|&x| x > 0.0)),
        "fscx" => Tag::ScaleX(f().map(|x| x.max(0.0))),
        "fscy" => Tag::ScaleY(f().map(|x| x.max(0.0))),
        "fsp" => Tag::Spacing(f()),
        "frx" => Tag::RotX(f()),
        "fry" => Tag::RotY(f()),
        "frz" | "fr" => Tag::RotZ(f()),
        "fax" => Tag::ShearX(f()),
        "fay" => Tag::ShearY(f()),
        "fe" => Tag::Encoding(f().map(|x| x as i32)),
        "c" => Tag::Colour(1, colour(v)),
        "1c" | "2c" | "3c" | "4c" => Tag::Colour(n(name), colour(v)),
        "alpha" => Tag::Alpha(0, alpha(v)),
        "1a" | "2a" | "3a" | "4a" => Tag::Alpha(n(name), alpha(v)),
        "an" => Tag::Align(f().map(|x| x as i32).filter(|a| (1..=9).contains(a))?),
        "a" => Tag::Align(f().map(|x| ssa_align(x as i32)).filter(|a| (1..=9).contains(a))?),
        "k" => Tag::Karaoke(Karaoke::Plain, f().unwrap_or(0.0)),
        "kf" | "K" => Tag::Karaoke(Karaoke::Fill, f().unwrap_or(0.0)),
        "ko" => Tag::Karaoke(Karaoke::Outline, f().unwrap_or(0.0)),
        "kt" => Tag::Karaoke(Karaoke::Time, f().unwrap_or(0.0)),
        "q" => Tag::Wrap(f().map(|x| x as i32).filter(|q| (0..=3).contains(q))),
        "r" => Tag::Reset((!v.is_empty()).then(|| v.to_owned())),
        "p" => Tag::Drawing(f().map_or(0, |x| x.max(0.0) as i32)),
        "pbo" => Tag::Baseline(f().unwrap_or(0.0)),
        _ => return None, // a tag that needs parentheses, written without them
    })
}

fn with_args(name: &str, inner: &str) -> Option<Tag> {
    let nums = || -> Vec<f64> { inner.split(',').filter_map(float).collect() };
    Some(match name {
        "pos" | "org" => {
            let v = nums();
            let (x, y) = (*v.first()?, *v.get(1)?);
            if name == "pos" { Tag::Pos(x, y) } else { Tag::Org(x, y) }
        }
        "move" => {
            let v = nums();
            let t = if v.len() >= 6 { Some((v[4], v[5])) } else { None };
            (v.len() >= 4).then(|| Tag::Move(v[0], v[1], v[2], v[3], t))?
        }
        "fad" => {
            let v = nums();
            (v.len() >= 2).then(|| Tag::Fad(v[0].max(0.0), v[1].max(0.0)))?
        }
        "fade" => {
            let v = nums();
            (v.len() >= 7).then(|| Tag::Fade([v[0], v[1], v[2], v[3], v[4], v[5], v[6]]))?
        }
        "clip" | "iclip" => {
            let inverse = name == "iclip";
            let parts: Vec<&str> = inner.split(',').collect();
            let v = nums();
            if parts.len() == 4 && v.len() == 4 {
                Tag::Clip(inverse, Clip::Rect(v[0], v[1], v[2], v[3]))
            } else {
                // a drawing, maybe after its scale
                let (scale, drawing) = match parts.as_slice() {
                    [s, d] if float(s).is_some() => (float(s).map_or(1, |x| x.max(1.0) as i32), d.trim()),
                    _ => (1, inner.trim()),
                };
                (!drawing.is_empty()).then(|| Tag::Clip(inverse, Clip::Drawing(scale, drawing.to_owned())))?
            }
        }
        "t" => {
            // the leading numbers (none, accel, t1 t2, or t1 t2 accel) then the tags from the first backslash
            let at = inner.find('\\')?;
            let lead: Vec<f64> = inner[..at].split(',').filter_map(float).collect();
            let (times, accel) = match lead.as_slice() {
                [] => (None, 1.0),
                [a] => (None, *a),
                [t1, t2] => (Some((*t1, *t2)), 1.0),
                [t1, t2, a, ..] => (Some((*t1, *t2)), *a),
            };
            let inner_tags: Vec<Tag> = block(&inner[at..]).into_iter().filter(|t| !matches!(t, Tag::Transform(..))).collect();
            Tag::Transform(times, if accel > 0.0 { accel } else { 1.0 }, inner_tags)
        }
        _ => with_value(name, inner)?, // \fs(20) and the like: the value in brackets
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tags_by_name_value_and_reset() {
        let t = block("\\b1\\i0\\u\\bord2.5\\xbord3\\shad-1\\fs40\\fscx150\\fsp-2\\frz30\\fr-5\\fnCourier New\\an8\\a6\\q2\\r\\rAlt");
        assert_eq!(t, vec![Tag::Bold(Some(1)), Tag::Italic(Some(false)), Tag::Underline(None), Tag::Border(Some(2.5)),
            Tag::BorderX(Some(3.0)), Tag::Shadow(Some(-1.0)), Tag::Size(Some(40.0)), Tag::ScaleX(Some(150.0)),
            Tag::Spacing(Some(-2.0)), Tag::RotZ(Some(30.0)), Tag::RotZ(Some(-5.0)), Tag::Font(Some("Courier New".into())),
            Tag::Align(8), Tag::Align(8), Tag::Wrap(Some(2)), Tag::Reset(None), Tag::Reset(Some("Alt".into()))]);
        assert_eq!(block("\\b700\\fs\\blur0.8\\be1"), vec![Tag::Bold(Some(700)), Tag::Size(None), Tag::Blur(Some(0.8)), Tag::EdgeBlur(Some(1.0))]);
    }

    #[test]
    fn colours_alphas_and_karaoke() {
        assert_eq!(block("\\c&H00FFFF&\\3c&HFF0000&\\1c&HFFFFFFFF&\\4c\\alpha&H80&\\2a&HFF\\1aFF"), vec![
            Tag::Colour(1, Some(0x00FFFF)), Tag::Colour(3, Some(0xFF0000)), Tag::Colour(1, Some(0xFFFFFF)), Tag::Colour(4, None),
            Tag::Alpha(0, Some(0x80)), Tag::Alpha(2, Some(0xFF)), Tag::Alpha(1, Some(0xFF))]);
        assert_eq!(block("\\k50\\K20\\kf30\\ko10\\kt100"), vec![Tag::Karaoke(Karaoke::Plain, 50.0), Tag::Karaoke(Karaoke::Fill, 20.0),
            Tag::Karaoke(Karaoke::Fill, 30.0), Tag::Karaoke(Karaoke::Outline, 10.0), Tag::Karaoke(Karaoke::Time, 100.0)]);
    }

    #[test]
    fn bracketed_tags_transforms_and_clips() {
        assert_eq!(block("\\pos(320,200)\\org(640, 360)\\move(10,20,30,40)\\move(1,2,3,4,100,200)\\fad(200,300)"), vec![
            Tag::Pos(320.0, 200.0), Tag::Org(640.0, 360.0), Tag::Move(10.0, 20.0, 30.0, 40.0, None),
            Tag::Move(1.0, 2.0, 3.0, 4.0, Some((100.0, 200.0))), Tag::Fad(200.0, 300.0)]);
        assert_eq!(block("\\fade(255,0,255,0,500,2000,2500)"), vec![Tag::Fade([255.0, 0.0, 255.0, 0.0, 500.0, 2000.0, 2500.0])]);
        assert_eq!(block("\\t(0,2000,\\fs96\\1c&H00FFFF&)\\t(0.5,\\frz360)\\t(\\alpha&HFF&)"), vec![
            Tag::Transform(Some((0.0, 2000.0)), 1.0, vec![Tag::Size(Some(96.0)), Tag::Colour(1, Some(0x00FFFF))]),
            Tag::Transform(None, 0.5, vec![Tag::RotZ(Some(360.0))]),
            Tag::Transform(None, 1.0, vec![Tag::Alpha(0, Some(0xFF))])]);
        assert_eq!(block("\\t(0,1000,\\clip(0,0,100,100))\\iclip(10,20,30,40)\\clip(2,m 0 0 l 10 0 10 10)\\clip(m 0 0 l 5 5)"), vec![
            Tag::Transform(Some((0.0, 1000.0)), 1.0, vec![Tag::Clip(false, Clip::Rect(0.0, 0.0, 100.0, 100.0))]),
            Tag::Clip(true, Clip::Rect(10.0, 20.0, 30.0, 40.0)), Tag::Clip(false, Clip::Drawing(2, "m 0 0 l 10 0 10 10".into())),
            Tag::Clip(false, Clip::Drawing(1, "m 0 0 l 5 5".into()))]);
        assert_eq!(block("\\p1\\pbo-5\\p0"), vec![Tag::Drawing(1), Tag::Baseline(-5.0), Tag::Drawing(0)]);
    }

    #[test]
    fn text_blocks_comments_and_damage() {
        assert_eq!(parse("Hi {\\b1}bold{a comment\\i1} x\\N{unclosed"), vec![Piece::Text("Hi ".into()), Piece::Tags(vec![Tag::Bold(Some(1))]),
            Piece::Text("bold".into()), Piece::Tags(vec![Tag::Italic(Some(true))]), Piece::Text(" x\\N{unclosed".into())]);
        // unknown tags, bracket tags without brackets, junk values: skipped, no panic; an unclosed bracket takes
        // the rest of the block (as libass does), so the \b after it is part of its argument
        assert_eq!(block("\\zz9\\fad\\an0\\an12\\b\\pos(1,"), vec![Tag::Bold(None)]);
        assert_eq!(block("\\pos(1,\\b"), vec![]);
        assert_eq!(block("\\pos(5)\\move(1,2)\\fade(1,2)\\clip()"), vec![]);
        for junk in ["\\", "\\t(", "\\t(\\t(\\b1))", "\\clip(1,2,3", "\\1c&H", "\\fs-5", "\\k", "\\(((", "\\é\\ü"] {
            let _ = block(junk);
        }
        assert_eq!(block("\\fs-5\\fs(20)"), vec![Tag::Size(None), Tag::Size(Some(20.0))]);
    }
}
