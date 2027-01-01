//! Reads subtitle files with reelport's readers and prints one line of JSON per file:
//! {"file", "ok", "format", "code_page", "ms", "cues": [[start, end, text], ...]} or {"file", "ok": false, "error"}.
//!
//!     subs_read FILE [FILE ...] [--cp N] [--fps F] [--no-cues]
//!
//! `--cp N` forces a legacy code page for files that are not Unicode, `--fps F` gives frame-counted
//! formats the video's frame rate; `ms` is the read time.

use std::time::Instant;

fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut cp = None;
    let mut fps = None;
    let mut duration = None;
    let mut cues_out = true;
    let mut files = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--cp" => {
                cp = args.get(i + 1).and_then(|v| v.parse().ok());
                i += 1;
            }
            "--fps" => {
                fps = args.get(i + 1).and_then(|v| v.parse().ok());
                i += 1;
            }
            "--duration" => {
                duration = args.get(i + 1).and_then(|v| v.parse().ok());
                i += 1;
            }
            "--no-cues" => cues_out = false,
            f => files.push(f.to_string()),
        }
        i += 1;
    }
    for f in files {
        let Ok(bytes) = std::fs::read(&f) else {
            println!("{{\"file\":\"{}\",\"ok\":false,\"error\":\"unreadable\"}}", esc(&f));
            continue;
        };
        let t = Instant::now();
        let r = reelport::subs::read(&bytes, &reelport::subs::Options { code_page: cp, fps, duration_ms: duration });
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        match r {
            Ok(track) => {
                let cues: Vec<String> = if cues_out {
                    track.cues.iter().map(|c| format!("[{},{},\"{}\"]", c.start_ms, c.end_ms, esc(&c.text))).collect()
                } else {
                    Vec::new()
                };
                println!("{{\"file\":\"{}\",\"ok\":true,\"format\":\"{:?}\",\"code_page\":{},\"ms\":{:.3},\"count\":{},\"cues\":[{}]}}",
                         esc(&f), track.format, track.code_page, ms, track.cues.len(), cues.join(","));
            }
            Err(e) => println!("{{\"file\":\"{}\",\"ok\":false,\"error\":\"{:?}\",\"ms\":{:.3}}}", esc(&f), e, ms),
        }
    }
}
