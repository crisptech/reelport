//! The software VP8 decoder from the command line (a test and measuring aid):
//!
//!   vp8soft decode INPUT OUT [options]   shown frames as planar 4:2:0 at the picture's size ("-": standard output)
//!   vp8soft bench  INPUT [options]       decode only (the frames are read into memory first); prints the speed
//!
//! INPUT is WebM/Matroska (through reelport's reader) or IVF. Options: --start SECONDS (from the key frame at or
//! before, output from the first frame at or after), --frames N (stop after N shown frames), --rounds N (bench:
//! decode the whole input N times), --scalar (no SIMD), --level N (SIMD up to 2 SSE2, 3 SSSE3, 4 AVX2), --no-filter
//! (a control: the loop filter left out), --threads N (through vp8::Pipeline: frames on N worker threads).
//!
//! Prints one line of JSON on standard error (decode) or standard output (bench): frames, times of the frames shown
//! (milliseconds), seconds. Exit code 0: done; 1: an error.

use reelport::demux::{Codec, Demuxer};
use reelport::soft::vp8;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::time::Instant;

struct Opts {
    start: f64,
    frames: u64,
    rounds: u32,
    threads: usize,
}

/// Frames (data, time in ns) and the picture size.
type Frames = (Vec<(Vec<u8>, i64)>, (u32, u32));

/// The frames of the input from the key frame at or before `start`: (data, time in ns).
fn frames(path: &str, start: f64) -> Result<Frames, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("can't read {path}: {e}"))?;
    if bytes.starts_with(b"DKIF") {
        return ivf(&bytes, start);
    }
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let (mut d, v) = Demuxer::open(&mut f)?;
    if v.codec != Codec::Vp8 {
        return Err(format!("not VP8 ({})", v.codec.name()));
    }
    if start > 0.0 {
        d.seek(&mut f, start)?;
    }
    let mut out = Vec::new();
    loop {
        let mut buf = Vec::new();
        match d.next(&mut f, &mut buf)? {
            Some(p) => out.push((buf, p.pts)),
            None => break,
        }
    }
    Ok((out, (v.width, v.height)))
}

/// IVF: a 32-octet header, then frames of a 12-octet header (size, time in the header's time base) and the data.
fn ivf(b: &[u8], start: f64) -> Result<Frames, String> {
    let u16le = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]) as u32;
    let u32le = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
    if b.len() < 32 || &b[8..12] != b"VP80" {
        return Err("not a VP8 IVF file".into());
    }
    let (w, h) = (u16le(12), u16le(14));
    let (rate, scale) = (u32le(16).max(1) as i64, u32le(20).max(1) as i64);
    let mut o = u16le(6) as usize;
    let mut all = Vec::new();
    while o + 12 <= b.len() {
        let n = u32le(o) as usize;
        let pts = i64::from_le_bytes(b[o + 4..o + 12].try_into().unwrap());
        let data = b.get(o + 12..o + 12 + n).ok_or("a cut off IVF frame")?.to_vec();
        all.push((data, pts * scale * 1_000_000_000 / rate));
        o += 12 + n;
    }
    // from the key frame at or before the start
    let want = (start * 1e9) as i64;
    let key = all.iter().rposition(|(d, t)| *t <= want && vp8::key_frame_in(d).is_some()).unwrap_or(0);
    Ok((all.split_off(key), (w, h)))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: vp8soft decode INPUT OUT | bench INPUT [--start S] [--frames N] [--rounds N] [--scalar] [--level N] [--no-filter] [--threads N]");
        std::process::exit(2);
    }
    let mut o = Opts { start: 0.0, frames: u64::MAX, rounds: 1, threads: 0 };
    let mut i = if args[1] == "decode" { 4 } else { 3 };
    while i < args.len() {
        let v = args.get(i + 1).cloned().unwrap_or_default();
        match args[i].as_str() {
            "--start" => {
                o.start = v.parse().unwrap_or(0.0);
                i += 1;
            }
            "--frames" => {
                o.frames = v.parse().unwrap_or(u64::MAX);
                i += 1;
            }
            "--rounds" => {
                o.rounds = v.parse().unwrap_or(1);
                i += 1;
            }
            "--scalar" => vp8::simd::force_scalar(true),
            "--level" => {
                vp8::simd::force_at_most(v.parse().unwrap_or(4));
                i += 1;
            }
            "--no-filter" => vp8::test_no_filter(true),
            "--threads" => {
                o.threads = v.parse().unwrap_or(0);
                i += 1;
            }
            a => {
                eprintln!("unknown option {a}");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    let r = match args[1].as_str() {
        "decode" => decode(&args[2], args.get(3).map(|s| s.as_str()).unwrap_or("-"), &o),
        "bench" => bench(&args[2], &o),
        m => Err(format!("unknown mode {m}")),
    };
    if let Err(e) = r {
        println!("{{\"error\":\"{}\"}}", e.replace(['"', '\\'], "'"));
        std::process::exit(1);
    }
}

fn decode(input: &str, out: &str, o: &Opts) -> Result<(), String> {
    let (frames, size) = frames(input, o.start)?;
    let mut w: Box<dyn Write> = if out == "-" { Box::new(BufWriter::with_capacity(1 << 22, std::io::stdout().lock())) } else { Box::new(BufWriter::with_capacity(1 << 22, File::create(out).map_err(|e| e.to_string())?)) };
    let mut dec = vp8::Decoder::new();
    let mut pipe = (o.threads > 1).then(|| vp8::Pipeline::new(o.threads));
    let mut times = Vec::new();
    let mut buf = Vec::new();
    let mut errors = 0u64;
    let want = (o.start * 1e9) as i64 - 500_000;
    let t0 = Instant::now();
    let mut size_now = (0, 0);
    // a picture decoded: written when it is at or after the start
    let mut emit = |f: Option<std::sync::Arc<vp8::Frame>>, pts: i64, (dw, dh): (usize, usize)| -> Result<bool, String> {
        if times.len() as u64 >= o.frames {
            return Ok(true);
        }
        let Some(p) = f else { return Ok(false) };
        if pts < want {
            return Ok(false);
        }
        let (pw, ph) = if size.0 > 0 { (size.0 as usize, size.1 as usize) } else { (dw, dh) };
        p.picture().write_i420(pw.min(dw), ph.min(dh), &mut buf);
        w.write_all(&buf).map_err(|e| e.to_string())?;
        times.push(pts as f64 / 1e6);
        Ok(times.len() as u64 >= o.frames)
    };
    'frames: for (data, pts) in &frames {
        match pipe.as_mut() {
            None => match dec.decode(data) {
                Ok(f) => {
                    size_now = (dec.width, dec.height);
                    if emit(f, *pts, size_now)? {
                        break;
                    }
                }
                Err(_) => errors += 1,
            },
            Some(pl) => {
                if pl.submit(data, *pts, false).is_err() {
                    errors += 1;
                }
                size_now = pl.size();
                while pl.pending() >= o.threads {
                    let Some((f, t)) = pl.take(true) else { break };
                    if emit(f, t, size_now)? {
                        break 'frames;
                    }
                }
            }
        }
    }
    if let Some(pl) = pipe.as_mut() {
        while let Some((f, t)) = pl.take(true) {
            if emit(f, t, size_now)? {
                break;
            }
        }
    }
    if pipe.is_some() {
        (dec.width, dec.height) = size_now;
    }
    w.flush().map_err(|e| e.to_string())?;
    // standard output closes before the summary goes out (a reader may wait for its end first)
    drop(w);
    let list: Vec<String> = times.iter().map(|t| format!("{t:.3}")).collect();
    let stats = format!("{:?}", dec.stats).replace("Stats ", "").replace(['{', '}'], "");
    eprintln!(
        "{{\"frames\":{},\"errors\":{},\"size\":\"{}x{}\",\"simd\":\"{}\",\"seconds\":{:.4},\"outside\":{},\"beyond_border\":{},\"stats\":\"{}\",\"times\":[{}]}}",
        times.len(),
        errors,
        dec.width,
        dec.height,
        vp8::simd::level(),
        t0.elapsed().as_secs_f64(),
        vp8::OUTSIDE.load(std::sync::atomic::Ordering::Relaxed),
        vp8::BEYOND_BORDER.load(std::sync::atomic::Ordering::Relaxed),
        stats.trim(),
        list.join(",")
    );
    Ok(())
}

fn bench(input: &str, o: &Opts) -> Result<(), String> {
    let (frames, _) = frames(input, o.start)?;
    let mut best = f64::MAX;
    let mut total = 0.0;
    let mut shown = 0u64;
    for _ in 0..o.rounds.max(1) {
        let mut dec = vp8::Decoder::new();
        let mut pipe = (o.threads > 1).then(|| vp8::Pipeline::new(o.threads));
        shown = 0;
        let t0 = Instant::now();
        for (data, pts) in &frames {
            match pipe.as_mut() {
                None => {
                    if let Ok(Some(_)) = dec.decode(data) {
                        shown += 1;
                    }
                }
                Some(pl) => {
                    let _ = pl.submit(data, *pts, false);
                    while pl.pending() >= o.threads {
                        if let Some((Some(_), _)) = pl.take(true) {
                            shown += 1;
                        }
                    }
                }
            }
        }
        if let Some(pl) = pipe.as_mut() {
            while let Some((f, _)) = pl.take(true) {
                shown += f.is_some() as u64;
            }
        }
        let s = t0.elapsed().as_secs_f64();
        best = best.min(s);
        total += s;
    }
    println!(
        "{{\"frames\":{},\"shown\":{},\"rounds\":{},\"best_seconds\":{:.4},\"mean_seconds\":{:.4},\"fps\":{:.1},\"simd\":\"{}\",\"threads\":{}}}",
        frames.len(),
        shown,
        o.rounds,
        best,
        total / o.rounds.max(1) as f64,
        frames.len() as f64 / best,
        vp8::simd::level(),
        o.threads.max(1)
    );
    Ok(())
}
