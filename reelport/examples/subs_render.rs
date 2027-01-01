//! Renders a subtitle file over a clean picture (ASS as written, other formats in the modern style), for scoring
//! against libass and VLC (M11 11e).
//!
//!     subs_render <subtitles> <reference.rgb> <width> <height> <fps_num> <fps_den> <frames> <out_dir> [ms,ms,...]
//!
//! For every frame n < frames it prints "n count": the pixels that differ from the reference by more than 12 in
//! a channel (below the 14 barcode rows), the measure score.py uses to tell whether a subtitle shows. At each
//! listed moment it writes `out_dir\t<ms>.rgb` (raw RGB, width x height).

use reelport::subs::{self, draw};
use std::io::Write;

fn main() {
    let a: Vec<String> = std::env::args().collect();
    if a.len() < 9 {
        eprintln!("usage: subs_render <subtitles> <reference.rgb> <w> <h> <fps_num> <fps_den> <frames> <out_dir> [ms,...]");
        std::process::exit(2);
    }
    let num = |i: usize| a[i].parse::<usize>().expect("a number");
    let (w, h, fn_, fd, frames) = (num(3), num(4), num(5) as f64, num(6) as f64, num(7));
    let bytes = std::fs::read(&a[1]).expect("read the subtitles");
    // the video's length, as the player passes it (the last LRC lyric shows to the end)
    let options = subs::Options { duration_ms: Some(frames as f64 * fd * 1000.0 / fn_), ..Default::default() };
    let track = subs::read(&bytes, &options).expect("subtitles");
    // ASS and SSA as written; every other format in the modern style
    let modern;
    let script = match track.script.as_ref() {
        Some(s) => s,
        None => {
            modern = subs::modern::script(&track, w as u32, h as u32);
            &modern
        }
    };
    let reference = std::fs::read(&a[2]).expect("read the reference");
    assert_eq!(reference.len(), w * h * 3, "reference size");
    let out = std::path::Path::new(&a[8]);
    let moments: Vec<u64> = a.get(9).map(|m| m.split(',').filter_map(|v| v.parse().ok()).collect()).unwrap_or_default();
    let mut renderer = draw::Renderer::default();
    let mut frame = reference.clone();
    let stdout = std::io::stdout();
    let mut o = stdout.lock();
    let changed = |f: &[u8]| f.as_chunks::<3>().0.iter().zip(reference.as_chunks::<3>().0).skip(14 * w)
        .filter(|(p, r)| p.iter().zip(*r).any(|(a, b)| a.abs_diff(*b) > 12)).count();
    let started = std::time::Instant::now();
    for n in 0..frames {
        let t = n as f64 * fd * 1000.0 / fn_;
        frame.copy_from_slice(&reference);
        draw::draw_frame(&mut renderer, script, t, &mut frame, w, h);
        writeln!(o, "{n} {}", changed(&frame)).unwrap();
    }
    for ms in moments {
        frame.copy_from_slice(&reference);
        // the picture on screen at that moment: the last frame that started by then
        let n = (ms as f64 * fn_ / (fd * 1000.0) + 1e-9).floor();
        draw::draw_frame(&mut renderer, script, n * fd * 1000.0 / fn_, &mut frame, w, h);
        std::fs::write(out.join(format!("t{ms:06}.rgb")), &frame).expect("write a moment");
    }
    eprintln!("{} frames + moments in {:.0} ms", frames, started.elapsed().as_secs_f64() * 1000.0);
}
