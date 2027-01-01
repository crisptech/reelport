//! SubRip (.srt): blocks of an optional number, a `start --> end` line and text lines, separated
//! by blank lines. Read leniently: numbers may be missing or wrong, blocks may come out of order
//! (kept in file order; players sort by time), and a timing line ends the previous block even
//! without a blank line before it.

use super::{clock, cue, Cue};

/// The start, end and what follows the end (VLC's `X1:.. Y2:..` box) of a `start --> end` line.
pub(crate) fn timing(line: &str) -> Option<(f64, f64, &str)> {
    let (a, b) = line.split_once("-->")?;
    let b = b.trim_start();
    let end = b.find(char::is_whitespace).unwrap_or(b.len());
    Some((clock(a)?, clock(&b[..end])?, &b[end..]))
}

pub fn parse(text: &str) -> Vec<Cue> {
    let mut cues = Vec::new();
    let mut current: Option<(f64, f64, &str, Vec<&str>)> = None;
    let lines: Vec<&str> = text.lines().collect();
    let finish = |(s, e, set, body): (f64, f64, &str, Vec<&str>)| cue(s, e, &body, set, str::to_owned);
    for (i, &line) in lines.iter().enumerate() {
        if let Some((s, e, set)) = timing(line) {
            if let Some(c) = current.take() {
                cues.push(finish(c));
            }
            current = Some((s, e, set, Vec::new()));
        } else if line.trim().is_empty() {
            if let Some(c) = current.take() {
                cues.push(finish(c));
            }
        } else if let Some((_, _, _, body)) = current.as_mut() {
            // a lone number followed by a timing line is the next block's counter, not text
            let counter = line.trim().bytes().all(|b| b.is_ascii_digit())
                && lines.get(i + 1).is_some_and(|n| timing(n).is_some());
            if !counter {
                body.push(line);
            }
        }
    }
    if let Some(c) = current.take() {
        cues.push(finish(c));
    }
    cues
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_with_and_without_numbers_and_blank_lines() {
        let srt = "1\n00:00:00,500 --> 00:00:02,000\nHello, <i>subtitles</i>.\n\n\
                   00:00:02,200 --> 00:00:04,000 X1:10 X2:20\nFirst line\nSecond line\n2\n\
                   00:00:04,200 --> 00:00:05,800\nNo blank line before me\n";
        let c = parse(srt);
        assert_eq!(c.len(), 3);
        assert_eq!((c[0].start_ms, c[0].end_ms, c[0].text.as_str()), (500.0, 2000.0, "Hello, subtitles."));
        assert_eq!(c[0].raw, "Hello, <i>subtitles</i>.");
        assert_eq!((c[1].text.as_str(), c[1].settings.as_str()), ("First line\nSecond line", "X1:10 X2:20"));
        assert_eq!((c[2].start_ms, c[2].text.as_str()), (4200.0, "No blank line before me"));
    }

    #[test]
    fn hours_over_99_and_damage() {
        let c = parse("1\n99:59:59,000 --> 100:00:01,000\nAcross hour 100\n");
        assert_eq!((c[0].start_ms, c[0].end_ms), (359_999_000.0, 360_001_000.0));
        assert!(parse("garbage\n-->\n00:00:01,000 --> \n").is_empty());
    }
}
