//! Text subtitle tracks inside media files (M11 stage 11d): Matroska and WebM (S_TEXT/UTF8, S_TEXT/ASS and
//! S_TEXT/SSA with the script header in CodecPrivate, S_TEXT/WEBVTT and D_WEBVTT/*), and MP4 and QuickTime
//! timed text (tx3g, text). Each frame or sample is one cue: Matroska's time and BlockDuration (else the next
//! cue's start), MP4's sample time to the next sample's (empty samples fill the gaps). Picture subtitles
//! (PGS, VobSub, DVB, XSUB) are listed by the probe and read with their decoders (stage 11g).

use super::{ass, cue, Cue, Format, Track};
use crate::near::Near;
use crate::{mkv, mp4};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// The cues of text subtitle track `id` (its number in the probe's track list) of the file at `path`.
pub fn read_track(path: &Path, id: u64) -> Result<Track, String> {
    if crate::hls::is_stream(path) {
        return crate::hls::subtitle_track(path, id);
    }
    let f = crate::net::open(path).map_err(|e| format!("can't open the file: {e}"))?;
    let mut r = Near::new(f);
    let mut head = [0u8; 12];
    let n = r.read(&mut head).map_err(|e| e.to_string())?;
    r.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    if n >= 4 && head[..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        return read_mkv(&mut r, id);
    }
    if n >= 8 && matches!(&head[4..8], b"ftyp" | b"moov" | b"mdat" | b"free" | b"wide" | b"skip") {
        return read_mp4(&mut r, id);
    }
    Err("reelport reads text subtitle tracks from Matroska, WebM, MP4 and QuickTime files".into())
}

fn utf8(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn read_mkv<R: Read + Seek>(r: &mut R, id: u64) -> Result<Track, String> {
    let m = mkv::read(r)?;
    let e = m.tracks.iter().find(|t| t.number == id && t.kind == 17).ok_or("no such subtitle track")?;
    let codec = e.codec_id.as_str();
    let format = match codec {
        "S_TEXT/UTF8" | "S_TEXT/ASCII" => Format::Srt,
        "S_TEXT/ASS" | "S_TEXT/SSA" | "S_ASS" | "S_SSA" => if codec.ends_with("SSA") { Format::Ssa } else { Format::Ass },
        c if c == "S_TEXT/WEBVTT" || c.starts_with("D_WEBVTT/") => Format::WebVtt,
        c => return Err(format!("{c} is a picture or other subtitle track, not text")),
    };
    // each frame with its start and, when the file gives it, its end (ns)
    let mut frames: Vec<(i64, Option<i64>, Vec<u8>)> = Vec::new();
    let mut w = mkv::Walker::new(&m, id);
    let mut buf = Vec::new();
    while let Some(f) = w.read(r, &m, &mut buf)? {
        if frames.len() >= 1_000_000 {
            return Err("damaged file: more than a million subtitle frames".into());
        }
        let end = f.duration.map(|d| f.time + d).or_else(|| e.default_duration.map(|d| f.time + d as i64));
        frames.push((f.time, end, std::mem::take(&mut buf)));
    }
    let next = super::next_starts(&frames.iter().map(|x| x.0 as f64).collect::<Vec<_>>());
    let ms = |ns: i64| ns as f64 / 1e6;
    let end_of = |i: usize| frames[i].1.map(ms).or(next[i].map(|ns| ns / 1e6)).unwrap_or(ms(frames[i].0) + 5000.0);
    let mut track = Track { format, code_page: 65001, fps: None, fps_assumed: false, cues: Vec::new(), script: None };
    if matches!(format, Format::Ass | Format::Ssa) {
        // the script's header is the CodecPrivate; each block is ReadOrder, Layer, Style, Name, MarginL,
        // MarginR, MarginV, Effect, Text
        let mut script = ass::parse_script(&utf8(&e.private));
        let wrap = script.info("WrapStyle").and_then(|v| v.trim().parse().ok()).unwrap_or(0);
        for (i, (t, _, data)) in frames.iter().enumerate() {
            let line = utf8(data);
            let f: Vec<&str> = line.splitn(9, ',').collect();
            let get = |k: usize| f.get(k).copied().unwrap_or("");
            let int = |k: usize| get(k).trim().parse::<i32>().unwrap_or(0);
            let text = if f.len() == 9 { get(8) } else { line.as_str() };
            let ev = ass::Event {
                layer: int(1), start_ms: ms(*t), end_ms: end_of(i), style: get(2).trim().to_owned(), name: get(3).trim().to_owned(),
                margin_l: int(4), margin_r: int(5), margin_v: int(6), effect: get(7).trim().to_owned(), text: text.to_owned(),
            };
            track.cues.push(Cue { start_ms: ev.start_ms, end_ms: ev.end_ms, text: ass::plain(text, wrap), raw: text.to_owned(), settings: String::new() });
            script.events.push(ev);
        }
        track.script = Some(script);
    } else {
        for (i, (t, _, data)) in frames.iter().enumerate() {
            let text = utf8(data).replace("\r\n", "\n");
            let lines: Vec<&str> = text.lines().collect();
            track.cues.push(if format == Format::WebVtt {
                super::webvtt_cue(ms(*t), end_of(i), &lines, "")
            } else {
                cue(ms(*t), end_of(i), &lines, "", str::to_owned)
            });
        }
    }
    Ok(track)
}

fn read_mp4<R: Read + Seek>(r: &mut R, id: u64) -> Result<Track, String> {
    let movie = mp4::read(r)?;
    let t = movie.tracks.iter().find(|t| t.id as u64 == id && matches!(&t.handler, b"sbtl" | b"text" | b"subt"))
        .ok_or("no such subtitle track")?;
    if !matches!(&t.codec, b"tx3g" | b"text") {
        return Err(format!("{} subtitles are not read yet", String::from_utf8_lossy(&t.codec)));
    }
    let order: Vec<usize> = t.display_order.iter().map(|&i| i as usize).filter(|&i| i < t.samples.len()).collect();
    let starts: Vec<f64> = order.iter().map(|&i| t.seconds(t.samples[i].pts) * 1000.0).collect();
    let next = super::next_starts(&starts);
    let end_all = t.seconds(t.media_end) * 1000.0;
    let mut track = Track { format: Format::MovText, code_page: 65001, fps: None, fps_assumed: false, cues: Vec::new(), script: None };
    let mut buf = Vec::new();
    for (k, &i) in order.iter().enumerate() {
        let s = t.samples[i];
        if s.size > 1 << 20 {
            return Err("damaged file: a subtitle sample over 1 MB".into());
        }
        mp4::read_sample(r, &s, &mut buf)?;
        // 3GPP TS 26.245: a 16-bit length, the text (UTF-8, or UTF-16 after a byte order mark), then style boxes
        let len = match buf.get(..2) {
            Some(b) => (u16::from_be_bytes([b[0], b[1]]) as usize).min(buf.len() - 2),
            None => 0,
        };
        let raw = &buf[2..2 + len];
        let text = match raw {
            [0xFE, 0xFF, rest @ ..] => String::from_utf16_lossy(&rest.as_chunks::<2>().0.iter().map(|&b| u16::from_be_bytes(b)).collect::<Vec<_>>()),
            _ => utf8(raw),
        };
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        if text.trim().is_empty() {
            continue; // an empty sample fills the time between cues
        }
        let end = next[k].unwrap_or(end_all.max(starts[k]));
        let lines: Vec<&str> = text.lines().collect();
        let mut c = cue(starts[k], end, &lines, "", str::to_owned);
        c.raw = text.clone();
        track.cues.push(c);
    }
    Ok(track)
}
