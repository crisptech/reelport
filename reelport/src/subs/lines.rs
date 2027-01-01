//! The line-based formats, and telling them and SubRip apart:
//! - SBV (YouTube) and SubViewer 2: `start,end` lines (`h:mm:ss.mmm` / `hh:mm:ss.cc`), text lines
//!   up to a blank line; SubViewer has an `[INFORMATION]` header and `[br]` line breaks.
//! - MicroDVD: `{start frame}{end frame}text`, `|` between lines, `{y:i}`-style control codes;
//!   a first cue `{1}{1}23.976` gives the frame rate.
//! - MPL2: `[start][end]text` in tenths of a second, `|` between lines, `/` at a line's start for
//!   italics.
//! - LRC lyrics: `[mm:ss.xx]` stamps (several may share a line), `[ti:]`-style tags, `[offset:ms]`
//!   (positive shows the lyrics sooner), `<mm:ss.xx>` word stamps; a line lasts until the next.
//!
//! An empty end (`{25}{}`, `[10][]`) runs to the next cue's start.

use super::{clock, cue, num, srt, Cue, Format};

/// `start,end` with both sides clocks (`0:00:01.000,0:00:02.000`).
fn comma_timing(line: &str) -> Option<(f64, f64, usize)> {
    let (a, b) = line.trim().split_once(',')?;
    if !a.contains(':') || !b.contains(':') {
        return None;
    }
    let digits = a.rsplit('.').next().map_or(0, str::len);
    Some((clock(a)?, clock(b)?, digits))
}

/// `{a}{b}rest` or `[a][b]rest` with `open`/`close` the brackets: (a, b or None, rest).
fn two_numbers(line: &str, open: char, close: char) -> Option<(f64, Option<f64>, &str)> {
    let r = line.trim_start().strip_prefix(open)?;
    let (a, r) = r.split_once(close)?;
    let r = r.strip_prefix(open)?;
    let (b, rest) = r.split_once(close)?;
    let b = if b.trim().is_empty() { None } else { Some(num(b)?) };
    Some((num(a)?, b, rest))
}

/// An LRC stamp's inside (`mm:ss.xx`, `mm:ss:xx`, `mm:ss`) in milliseconds.
fn lrc_time(t: &str) -> Option<f64> {
    let parts: Vec<&str> = t.trim().split(':').collect();
    match parts.as_slice() {
        [m, s, cs] if !s.contains('.') && !cs.contains('.') => clock(&format!("{m}:{s}.{cs}")),
        _ => clock(t),
    }
}

/// The format of a text that isn't WebVTT: by the first line that has one's shape.
pub fn sniff(text: &str) -> Option<Format> {
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()).take(40) {
        if srt::timing(line).is_some() {
            return Some(Format::Srt);
        }
        if line.eq_ignore_ascii_case("[INFORMATION]") {
            return Some(Format::SubViewer);
        }
        if let Some((_, _, digits)) = comma_timing(line) {
            return Some(if digits == 2 { Format::SubViewer } else { Format::Sbv });
        }
        if two_numbers(line, '{', '}').is_some() {
            return Some(Format::MicroDvd);
        }
        if two_numbers(line, '[', ']').is_some() {
            return Some(Format::Mpl2);
        }
        if line.strip_prefix('[').and_then(|r| r.split_once(']')).is_some_and(|(t, _)| lrc_time(t).is_some()) {
            return Some(Format::Lrc);
        }
    }
    None
}

/// SBV and SubViewer 2.
pub fn parse_comma(text: &str) -> Vec<Cue> {
    let mut cues = Vec::new();
    let mut current: Option<(f64, f64, Vec<String>)> = None;
    let finish = |(s, e, body): (f64, f64, Vec<String>)| {
        let lines: Vec<&str> = body.iter().map(String::as_str).collect();
        cue(s, e, &lines, "", str::to_owned)
    };
    for line in text.lines() {
        if let Some((s, e, _)) = comma_timing(line) {
            if let Some(c) = current.take() {
                cues.push(finish(c));
            }
            current = Some((s, e, Vec::new()));
        } else if line.trim().is_empty() {
            if let Some(c) = current.take() {
                cues.push(finish(c));
            }
        } else if let Some((_, _, body)) = current.as_mut() {
            body.extend(split_br(line));
        }
    }
    if let Some(c) = current.take() {
        cues.push(finish(c));
    }
    cues
}

/// A SubViewer line split at its `[br]`s (any case).
fn split_br(line: &str) -> Vec<String> {
    let lower = line.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(i) = lower[from..].find("[br]") {
        out.push(line[from..from + i].to_owned());
        from += i + 4;
    }
    out.push(line[from..].to_owned());
    out
}

/// Cues from `(start, end or None, text)` in file order; a missing end runs to the next start.
fn with_open_ends(items: Vec<(f64, Option<f64>, &str)>, clean: impl Fn(&str) -> String + Copy) -> Vec<Cue> {
    let starts: Vec<f64> = items.iter().map(|x| x.0).collect();
    items.iter().enumerate().map(|(i, &(s, e, t))| {
        let end = e.unwrap_or_else(|| starts.get(i + 1).copied().filter(|&n| n > s).unwrap_or(s + 5000.0));
        let body: Vec<&str> = t.split('|').collect();
        let mut c = cue(s, end, &body, "", clean);
        c.raw = t.to_owned();
        c
    }).collect()
}

/// MPL2, in tenths of a second.
pub fn parse_mpl2(text: &str) -> Vec<Cue> {
    let items = text.lines().filter_map(|l| two_numbers(l, '[', ']'))
        .map(|(a, b, t)| (a * 100.0, b.map(|b| b * 100.0), t)).collect();
    with_open_ends(items, |l| l.trim_start().strip_prefix('/').unwrap_or(l).to_owned())
}

/// MicroDVD: the cues, the frame rate used and whether it was assumed. The file's `{1}{1}fps`
/// line wins over `fps` (the video's); with neither, 23.976.
pub fn parse_microdvd(text: &str, fps: Option<f64>) -> (Vec<Cue>, f64, bool) {
    let mut items: Vec<(f64, Option<f64>, &str)> = text.lines().filter_map(|l| two_numbers(l, '{', '}')).collect();
    let in_file = items.first().filter(|x| x.0 <= 1.0).and_then(|x| x.2.trim().parse::<f64>().ok())
        .filter(|f| (5.0..=200.0).contains(f));
    if in_file.is_some() {
        items.remove(0);
    }
    let (rate, assumed) = match (in_file, fps) {
        (Some(f), _) | (None, Some(f)) => (f, false),
        (None, None) => (23.976, true),
    };
    // 23.976, 29.97 and 59.94 are rounded spellings of 24000/1001, 30000/1001 and 60000/1001
    let exact = [24000.0 / 1001.0, 30000.0 / 1001.0, 60000.0 / 1001.0, 48000.0 / 1001.0]
        .into_iter().find(|r| (r - rate).abs() < 0.0015).unwrap_or(rate);
    let ms = 1000.0 / exact;
    let items = items.into_iter().map(|(a, b, t)| (a * ms, b.map(|b| b * ms), t)).collect();
    (with_open_ends(items, strip_control_codes), rate, assumed)
}

/// MicroDVD control codes `{y:i}`, `{c:$0000FF}`, `{f:Arial}`... (a letter, a colon, a value).
fn strip_control_codes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let b = tail.as_bytes();
        match tail.find('}') {
            Some(end) if b.len() > 2 && b[1].is_ascii_alphabetic() && b[2] == b':' => rest = &tail[end + 1..],
            _ => {
                out.push('{');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// LRC lyrics; `duration_ms` is where the last line ends (else 5 s after it starts).
pub fn parse_lrc(text: &str, duration_ms: Option<f64>) -> Vec<Cue> {
    let mut offset = 0.0;
    let mut stamped: Vec<(f64, &str)> = Vec::new();
    for line in text.lines() {
        let mut rest = line.trim();
        let mut times = Vec::new();
        while let Some((tag, after)) = rest.strip_prefix('[').and_then(|r| r.split_once(']')) {
            if let Some(t) = lrc_time(tag) {
                times.push(t);
            } else if let Some(v) = tag.strip_prefix("offset:") {
                offset = v.trim().trim_start_matches('+').parse::<f64>().unwrap_or(0.0);
            }
            rest = after;
        }
        stamped.extend(times.into_iter().map(|t| (t, rest)));
    }
    stamped.sort_by(|a, b| a.0.total_cmp(&b.0)); // stable: lines at one time keep file order
    let mut cues = Vec::new();
    let nexts = super::next_starts(&stamped.iter().map(|x| x.0).collect::<Vec<_>>());
    for (i, &(t, words)) in stamped.iter().enumerate() {
        if words.trim().is_empty() {
            continue; // an empty stamped line only ends the one before
        }
        let next = nexts[i];
        let start = (t - offset).max(0.0);
        let end = next.map_or_else(|| duration_ms.filter(|&d| d > start).unwrap_or(start + 5000.0), |n| (n - offset).max(0.0));
        let mut c = cue(start, end, &[words], "", |l| l.split_whitespace().collect::<Vec<_>>().join(" "));
        c.raw = words.to_owned();
        cues.push(c);
    }
    cues
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sbv_and_subviewer() {
        let c = parse_comma("0:00:00.500,0:00:02.000\nHello\nthere\n\n0:00:02.200,0:00:04.000\nNext\n");
        assert_eq!((c[0].start_ms, c[0].end_ms, c[0].text.as_str()), (500.0, 2000.0, "Hello\nthere"));
        assert_eq!(c[1].start_ms, 2200.0);
        let c = parse_comma("[INFORMATION]\n[TITLE]x\n[END INFORMATION]\n[SUBTITLE]\n[COLF]&HFFFFFF\n\
                             00:00:00.50,00:00:02.00\nFirst[br]Second[BR]Third\n");
        assert_eq!(c.len(), 1);
        assert_eq!((c[0].start_ms, c[0].end_ms, c[0].text.as_str()), (500.0, 2000.0, "First\nSecond\nThird"));
    }

    #[test]
    fn microdvd_frame_rates_and_codes() {
        let (c, fps, assumed) = parse_microdvd("{1}{1}23.976\n{12}{48}{y:i}Hello|{c:$00FFFF}there\n{53}{}Open end\n{96}{120}x\n", Some(25.0));
        assert_eq!((fps, assumed, c.len()), (23.976, false, 3));
        assert!((c[0].start_ms - 500.5).abs() < 1e-9 && (c[0].end_ms - 2002.0).abs() < 1e-9);
        assert_eq!((c[0].text.as_str(), c[0].raw.as_str()), ("Hello\nthere", "{y:i}Hello|{c:$00FFFF}there"));
        assert!((c[1].end_ms - 4004.0).abs() < 1e-9, "an open end runs to the next start");
        let (c, fps, assumed) = parse_microdvd("{25}{50}Hi {not a code}\n", Some(25.0));
        assert_eq!((fps, assumed, c[0].start_ms, c[0].text.as_str()), (25.0, false, 1000.0, "Hi {not a code}"));
        assert!(parse_microdvd("{25}{50}Hi\n", None).2);
    }

    #[test]
    fn mpl2_and_lrc() {
        let c = parse_mpl2("[5][20]Hello|/Italic line\n[22][40]Next\n");
        assert_eq!((c[0].start_ms, c[0].end_ms, c[0].text.as_str()), (500.0, 2000.0, "Hello\nItalic line"));
        let c = parse_lrc("[ti:Song]\n[offset:+100]\n[00:01.00][00:05.00]Chorus\n[00:02.50]<00:02.50>Word <00:02.90>times\n[00:04:00]\n", Some(9000.0));
        let got: Vec<(f64, f64, &str)> = c.iter().map(|c| (c.start_ms, c.end_ms, c.text.as_str())).collect();
        assert_eq!(got, vec![(900.0, 2400.0, "Chorus"), (2400.0, 3900.0, "Word times"), (4900.0, 9000.0, "Chorus")]);
    }
}
