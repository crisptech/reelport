//! WebVTT (.vtt), from the W3C WebVTT description: a `WEBVTT` line, a header up to the first
//! blank line, then blocks separated by blank lines. A block is a NOTE (comment), a STYLE or
//! REGION definition (skipped here; the cue settings that name a region are kept in `settings`),
//! or a cue: an optional id line, `start --> end [settings]`, and text lines. Times are
//! `[h:]mm:ss.ttt`; text has `<b> <i> <u> <c.class> <v Name> <lang> <ruby> <rt>` and
//! `<hh:mm:ss.ttt>` karaoke stamps, and entities.

use super::{cue, srt::timing, Cue};

/// Whether the text is WebVTT: it starts with `WEBVTT`, then a space, a tab or the line's end.
pub fn sniff(text: &str) -> bool {
    text.strip_prefix("WEBVTT").is_some_and(|r| r.is_empty() || r.starts_with([' ', '\t', '\n']))
}

pub fn parse(text: &str) -> Vec<Cue> {
    let mut cues = Vec::new();
    // blocks are runs of non-blank lines; the first is the header
    let lines: Vec<&str> = text.lines().collect();
    let mut blocks = lines.split(|l| l.trim().is_empty()).filter(|b| !b.is_empty());
    blocks.next();
    for block in blocks {
        // the timing line is the first or (after an id) the second; NOTE, STYLE and REGION
        // blocks have none in either place
        let Some(mut i) = block.iter().take(2).position(|l| l.contains("-->")) else { continue };
        // a later "-->" line inside a block starts another cue (a missing blank line)
        while let Some((s, e, settings)) = block.get(i).and_then(|l| timing(l)) {
            let end = block[i + 1..].iter().position(|l| l.contains("-->")).map_or(block.len(), |p| i + 1 + p);
            cues.push(cue(s, e, &block[i + 1..end], settings, str::to_owned));
            i = end;
        }
    }
    cues
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_notes_styles_regions_ids_settings_and_tags() {
        let v = "WEBVTT - title\nKind: captions\n\nSTYLE\n::cue { color: red }\n\nREGION\nid:r1\nwidth:40%\n\n\
                 NOTE a comment\n--> not a cue\n\nc1\n00:00.500 --> 00:02.000\nShort stamps\n\n\
                 00:00:02.200 --> 00:00:04.000 line:0 align:start\n<v Alice>Hi</v> &amp; <c.red>red</c>\n\
                 two lines<00:00:03.000> stamp\n00:00:05.000 --> 00:00:06.000\nno blank line\n";
        let c = parse(v);
        assert_eq!(c.len(), 3, "{c:?}");
        assert_eq!((c[0].start_ms, c[0].end_ms, c[0].text.as_str()), (500.0, 2000.0, "Short stamps"));
        assert_eq!((c[1].text.as_str(), c[1].settings.as_str()), ("Hi & red\ntwo lines stamp", "line:0 align:start"));
        assert_eq!((c[2].start_ms, c[2].text.as_str()), (5000.0, "no blank line"));
        assert!(sniff("WEBVTT\n") && sniff("WEBVTT - x\n") && !sniff("WEBVTTX\n") && !sniff("1\n00:00:01,000 --> 00:00:02,000\n"));
    }
}
