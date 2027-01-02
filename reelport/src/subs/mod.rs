//! Subtitle files: reading text subtitle formats into timed cues (M11 stage 11c).
//!
//! `read` takes a file's bytes, works out its text encoding and its format, and gives the cues
//! with start and end in milliseconds and their text (plain, lines joined by `\n`; `raw` keeps
//! the markup). Every format's reader is written from public descriptions of the format; none
//! panics on damaged input.

pub mod ass;
pub mod draw;
pub mod drawing;
pub mod dvb;
pub mod embedded;
pub mod encoding;
mod html_names;
#[cfg(any(not(windows), test))]
mod pages;
pub mod ffi;
pub mod layout;
pub mod live;
pub mod lines;
pub mod markup;
pub mod modern;
pub mod pgs;
pub mod picture;
pub mod scripts;
pub mod spu;
pub mod srt;
pub mod tags;
pub mod vtt;

/// One timed piece of subtitle text.
#[derive(Debug, Clone, PartialEq)]
pub struct Cue {
    pub start_ms: f64,
    pub end_ms: f64,
    /// The text without markup, lines joined by `\n`.
    pub text: String,
    /// The text as written in the file (tags kept).
    pub raw: String,
    /// Placement written beside the times: WebVTT cue settings (`line:0 align:start`), SubRip's
    /// `X1:.. Y2:..` box; empty when there are none.
    pub settings: String,
}

/// The formats `read` knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Srt,
    /// Advanced SubStation Alpha (v4.00+).
    Ass,
    /// SubStation Alpha (v4.00).
    Ssa,
    WebVtt,
    /// YouTube's SubViewer-like `h:mm:ss.mmm,h:mm:ss.mmm` blocks.
    Sbv,
    /// SubViewer 2: an `[INFORMATION]` header, `hh:mm:ss.cc,hh:mm:ss.cc` blocks, `[br]` breaks.
    SubViewer,
    /// `{start frame}{end frame}text`.
    MicroDvd,
    /// `[start][end]text` in tenths of a second.
    Mpl2,
    /// Song lyrics: `[mm:ss.xx]text`, each line shown until the next.
    Lrc,
    /// Microsoft SAMI (.smi).
    Sami,
    /// W3C TTML, and DFXP (its older namespace).
    Ttml,
    /// 3GPP timed text (tx3g) in MP4 and QuickTime files.
    MovText,
}

/// What `read` may be told about the file.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Options {
    /// A legacy code page for files without a BOM that are not UTF-8 (the user's choice, or the
    /// system's ANSI page); None guesses.
    pub code_page: Option<u32>,
    /// The video's frame rate, for frame-counted formats (MicroDVD) whose file doesn't give one.
    pub fps: Option<f64>,
    /// The media's length, where the last line of lyrics ends; None: 5 s after it starts.
    pub duration_ms: Option<f64>,
}

/// A read subtitle file.
#[derive(Debug, Clone, PartialEq)]
pub struct Track {
    pub format: Format,
    /// The Windows code page the text was decoded from (65001 UTF-8, 1200 UTF-16 LE, 1201 UTF-16 BE).
    pub code_page: u32,
    /// The frame rate frame-counted times were turned into milliseconds with.
    pub fps: Option<f64>,
    /// True when that frame rate is the 23.976 default, neither in the file nor given.
    pub fps_assumed: bool,
    pub cues: Vec<Cue>,
    /// For ASS and SSA, the whole script (info, styles, events) for drawing it.
    pub script: Option<ass::Script>,
}

/// Why a subtitle file could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The bytes are not text in any encoding tried.
    NotText,
    /// The text is not a subtitle format this reader knows.
    UnknownFormat,
}

/// Reads a subtitle file.
pub fn read(bytes: &[u8], options: &Options) -> Result<Track, Error> {
    let (text, code_page) = encoding::decode(bytes, options.code_page).ok_or(Error::NotText)?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    // Every reader splits on LF. A file with no LF at all ends its lines with CR (old Mac); in
    // any other, a CR is noise ("\r\r\n" is a CRLF file converted twice) and goes.
    let text = match (text.contains('\r'), text.contains('\n')) {
        (true, true) => text.replace('\r', ""),
        (true, false) => text.replace('\r', "\n"),
        _ => text.to_owned(),
    };
    let text = text.as_str();
    let track = |format, cues| Track { format, code_page, fps: None, fps_assumed: false, cues, script: None };
    if ass::sniff(text) {
        let (cues, script) = ass::parse(text);
        let ssa = script.info("ScriptType").is_some_and(|v| v.eq_ignore_ascii_case("v4.00"))
            || text.lines().any(|l| l.trim().eq_ignore_ascii_case("[V4 Styles]"));
        return Ok(Track { script: Some(script), ..track(if ssa { Format::Ssa } else { Format::Ass }, cues) });
    }
    if vtt::sniff(text) {
        return Ok(track(Format::WebVtt, vtt::parse(text)));
    }
    if markup::sniff_sami(text) {
        return Ok(track(Format::Sami, markup::parse_sami(text)));
    }
    if markup::sniff_ttml(text) {
        return Ok(track(Format::Ttml, markup::parse_ttml(text)));
    }
    match lines::sniff(text) {
        Some(Format::Srt) => Ok(track(Format::Srt, srt::parse(text))),
        Some(f @ (Format::Sbv | Format::SubViewer)) => Ok(track(f, lines::parse_comma(text))),
        Some(Format::Mpl2) => Ok(track(Format::Mpl2, lines::parse_mpl2(text))),
        Some(Format::Lrc) => Ok(track(Format::Lrc, lines::parse_lrc(text, options.duration_ms))),
        Some(Format::MicroDvd) => {
            let (cues, fps, assumed) = lines::parse_microdvd(text, options.fps);
            Ok(Track { fps: Some(fps), fps_assumed: assumed, ..track(Format::MicroDvd, cues) })
        }
        _ => Err(Error::UnknownFormat),
    }
}

/// Parses `h:mm:ss,mmm` / `h:mm:ss.mmm` (hours of any length, 1-3 fraction digits) into
/// milliseconds.
pub(crate) fn clock(s: &str) -> Option<f64> {
    let s = s.trim();
    let (hms, frac) = match s.find([',', '.']) {
        Some(i) if i + 1 < s.len() => (&s[..i], &s[i + 1..]),
        Some(_) => return None, // a separator with no digits after it
        None => (s, ""),
    };
    let mut parts = hms.split(':');
    let (h, m, sec) = match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(h), Some(m), Some(s), None) => (h, m, s),
        (Some(m), Some(s), None, None) => ("0", m, s),
        _ => return None,
    };
    let ms = if frac.is_empty() {
        0.0
    } else {
        let digits: String = frac.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() || digits.len() != frac.len() {
            return None;
        }
        digits.parse::<f64>().ok()? * 10f64.powi(3 - digits.len() as i32)
    };
    Some(((num(h)? * 60.0 + num(m)?) * 60.0 + num(sec)?) * 1000.0 + ms)
}

/// For each start, the first later start that is greater, in one backward pass for the usual
/// case (later cues start at or after this one); out-of-order files fall back to a search.
pub(crate) fn next_starts(starts: &[f64]) -> Vec<Option<f64>> {
    let mut out = vec![None; starts.len()];
    let mut next_diff: Option<usize> = None; // the first later index whose start differs
    for i in (0..starts.len()).rev() {
        out[i] = match next_diff {
            Some(j) if starts[j] > starts[i] => Some(starts[j]),
            Some(j) => starts[j..].iter().copied().find(|&n| n > starts[i]),
            None => None,
        };
        if i > 0 && starts[i - 1] != starts[i] {
            next_diff = Some(i);
        }
    }
    out
}

/// A run of ASCII digits (spaces around allowed) as a number.
pub(crate) fn num(t: &str) -> Option<f64> {
    let t = t.trim();
    (!t.is_empty() && t.bytes().all(|b| b.is_ascii_digit())).then(|| t.parse().ok()).flatten()
}

/// Removes HTML-like tags (`<i>`, `</font>`, WebVTT `<c.red>`, `<v Name>`, `<00:00:08.300>`),
/// `{\an8}`-style ASS overrides, and decodes entities, keeping text that only looks like a tag
/// (`a < b > c`, `<not a tag>` stays when it isn't one of the known tag names).
fn strip_tags(s: &str) -> String {
    basic_entities(&strip_tags_with(s, String::push_str))
}

// A WebVTT tag separates text runs: `&co<i>py;</i>` is not a character reference.
fn strip_tags_with(s: &str, append: fn(&mut String, &str)) -> String {
    const TAGS: &[&str] = &["i", "b", "u", "s", "font", "ruby", "rt", "c", "v", "lang", "span"];
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find(['<', '{']) {
        append(&mut out, &rest[..i]);
        let tail = &rest[i..];
        if tail.starts_with("{\\") {
            if let Some(end) = tail.find('}') {
                rest = &tail[end + 1..];
                continue;
            }
        } else if tail.starts_with('<') {
            if let Some(end) = tail.find('>') {
                // a tag's name follows "<" or "</" directly: "< b >" is text
                let inner = tail[1..end].trim_start_matches('/');
                let name = inner.chars().take_while(|c| c.is_ascii_alphanumeric()).collect::<String>().to_ascii_lowercase();
                if TAGS.contains(&name.as_str()) || clock(inner).is_some() {
                    rest = &tail[end + 1..];
                    continue;
                }
            }
        }
        out.push(tail.chars().next().unwrap_or(' '));
        rest = &tail[tail.chars().next().map_or(1, char::len_utf8)..];
    }
    append(&mut out, rest);
    out
}

enum References {
    Basic,
    Html,
    HtmlToAss,
}

/// WebVTT and SAMI allow HTML names, some of which stand for two code points.
fn entities(s: &str) -> String {
    decode_entities(s, References::Html)
}

/// Keep the small set of names previously recognized in other formats.
fn basic_entities(s: &str) -> String {
    decode_entities(s, References::Basic)
}

/// Decode once, after stripping tags. Leave unknown or incomplete references as written.
fn decode_entities(s: &str, mode: References) -> String {
    use html_names::{LONGEST, NAMES};
    if !s.contains('&') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some((before, tail)) = rest.split_once('&') {
        out.push_str(before);
        // Stop at the longest name even if the input is a long run of ampersands.
        if let Some(end) = tail.bytes().take(LONGEST + 1).position(|b| b == b';') {
            let name = &tail[..end];
            if let Some(n) = name.strip_prefix('#').filter(|_| end <= 9) {
                let value = match n.strip_prefix(['x', 'X']) {
                    Some(h) => u32::from_str_radix(h, 16).ok(),
                    None => n.parse().ok(),
                };
                if let Some(c) = value.and_then(char::from_u32) {
                    out.push(c);
                    rest = &tail[end + 1..];
                    continue;
                }
            } else if !matches!(mode, References::Basic) || matches!(name, "amp" | "lt" | "gt" | "quot" | "apos" | "nbsp" | "lrm" | "rlm") {
                if let Ok(i) = NAMES.binary_search_by_key(&name, |&(key, _)| key) {
                    match (&mode, NAMES[i].1) {
                        // ASS cannot quote braces or a backslash. Keep the reference as text
                        // rather than turn a subtitle into a command or discard its contents.
                        (References::HtmlToAss, "{" | "}" | "\\") => {
                            out.push('&');
                            out.push_str(&tail[..=end]);
                        }
                        (References::HtmlToAss, "\n") => out.push_str("\\N"),
                        (_, value) => out.push_str(value),
                    }
                    rest = &tail[end + 1..];
                    continue;
                }
            }
        }
        out.push('&');
        rest = tail;
    }
    out.push_str(rest);
    out
}

/// A cue from its times and the text lines as written; `clean` turns one written line into
/// plain text (after the common tags and entities are gone).
pub(crate) fn cue(start_ms: f64, end_ms: f64, body: &[&str], settings: &str, clean: impl Fn(&str) -> String) -> Cue {
    text_cue(start_ms, end_ms, body, settings, |line| clean(&strip_tags(line)))
}

fn webvtt_cue(start_ms: f64, end_ms: f64, body: &[&str], settings: &str) -> Cue {
    text_cue(start_ms, end_ms, body, settings, |line| strip_tags_with(line, |out, s| out.push_str(&entities(s))))
}

fn text_cue(start_ms: f64, end_ms: f64, body: &[&str], settings: &str, clean: impl Fn(&str) -> String) -> Cue {
    let raw = body.join("\n");
    let text = body.iter().map(|l| clean(l).trim().to_owned()).collect::<Vec<_>>().join("\n");
    Cue { start_ms, end_ms, text, raw, settings: settings.trim().to_owned() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clocks_in_every_spelling() {
        assert_eq!(clock("00:00:01,500"), Some(1500.0));
        assert_eq!(clock("1:02:03.4"), Some(3_723_400.0));
        assert_eq!(clock("100:00:01,000"), Some(360_001_000.0));
        assert_eq!(clock("02:03.25"), Some(123_250.0));
        assert_eq!(clock("aa:00:01,000"), None);
        assert_eq!(clock("00:00:01,"), None);
        assert_eq!(clock("00:00:01,5x"), None);
    }

    #[test]
    fn tags_go_and_text_that_only_looks_like_a_tag_stays() {
        assert_eq!(strip_tags("<i>Italic</i> and <b>bold</b>"), "Italic and bold");
        assert_eq!(strip_tags("<font color=\"#ff0\">Yellow</font>"), "Yellow");
        assert_eq!(strip_tags("{\\an8}Top"), "Top");
        assert_eq!(strip_tags("Underline strike &amp; <not a tag>"), "Underline strike & <not a tag>");
        assert_eq!(strip_tags("a < b > c"), "a < b > c");
        assert_eq!(strip_tags("<v Alice>Voice</v> and <00:00:08.300>a <c.red.big>time</c>"), "Voice and a time");
        assert_eq!(entities("&amp;lt; &#233;&#xE9; &bogus; & x"), "&lt; éé &bogus; & x");
    }

    #[test]
    fn html_names_in_webvtt_and_sami() {
        let vtt = "WEBVTT\n\n00:01.000 --> 00:02.000\nTom &amp; Ren&eacute;e&hellip; &copy; &#233;\n";
        let sami = "<SAMI><BODY><SYNC Start=1000><P>Caf&eacute; &mdash; open&hellip;<SYNC Start=2000><P>&nbsp;</BODY></SAMI>";
        let v = read(vtt.as_bytes(), &Options::default()).unwrap();
        assert_eq!(v.cues[0].text, "Tom & Renée… © é");
        assert_eq!(v.cues[0].raw, "Tom &amp; Ren&eacute;e&hellip; &copy; &#233;");
        let s = read(sami.as_bytes(), &Options::default()).unwrap();
        assert_eq!(s.cues.len(), 1);
        assert_eq!(s.cues[0].text, "Café — open…");
        assert_eq!(s.cues[0].end_ms, 2000.0);
        assert!(modern::script(&v, 1280, 720).events[0].text.ends_with(&v.cues[0].text));
        let srt = read(b"1\n00:00:01,000 --> 00:00:02,000\n&copy; &amp;\n", &Options::default()).unwrap();
        assert_eq!(srt.cues[0].text, "&copy; &");
    }

    #[test]
    fn html_names_are_exact_and_decoded_only_once() {
        assert_eq!(entities("&CounterClockwiseContourIntegral; &NotEqualTilde;"), "∳ ≂\u{338}");
        assert_eq!(entities("&amp;copy; &copycat; &Copy; &copy"), "&copy; &copycat; &Copy; &copy");
        assert_eq!(entities("日&bad&copy;&#xE9;&#233; &#xD800;"), "日&bad©éé &#xD800;");
    }

    #[test]
    fn html_names_do_not_cross_markup_or_create_ass_commands() {
        let body = "&co<i>py;</i> &lbrace;word&rbrace; a&bsol;Nbc&NewLine;next";
        for input in [format!("WEBVTT\n\n00:01.000 --> 00:02.000\n{body}\n"),
                      format!("<SAMI><BODY><SYNC Start=1000><P>{body}</BODY></SAMI>")] {
            let track = read(input.as_bytes(), &Options::default()).unwrap();
            assert_eq!(track.cues[0].text, "&copy; {word} a\\Nbc\nnext");
            let script = modern::script(&track, 1280, 720);
            assert_eq!(ass::plain(&script.events[0].text, 0), "&copy; &lbrace;word&rbrace; a&bsol;Nbc\nnext");
        }
    }

    #[test]
    fn formats_are_told_apart_and_line_ends_mended() {
        let o = Options::default();
        let f = |s: &str| read(s.as_bytes(), &o).map(|t| t.format);
        assert_eq!(f("1\r00:00:01,000 --> 00:00:02,000\rHi\r\r"), Ok(Format::Srt));
        assert_eq!(read(b"1\r00:00:01,000 --> 00:00:02,000\rHi\r\r", &o).unwrap().cues[0].text, "Hi");
        assert_eq!(read(b"1\r\r\n00:00:01,000 --> 00:00:02,000\r\r\nHi\r\r\n", &o).unwrap().cues[0].text, "Hi");
        assert_eq!(f("WEBVTT\n\n00:01.000 --> 00:02.000\nHi\n"), Ok(Format::WebVtt));
        assert_eq!(f("0:00:01.000,0:00:02.000\nHi\n"), Ok(Format::Sbv));
        assert_eq!(f("[INFORMATION]\n[END INFORMATION]\n[SUBTITLE]\n00:00:01.00,00:00:02.00\nHi\n"), Ok(Format::SubViewer));
        assert_eq!(f("{1}{1}25\n{25}{50}Hi\n"), Ok(Format::MicroDvd));
        assert_eq!(f("[10][20]Hi\n"), Ok(Format::Mpl2));
        assert_eq!(f("[ti:Song]\n[00:01.00]Hi\n"), Ok(Format::Lrc));
        assert_eq!(f("[Script Info]\nScriptType: v4.00+\n"), Ok(Format::Ass));
        assert_eq!(f("[Script Info]\nScriptType: v4.00\n"), Ok(Format::Ssa));
        assert_eq!(f("<SAMI><BODY><SYNC Start=0><P>Hi</BODY></SAMI>"), Ok(Format::Sami));
        assert_eq!(f("<?xml version=\"1.0\"?>\n<tt xmlns=\"http://www.w3.org/ns/ttml\"><body/></tt>"), Ok(Format::Ttml));
        assert_eq!(f("just some text\n"), Err(Error::UnknownFormat));
        assert_eq!(read(&[0xFF, 0xFE, 0x00, 0xD8], &o).map(|t| t.cues.len()), Err(Error::UnknownFormat));
    }
}
