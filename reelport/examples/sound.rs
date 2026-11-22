//! reelport's sound decoders from the command line (for comparing with another decoder and for timing):
//!
//!   sound decode INPUT OUT [--start S] [--seconds T]   decoded samples to OUT, raw and interleaved: 32-bit
//!                                                      little-endian integers (left-justified) for PCM and FLAC,
//!                                                      32-bit floats for Vorbis, Opus and float PCM
//!   sound bench INPUT                                  decodes the whole track, prints the time it took
//!   sound probe INPUT                                  whether the player takes INPUT as a sound file
//!   sound resample FROM TO [--linear]                  pass band ripple and stop band (alias) figures
//!                                                      (--linear: the control, linear interpolation)
//!
//! SOUND_FAULT=silk|celt|order (Opus) turns on a test-only control that must fail an accuracy comparison.
//! Each prints one line of JSON. Samples before position 0 (Vorbis start trimming) are dropped, as are those
//! before S after a seek. Exit code 0: done; 1: an error (printed).

use reelport::sound::{resample::Resampler, Out, Track};
use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::time::Instant;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let opt = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).and_then(|v| v.parse::<f64>().ok());
    let r = match args.get(1).map(|s| s.as_str()) {
        Some("decode") if args.len() >= 4 => decode(&args[2], Some(&args[3]), opt("--start"), opt("--seconds")),
        Some("bench") if args.len() >= 3 => decode(&args[2], None, None, None),
        Some("probe") if args.len() >= 3 => {
            let t0 = Instant::now();
            let s = reelport::sound::is_sound_file(std::path::Path::new(&args[2]));
            Ok(format!("{{\"sound_file\":{s},\"probe_ms\":{:.3}}}", t0.elapsed().as_secs_f64() * 1000.0))
        }
        Some("resample") if args.len() >= 4 => resample(args[2].parse().unwrap_or(44100), args[3].parse().unwrap_or(48000), args.iter().any(|a| a == "--linear")),
        _ => Err("usage: sound decode INPUT OUT [--start S] [--seconds T] | sound bench INPUT | sound probe INPUT | sound resample FROM TO [--linear]".into()),
    };
    match r {
        Ok(line) => println!("{line}"),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}

fn decode(path: &str, out_path: Option<&str>, start: Option<f64>, seconds: Option<f64>) -> Result<String, String> {
    let t0 = Instant::now();
    let f = File::open(path).map_err(|e| format!("can't open {path}: {e}"))?;
    let mut t = Track::open(Box::new(BufReader::with_capacity(1 << 16, f)))?;
    let open_ms = t0.elapsed().as_secs_f64() * 1000.0;
    // a control that must fail the accuracy checks (Opus): SOUND_FAULT=silk, celt or order
    match std::env::var("SOUND_FAULT").as_deref() {
        Ok("silk") => t.set_test_fault(1),
        Ok("celt") => t.set_test_fault(2),
        Ok("order") => t.set_test_fault(3),
        _ => {}
    }
    let ch = t.info.channels as usize;
    let rate = t.info.rate as f64;
    let from = match start {
        Some(s) => {
            t.seek(s)?;
            (s * rate).round() as i64
        }
        None => 0,
    };
    let until = seconds.map(|s| from + (s * rate).round() as i64);
    let mut w = match out_path {
        Some(p) => Some(BufWriter::new(File::create(p).map_err(|e| format!("can't create {p}: {e}"))?)),
        None => None,
    };
    let mut out = Out::default();
    let (mut frames, mut blocks, mut jumps) = (0u64, 0u64, 0u64);
    let mut expect: Option<i64> = None;
    let mut first_pos = None;
    let t1 = Instant::now();
    let show = std::env::var_os("SOUND_BLOCKS").is_some();
    while let Some(b) = t.next(&mut out)? {
        blocks += 1;
        if show && blocks <= 6 {
            eprintln!("block {} pos {} frames {}", blocks, b.pos, b.frames);
        }
        if expect.is_some_and(|e| e != b.pos) {
            jumps += 1;
        }
        expect = Some(b.pos + b.frames as i64);
        // the part of the block at or after `from` (and before `until`)
        let lo = (from - b.pos).clamp(0, b.frames as i64) as usize;
        let hi = until.map_or(b.frames, |u| (u - b.pos).clamp(0, b.frames as i64) as usize);
        if hi > lo {
            first_pos.get_or_insert(b.pos + lo as i64);
            frames += (hi - lo) as u64;
            if let Some(w) = w.as_mut() {
                let mut bytes = Vec::with_capacity((hi - lo) * ch * 4);
                if t.info.float {
                    out.float[lo * ch..hi * ch].iter().for_each(|v| bytes.extend_from_slice(&v.to_le_bytes()));
                } else {
                    out.int[lo * ch..hi * ch].iter().for_each(|v| bytes.extend_from_slice(&v.to_le_bytes()));
                }
                w.write_all(&bytes).map_err(|e| format!("can't write: {e}"))?;
            }
        }
        out.clear();
        if until.is_some_and(|u| b.pos + b.frames as i64 >= u) {
            break;
        }
    }
    if let Some(mut w) = w {
        w.flush().map_err(|e| format!("can't write: {e}"))?;
    }
    let ms = t1.elapsed().as_secs_f64() * 1000.0;
    let i = &t.info;
    Ok(format!(
        "{{\"codec\":\"{}\",\"container\":\"{}\",\"rate\":{},\"channels\":{},\"mask\":{},\"bits\":{},\"float\":{},\"frames\":{frames},\"blocks\":{blocks},\
         \"jumps\":{jumps},\"first\":{},\"open_ms\":{open_ms:.3},\"decode_ms\":{ms:.3},\"duration\":{:.4},\"x_realtime\":{:.1}}}",
        i.codec,
        i.container,
        i.rate,
        i.channels,
        i.mask,
        i.bits,
        i.float,
        first_pos.unwrap_or(0),
        i.duration,
        frames as f64 / rate / (ms / 1000.0).max(1e-9)
    ))
}

/// Pass band ripple (worst deviation from 0 dB at 40 frequencies up to 20 kHz scaled to the lower rate) and
/// the worst alias or image level (tones in the band that cannot be represented), in dB.
/// `linear`: the control, linear interpolation in place of the resampler (its figures must miss the marks).
fn resample(from: u32, to: u32, linear: bool) -> Result<String, String> {
    let n = 1 << 15;
    let level = |x: &[f32], rate: f64, f: f64| {
        let (mut re, mut im) = (0.0f64, 0.0f64);
        let len = x.len();
        for (i, &v) in x.iter().enumerate() {
            let w = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / len as f64).cos();
            let a = 2.0 * std::f64::consts::PI * f * i as f64 / rate;
            re += v as f64 * w * a.cos();
            im += v as f64 * w * a.sin();
        }
        2.0 * (re * re + im * im).sqrt() / (len as f64 * 0.5)
    };
    let through = |f: f64| {
        let x: Vec<f32> = (0..n).map(|i| 0.5 * (2.0 * std::f64::consts::PI * f * i as f64 / from as f64).sin() as f32).collect();
        if linear {
            let step = from as f64 / to as f64;
            return (0..((n as f64 - 1.0) / step) as usize)
                .map(|k| {
                    let t = k as f64 * step;
                    let (i, fr) = (t as usize, (t - t.floor()) as f32);
                    x[i] * (1.0 - fr) + x[(i + 1).min(n - 1)] * fr
                })
                .collect();
        }
        let mut r = Resampler::new(from, to, 1);
        let mut y = Vec::new();
        for c in x.chunks(1024) {
            r.run(c, &mut y);
        }
        r.flush(&mut y);
        y
    };
    let low = from.min(to) as f64;
    let pass_edge = 20000.0 * low / 44100.0;
    let mut ripple = 0f64;
    for k in 0..40 {
        let f = 20.0 * (pass_edge / 20.0).powf(k as f64 / 39.0);
        let y = through(f);
        let g = level(&y[2000..y.len() - 2000], to as f64, f) / 0.5;
        ripple = ripple.max((20.0 * g.log10()).abs());
    }
    // tones between the lower Nyquist frequency and the input's: where they would land in the output
    let mut alias = -300f64;
    let t0 = Instant::now();
    let mut tested = 0;
    if from > to {
        for k in 0..20 {
            let f = to as f64 / 2.0 + (from as f64 / 2.0 - to as f64 / 2.0) * (k as f64 + 0.5) / 20.0;
            let mut a = f % to as f64;
            if a > to as f64 / 2.0 {
                a = to as f64 - a;
            }
            let y = through(f);
            let g = level(&y[2000..y.len() - 2000], to as f64, a) / 0.5;
            alias = alias.max(20.0 * g.max(1e-15).log10());
            tested += 1;
        }
    } else {
        // images of tones near the input Nyquist frequency, mirrored about it, inside the output band
        for k in 0..20 {
            let f = from as f64 / 2.0 * (0.91 + 0.09 * (k as f64 + 0.5) / 20.0);
            let image = from as f64 - f;
            if image >= to as f64 / 2.0 {
                continue;
            }
            let y = through(f);
            let g = level(&y[2000..y.len() - 2000], to as f64, image) / 0.5;
            alias = alias.max(20.0 * g.max(1e-15).log10());
            tested += 1;
        }
    }
    let taps = Resampler::new(from, to, 1).taps();
    // speed: stereo, 10 s of input
    let x = vec![0.1f32; from as usize * 2 * 10];
    let mut r = Resampler::new(from, to, 2);
    let mut y = Vec::new();
    let t1 = Instant::now();
    r.run(&x, &mut y);
    let ms = t1.elapsed().as_secs_f64() * 1000.0;
    Ok(format!(
        "{{\"linear_control\":{linear},\"from\":{from},\"to\":{to},\"taps\":{taps},\"pass_edge_hz\":{pass_edge:.0},\"ripple_db\":{ripple:.5},\"worst_alias_db\":{alias:.1},\"alias_tones\":{tested},\
         \"stereo_10s_ms\":{ms:.2},\"measure_ms\":{:.0}}}",
        t0.elapsed().as_secs_f64() * 1000.0
    ))
}
