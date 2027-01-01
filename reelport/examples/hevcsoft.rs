//! The software HEVC decoder from the command line (a test and measuring aid):
//!
//!   hevcsoft decode INPUT OUT [options]   output pictures as planar 4:2:0 inside the conformance window ("-": standard
//!                                         output; 10-bit samples as little-endian pairs; monochrome: the luma only)
//!   hevcsoft md5    INPUT [options]       one line per output picture on standard output: index, width, height, bit
//!                                         depth and the MD5 of the picture as `decode` writes it
//!   hevcsoft bench  INPUT [options]       decode only (the input is read into memory first); prints the speed
//!
//! INPUT is MP4 or Matroska (through reelport's reader) or an Annex B byte stream (.bit, .bin, .hevc, .265, .h265).
//! Options: --start SECONDS (containers: from the IRAP picture at or before, output from the first picture at or
//! after), --frames N (stop after N output pictures), --rounds N (bench: decode the whole input N times), --threads N,
//! --hash (check every picture against the stream's picture hash SEI), and the controls --no-deblock and --no-sao
//! (that filter left out).
//!
//! Prints one line of JSON on standard error (decode, md5) or standard output (bench). Exit code 0: done; 1: an
//! error.

use reelport::demux::{Codec, Demuxer};
use reelport::soft::hevc::bits::{annexb_units, length_units};
use reelport::soft::hevc::decoder::{Decoder, Options};
use reelport::soft::hevc::picture::Frame;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::time::Instant;

struct Opts {
    start: f64,
    frames: u64,
    rounds: u32,
    threads: usize,
    hash: bool,
}

/// The input as access units of NAL units: (NAL units, time in ns). An Annex B stream is one unit of all its NAL
/// units (the decoder finds where pictures start).
struct Input {
    units: Vec<(Vec<Vec<u8>>, i64)>,
    annexb: bool,
}

fn read_input(path: &str, start: f64) -> Result<Input, String> {
    let lower = path.to_ascii_lowercase();
    if [".bit", ".bin", ".hevc", ".265", ".h265"].iter().any(|e| lower.ends_with(e)) {
        let bytes = std::fs::read(path).map_err(|e| format!("can't read {path}: {e}"))?;
        let nals = annexb_units(&bytes).into_iter().map(|n| n.to_vec()).collect();
        return Ok(Input { units: vec![(nals, 0)], annexb: true });
    }
    let mut f = File::open(path).map_err(|e| format!("can't read {path}: {e}"))?;
    let (mut d, v) = Demuxer::open(&mut f)?;
    if v.codec != Codec::Hevc {
        return Err(format!("not HEVC ({})", v.codec.name()));
    }
    let cfg = reelport::hevc::parse_hvcc(&v.config)?;
    if start > 0.0 {
        d.seek(&mut f, start)?;
    }
    let mut units = vec![(cfg.nals.clone(), i64::MIN)];
    loop {
        let mut buf = Vec::new();
        match d.next(&mut f, &mut buf)? {
            Some(p) => {
                let nals = length_units(&buf, cfg.length_size as usize)?.into_iter().map(|n| n.to_vec()).collect();
                units.push((nals, p.pts));
            }
            None => break,
        }
    }
    Ok(Input { units, annexb: false })
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: hevcsoft decode INPUT OUT | md5 INPUT | bench INPUT [--start S] [--frames N] [--rounds N] [--threads N] [--hash] [--no-deblock] [--no-sao]");
        std::process::exit(2);
    }
    let mut o = Opts { start: 0.0, frames: u64::MAX, rounds: 1, threads: 1, hash: false };
    let (mut no_deblock, mut no_sao) = (false, false);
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
            "--hash" => o.hash = true,
            "--no-deblock" => no_deblock = true,
            "--no-sao" => no_sao = true,
            a => {
                eprintln!("unknown option {a}");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    reelport::soft::hevc::test_leave_out(no_deblock, no_sao);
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

/// The picture as `decode` writes it: planar 4:2:0, or the luma alone for monochrome.
fn bytes_of(p: &Frame, buf: &mut Vec<u8>) {
    p.write_i420(buf);
    if !p.chroma {
        let (w, h) = p.visible();
        buf.truncate(w * h * if p.bit_depth_y > 8 { 2 } else { 1 });
    }
}

/// Feeds every unit, calling `each` with the pictures that come out; returns the errors (unit index and message).
fn run(dec: &mut Decoder, input: &Input, mut each: impl FnMut(&Frame) -> bool) -> Vec<String> {
    let mut errors = Vec::new();
    'units: for (n, (nals, tag)) in input.units.iter().enumerate() {
        let r = if input.annexb {
            let mut r = Ok(());
            for nal in nals {
                if let Err(e) = dec.nal(nal, n as i64) {
                    r = Err(e);
                    break;
                }
                while let Some(f) = dec.take() {
                    if !each(&f) {
                        break 'units;
                    }
                }
            }
            r
        } else if *tag == i64::MIN {
            nals.iter().try_for_each(|nal| dec.nal(nal, 0))
        } else {
            let refs: Vec<&[u8]> = nals.iter().map(|v| v.as_slice()).collect();
            dec.decode_sample(&refs, *tag)
        };
        if let Err(e) = r {
            errors.push(format!("unit {n}: {e}"));
        }
        while let Some(f) = dec.take() {
            if !each(&f) {
                break 'units;
            }
        }
    }
    if let Err(e) = dec.flush() {
        errors.push(format!("end: {e}"));
    }
    while let Some(f) = dec.take() {
        if !each(&f) {
            break;
        }
    }
    errors
}

/// Decodes the input: the output pictures go to `out` (raw), or (None) their MD5s to standard output.
fn decode(input: &str, out: Option<&str>, o: &Opts) -> Result<(), String> {
    let inp = read_input(input, o.start)?;
    let mut w: Box<dyn Write> = match out {
        Some("-") | None => Box::new(BufWriter::with_capacity(1 << 22, std::io::stdout().lock())),
        Some(p) => Box::new(BufWriter::with_capacity(1 << 22, File::create(p).map_err(|e| e.to_string())?)),
    };
    let mut dec = Decoder::new(Options { threads: o.threads, check_hash: o.hash });
    let mut buf = Vec::new();
    let mut shown = 0u64;
    let mut io_err = None;
    let want = if inp.annexb { i64::MIN } else { (o.start * 1e9) as i64 - 500_000 };
    let t0 = Instant::now();
    let errors = run(&mut dec, &inp, |p| {
        if p.tag < want {
            return true;
        }
        if shown >= o.frames {
            return false;
        }
        bytes_of(p, &mut buf);
        let (vw, vh) = p.visible();
        let r = if out.is_some() { w.write_all(&buf) } else { writeln!(w, "{shown} {vw} {vh} {} {}", p.bit_depth_y, md5_hex(&buf)) };
        if let Err(e) = r {
            io_err = Some(e.to_string());
            return false;
        }
        shown += 1;
        true
    });
    if let Some(e) = io_err {
        return Err(e);
    }
    w.flush().map_err(|e| e.to_string())?;
    drop(w);
    let errs: Vec<String> = errors.iter().take(5).map(|e| format!("\"{}\"", e.replace(['"', '\\'], "'"))).collect();
    let s = &dec.stats;
    eprintln!(
        "{{\"frames\":{},\"units\":{},\"decoded\":{},\"damaged\":{},\"skipped\":{},\"hashed\":{},\"hash_mismatch\":{},\"errors\":{},\"first_errors\":[{}],\"last_error\":\"{}\",\"seconds\":{:.4}}}",
        shown,
        inp.units.len(),
        s.decoded,
        s.damaged,
        s.skipped,
        s.hashed,
        s.hash_mismatch,
        errors.len(),
        errs.join(","),
        dec.last_error.clone().unwrap_or_default().replace(['"', '\\'], "'"),
        t0.elapsed().as_secs_f64()
    );
    Ok(())
}

fn bench(input: &str, o: &Opts) -> Result<(), String> {
    let inp = read_input(input, o.start)?;
    let mut best = f64::MAX;
    let mut total = 0.0;
    let mut shown = 0u64;
    let mut errors = 0usize;
    for _ in 0..o.rounds.max(1) {
        let mut dec = Decoder::new(Options { threads: o.threads, check_hash: false });
        shown = 0;
        let t0 = Instant::now();
        errors = run(&mut dec, &inp, |_| {
            shown += 1;
            shown < o.frames
        })
        .len();
        let s = t0.elapsed().as_secs_f64();
        best = best.min(s);
        total += s;
    }
    println!(
        "{{\"units\":{},\"shown\":{},\"errors\":{},\"rounds\":{},\"best_seconds\":{:.4},\"mean_seconds\":{:.4},\"fps\":{:.1},\"threads\":{}}}",
        inp.units.len(),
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
    reelport::soft::hevc::sei::md5(data).iter().map(|b| format!("{b:02x}")).collect()
}
