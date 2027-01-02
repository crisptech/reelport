//! The look of plain subtitles (SubRip, WebVTT and the other text formats): modern and smooth, not the old
//! closed-caption box (the user's choice for M11). They are turned into an ASS script in one style and drawn by the
//! same renderer as ASS: Segoe UI Semibold, white, a soft dark halo and a faint shadow, no box, set well above
//! the bottom and kept to short lines. Sizes follow the picture's height, so the look is the same at any
//! resolution. Simple markup (`<i>`, `<b>`, `<u>`, `<s>`, `<font color>`) and ASS override blocks written in
//! SubRip files (`{\an8}`) are kept.
//!
//! The halo is tuned by measure (work\m11\make_look.py): the letters' contrast against the ring just outside them,
//! at its brightest 10 %, is 6.2 to 20 : 1 on a bright sky, a dark night and a busy picture, at 720p and 360p
//! (WCAG AA asks 4.5); a thin 75 % edge measured 1.05 to 3.9 on the bright and busy ones.

use super::ass::{self, Event, Script};
use super::Track;

/// The style's numbers, as shares of the picture's height (and width for the side margins).
pub mod look {
    /// The font size in ASS terms (the line's height); with Segoe UI's metrics the letters are ~5 % tall.
    pub const SIZE: f64 = 0.066;
    /// The soft dark halo and the shadow's offset.
    pub const EDGE: f64 = 0.0062;
    pub const SHADOW: f64 = 0.0022;
    /// The edge's softness (an ASS \blur, in pixels of a 720-line picture).
    pub const SOFT: f64 = 1.3;
    /// The space below the lowest line, and on each side (lines wrap within the rest).
    pub const BOTTOM: f64 = 0.075;
    pub const SIDE: f64 = 0.12;
    /// Edge and shadow opacity (ASS alpha: 0 opaque, 255 clear).
    pub const EDGE_ALPHA: u8 = 0x00;
    pub const SHADOW_ALPHA: u8 = 0x50;
    pub const FONT: &str = "Segoe UI Semibold";
}

/// The ASS script that draws `track`'s cues in the modern style on a `w` x `h` picture.
pub fn script(track: &Track, w: u32, h: u32) -> Script {
    let (w, h) = (w.max(1) as f64, h.max(1) as f64);
    let size = (look::SIZE * h).round();
    let header = format!(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: {w}\nPlayResY: {h}\nWrapStyle: 0\nScaledBorderAndShadow: yes\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, \
         Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, \
         MarginR, MarginV, Encoding\nStyle: Modern,{font},{size},&H00FFFFFF,&H00FFFFFF,&H{ea:02X}000000,&H{sa:02X}000000,\
         0,0,0,0,100,100,0,0,1,{edge:.2},{shadow:.2},2,{side},{side},{bottom},1\n",
        font = look::FONT, ea = look::EDGE_ALPHA, sa = look::SHADOW_ALPHA, edge = look::EDGE * h, shadow = look::SHADOW * h,
        side = (look::SIDE * w).round(), bottom = (look::BOTTOM * h).round());
    let mut s = ass::parse_script(&header);
    let soft = format!("{{\\blur{:.2}}}", look::SOFT * h / 720.0);
    let html = matches!(track.format, super::Format::WebVtt | super::Format::Sami);
    s.events = track.cues.iter().filter(|c| c.end_ms > c.start_ms).map(|c| Event {
        layer: 0, start_ms: c.start_ms, end_ms: c.end_ms, style: "Modern".into(), name: String::new(),
        margin_l: 0, margin_r: 0, margin_v: 0, effect: String::new(),
        text: format!("{soft}{}", to_ass_with(if c.raw.is_empty() { &c.text } else { &c.raw }, html)),
    }).collect();
    s
}

/// A plain cue's text with its simple markup as ASS override tags; other tags dropped, `{...}` blocks kept.
pub fn to_ass(raw: &str) -> String {
    to_ass_with(raw, false)
}

fn to_ass_with(raw: &str, html: bool) -> String {
    let mut out = String::with_capacity(raw.len() + 16);
    // text between tags, its entities (&amp; &lt; ...) decoded once the tags are out, so `&lt;x&gt;` stays text
    let mut text = String::new();
    let flush = |text: &mut String, out: &mut String| {
        let mode = if html { super::References::HtmlToAss } else { super::References::Basic };
        out.push_str(&super::decode_entities(text, mode));
        text.clear();
    };
    let mut rest = raw;
    while let Some(c) = rest.chars().next() {
        if c == '<' {
            if let Some(end) = rest.find('>') {
                let tag = rest[1..end].trim().to_ascii_lowercase();
                flush(&mut text, &mut out);
                out.push_str(&tag_to_ass(&tag));
                rest = &rest[end + 1..];
                continue;
            }
        }
        match c {
            '\n' => text.push_str("\\N"),
            '\r' => {}
            _ => text.push(c),
        }
        rest = &rest[c.len_utf8()..];
    }
    flush(&mut text, &mut out);
    out
}

fn tag_to_ass(tag: &str) -> String {
    let (close, name) = match tag.strip_prefix('/') {
        Some(n) => (true, n.trim()),
        None => (false, tag),
    };
    let word = name.split(|c: char| c.is_whitespace() || c == '.' || c == '=').next().unwrap_or("");
    let on = if close { 0 } else { 1 };
    match word {
        "i" | "b" | "u" | "s" => format!("{{\\{word}{on}}}"),
        "font" if close => "{\\c}".into(),
        "font" => colour_of(name).map_or(String::new(), |c| format!("{{\\c&H{c:06X}&}}")),
        _ => String::new(),
    }
}

/// `color="#rrggbb"` (or a few names) in a `<font>` tag, as ASS 0xBBGGRR.
fn colour_of(tag: &str) -> Option<u32> {
    let at = tag.find("color")?;
    let v = tag[at + 5..].trim_start().strip_prefix('=')?.trim().trim_matches(|c| c == '"' || c == '\'');
    let v = v.split_whitespace().next()?;
    let rgb = if let Some(hex) = v.strip_prefix('#') {
        u32::from_str_radix(hex.get(..6)?, 16).ok()?
    } else {
        match v {
            "white" => 0xFFFFFF, "yellow" => 0xFFFF00, "red" => 0xFF0000, "green" => 0x00FF00, "lime" => 0x00FF00,
            "blue" => 0x0000FF, "cyan" => 0x00FFFF, "aqua" => 0x00FFFF, "magenta" => 0xFF00FF, "black" => 0x000000,
            _ => return None,
        }
    };
    Some(((rgb & 0xFF) << 16) | (rgb & 0xFF00) | (rgb >> 16))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn simple_markup_becomes_ass_tags() {
        assert_eq!(to_ass("<i>Hi</i> there\nyou"), "{\\i1}Hi{\\i0} there\\Nyou");
        assert_eq!(to_ass("<font color=\"#ffff00\">Yellow</font>"), "{\\c&H00FFFF&}Yellow{\\c}");
        assert_eq!(to_ass("{\\an8}Top <unknown>x</unknown>"), "{\\an8}Top x");
        assert_eq!(to_ass("a < b"), "a < b");
        assert_eq!(to_ass("<u>U</u> &amp; &lt;not a tag&gt;"), "{\\u1}U{\\u0} & <not a tag>");
    }

    #[test]
    fn a_plain_track_draws_in_the_modern_style() {
        let track = super::super::read(b"1\r\n00:00:01,000 --> 00:00:02,500\r\nHello <i>there</i>\r\n", &Default::default()).unwrap();
        let s = script(&track, 1280, 720);
        assert_eq!(s.events.len(), 1);
        assert_eq!((s.events[0].start_ms, s.events[0].end_ms), (1000.0, 2500.0));
        let st = &s.styles[0];
        assert_eq!((st.font.as_str(), st.size, st.margin_v), (look::FONT, 48.0, 54));
        assert!(s.events[0].text.ends_with("Hello {\\i1}there{\\i0}"), "{}", s.events[0].text);
        // the font is installed here, so the style is not quietly drawn in a fallback
        if cfg!(windows) {
            assert!(typeport::system::find(look::FONT, false, false).is_some(), "{} not found", look::FONT);
        }
    }
}
