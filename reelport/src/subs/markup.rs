//! The tag-based formats, over one forgiving tokenizer (tags with quoted or bare attributes,
//! comments, `<?...?>`, CDATA; names compared without case or namespace prefix):
//! - SAMI (.smi): `<SYNC Start=ms>` starts a cue that runs to the next SYNC; a SYNC holding only
//!   `&nbsp;` just ends the one before. Files with several languages (`<P Class=ENCC>`,
//!   `<P Class=FRCC>`) give the first class's text.
//! - TTML and its older DFXP namespace (.ttml, .dfxp, .xml): `<p begin end|dur>` in `<div>`s in
//!   `<body>`, times relative to the parent's begin; clock (`00:00:01.5`), frames
//!   (`00:00:04:05` with `ttp:frameRate` and `ttp:frameRateMultiplier`), and offsets (`2.2s`,
//!   `7600ms`, `1.5m`, `1h`, `30f`, `60000000t` with `ttp:tickRate`). `<br/>` breaks a line.

use super::{basic_entities, clock, entities, Cue};

enum Token<'a> {
    Open { name: String, attrs: Vec<(String, String)>, closed: bool },
    Close(String),
    Text(&'a str),
}

/// A tag name without its namespace prefix, lower case.
fn local(name: &str) -> String {
    name.rsplit(':').next().unwrap_or(name).to_ascii_lowercase()
}

/// The tokens and the byte offset each starts at.
fn tokens(s: &str) -> Vec<(usize, Token<'_>)> {
    let mut out = Vec::new();
    let mut i = 0;
    let b = s.as_bytes();
    while i < s.len() {
        if b[i] != b'<' {
            let end = s[i..].find('<').map_or(s.len(), |n| i + n);
            out.push((i, Token::Text(&s[i..end])));
            i = end;
            continue;
        }
        let rest = &s[i..];
        let skip_to = |close: &str| rest.find(close).map_or(s.len(), |n| i + n + close.len());
        if rest.starts_with("<!--") {
            i = skip_to("-->");
        } else if let Some(cdata) = rest.strip_prefix("<![CDATA[") {
            let n = cdata.find("]]>").unwrap_or(cdata.len());
            out.push((i, Token::Text(&cdata[..n])));
            i = skip_to("]]>");
        } else if rest.starts_with("<?") || rest.starts_with("<!") {
            i = skip_to(">");
        } else {
            let tag = rest[1..].starts_with(|c: char| c.is_ascii_alphabetic() || c == '/');
            let Some(end) = rest.find('>').filter(|_| tag) else {
                out.push((i, Token::Text("<"))); // "a < 3" and the like are text
                i += 1;
                continue;
            };
            let inner = &rest[1..end];
            if let Some(name) = inner.strip_prefix('/') {
                out.push((i, Token::Close(local(name.trim()))));
            } else {
                let closed = inner.ends_with('/');
                let inner = inner.trim_end_matches('/');
                let name_end = inner.find(|c: char| c.is_whitespace()).unwrap_or(inner.len());
                out.push((i, Token::Open { name: local(&inner[..name_end]), attrs: attributes(&inner[name_end..]), closed }));
            }
            i += end + 1;
        }
    }
    out
}

/// `a="1" b='2' c=3 d` as (local name, value) pairs.
fn attributes(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = s.trim_start();
    while !rest.is_empty() {
        let name_end = rest.find(|c: char| c == '=' || c.is_whitespace()).unwrap_or(rest.len());
        let name = local(&rest[..name_end]);
        rest = rest[name_end..].trim_start();
        let value = if let Some(r) = rest.strip_prefix('=') {
            let r = r.trim_start();
            let (v, after) = match r.chars().next() {
                Some(q @ ('"' | '\'')) => {
                    let close = r[1..].find(q).map_or(r.len(), |n| n + 1);
                    (&r[1..close], r.get(close + 1..).unwrap_or(""))
                }
                _ => {
                    let e = r.find(char::is_whitespace).unwrap_or(r.len());
                    (&r[..e], &r[e..])
                }
            };
            rest = after.trim_start();
            basic_entities(v)
        } else {
            String::new()
        };
        if !name.is_empty() {
            out.push((name, value));
        }
    }
    out
}

fn attr<'a>(attrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    attrs.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
}

/// Text the way HTML and XML show it: runs of white space are one space, `\n` (from `<br>`) is
/// a line break, lines trimmed.
fn tidy(s: &str) -> String {
    let lines: Vec<String> = s.split('\n').map(|l| l.split_whitespace().collect::<Vec<_>>().join(" ")).collect();
    lines.join("\n").trim_matches('\n').to_owned()
}

/// Cues from (start, text, raw, settings); empty text only ends the cue before. A cue without a
/// later start lasts 5 s.
fn open_ended(items: Vec<(f64, String, String)>) -> Vec<Cue> {
    let mut cues = Vec::new();
    let next = super::next_starts(&items.iter().map(|x| x.0).collect::<Vec<_>>());
    for (i, (start, text, raw)) in items.iter().enumerate() {
        if text.is_empty() {
            continue;
        }
        let end = next[i].unwrap_or(start + 5000.0);
        cues.push(Cue { start_ms: *start, end_ms: end, text: text.clone(), raw: raw.clone(), settings: String::new() });
    }
    cues
}

fn head(text: &str) -> String {
    text.chars().take(4096).collect::<String>().to_ascii_lowercase()
}

/// Whether the text is SAMI.
pub fn sniff_sami(text: &str) -> bool {
    head(text).contains("<sami")
}

/// Whether the text is TTML or DFXP: a `<tt` (or `<tt:tt`, `<ns:tt`) root element.
pub fn sniff_ttml(text: &str) -> bool {
    let h = head(text);
    tokens(&h).iter().any(|(_, t)| matches!(t, Token::Open { name, .. } if name == "tt"))
}

pub fn parse_sami(text: &str) -> Vec<Cue> {
    let toks = tokens(text);
    let mut items: Vec<(f64, String, String)> = Vec::new();
    let mut current: Option<(f64, usize, String)> = None; // start, raw offset, text
    let mut class: Option<String> = None;
    let mut skipping = false;
    let flush = |c: Option<(f64, usize, String)>, end: usize, items: &mut Vec<(f64, String, String)>| {
        if let Some((s, from, t)) = c {
            items.push((s, tidy(&t), text[from..end].trim().to_owned()));
        }
    };
    for (pos, tok) in &toks {
        match tok {
            Token::Open { name, attrs, .. } if name == "sync" => {
                flush(current.take(), *pos, &mut items);
                let start = attr(attrs, "start").and_then(|v| v.trim().trim_end_matches("ms").trim().parse::<f64>().ok());
                current = start.map(|s| (s, pos + text[*pos..].find('>').map_or(0, |n| n + 1), String::new()));
                skipping = false;
            }
            Token::Open { name, attrs, .. } if name == "p" => {
                let c = attr(attrs, "class").map(str::to_ascii_lowercase);
                if class.is_none() {
                    class.clone_from(&c);
                }
                skipping = c.is_some() && c != class;
            }
            Token::Open { name, .. } if name == "br" => {
                if let (Some((_, _, t)), false) = (current.as_mut(), skipping) {
                    t.push('\n');
                }
            }
            Token::Close(name) if name == "body" || name == "sami" => {
                flush(current.take(), *pos, &mut items);
            }
            Token::Text(s) => {
                if let (Some((_, _, t)), false) = (current.as_mut(), skipping) {
                    t.push_str(&entities(&s.replace(['\n', '\t'], " ")));
                }
            }
            _ => {}
        }
    }
    flush(current.take(), text.len(), &mut items);
    open_ended(items)
}

/// TTML's timing parameters.
struct Rates {
    frame: f64,
    tick: f64,
}

/// A TTML time expression in milliseconds.
fn ttml_time(v: &str, r: &Rates) -> Option<f64> {
    let v = v.trim();
    let parts: Vec<&str> = v.split(':').collect();
    if parts.len() == 4 {
        // hh:mm:ss:ff (frames, maybe with .subframes)
        let base = clock(&parts[..3].join(":"))?;
        let frames: f64 = parts[3].parse().ok()?;
        return Some(base + frames * 1000.0 / r.frame);
    }
    if parts.len() >= 2 {
        return clock(v);
    }
    let unit_at = v.find(|c: char| c.is_ascii_alphabetic())?;
    let n: f64 = v[..unit_at].parse().ok()?;
    Some(match &v[unit_at..] {
        "h" => n * 3_600_000.0,
        "m" => n * 60_000.0,
        "s" => n * 1000.0,
        "ms" => n,
        "f" => n * 1000.0 / r.frame,
        "t" => n * 1000.0 / r.tick,
        _ => return None,
    })
}

pub fn parse_ttml(text: &str) -> Vec<Cue> {
    let toks = tokens(text);
    let mut rates = Rates { frame: 30.0, tick: 1.0 };
    // (element name, begin, end) of each open timed ancestor, absolute ms
    let mut stack: Vec<(String, f64, Option<f64>)> = Vec::new();
    let mut cues = Vec::new();
    let mut para: Option<(f64, Option<f64>, usize, String, String)> = None; // begin, end, raw from, text, region
    let mut depth_in_p = 0usize;
    for (pos, tok) in &toks {
        match tok {
            Token::Open { name, attrs, closed } => {
                if name == "tt" {
                    let frame = attr(attrs, "framerate").and_then(|v| v.trim().parse::<f64>().ok()).unwrap_or(30.0);
                    let mult = attr(attrs, "frameratemultiplier").and_then(|v| {
                        let mut it = v.split_whitespace().filter_map(|n| n.parse::<f64>().ok());
                        Some(it.next()? / it.next()?)
                    }).unwrap_or(1.0);
                    let sub = attr(attrs, "subframerate").and_then(|v| v.trim().parse::<f64>().ok()).unwrap_or(1.0);
                    rates.frame = frame * mult;
                    rates.tick = attr(attrs, "tickrate").and_then(|v| v.trim().parse().ok()).unwrap_or(rates.frame * sub);
                }
                if para.is_some() {
                    if name == "br" {
                        if let Some(p) = para.as_mut() {
                            p.3.push('\n');
                        }
                    } else if !closed {
                        depth_in_p += 1;
                    }
                    continue;
                }
                if !matches!(name.as_str(), "body" | "div" | "p") {
                    continue;
                }
                let (parent_begin, parent_end) = stack.last().map_or((0.0, None), |x| (x.1, x.2));
                let begin = attr(attrs, "begin").and_then(|v| ttml_time(v, &rates)).map_or(parent_begin, |b| parent_begin + b);
                let end = attr(attrs, "end").and_then(|v| ttml_time(v, &rates)).map(|e| parent_begin + e)
                    .or_else(|| attr(attrs, "dur").and_then(|v| ttml_time(v, &rates)).map(|d| begin + d))
                    .or(parent_end);
                if name == "p" {
                    if *closed {
                        continue;
                    }
                    let region = attr(attrs, "region").map(|r| format!("region:{r}")).unwrap_or_default();
                    let from = pos + text[*pos..].find('>').map_or(0, |n| n + 1);
                    para = Some((begin, end, from, String::new(), region));
                    depth_in_p = 0;
                } else if !closed {
                    stack.push((name.clone(), begin, end));
                }
            }
            Token::Close(name) => {
                if para.is_some() {
                    if depth_in_p > 0 {
                        depth_in_p -= 1;
                    } else if name == "p" {
                        if let Some((b, e, from, t, region)) = para.take() {
                            let t = tidy(&basic_entities(&t));
                            if let (Some(e), false) = (e, t.is_empty()) {
                                cues.push(Cue { start_ms: b, end_ms: e, text: t, raw: text[from..*pos].trim().to_owned(), settings: region });
                            }
                        }
                    }
                } else if stack.last().is_some_and(|x| &x.0 == name) {
                    stack.pop();
                }
            }
            Token::Text(s) => {
                if let Some(p) = para.as_mut() {
                    p.3.push_str(&s.replace(['\n', '\t'], " ")); // only <br/> breaks a line
                }
            }
        }
    }
    cues
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sami_syncs_blank_syncs_and_languages() {
        let smi = "<SAMI><HEAD><TITLE>T</TITLE><STYLE><!-- P { color: white } --></STYLE></HEAD><BODY>\n\
                   <SYNC Start=500><P Class=ENCC>Hello,\n  <i>subtitles</i>.<P Class=FRCC>Bonjour\n\
                   <SYNC Start=\"2000\"><P Class=ENCC>&nbsp;\n<SYNC Start=2200><P Class=ENCC>One<br>Two &amp; a < 3\n\
                   <SYNC Start=4000><P Class=ENCC>Last</BODY></SAMI>";
        assert!(sniff_sami(smi) && !sniff_ttml(smi));
        let c = parse_sami(smi);
        let got: Vec<(f64, f64, &str)> = c.iter().map(|c| (c.start_ms, c.end_ms, c.text.as_str())).collect();
        assert_eq!(got, vec![(500.0, 2000.0, "Hello, subtitles."), (2200.0, 4000.0, "One\nTwo & a < 3"), (4000.0, 9000.0, "Last")]);
    }

    #[test]
    fn ttml_times_nesting_and_breaks() {
        let tt = "<?xml version=\"1.0\"?>\n<tt:tt xmlns:tt=\"http://www.w3.org/ns/ttml\" ttp:frameRate=\"30\" ttp:frameRateMultiplier=\"1000 1001\" ttp:tickRate=\"10000000\">\
                  <tt:body><tt:div begin=\"10s\"><tt:p begin=\"00:00:00.500\" end=\"2s\" region=\"top\">Clock <tt:span tts:color=\"red\">red</tt:span>\n  text</tt:p>\
                  <tt:p begin=\"00:00:04:15\" dur=\"30f\">Frames<tt:br/>two</tt:p><tt:p begin=\"60000000t\" end=\"75000000t\"><![CDATA[a < b]]></tt:p>\
                  <tt:p begin=\"1s\">no end</tt:p></tt:div></tt:body></tt:tt>";
        assert!(sniff_ttml(tt));
        let c = parse_ttml(tt);
        assert_eq!(c.len(), 3, "{c:?}");
        assert_eq!((c[0].start_ms, c[0].end_ms, c[0].text.as_str(), c[0].settings.as_str()), (10_500.0, 12_000.0, "Clock red text", "region:top"));
        let fps = 30_000.0 / 1001.0;
        assert!((c[1].start_ms - (14_000.0 + 15_000.0 / fps)).abs() < 1e-6 && (c[1].end_ms - c[1].start_ms - 30_000.0 / fps).abs() < 1e-6);
        assert_eq!(c[1].text, "Frames\ntwo");
        assert_eq!((c[2].start_ms, c[2].end_ms, c[2].text.as_str()), (16_000.0, 17_500.0, "a < b"));
    }
}
