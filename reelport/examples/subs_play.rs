//! Plays a video with subtitles through frames for the host (RP_HOST_FRAMES) at speed 1 and records every frame
//! taken, for the M11 11f gate: whether its subtitle is on the same frame as its video.
//!
//!     subs_play <video> <subtitles | -> <out.json> [--track auto|N] [--soft] [--perf] [--timeout S]
//!
//! The video is one of the corpus's barcoded backgrounds (work\m11\corpus\make_corpus.py): each frame's number is
//! read from its barcode and the pixels below it that differ from the clean first picture by more than 12 in a
//! channel are counted (vlc_ref.py's rule). out.json: {"frames": [{"n", "count", "pts"}...], "stats", "counts"}.
//! --perf takes the frames without counting them (as VLC's perf run writes them into a pipe) and only notes the
//! first one with a subtitle on stdout ("first_sub <seconds since start>"); --soft decodes on the processor.
//! --track shows a subtitle track of the video itself (auto: its default track reelport shows, else its first); exit code 3
//! when it has no text subtitle track.

use reelport::session::*;
use std::time::{Duration, Instant};

#[link(name = "kernel32")]
extern "system" {
    fn WaitForSingleObject(h: isize, ms: u32) -> u32;
}

const BAR_ROWS: usize = 12;
const BAR_BITS: usize = 16;
const BAR_X0: usize = 4;
const BAR_W: usize = 12;
const BODY: usize = BAR_ROWS + 2;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// The frame number in a BGRA picture's barcode (None when its guards or parity are wrong).
fn barcode(px: &[u8], w: usize) -> Option<u32> {
    let y = BAR_ROWS / 2;
    let bit = |i: usize| {
        let x = BAR_X0 + i * BAR_W + BAR_W / 2;
        let p = &px[(y * w + x) * 4..][..3];
        (p.iter().map(|&v| v as u32).sum::<u32>() / 3 > 128) as u32
    };
    let v: Vec<u32> = (0..BAR_BITS + 3).map(bit).collect();
    if v[0] != 1 || v[BAR_BITS + 2] != 1 || v[1..=BAR_BITS].iter().sum::<u32>() & 1 != v[BAR_BITS + 1] {
        return None;
    }
    Some(v[1..=BAR_BITS].iter().fold(0, |n, b| n << 1 | b))
}

/// Pixels below the barcode that differ from the reference by more than 12 in a channel (`first`: stop at one).
fn changed(px: &[u8], reference: &[u8], w: usize, first: bool) -> usize {
    let mut n = 0;
    for (a, b) in px[BODY * w * 4..].as_chunks::<4>().0.iter().zip(reference[BODY * w * 4..].as_chunks::<4>().0) {
        if (0..3).any(|k| a[k].abs_diff(b[k]) > 12) {
            n += 1;
            if first {
                return n;
            }
        }
    }
    n
}

fn text(f: impl Fn(*mut u8, usize) -> usize) -> String {
    let mut buf = vec![0u8; 1 << 16];
    let n = f(buf.as_mut_ptr(), buf.len()).min(buf.len());
    String::from_utf8_lossy(&buf[..n]).trim_end_matches('\0').to_owned()
}

fn main() {
    let started = Instant::now();
    let a: Vec<String> = std::env::args().collect();
    if a.len() < 4 {
        eprintln!("usage: subs_play <video> <subtitles | -> <out.json> [--soft] [--perf] [--timeout S]");
        std::process::exit(2);
    }
    let perf = a.iter().any(|x| x == "--perf");
    let soft = a.iter().any(|x| x == "--soft");
    let timeout = a.iter().position(|x| x == "--timeout").and_then(|i| a.get(i + 1)).and_then(|v| v.parse().ok()).unwrap_or(30.0);
    let flags = 131072 | 4096 | 8192 | 16384 | if soft { 2048 } else { 0 }; // HOST_FRAMES HIDDEN START_PAUSED START_MUTED (SOFTWARE)
    let o = RpOptions { flags, ..Default::default() };
    let video = wide(&a[1]);
    // SAFETY: the reelport C interface with NUL-terminated paths, live buffers and the handle it gave
    unsafe {
        let h = rp_open(video.as_ptr(), &o);
        if h.is_null() {
            eprintln!("open failed: {}", text(|b, n| rp_last_error(b, n)));
            std::process::exit(1);
        }
        let ev = rp_frames_event(h);
        let mut w = 0u32;
        let mut info = RpFrame { size: std::mem::size_of::<RpFrame>() as u32, ..Default::default() };
        let mut buf: Vec<u8> = Vec::new();
        // the paused first picture, before any subtitle: the clean reference
        let mut reference = None;
        let until = Instant::now() + Duration::from_secs(10);
        while reference.is_none() && Instant::now() < until {
            WaitForSingleObject(ev, 50);
            let got = rp_frame_take(h, buf.as_mut_ptr(), buf.len(), &mut info);
            if got == RP_E_BUFFER {
                w = info.width;
                buf = vec![0; w as usize * info.height as usize * 4];
                continue;
            }
            if got == 1 {
                reference = Some(buf.clone());
            }
        }
        let Some(reference) = reference else {
            eprintln!("no first picture: {}", text(|b, n| rp_last_error(b, n)));
            std::process::exit(1);
        };
        if a[2] != "-" {
            let subs = wide(&a[2]);
            let r = rp_subs_load(h, subs.as_ptr(), 0);
            if r != RP_OK {
                eprintln!("rp_subs_load: {r} {}", text(|b, n| rp_last_error(b, n)));
                std::process::exit(1);
            }
        }
        if let Some(want) = a.iter().position(|x| x == "--track").and_then(|i| a.get(i + 1)) {
            let tracks = text(|b, n| rp_tracks_json(h, b, n));
            // each track's object: kind, id, ... default, ... playable
            let subs: Vec<(i64, bool)> = tracks.split("},{").filter(|t| t.contains("\"kind\":\"subtitle\"") && t.contains("\"playable\":true"))
                .filter_map(|t| {
                    let id = t.split("\"id\":").nth(1)?.split(',').next()?.parse().ok()?;
                    Some((id, t.contains("\"default\":true")))
                }).collect();
            let id = match want.as_str() {
                "auto" => subs.iter().find(|t| t.1).or(subs.first()).map(|t| t.0),
                n => n.parse().ok(),
            };
            let Some(id) = id else {
                eprintln!("no subtitle track reelport shows: {tracks}");
                std::process::exit(3);
            };
            let r = rp_select_track(h, 3, id);
            if r != RP_OK {
                eprintln!("rp_select_track: {r} {}", text(|b, n| rp_last_error(b, n)));
                std::process::exit(1);
            }
            // the track is read on a thread of its own: wait until it is shown
            let until = Instant::now() + Duration::from_secs(10);
            while !text(|b, n| rp_tracks_json(h, b, n)).split("},{").any(|t| t.contains(&format!("\"id\":{id},")) && t.contains("\"kind\":\"subtitle\"") && t.contains("\"selected\":true")) {
                if Instant::now() > until {
                    eprintln!("subtitle track {id} never shown");
                    std::process::exit(1);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        rp_seek(h, 0.0);
        rp_play(h);
        let w = w as usize;
        let mut frames = Vec::new();
        let mut first_sub = false;
        let end = Instant::now() + Duration::from_secs_f64(timeout);
        while Instant::now() < end {
            WaitForSingleObject(ev, 100);
            while rp_frame_take(h, buf.as_mut_ptr(), buf.len(), &mut info) == 1 {
                if perf {
                    if !first_sub && changed(&buf, &reference, w, true) > 0 {
                        first_sub = true;
                        println!("first_sub {:.3}", started.elapsed().as_secs_f64());
                    }
                    frames.push(format!("{{\"pts\":{}}}", info.pts));
                } else {
                    let n = barcode(&buf, w).map_or("null".to_owned(), |n| n.to_string());
                    frames.push(format!("{{\"n\":{n},\"count\":{},\"pts\":{}}}", changed(&buf, &reference, w, false), info.pts));
                }
            }
            let st = rp_state(h);
            if st == RP_STATE_ENDED || st == RP_STATE_ERROR || st == RP_STATE_CLOSED {
                break;
            }
        }
        let stats = text(|b, n| rp_stats(h, b, n));
        let (mut drawn, mut skipped) = (0u64, 0u64);
        rp_frames_counts(h, &mut drawn, &mut skipped);
        rp_close(h);
        let out = format!("{{\"frames\":[{}],\"stats\":{},\"counts\":{{\"drawn\":{drawn},\"skipped\":{skipped}}},\"wall_s\":{:.3}}}",
                          frames.join(","), if stats.is_empty() { "null" } else { &stats }, started.elapsed().as_secs_f64());
        std::fs::write(&a[3], out).expect("write out.json");
        println!("frames {} drawn {drawn} skipped {skipped}", frames.len());
    }
}
