//! reelport's sound decoders from the command line (for comparing with another decoder and for timing):
//!
//!   sound decode INPUT OUT [--start S] [--seconds T]   decoded samples to OUT, raw and interleaved: 32-bit
//!                                                      little-endian integers (left-justified) for PCM and FLAC,
//!                                                      32-bit floats for Vorbis, Opus and float PCM
//!                                                      (INPUT may be an address: a live one, radio, is read
//!                                                      as it comes, and --seconds ends it; the line adds the
//!                                                      network figures and the station's)
//!   sound bench INPUT                                  decodes the whole track, prints the time it took
//!   sound probe INPUT                                  whether the player takes INPUT as a sound file
//!   sound opusbit INPUT.bit OUT --channels N [--inv|--no-inv] Opus test vector (the opus_demo -d format: per packet
//!                                                      a big-endian length, the encoder's final range, the
//!                                                      packet) decoded at 48 kHz to N channels as 16-bit
//!                                                      little-endian PCM, each final range checked
//!                                                      (phase inversion as RFC 8251 section 10 allows: on
//!                                                      for 2 channels, off for 1, unless --inv/--no-inv)
//!   sound seeks INPUT S1 S2 ...                        seeks one after another as a player does: per target
//!                                                      the first block that reaches it (its position against
//!                                                      the target in samples) and the time taken
//!   sound eac3dep MAIN.eac3 DEP.eac3 OUT.eac3 CHANMAP  an E-AC-3 programme: DEP's frames made a dependent
//!                                                      substream with chanmap CHANMAP (hex) after MAIN's
//!   sound undither IN.ac3 OUT.ac3                      a raw AC-3/E-AC-3 file with every dithflag cleared and its
//!                                                      CRCs made right again (zero-bit mantissas then decode to 0
//!                                                      in every decoder: a deterministic comparison)
//!   sound resample FROM TO [--linear]                  pass band ripple and stop band (alias) figures
//!                                                      (--linear: the control, linear interpolation)
//!
//! SOUND_FAULT=silk|celt|order (Opus), exp|cpl (AC-3, E-AC-3), dts (DTS), order|bytes (Blu-ray LPCM: the channels
//! reversed, each sample's octets reversed) turns on a test-only control that must
//! fail an accuracy comparison. AC-3, E-AC-3 and DTS: SOUND_DRC=S applies share S of the dynamic range control
//! (default 1; 0 is off), SOUND_DIALNORM=0 leaves dialogue normalization out, SOUND_DEVICE=stereo|mono gives the
//! standards' downmix for such a device; the line adds sync_frames and bad_frames (frames concealed).
//! SOUND_TRACK=N picks the sound track by its number (MP4 track ID, Matroska TrackNumber, AVI stream number, MPEG
//! transport stream PID, program stream stream_id, or for private stream 1 its stream_id times 256 plus the
//! sub-stream number) for decode and seeks. Each prints one line of JSON. Samples before position 0 (Vorbis start trimming) are dropped, as are those
//! before S after a seek. Exit code 0: done; 1: an error (printed).

use reelport::near::Near;
use reelport::sound::{resample::Resampler, Out, Track};
use std::fs::File;
use std::io::{BufWriter, Write};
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
        Some("opusbit") if args.len() >= 4 => opusbit(&args[2], &args[3], opt("--channels").unwrap_or(2.0) as usize, if args.iter().any(|a| a == "--inv") { Some(true) } else if args.iter().any(|a| a == "--no-inv") { Some(false) } else { None }),
        Some("seeks") if args.len() >= 4 => seeks(&args[2], &args[3..]),
        Some("undither") if args.len() >= 4 => undither(&args[2], &args[3]),
        Some("eac3dep") if args.len() >= 6 => eac3dep(&args[2], &args[3], &args[4], u16::from_str_radix(args[5].trim_start_matches("0x"), 16).map_err(|e| e.to_string())),
        Some("resample") if args.len() >= 4 => resample(args[2].parse().unwrap_or(44100), args[3].parse().unwrap_or(48000), args.iter().any(|a| a == "--linear")),
        _ => Err("usage: sound decode INPUT OUT [--start S] [--seconds T] | sound bench INPUT | sound probe INPUT | sound opusbit INPUT.bit OUT --channels N [--inv|--no-inv] | sound seeks INPUT S1 S2 ... | sound resample FROM TO [--linear]".into()),
    };
    match r {
        Ok(line) => println!("{line}"),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}

/// Seeks one after another, as a player does: per target the first block that reaches it (the player skips
/// the ones before), its position against the target in samples, and how long the seek and that block took.
fn seeks(path: &str, targets: &[String]) -> Result<String, String> {
    let f = File::open(path).map_err(|e| format!("can't open {path}: {e}"))?;
    let mut t = Track::open_choice(Box::new(Near::with_capacity(1 << 16, f)), track_choice())?;
    let rate = t.info.rate as f64;
    let mut out = Out::default();
    let mut rows = Vec::new();
    for s in targets {
        let s: f64 = s.parse().map_err(|_| format!("not a time: {s}"))?;
        let t0 = Instant::now();
        t.seek(s)?;
        let want = (s * rate).round() as i64;
        let (mut first, mut skipped) = (None, 0u32);
        while let Some(b) = t.next(&mut out)? {
            out.clear();
            if b.pos + (b.frames as i64) <= want {
                skipped += 1;
                continue;
            }
            first = Some(b);
            break;
        }
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        rows.push(match first {
            Some(b) => format!("{{\"target\":{s},\"first_pos_minus_target\":{},\"frames\":{},\"skipped\":{skipped},\"ms\":{ms:.3}}}", b.pos - want, b.frames),
            None => format!("{{\"target\":{s},\"first_pos_minus_target\":null,\"skipped\":{skipped},\"ms\":{ms:.3}}}"),
        });
    }
    Ok(format!("[{}]", rows.join(",")))
}

fn track_choice() -> Option<u64> {
    std::env::var("SOUND_TRACK").ok().and_then(|v| v.parse().ok())
}

fn decode(path: &str, out_path: Option<&str>, start: Option<f64>, seconds: Option<f64>) -> Result<String, String> {
    let t0 = Instant::now();
    let p = std::path::Path::new(path);
    let mut t = if reelport::hls::is_stream(p) {
        // an HLS or DASH stream (a file or an address): its sound as the player reads it
        Track::open_hls(p, track_choice())?
    } else if reelport::net::is_url(p) {
        // an address: a file on the web, or a live stream (radio), read as the player reads it; a live one waits
        // for its octets instead of giving silence (the samples written are the stream's)
        let f = reelport::net::open(p).map_err(|e| format!("can't open {path}: {e}"))?;
        if reelport::net::is_live(p) {
            let mut t = Track::open_radio(Box::new(f), p)?;
            t.set_radio_blocking(true);
            t
        } else {
            Track::open_choice(Box::new(Near::with_capacity(1 << 16, f)), track_choice())?
        }
    } else {
        let f = File::open(path).map_err(|e| format!("can't open {path}: {e}"))?;
        Track::open_choice(Box::new(Near::with_capacity(1 << 16, f)), track_choice())?
    };
    let open_ms = t0.elapsed().as_secs_f64() * 1000.0;
    // a control that must fail the accuracy checks: SOUND_FAULT=silk, celt or order (Opus), exp or cpl (AC-3,
    // E-AC-3), dts (DTS), order or bytes (Blu-ray LPCM: the channels reversed, each sample's octets reversed)
    match std::env::var("SOUND_FAULT").as_deref() {
        Ok("silk") | Ok("exp") | Ok("dts") => t.set_test_fault(1),
        Ok("celt") | Ok("cpl") => t.set_test_fault(2),
        Ok("order") => t.set_test_fault(3),
        Ok("bytes") => t.set_test_fault(5),
        _ => {}
    }
    // AC-3, E-AC-3, DTS: SOUND_DRC=share of dynamic range control (default 1), SOUND_DIALNORM=0 turns dialogue
    // normalization off, SOUND_DEVICE=stereo or mono fits the output to such a device (the standards' downmix)
    let drc = std::env::var("SOUND_DRC").ok().and_then(|v| v.parse::<f32>().ok()).unwrap_or(1.0);
    let dialnorm = std::env::var("SOUND_DIALNORM").map_or(true, |v| v != "0");
    t.set_options(drc, dialnorm);
    if std::env::var("SOUND_DITHER").is_ok_and(|v| v == "0") {
        t.set_dither(false);
    }
    match std::env::var("SOUND_DEVICE").as_deref() {
        Ok("stereo") => t.prefer_layout(3, 2),
        Ok("mono") => t.prefer_layout(4, 1),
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
    let mut counts = t.frame_counts().map_or(String::new(), |(f, b)| format!(",\"sync_frames\":{f},\"bad_frames\":{b}")) + &t.tool_counts();
    if reelport::net::is_url(p) {
        // the address's network figures (and the station's, for radio): its titles, reconnects, octets
        counts += &reelport::net::stats_json(p);
    }
    Ok(format!(
        "{{\"codec\":\"{}\",\"container\":\"{}\",\"rate\":{},\"channels\":{},\"mask\":{},\"bits\":{},\"float\":{},\"frames\":{frames},\"blocks\":{blocks},\
         \"jumps\":{jumps},\"first\":{},\"open_ms\":{open_ms:.3},\"decode_ms\":{ms:.3},\"duration\":{:.4},\"x_realtime\":{:.1}{counts}}}",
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

/// An Opus test vector in opus_demo's format, decoded as `opus_demo -d 48000 N` does: a packet of length 0 is
/// lost (one frame of the last packet's size concealed); the final range coder state is checked against the
/// encoder's after every packet that is not lost and does not follow a lost one, when the file carries one.
fn opusbit(path: &str, out_path: &str, channels: usize, inv: Option<bool>) -> Result<String, String> {
    use reelport::sound::opus::{Decoder, Head};
    if !(1..=2).contains(&channels) {
        return Err("--channels must be 1 or 2".into());
    }
    let data = std::fs::read(path).map_err(|e| format!("can't read {path}: {e}"))?;
    let mut d = Decoder::new(&Head::simple(channels))?;
    match std::env::var("SOUND_FAULT").as_deref() {
        Ok("silk") => d.set_fault(1),
        Ok("celt") => d.set_fault(2),
        _ => {}
    }
    if let Some(on) = inv {
        d.set_phase_inversion(on);
    }
    let (mut packets, mut lost_n, mut checked, mut mismatched, mut errors) = (0u64, 0u64, 0u64, 0u64, 0u64);
    let mut first_mismatch: i64 = -1;
    let mut lost_prev = true;
    let mut pcm = Vec::new();
    let mut at = 0usize;
    let t0 = Instant::now();
    while at + 8 <= data.len() {
        let len = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize;
        let range = u32::from_be_bytes(data[at + 4..at + 8].try_into().unwrap());
        at += 8;
        if len > 1500 || at + len > data.len() {
            return Err(format!("packet {packets}: bad length {len}"));
        }
        let packet = &data[at..at + len];
        at += len;
        let lost = len == 0;
        let r = if lost { d.decode(None, d.last_frame_size(), &mut pcm) } else { d.decode(Some(packet), 0, &mut pcm) };
        if r.is_err() {
            errors += 1;
        }
        if range != 0 && !lost && !lost_prev {
            checked += 1;
            if d.final_range() != range {
                mismatched += 1;
                if first_mismatch < 0 {
                    first_mismatch = packets as i64;
                }
            }
        }
        lost_n += lost as u64;
        lost_prev = lost;
        packets += 1;
    }
    let ms = t0.elapsed().as_secs_f64() * 1000.0;
    let bytes: Vec<u8> = pcm.iter().flat_map(|&v| ((v * 32768.0).clamp(-32768.0, 32767.0).round_ties_even() as i16).to_le_bytes()).collect();
    std::fs::write(out_path, &bytes).map_err(|e| format!("can't write {out_path}: {e}"))?;
    Ok(format!(
        "{{\"packets\":{packets},\"lost\":{lost_n},\"errors\":{errors},\"ranges_checked\":{checked},\"ranges_wrong\":{mismatched},\"first_wrong\":{first_mismatch},\"samples\":{},\"channels\":{channels},\"decode_ms\":{ms:.1}}}",
        pcm.len() / channels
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

/// An E-AC-3 programme with a dependent substream, made from two raw E-AC-3 files of one independent substream
/// each with the same number of frames and blocks: each frame of `dep` becomes a dependent substream (strmtyp 1)
/// with chanmape set and `chanmap` (Table E.1.4) inserted after compre/compr and the fields only an independent
/// substream has taken out (programme scale and mixing data, convsync, convexpstr, convsnroffst), placed after
/// the frame of `main`. The frame keeps its size (two 16-bit words more when it needs them; frmsiz follows);
/// crc2 is made right again.
fn eac3dep(main: &str, dep: &str, out_path: &str, chanmap: Result<u16, String>) -> Result<String, String> {
    use reelport::sound::ac3;
    let chanmap = chanmap?;
    let m = std::fs::read(main).map_err(|e| format!("can't read {main}: {e}"))?;
    let d = std::fs::read(dep).map_err(|e| format!("can't read {dep}: {e}"))?;
    let frames = |x: &[u8]| -> Vec<(usize, usize)> {
        let mut v = Vec::new();
        let mut at = 0;
        while let Some(s) = ac3::sync(&x[at..]) {
            if at + s.size > x.len() {
                break;
            }
            v.push((at, s.size));
            at += s.size;
        }
        v
    };
    let (fm, fd) = (frames(&m), frames(&d));
    if fm.len() != fd.len() || fm.is_empty() {
        return Err(format!("{} and {} frames: they must match", fm.len(), fd.len()));
    }
    let mut dec = ac3::Decoder::new(&d)?;
    let bit = |f: &[u8], i: usize| (f[i / 8] >> (7 - i % 8)) & 1;
    let mut out = Vec::with_capacity(m.len() + d.len());
    for (&(ma, ms), &(da, ds)) in fm.iter().zip(&fd) {
        out.extend_from_slice(&m[ma..ma + ms]);
        let f = &d[da..da + ds];
        let s = ac3::sync(f).ok_or("lost sync")?;
        if !s.eac3 || s.acmod == 0 {
            return Err("the dependent stream must be E-AC-3 with acmod above 0".into());
        }
        let marks = dec.dither_marks(f)?;
        // syncinfo 16, strmtyp 2, substreamid 3, frmsiz 11, fscod 2, numblkscod 2, acmod 3, lfeon 1, bsid 5,
        // dialnorm 5: compre at bit 50
        let at = if bit(f, 50) == 1 { 59 } else { 51 };
        let old = ds * 8;
        let gone: usize = marks.only_independent.iter().map(|r| r.1).sum();
        let ds = if marks.end + 17 - gone + 18 > old { ds + 4 } else { ds };
        let total = ds * 8;
        let mut bits: Vec<u8> = (0..marks.end).filter(|&i| !marks.only_independent.iter().any(|&(a, n)| i >= a && i < a + n)).map(|i| bit(f, i)).collect();
        bits[16] = 0;
        bits[17] = 1;
        let words = ds / 2 - 1;
        for k in 0..11 {
            bits[21 + k] = ((words >> (10 - k)) & 1) as u8;
        }
        let ins: Vec<u8> = std::iter::once(1u8).chain((0..16).map(|k| ((chanmap >> (15 - k)) & 1) as u8)).collect();
        bits.splice(at..at, ins);
        bits.resize(total - 18, 0);
        bits.extend((old - 18..old).map(|i| bit(f, i)));
        let mut g: Vec<u8> = bits.chunks(8).map(|c| c.iter().fold(0, |a, &b| (a << 1) | b)).collect();
        let c = ac3::crc16(&g[2..ds - 2]);
        g[ds - 2..].copy_from_slice(&c.to_be_bytes());
        out.extend_from_slice(&g);
    }
    std::fs::write(out_path, &out).map_err(|e| format!("can't write {out_path}: {e}"))?;
    Ok(format!("{{\"frames\":{}}}", fm.len()))
}

/// A raw AC-3/E-AC-3 file with dither turned off in independent substream 0: every set dithflag cleared; in an
/// E-AC-3 frame that has no dither flags (dithflage 0: dither on everywhere) dithflage set and the flags inserted
/// as 0 (the bits come out of the unused space before the frame's last 18 bits; a frame without that much room
/// is counted and left as it was). The CRC words are made right again (crc1 solved over GF(2) so the first 5/8
/// checks; crc2 as the remainder of the rest).
fn undither(path: &str, out_path: &str) -> Result<String, String> {
    use reelport::sound::ac3;
    let d = std::fs::read(path).map_err(|e| format!("can't read {path}: {e}"))?;
    let start = (0..d.len().saturating_sub(1)).find(|&i| d[i] == 0x0B && d[i + 1] == 0x77).ok_or("no AC-3 sync word")?;
    let mut dec = ac3::Decoder::new(&d[start..])?;
    let (mut frames, mut cleared, mut inserted, mut no_room) = (0u64, 0u64, 0u64, 0u64);
    let mut out = d[..start].to_vec();
    let mut at = start;
    let bit = |f: &[u8], i: usize| (f[i / 8] >> (7 - i % 8)) & 1;
    while let Some(s) = ac3::sync(&d[at..]) {
        if at + s.size > d.len() {
            break;
        }
        let mut f = d[at..at + s.size].to_vec();
        if s.starts_unit() {
            let m = dec.dither_marks(&f)?;
            frames += 1;
            for &b in &m.set {
                f[b / 8] &= !(0x80u8 >> (b % 8));
            }
            cleared += m.set.len() as u64;
            if let (Some(flag), false) = (m.dithflage_at, m.insert_at.is_empty()) {
                let total = s.size * 8;
                let add = m.insert_at.len() * m.nfchans;
                if m.end + add <= total - 18 {
                    let mut bits: Vec<u8> = Vec::with_capacity(total);
                    let mut ins = m.insert_at.iter().peekable();
                    for i in 0..m.end {
                        if ins.peek() == Some(&&i) {
                            ins.next();
                            bits.extend(std::iter::repeat_n(0u8, m.nfchans));
                        }
                        bits.push(if i == flag { 1 } else { bit(&f, i) });
                    }
                    bits.resize(total - 18, 0);
                    for i in total - 18..total {
                        bits.push(bit(&f, i));
                    }
                    for (k, byte) in f.iter_mut().enumerate() {
                        *byte = bits[8 * k..8 * k + 8].iter().fold(0, |a, &b| (a << 1) | b);
                    }
                    inserted += 1;
                } else {
                    no_room += 1;
                }
            }
            if !s.eac3 {
                let words = s.size / 2;
                let five8 = 2 * ((words >> 1) + (words >> 3));
                f[2] = 0;
                f[3] = 0;
                let base = ac3::crc16(&f[2..five8]);
                let mut cols = [0u16; 16];
                for (k, c) in cols.iter_mut().enumerate() {
                    let mut z = vec![0u8; five8 - 2];
                    z[k / 8] = 0x80 >> (k % 8);
                    *c = ac3::crc16(&z);
                }
                let x = (0u32..65536)
                    .find(|&x| cols.iter().enumerate().fold(base, |v, (k, c)| if x & (0x8000 >> k) != 0 { v ^ c } else { v }) == 0)
                    .ok_or("crc1 cannot be solved")? as u16;
                f[2..4].copy_from_slice(&x.to_be_bytes());
            }
            let n = f.len();
            let c = ac3::crc16(&f[2..n - 2]);
            f[n - 2..].copy_from_slice(&c.to_be_bytes());
        }
        out.extend_from_slice(&f);
        at += s.size;
    }
    out.extend_from_slice(&d[at..]);
    std::fs::write(out_path, &out).map_err(|e| format!("can't write {out_path}: {e}"))?;
    Ok(format!("{{\"frames\":{frames},\"dithflags_cleared\":{cleared},\"eac3_frames_given_flags\":{inserted},\"eac3_frames_without_room\":{no_room}}}"))
}
