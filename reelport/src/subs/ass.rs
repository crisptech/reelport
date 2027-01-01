//! Advanced SubStation Alpha (.ass, v4.00+) and SubStation Alpha (.ssa, v4.00), from the
//! published format description: `[Script Info]` key: value lines, a styles section (`[V4+ Styles]`
//! or `[V4 Styles]`) and `[Events]`, each with a `Format:` line naming the fields of the
//! `Style:` / `Dialogue:` lines after it. The last field (Text) may hold commas. Times are
//! `h:mm:ss.cc`. Text has `{\override}` blocks, `\N` (line break), `\n` (a break only under wrap
//! style 2, else a space) and `\h` (a hard space); between `{\p1}` and `{\p0}` it is a drawing.
//!
//! The whole script is kept (`Script`) for drawing it; the cues carry the plain text.

use super::{clock, Cue};

/// One style, with SSA's values turned into ASS's (colours as 0xAABBGGRR with alpha 0 opaque,
/// alignment as a numpad 1-9).
#[derive(Debug, Clone, PartialEq)]
pub struct Style {
    pub name: String,
    pub font: String,
    pub size: f64,
    pub primary: u32,
    pub secondary: u32,
    pub outline_colour: u32,
    pub back: u32,
    /// 0 off, -1 or 1 on, or a font weight (700).
    pub bold: i32,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub scale_x: f64,
    pub scale_y: f64,
    pub spacing: f64,
    pub angle: f64,
    /// 1 outline and shadow, 3 opaque box.
    pub border_style: i32,
    pub outline: f64,
    pub shadow: f64,
    pub alignment: i32,
    pub margin_l: i32,
    pub margin_r: i32,
    pub margin_v: i32,
    pub encoding: i32,
}

impl Default for Style {
    fn default() -> Self {
        Style {
            name: "Default".into(), font: "Arial".into(), size: 20.0, primary: 0x00FF_FFFF, secondary: 0x0000_FFFF,
            outline_colour: 0, back: 0, bold: 0, italic: false, underline: false, strike: false, scale_x: 100.0,
            scale_y: 100.0, spacing: 0.0, angle: 0.0, border_style: 1, outline: 2.0, shadow: 2.0, alignment: 2,
            margin_l: 10, margin_r: 10, margin_v: 10, encoding: 1,
        }
    }
}

/// One `Dialogue:` line.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub layer: i32,
    pub start_ms: f64,
    pub end_ms: f64,
    pub style: String,
    pub name: String,
    pub margin_l: i32,
    pub margin_r: i32,
    pub margin_v: i32,
    pub effect: String,
    /// The text as written, override blocks and all.
    pub text: String,
}

/// A whole script.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Script {
    /// `[Script Info]` in file order (`PlayResX`, `WrapStyle`, `ScaledBorderAndShadow`...).
    pub info: Vec<(String, String)>,
    pub styles: Vec<Style>,
    pub events: Vec<Event>,
}

impl Script {
    /// A `[Script Info]` value by its key (any case).
    pub fn info(&self, key: &str) -> Option<&str> {
        self.info.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)).map(|(_, v)| v.as_str())
    }

    /// A style by name (any case, a leading `*` ignored, as VSFilter does), else the first.
    pub fn style(&self, name: &str) -> Option<&Style> {
        let name = name.trim().trim_start_matches('*');
        self.styles.iter().find(|s| s.name.eq_ignore_ascii_case(name)).or_else(|| self.styles.first())
    }
}

/// Whether the text is (A)SS: a known section header among its first lines.
pub fn sniff(text: &str) -> bool {
    text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with(';')).take(5).any(|l| {
        ["[script info]", "[v4+ styles]", "[v4 styles]", "[v4 styles+]", "[events]"].contains(&l.to_ascii_lowercase().as_str())
    })
}

/// `&HAABBGGRR&`, `&HBBGGRR`, `#...` hex or SSA's decimal; None when neither.
pub fn colour(v: &str) -> Option<u32> {
    let v = v.trim().trim_end_matches('&');
    if let Some(h) = v.strip_prefix("&H").or_else(|| v.strip_prefix("&h")).or_else(|| v.strip_prefix('&')) {
        return u32::from_str_radix(h, 16).ok();
    }
    // decimal, which may be negative (signed 32-bit in old SSA writers)
    v.parse::<i64>().ok().map(|n| n as u32)
}

fn flag(v: &str) -> i32 {
    v.trim().parse::<f64>().map_or(0, |f| f as i32)
}

fn float(v: &str, default: f64) -> f64 {
    v.trim().parse().unwrap_or(default)
}

/// SSA v4 alignment (1-3 bottom, 5-7 top, 9-11 middle; +4/+8 flags) as a numpad 1-9.
fn ssa_alignment(a: i32) -> i32 {
    let col = match a & 3 { 0 => 2, c => c };
    match a {
        _ if a & 8 != 0 => 3 + col,  // middle
        _ if a & 4 != 0 => 6 + col,  // top
        _ => col,
    }
}

fn parse_style(fields: &[String], values: &[&str], ssa: bool) -> Style {
    let mut s = Style::default();
    for (f, v) in fields.iter().zip(values) {
        let v = v.trim();
        match f.as_str() {
            "name" => s.name = v.to_owned(),
            "fontname" => s.font = v.to_owned(),
            "fontsize" => s.size = float(v, s.size),
            "primarycolour" | "primarycolor" => s.primary = colour(v).unwrap_or(s.primary),
            "secondarycolour" | "secondarycolor" => s.secondary = colour(v).unwrap_or(s.secondary),
            "outlinecolour" | "outlinecolor" | "tertiarycolour" | "tertiarycolor" => s.outline_colour = colour(v).unwrap_or(s.outline_colour),
            "backcolour" | "backcolor" => s.back = colour(v).unwrap_or(s.back),
            "bold" => s.bold = flag(v),
            "italic" => s.italic = flag(v) != 0,
            "underline" => s.underline = flag(v) != 0,
            "strikeout" => s.strike = flag(v) != 0,
            "scalex" => s.scale_x = float(v, 100.0),
            "scaley" => s.scale_y = float(v, 100.0),
            "spacing" => s.spacing = float(v, 0.0),
            "angle" => s.angle = float(v, 0.0),
            "borderstyle" => s.border_style = flag(v),
            "outline" => s.outline = float(v, s.outline),
            "shadow" => s.shadow = float(v, s.shadow),
            "alignment" => s.alignment = if ssa { ssa_alignment(flag(v)) } else { flag(v).clamp(1, 9) },
            "marginl" => s.margin_l = flag(v),
            "marginr" => s.margin_r = flag(v),
            "marginv" => s.margin_v = flag(v),
            "encoding" => s.encoding = flag(v),
            _ => {}
        }
    }
    s
}

/// Splits `values` into at most `n` fields (the last keeps its commas).
fn split_fields(values: &str, n: usize) -> Vec<&str> {
    values.splitn(n.max(1), ',').collect()
}

const EVENT_FIELDS: &[&str] = &["layer", "start", "end", "style", "name", "marginl", "marginr", "marginv", "effect", "text"];
const SSA_STYLE_FIELDS: &[&str] = &["name", "fontname", "fontsize", "primarycolour", "secondarycolour", "tertiarycolour",
    "backcolour", "bold", "italic", "borderstyle", "outline", "shadow", "alignment", "marginl", "marginr", "marginv",
    "alphalevel", "encoding"];
const ASS_STYLE_FIELDS: &[&str] = &["name", "fontname", "fontsize", "primarycolour", "secondarycolour", "outlinecolour",
    "backcolour", "bold", "italic", "underline", "strikeout", "scalex", "scaley", "spacing", "angle", "borderstyle",
    "outline", "shadow", "alignment", "marginl", "marginr", "marginv", "encoding"];

fn names(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| (*s).to_owned()).collect()
}

pub fn parse_script(text: &str) -> Script {
    #[derive(PartialEq)]
    enum Section { Info, Styles, Events, Other }
    let mut script = Script::default();
    let mut section = Section::Other;
    let mut ssa = false;
    let (mut style_fields, mut event_fields): (Option<Vec<String>>, Option<Vec<String>>) = (None, None);
    let default_events = names(EVENT_FIELDS);
    for line in text.lines() {
        let line = line.trim_start();
        if line.starts_with('[') && line.trim_end().ends_with(']') {
            let name = line.trim_end().to_ascii_lowercase();
            section = match name.as_str() {
                "[script info]" => Section::Info,
                "[v4+ styles]" | "[v4 styles+]" => Section::Styles,
                "[v4 styles]" => { ssa = true; Section::Styles }
                "[events]" => Section::Events,
                _ => Section::Other, // [Fonts], [Graphics], [Aegisub Project Garbage]...
            };
            continue;
        }
        let Some((key, value)) = line.split_once(':') else { continue };
        let key = key.trim();
        match section {
            Section::Info if !line.starts_with(';') => {
                if key.eq_ignore_ascii_case("ScriptType") && value.trim().eq_ignore_ascii_case("v4.00") {
                    ssa = true;
                }
                script.info.push((key.to_owned(), value.trim().to_owned()));
            }
            Section::Styles if key.eq_ignore_ascii_case("Format") => {
                style_fields = Some(value.split(',').map(|f| f.trim().to_ascii_lowercase()).collect());
            }
            Section::Styles if key.eq_ignore_ascii_case("Style") => {
                let fields = style_fields.clone().unwrap_or_else(|| names(if ssa { SSA_STYLE_FIELDS } else { ASS_STYLE_FIELDS }));
                let values = split_fields(value, fields.len());
                script.styles.push(parse_style(&fields, &values, ssa));
            }
            Section::Events if key.eq_ignore_ascii_case("Format") => {
                event_fields = Some(value.split(',').map(|f| f.trim().to_ascii_lowercase()).collect());
            }
            Section::Events if key.eq_ignore_ascii_case("Dialogue") => {
                let fields = event_fields.as_ref().unwrap_or(&default_events);
                if let Some(e) = parse_event(fields, value) {
                    script.events.push(e);
                }
            }
            _ => {}
        }
    }
    script
}

fn parse_event(fields: &[String], value: &str) -> Option<Event> {
    let values = split_fields(value.strip_prefix(' ').unwrap_or(value), fields.len());
    let get = |name: &str| fields.iter().position(|f| f == name).and_then(|i| values.get(i)).copied();
    let start = clock(get("start")?)?;
    let end = clock(get("end")?)?;
    let int = |name: &str| get(name).map_or(0, |v| v.trim().parse::<i32>().unwrap_or(0));
    Some(Event {
        layer: get("layer").and_then(|v| v.trim().parse().ok()).unwrap_or(0),
        start_ms: start,
        end_ms: end,
        style: get("style").unwrap_or("Default").trim().to_owned(),
        name: get("name").unwrap_or("").trim().to_owned(),
        margin_l: int("marginl"),
        margin_r: int("marginr"),
        margin_v: int("marginv"),
        effect: get("effect").unwrap_or("").trim().to_owned(),
        text: get("text").unwrap_or("").to_owned(),
    })
}

/// The last `\<tag><digits>` in an override block (`\p1`, `\q2`), not `\pos` and the like.
fn last_number_tag(block: &str, tag: char) -> Option<i32> {
    let mut found = None;
    let b = block.as_bytes();
    for (i, _) in block.match_indices('\\') {
        if b.get(i + 1) == Some(&(tag as u8)) {
            let digits: String = block[i + 2..].chars().take_while(char::is_ascii_digit).collect();
            if !digits.is_empty() {
                found = digits.parse().ok();
            }
        }
    }
    found
}

/// An event's text as plain text: override blocks gone, drawings left out, `\N` a line break,
/// `\n` a break under wrap style 2 (from the script or a `\q2` before it) else a space, `\h` a
/// space.
pub fn plain(text: &str, wrap_style: i32) -> String {
    let mut out = String::with_capacity(text.len());
    let (mut drawing, mut wrap) = (false, wrap_style);
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if c == '{' {
            if let Some(end) = rest.find('}') {
                let block = &rest[1..end];
                if let Some(p) = last_number_tag(block, 'p') {
                    drawing = p > 0;
                }
                if let Some(q) = last_number_tag(block, 'q') {
                    wrap = q;
                }
                rest = &rest[end + 1..];
                continue;
            }
        }
        if c == '\\' {
            let next = rest[1..].chars().next();
            let sub = match next {
                Some('N') => Some('\n'),
                Some('n') => Some(if wrap == 2 { '\n' } else { ' ' }),
                Some('h') => Some(' '),
                _ => None,
            };
            if let Some(s) = sub {
                if !drawing {
                    out.push(s);
                }
                rest = &rest[2..];
                continue;
            }
        }
        if !drawing {
            out.push(c);
        }
        rest = &rest[c.len_utf8()..];
    }
    out.lines().map(str::trim).collect::<Vec<_>>().join("\n")
}

/// The script and its events as cues.
pub fn parse(text: &str) -> (Vec<Cue>, Script) {
    let script = parse_script(text);
    let wrap = script.info("WrapStyle").and_then(|v| v.trim().parse().ok()).unwrap_or(0);
    let cues = script.events.iter().map(|e| Cue {
        start_ms: e.start_ms,
        end_ms: e.end_ms,
        text: plain(&e.text, wrap),
        raw: e.text.clone(),
        settings: String::new(),
    }).collect();
    (cues, script)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ASS: &str = "[Script Info]\n; a comment: with a colon\nScriptType: v4.00+\nPlayResX: 1280\nWrapStyle: 0\n\n\
        [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
        Style: Big,Arial,72,&H0000FFFF,&H00FF8000,&H00FF0000,&H80000000,-1,0,0,0,150,80,4,10,3,4,0,5,40,41,42,1\n\n\
        [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
        Comment: 0,0:00:00.00,0:00:01.00,Big,,0,0,0,,not shown\n\
        Dialogue: 1,0:00:00.50,0:00:02.00,big,Bob,0,0,7,,{\\an8\\pos(1,2)}Hello, world\\Nnext\\nsoft\\hhard\n\
        Dialogue: 0,0:00:02.00,100:00:01.00,Big,,0,0,0,,{\\q2}a\\nb {\\p1}m 0 0 l 1 1{\\p0} c {\\k50}d\n";

    #[test]
    fn sections_styles_events_and_plain_text() {
        assert!(sniff(ASS) && !sniff("1\n00:00:01,000 --> 00:00:02,000\nHi\n"));
        let (cues, s) = parse(ASS);
        assert_eq!(s.info("playresx"), Some("1280"));
        let st = s.style("BIG").unwrap();
        assert_eq!((st.font.as_str(), st.size, st.primary, st.back, st.bold), ("Arial", 72.0, 0x0000_FFFF, 0x8000_0000, -1));
        assert_eq!((st.scale_x, st.scale_y, st.spacing, st.angle, st.border_style, st.alignment), (150.0, 80.0, 4.0, 10.0, 3, 5));
        assert_eq!((st.margin_l, st.margin_r, st.margin_v), (40, 41, 42));
        assert_eq!(cues.len(), 2);
        assert_eq!((cues[0].start_ms, cues[0].end_ms), (500.0, 2000.0));
        assert_eq!(cues[0].text, "Hello, world\nnext soft hard");
        assert_eq!((s.events[0].layer, s.events[0].name.as_str(), s.events[0].margin_v), (1, "Bob", 7));
        assert_eq!(cues[1].end_ms, 360_001_000.0);
        assert_eq!(cues[1].text, "a\nb  c d");
    }

    #[test]
    fn ssa_v4_colours_and_alignment() {
        let ssa = "[Script Info]\nScriptType: v4.00\n\n[V4 Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, TertiaryColour, BackColour, Bold, Italic, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, AlphaLevel, Encoding\n\
            Style: Top,Arial,48,65535,16744448,255,0,-1,0,1,3,1,6,40,40,40,0,1\nStyle: Mid,Arial,48,16777215,0,0,0,0,-1,1,3,1,10,40,40,40,0,1\n\n\
            [Events]\nFormat: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
            Dialogue: Marked=0,0:00:06.00,0:00:07.50,Top,,0000,0000,0000,,Two lines\\Nin SSA\n";
        let (cues, s) = parse(ssa);
        assert_eq!((s.styles[0].primary, s.styles[0].outline_colour, s.styles[0].alignment), (0xFFFF, 255, 8));
        assert_eq!(s.styles[1].alignment, 5);
        assert_eq!((cues[0].start_ms, cues[0].text.as_str()), (6000.0, "Two lines\nin SSA"));
        assert_eq!([1, 2, 3, 5, 6, 7, 9, 10, 11].map(ssa_alignment), [1, 2, 3, 7, 8, 9, 4, 5, 6]);
    }
}
