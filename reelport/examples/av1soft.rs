//! The software AV1 decoder from the command line (a test and measuring aid):
//!
//!   av1soft decode INPUT OUT [options]   shown frames as planar 4:2:0 at the picture's size ("-": standard output;
//!                                        10-bit samples as little-endian pairs; monochrome: the luma only)
//!   av1soft md5    INPUT [options]       one line per shown frame on standard output: index, width, height, bit
//!                                        depth and the MD5 of the frame as `decode` writes it
//!   av1soft bench  INPUT [options]       decode only (the samples are read into memory first); prints the speed
//!
//! INPUT is WebM/Matroska/MP4 (through reelport's reader), IVF or a raw OBU stream (Annex B is not read). Options:
//! --start SECONDS (from the key frame at or before, output from the first frame at or after), --frames N (stop after N shown frames),
//! --rounds N (bench: decode the whole input N times), --threads N, and the controls --no-lf, --no-cdef, --no-lr
//! (that filter left out), --cover (decode, md5: the frame kinds and coding tools used, counted).
//!
//! Prints one line of JSON on standard error (decode, md5) or standard output (bench). Exit code 0: done; 1: an
//! error.

use reelport::demux::{Codec, Demuxer};
use reelport::soft::av1;
use reelport::soft::vp9::Picture;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::time::Instant;

struct Opts {
    start: f64,
    frames: u64,
    rounds: u32,
    threads: usize,
}

/// The samples of the input: (data, time in ns).
fn samples(path: &str, start: f64) -> Result<Vec<(Vec<u8>, i64)>, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("can't read {path}: {e}"))?;
    if bytes.starts_with(b"DKIF") {
        return ivf(&bytes, start);
    }
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".obu") {
        return Ok(vec![(bytes, 0)]);
    }
    let mut f = File::open(path).map_err(|e| e.to_string())?;
    let (mut d, v) = Demuxer::open(&mut f)?;
    if v.codec != Codec::Av1 {
        return Err(format!("not AV1 ({})", v.codec.name()));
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
    Ok(out)
}

/// IVF: a 32-octet header, then frames of a 12-octet header (size, time) and the data.
fn ivf(b: &[u8], start: f64) -> Result<Vec<(Vec<u8>, i64)>, String> {
    let u16le = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]) as u32;
    let u32le = |o: usize| u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]);
    if b.len() < 32 || &b[8..12] != b"AV01" {
        return Err("not an AV1 IVF file".into());
    }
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
    // a start: from the last sample at or before it that carries a sequence header (a key frame)
    let want = (start * 1e9) as i64;
    let key = all.iter().rposition(|(d, t)| *t <= want && matches!(reelport::av1::sequence_header_in(d), Ok(Some(_)))).unwrap_or(0);
    Ok(all.split_off(key))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: av1soft decode INPUT OUT | md5 INPUT | bench INPUT [--start S] [--frames N] [--rounds N] [--threads N] [--no-lf] [--no-cdef] [--no-lr]");
        std::process::exit(2);
    }
    let mut o = Opts { start: 0.0, frames: u64::MAX, rounds: 1, threads: 1 };
    let (mut lf, mut cdef, mut lr) = (false, false, false);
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
            "--threads" => {
                o.threads = v.parse().unwrap_or(1);
                i += 1;
            }
            "--no-lf" => lf = true,
            "--no-cdef" => cdef = true,
            "--no-lr" => lr = true,
            "--cover" => av1::cover::on(true),
            a => {
                eprintln!("unknown option {a}");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    av1::test_leave_out(lf, cdef, lr);
    let r = match args[1].as_str() {
        "decode" => decode(&args[2], Some(args.get(3).map(|s| s.as_str()).unwrap_or("-")), &o),
        "md5" => decode(&args[2], None, &o),
        "bench" => bench(&args[2], &o),
        m => Err(format!("unknown mode {m}")),
    };
    if let Err(e) = r {
        println!("{{\"error\":\"{}\"}}", e.replace(['"', '\\'], "'"));
        std::process::exit(1);
    }
}

/// The frame as `decode` writes it: planar 4:2:0, or the luma alone for monochrome.
fn bytes_of(p: &Picture, mono: bool, buf: &mut Vec<u8>) {
    p.write_i420(buf);
    if mono {
        let (w, h) = (p.width(), p.height());
        buf.truncate(w * h * if p.bit_depth() > 8 { 2 } else { 1 });
    }
}

/// Decodes the input: the shown frames go to `out` (raw), or (None) their MD5s to standard output.
fn decode(input: &str, out: Option<&str>, o: &Opts) -> Result<(), String> {
    let samples = samples(input, o.start)?;
    let mut w: Box<dyn Write> = match out {
        Some("-") | None => Box::new(BufWriter::with_capacity(1 << 22, std::io::stdout().lock())),
        Some(p) => Box::new(BufWriter::with_capacity(1 << 22, File::create(p).map_err(|e| e.to_string())?)),
    };
    let mut dec = av1::Decoder::new(o.threads);
    let mut buf = Vec::new();
    let mut shown = 0u64;
    let mut errors = Vec::new();
    let want = (o.start * 1e9) as i64 - 500_000;
    let t0 = Instant::now();
    'samples: for (n, (data, pts)) in samples.iter().enumerate() {
        match dec.decode(data) {
            Ok(pics) => {
                let mono = dec.hdr.seq.as_ref().map(|s| s.mono_chrome).unwrap_or(false);
                for p in pics {
                    if *pts < want {
                        continue;
                    }
                    if shown >= o.frames {
                        break 'samples;
                    }
                    bytes_of(&p, mono, &mut buf);
                    if out.is_some() {
                        w.write_all(&buf).map_err(|e| e.to_string())?;
                    } else {
                        writeln!(w, "{shown} {} {} {} {}", p.width(), p.height(), p.bit_depth(), md5_hex(&buf)).map_err(|e| e.to_string())?;
                    }
                    shown += 1;
                }
            }
            Err(e) => errors.push(format!("sample {n}: {e}")),
        }
    }
    w.flush().map_err(|e| e.to_string())?;
    drop(w);
    let errs: Vec<String> = errors.iter().take(5).map(|e| format!("\"{}\"", e.replace(['"', '\\'], "'"))).collect();
    let cover: Vec<String> = if av1::cover::enabled() { av1::cover::counts().iter().filter(|c| c.1 > 0).map(|(n, c)| format!("\"{n}\":{c}")).collect() } else { Vec::new() };
    eprintln!(
        "{{\"frames\":{},\"samples\":{},\"decoded\":{},\"errors\":{},\"first_errors\":[{}],\"seconds\":{:.4},\"cover\":{{{}}}}}",
        shown,
        samples.len(),
        dec.frames,
        errors.len(),
        errs.join(","),
        t0.elapsed().as_secs_f64(),
        cover.join(",")
    );
    Ok(())
}

fn bench(input: &str, o: &Opts) -> Result<(), String> {
    let samples = samples(input, o.start)?;
    let mut best = f64::MAX;
    let mut total = 0.0;
    let mut shown = 0u64;
    let mut errors = 0u64;
    for _ in 0..o.rounds.max(1) {
        let mut dec = av1::Decoder::new(o.threads);
        shown = 0;
        errors = 0;
        let t0 = Instant::now();
        for (data, _) in &samples {
            match dec.decode(data) {
                Ok(p) => shown += p.len() as u64,
                Err(_) => errors += 1,
            }
            if shown >= o.frames {
                break;
            }
        }
        let s = t0.elapsed().as_secs_f64();
        best = best.min(s);
        total += s;
    }
    println!(
        "{{\"samples\":{},\"shown\":{},\"errors\":{},\"rounds\":{},\"best_seconds\":{:.4},\"mean_seconds\":{:.4},\"fps\":{:.1},\"threads\":{}}}",
        samples.len(),
        shown,
        errors,
        o.rounds,
        best,
        total / o.rounds.max(1) as f64,
        shown as f64 / best,
        o.threads.max(1)
    );
    Ok(())
}

/// MD5 (RFC 1321) of `data`, in hexadecimal.
fn md5_hex(data: &[u8]) -> String {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15,
        21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    let k: Vec<u32> = (0..64).map(|i| ((i as f64 + 1.0).sin().abs() * 4294967296.0) as u32).collect();
    let (mut a0, mut b0, mut c0, mut d0) = (0x67452301u32, 0xefcdab89u32, 0x98badcfeu32, 0x10325476u32);
    let mut msg = data.to_vec();
    let bits = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_le_bytes());
    for chunk in msg.chunks(64) {
        let m: Vec<u32> = chunk.chunks(4).map(|c| u32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect();
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(k[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    [a0, b0, c0, d0].iter().flat_map(|v| v.to_le_bytes()).map(|b| format!("{b:02x}")).collect()
}
