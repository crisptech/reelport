//! The software H.264 decoder from the command line (a test and measuring aid):
//!
//!   h264soft decode  INPUT OUT.yuv [options]   decoded frames as planar 4:2:0 (output order)
//!   h264soft compare INPUT REF.yuv [options]   against another decoder's planar 4:2:0 frames
//!   h264soft bench   INPUT [options]           decode to memory only; prints frames per second
//!
//! INPUT is an MP4 file (.mp4, .m4v, .mov) or a raw H.264 byte stream (Annex B: anything else).
//! Options: --start SECONDS (MP4: from the keyframe at or before, output from the first frame at or
//! after), --frames N, --threads N, --no-deblock (a control: must then differ on filtered streams),
//! --shift K (compare frame i with reference frame i + K: a control that must fail), --scalar (no SIMD),
//! --full-dpb (output a frame only when the picture buffer is full; always on for byte streams).
//!
//! Prints one line of JSON. Exit code 0: done; 1: an error; 3: the stream uses something the decoder
//! refuses (the reason is in "refused").

use reelport::{h264, mp4, soft};
use std::fs::File;
use std::io::{BufReader, BufWriter, Cursor, Read, Write};
use std::time::Instant;

struct Opts {
    start: f64,
    frames: u64,
    threads: usize,
    no_deblock: bool,
    shift: u64,
    scalar: bool,
    full_dpb: bool,
}

enum Mode {
    Decode(String),
    Compare(String),
    Bench,
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 {
        eprintln!("usage: h264soft decode|compare|bench INPUT [OUT|REF] [--start S] [--frames N] [--threads N] [--no-deblock] [--shift K] [--scalar] [--full-dpb]");
        std::process::exit(2);
    }
    let mut o = Opts { start: 0.0, frames: u64::MAX, threads: 1, no_deblock: false, shift: 0, scalar: false, full_dpb: false };
    let mut rest = Vec::new();
    let mut i = 3;
    if args[1] != "bench" && args.len() > 3 {
        rest.push(args[3].clone());
        i = 4;
    }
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
            "--threads" => {
                o.threads = v.parse().unwrap_or(1);
                i += 1;
            }
            "--shift" => {
                o.shift = v.parse().unwrap_or(0);
                i += 1;
            }
            "--no-deblock" => o.no_deblock = true,
            "--scalar" => o.scalar = true,
            "--full-dpb" => o.full_dpb = true,
            a => {
                eprintln!("unknown option {a}");
                std::process::exit(2);
            }
        }
        i += 1;
    }
    let mode = match args[1].as_str() {
        "decode" => Mode::Decode(rest.first().cloned().unwrap_or_default()),
        "compare" => Mode::Compare(rest.first().cloned().unwrap_or_default()),
        "bench" => Mode::Bench,
        m => {
            eprintln!("unknown mode {m}");
            std::process::exit(2);
        }
    };
    let mut st = Stats::default();
    let r = run(&args[2], &o, &mode, &mut st);
    let (err, refused) = match &r {
        Ok(()) => (String::new(), String::new()),
        Err(e) if e.contains("not supported") => (String::new(), e.clone()),
        Err(e) => (e.clone(), String::new()),
    };
    let clean = |s: &str| s.replace(['"', '\\'], "'");
    println!(
        "{{\"frames\":{},\"decoded\":{},\"differ\":{},\"max_diff\":{},\"first_diff\":{},\"first_mb\":{},\"first_pts\":{:.4},\"seconds\":{:.4},\"decode_seconds\":{:.4},\"fps\":{:.2},\"damaged\":{},\"decoder_failures\":{},\"threads\":{},\"simd\":\"{}\",\"size\":\"{}x{}\",\"reference_left\":{},\"last_error\":\"{}\",\"error\":\"{}\",\"refused\":\"{}\"}}",
        st.emitted,
        st.decoded,
        st.differ,
        st.max_diff,
        st.first_diff.map_or("null".into(), |v| v.to_string()),
        st.first_mb,
        st.first_pts.unwrap_or(0.0),
        st.wall,
        st.decode_time,
        st.decoded as f64 / st.wall.max(1e-9),
        st.damaged,
        st.panics,
        o.threads,
        soft::simd::level(),
        st.size.0,
        st.size.1,
        st.reference_left,
        clean(&st.last_error),
        clean(&err),
        clean(&refused)
    );
    if !refused.is_empty() {
        std::process::exit(3);
    }
    if !err.is_empty() {
        std::process::exit(1);
    }
}

#[derive(Default)]
struct Stats {
    emitted: u64,
    decoded: u64,
    differ: u64,
    max_diff: u32,
    first_diff: Option<u64>,
    first_mb: usize,
    first_pts: Option<f64>,
    wall: f64,
    decode_time: f64,
    damaged: u64,
    size: (u32, u32),
    /// Bytes of the reference left over after the last decoded frame (a frame count mismatch).
    reference_left: u64,
    last_error: String,
    panics: u64,
}

/// One access unit: its bytes and the NAL units inside them.
struct Au {
    data: Vec<u8>,
    nals: Vec<(usize, usize)>,
    seconds: f64,
    tag: i64,
}

/// Access units of an MP4 file's H.264 track, from the keyframe at or before `start`.
fn mp4_units(bytes: Vec<u8>, start: f64, params: &mut h264::Params) -> Result<Vec<Au>, String> {
    let mut cur = Cursor::new(bytes);
    let movie = mp4::read(&mut cur)?;
    let t = movie.h264_track().ok_or("no H.264 track")?.clone();
    let avc = t.avc.clone().ok_or("no avcC")?;
    for n in avc.sps.iter().chain(&avc.pps) {
        params.add(n)?;
    }
    let key = t.keyframe_at_or_before(start).unwrap_or(0);
    let mut out = Vec::new();
    for s in &t.samples[key..] {
        let mut data = Vec::new();
        mp4::read_sample(&mut cur, s, &mut data)?;
        let base = data.as_ptr() as usize;
        let nals = mp4::nal_units(&data, avc.length_size)?.iter().map(|n| (n.as_ptr() as usize - base, n.as_ptr() as usize - base + n.len())).collect();
        out.push(Au { data, nals, seconds: t.seconds(s.pts), tag: s.pts });
    }
    Ok(out)
}

/// Does slice `b` start a new picture after slice `a` (7.4.1.2.4)?
fn new_picture(a: &(h264::NalHeader, h264::SliceHeader, u8), b: &(h264::NalHeader, h264::SliceHeader, u8)) -> bool {
    let (ha, sa, pa) = a;
    let (hb, sb, _) = b;
    sa.frame_num != sb.frame_num
        || sa.pps_id != sb.pps_id
        || sa.field_pic != sb.field_pic
        || sa.bottom_field != sb.bottom_field
        || (ha.ref_idc == 0) != (hb.ref_idc == 0)
        || (*pa == 0 && (sa.poc_lsb != sb.poc_lsb || sa.delta_poc_bottom != sb.delta_poc_bottom))
        || (*pa == 1 && sa.delta_poc != sb.delta_poc)
        || (ha.kind == h264::NAL_IDR) != (hb.kind == h264::NAL_IDR)
        || (ha.kind == h264::NAL_IDR && sa.idr_pic_id != sb.idr_pic_id)
}

/// Access units of a raw byte stream (Annex B).
fn annexb_units(bytes: &[u8]) -> Result<Vec<Au>, String> {
    // NAL units between start codes (trailing zero bytes belong to the next start code)
    let mut nals: Vec<(usize, usize)> = Vec::new();
    let mut i = 0;
    let mut begin = None;
    while i + 3 <= bytes.len() {
        if bytes[i] == 0 && bytes[i + 1] == 0 && bytes[i + 2] == 1 {
            if let Some(b) = begin {
                let mut e = i;
                while e > b && bytes[e - 1] == 0 {
                    e -= 1;
                }
                nals.push((b, e));
            }
            begin = Some(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    if let Some(b) = begin {
        let mut e = bytes.len();
        while e > b && bytes[e - 1] == 0 {
            e -= 1;
        }
        nals.push((b, e));
    }
    let mut scan = h264::Params::default();
    let mut out: Vec<Au> = Vec::new();
    let mut cur: Vec<(usize, usize)> = Vec::new();
    let mut last: Option<(h264::NalHeader, h264::SliceHeader, u8)> = None;
    let flush = |cur: &mut Vec<(usize, usize)>, out: &mut Vec<Au>| {
        if cur.is_empty() {
            return;
        }
        let mut data = Vec::new();
        let mut ranges = Vec::new();
        for &(a, b) in cur.iter() {
            ranges.push((data.len(), data.len() + b - a));
            data.extend_from_slice(&bytes[a..b]);
        }
        let n = out.len() as i64;
        out.push(Au { data, nals: ranges, seconds: n as f64 / 30.0, tag: n });
        cur.clear();
    };
    for &(a, b) in &nals {
        if b <= a {
            continue;
        }
        let nal = &bytes[a..b];
        let Ok(h) = h264::nal_header(nal) else { continue };
        match h.kind {
            h264::NAL_SLICE | h264::NAL_IDR => {
                let Ok(sh) = h264::parse_slice_header(nal, |i| scan.sps(i), |i| scan.pps(i)) else {
                    cur.push((a, b));
                    continue;
                };
                let poc_type = scan.pps(sh.pps_id).and_then(|p| scan.sps(p.sps_id)).map_or(0, |s| s.poc_type);
                let this = (h, sh, poc_type);
                if last.as_ref().is_some_and(|l| new_picture(l, &this)) {
                    flush(&mut cur, &mut out);
                }
                last = Some(this);
                cur.push((a, b));
            }
            // parameter sets, SEI, access unit delimiters and the like end the picture before them
            6..=9 | 14..=18 => {
                if last.is_some() {
                    flush(&mut cur, &mut out);
                    last = None;
                }
                if matches!(h.kind, h264::NAL_SPS | h264::NAL_PPS) {
                    let _ = scan.add(nal);
                }
                cur.push((a, b));
            }
            _ => cur.push((a, b)),
        }
    }
    flush(&mut cur, &mut out);
    Ok(out)
}

fn run(path: &str, o: &Opts, mode: &Mode, st: &mut Stats) -> Result<(), String> {
    if o.scalar {
        soft::simd::force_scalar(true);
    }
    let started = Instant::now();
    let mut bytes = Vec::new();
    File::open(path).and_then(|mut f| f.read_to_end(&mut bytes)).map_err(|e| format!("{path}: {e}"))?;
    let lower = path.to_ascii_lowercase();
    let is_mp4 = lower.ends_with(".mp4") || lower.ends_with(".m4v") || lower.ends_with(".mov");
    let mut params = h264::Params::default();
    let units = if is_mp4 { mp4_units(bytes, o.start, &mut params)? } else { annexb_units(&bytes)? };
    let mut dpb = h264::Dpb::new();
    dpb.bump_when_full = o.full_dpb || !is_mp4;
    let mut dec: Option<soft::Decoder> = None;
    let mut out: Option<BufWriter<File>> = None;
    let mut reference: Option<BufReader<File>> = None;
    match mode {
        Mode::Decode(p) => out = Some(BufWriter::new(File::create(p).map_err(|e| format!("{p}: {e}"))?)),
        Mode::Compare(p) => reference = Some(BufReader::new(File::open(p).map_err(|e| format!("{p}: {e}"))?)),
        Mode::Bench => {}
    }
    let mut img = Vec::new();
    let mut want = Vec::new();
    let mut shifted = false;
    let mut emit = |dec: &soft::Decoder, f: &h264::Frame, seconds: f64, st: &mut Stats| -> Result<bool, String> {
        if seconds < o.start - 1e-6 {
            return Ok(true);
        }
        if st.emitted >= o.frames {
            return Ok(false);
        }
        st.first_pts.get_or_insert(seconds);
        if matches!(mode, Mode::Bench) {
            // decode only: nothing looks at the frame, so nothing waits for it either
            st.emitted += 1;
            return Ok(st.emitted < o.frames);
        }
        let handle = dec.frame(f.id).ok_or("output frame missing")?;
        let fr = handle.get().ok_or("output frame missing")?;
        let vis = dec.visible;
        match mode {
            Mode::Bench => {}
            Mode::Decode(_) => {
                fr.write_i420(vis, &mut img);
                out.as_mut().map(|w| w.write_all(&img)).transpose().map_err(|e| e.to_string())?;
            }
            Mode::Compare(_) => {
                fr.write_i420(vis, &mut img);
                want.resize(img.len(), 0);
                let r = reference.as_mut().ok_or("no reference")?;
                if !shifted {
                    shifted = true;
                    for _ in 0..o.shift {
                        r.read_exact(&mut want).map_err(|e| format!("reference shorter than the shift: {e}"))?;
                    }
                }
                if r.read_exact(&mut want).is_err() {
                    return Err(format!("the reference has only {} frames", st.emitted));
                }
                let d = img.iter().zip(&want).map(|(a, b)| a.abs_diff(*b) as u32).max().unwrap_or(0);
                if d > 0 {
                    st.differ += 1;
                    st.max_diff = st.max_diff.max(d);
                    if st.first_diff.is_none() {
                        st.first_diff = Some(st.emitted);
                        // where: the macroblock of the first differing sample (luma, else chroma)
                        let (w, h) = (vis.2 as usize, vis.3 as usize);
                        let i = img.iter().zip(&want).position(|(a, b)| a != b).unwrap_or(0);
                        let (x, y) = if i < w * h {
                            (i % w, i / w)
                        } else {
                            let c = (i - w * h) % (w * h / 4).max(1);
                            ((c % (w / 2).max(1)) * 2, (c / (w / 2).max(1)) * 2)
                        };
                        st.first_mb = ((y + vis.1 as usize) / 16) * dec.mbw + (x + vis.0 as usize) / 16;
                    }
                }
            }
        }
        st.emitted += 1;
        Ok(st.emitted < o.frames)
    };
    // presentation time of each frame by its tag
    let by_tag: std::collections::HashMap<i64, f64> = units.iter().map(|u| (u.tag, u.seconds)).collect();
    let quick_seconds = |tag: i64| by_tag.get(&tag).copied().unwrap_or(0.0);
    let mut going = true;
    let mut result = Ok(());
    for au in &units {
        if !going {
            break;
        }
        let nals: Vec<&[u8]> = au.nals.iter().map(|&(a, b)| &au.data[a..b]).collect();
        let pic = match h264::access_unit(&mut params, &nals) {
            Ok(Some(p)) => p,
            Ok(None) => continue,
            Err(e) => {
                result = Err(e);
                break;
            }
        };
        if dec.is_none() {
            let mut d = soft::Decoder::new(&pic.sps, pic.sps.dpb_frames() + 3)?;
            d.no_deblock = o.no_deblock;
            d.set_threads(o.threads);
            st.size = (d.visible.2, d.visible.3);
            dec = Some(d);
        }
        let Some(d) = dec.as_mut() else { break };
        let mut done = h264::Done::default();
        let cur = match dpb.begin(&pic.sps, pic.nal, &pic.header, &mut done) {
            Ok(c) => c,
            Err(e) => {
                result = Err(e);
                break;
            }
        };
        for f in &done.output {
            if going {
                going &= emit(d, f, quick_seconds(f.tag), st)?;
            }
        }
        for id in done.released {
            d.release(id);
        }
        let id = d.acquire().ok_or("no free frame")?;
        let t0 = Instant::now();
        let r = d.decode(&pic, &cur, id);
        st.decode_time += t0.elapsed().as_secs_f64();
        if let Err(e) = r {
            result = Err(e);
            break;
        }
        st.decoded += 1;
        let done = dpb.finish(&cur, id, au.tag);
        for f in &done.output {
            if going {
                going &= emit(d, f, quick_seconds(f.tag), st)?;
            }
        }
        for id in done.released {
            d.release(id);
        }
    }
    if let Some(d) = dec.as_mut() {
        if going && result.is_ok() {
            let done = dpb.flush();
            for f in &done.output {
                if going {
                    going &= emit(d, f, quick_seconds(f.tag), st)?;
                }
            }
        }
        d.wait_idle();
        st.damaged = d.damaged();
        st.last_error = d.last_error();
        st.panics = d.panics();
    }
    st.wall = started.elapsed().as_secs_f64();
    if let Some(w) = out.as_mut() {
        w.flush().map_err(|e| e.to_string())?;
    }
    if let Some(r) = reference.as_mut() {
        // whatever the reference still holds counts against a match
        let mut rest = Vec::new();
        st.reference_left = r.read_to_end(&mut rest).unwrap_or(0) as u64;
    }
    result
}
