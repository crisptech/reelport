//! The MPEG transport stream and program stream reader from the command line (stage 9b: for comparing with FFmpeg
//! and for the fuzz):
//!
//!   ts probe FILE                   the form, programs and streams (codec, time stamps, picture period, why a
//!                                   stream is not played), damage seen, the note, and the media info (JSON)
//!   ts packets FILE [--track N]     the video track's access units in decoding order as the player reads them:
//!                                   presentation time (ms), keyframe flag, size and FNV-1a hash of the data
//!                                   (length-prefixed, as the decoder gets it), whether the time is the unit's
//!                                   own, the random access indicator; then the damage skipped
//!   ts frames FILE --track N        a sound track's frames: first sample, size, FNV-1a hash of the frame as in
//!                                   the stream (ADTS with its header; LPCM blocks as plain big-endian samples)
//!   ts es FILE --track N OUT        the sound track's elementary stream written whole (frames joined; LPCM as
//!                                   plain big-endian samples)
//!   ts seeks FILE T1 T2 ...         the keyframe each seek lands on (its time and keyframe flag)
//!   ts fuzz FILE CASES [--seed X] [--cap-mb M] [--fault alloc]
//!                                   damaged copies read in memory: the reader, the video access units (with a
//!                                   seek) and the sound track (opened and decoded up to 64 blocks, with a seek);
//!                                   the most memory any case held at once (a counting allocator) against a cap
//!                                   (default 256 MB)
//!
//! Track numbers: TS the PID; PS the stream_id, times 256 plus the sub-stream number for private stream 1.
//! Exit codes: 0 done; 1 an error (printed); 4 the fuzz's memory cap exceeded. A panic in a release build ends
//! the process (exit code 0xc0000409): the fuzz runs in batches so each crash shows. Control: --fault alloc
//! makes every case allocate 4 MB for each PES packet the scan counted in the first stream, unchecked (up to
//! 1 GB, never written): the cap must catch it.

use reelport::{avi, demux, media, mpeg, sound};
use std::alloc::{GlobalAlloc, Layout, System};
use std::io::{Cursor, Write};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Counting;
static NOW: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: forwards to the system allocator; only counts
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = System.alloc(l);
        if !p.is_null() {
            let n = NOW.fetch_add(l.size(), Ordering::Relaxed) + l.size();
            PEAK.fetch_max(n, Ordering::Relaxed);
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        NOW.fetch_sub(l.size(), Ordering::Relaxed);
        System.dealloc(p, l)
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        let q = System.realloc(p, l, new);
        if !q.is_null() {
            if new >= l.size() {
                let n = NOW.fetch_add(new - l.size(), Ordering::Relaxed) + new - l.size();
                PEAK.fetch_max(n, Ordering::Relaxed);
            } else {
                NOW.fetch_sub(l.size() - new, Ordering::Relaxed);
            }
        }
        q
    }
}

#[global_allocator]
static A: Counting = Counting;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

/// A damaged copy: bit flips, cut short, runs overwritten, words in the first 64 KB (the tables, the first PES
/// headers) set to big or odd values, junk put in, a part taken out, whole packets dropped or repeated, the
/// continuity counters or the PES lengths changed.
fn mutate(src: &[u8], rng: &mut Rng) -> Vec<u8> {
    let mut f = src.to_vec();
    let len = f.len();
    let head = len.min(64 << 10);
    match rng.below(11) {
        0 => {
            for _ in 0..1 + rng.below(8) {
                let i = rng.below(len);
                f[i] ^= 1 << rng.below(8);
            }
        }
        1 => f.truncate(rng.below(len)),
        2 => {
            let i = rng.below(len.saturating_sub(4));
            let v = [0xff, 0x00, 0x7f, 0x47][rng.below(4)];
            f[i..i + 4].fill(v);
        }
        3 | 4 => {
            for _ in 0..1 + rng.below(4) {
                let i = rng.below(head.saturating_sub(4));
                let v: u32 = [0xFFFF_FFFF, 0x7FFF_FFFF, 0x8000_0000, 0, 1, 0x0000_01BA, 0x0000_01E0, rng.next() as u32][rng.below(8)];
                f[i..i + 4].copy_from_slice(&v.to_be_bytes());
            }
        }
        5 => {
            for _ in 0..1 + rng.below(32) {
                let i = rng.below(head);
                f[i] = rng.next() as u8;
            }
        }
        6 => {
            let i = rng.below(len);
            let n = rng.below(400);
            let junk: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
            f.splice(i..i, junk);
        }
        7 => {
            let a = rng.below(len);
            let n = rng.below(len - a);
            f.drain(a..a + n);
        }
        8 => {
            // whole 188-octet packets dropped or repeated
            for _ in 0..1 + rng.below(16) {
                let k = rng.below(len / 188) * 188;
                if k + 188 > f.len() {
                    continue;
                }
                if rng.below(2) == 0 {
                    f.drain(k..k + 188);
                } else {
                    let p: Vec<u8> = f[k..k + 188].to_vec();
                    f.splice(k..k, p);
                }
            }
        }
        9 => {
            // continuity counters scrambled in a run of packets
            let k = rng.below(len / 188);
            for p in k..(k + 1 + rng.below(64)).min(len / 188) {
                let at = p * 188 + 3;
                if at < f.len() {
                    f[at] = (f[at] & 0xF0) | (rng.next() as u8 & 15);
                }
            }
        }
        _ => {
            // PES packet lengths (after a start code) set to odd values
            let starts: Vec<usize> = (0..len.saturating_sub(6)).filter(|&i| f[i] == 0 && f[i + 1] == 0 && f[i + 2] == 1 && f[i + 3] >= 0xBD).take(4096).collect();
            for _ in 0..1 + rng.below(8) {
                if starts.is_empty() {
                    break;
                }
                let i = starts[rng.below(starts.len())] + 4;
                let v: u16 = [0, 1, 0xFFFF, 0x8000, rng.next() as u16][rng.below(5)];
                f[i..i + 2].copy_from_slice(&v.to_be_bytes());
            }
        }
    }
    f
}

fn fnv(d: &[u8]) -> u64 {
    d.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
}

fn q(s: &str) -> String {
    media::json_str(s)
}

fn opt_t(v: Option<i64>) -> String {
    v.map_or("null".into(), |t| t.to_string())
}

fn damage_json(d: &mpeg::Damage) -> String {
    format!(
        "{{\"resyncs\":{},\"skipped\":{},\"cc_errors\":{},\"tei\":{},\"discontinuities\":{},\"bad_pes\":{},\"bad_sections\":{},\"cut\":{}}}",
        d.resyncs, d.skipped, d.cc_errors, d.tei, d.discontinuities, d.bad_pes, d.bad_sections, d.cut
    )
}

fn open(path: &str) -> Result<std::io::BufReader<std::fs::File>, String> {
    Ok(std::io::BufReader::with_capacity(1 << 16, std::fs::File::open(path).map_err(|e| e.to_string())?))
}

fn probe(path: &str) -> Result<String, String> {
    let mut f = open(path)?;
    let t = std::time::Instant::now();
    let m = mpeg::read_with(&mut f, true)?;
    let ms = t.elapsed().as_secs_f64() * 1e3;
    let streams: Vec<String> = m
        .streams
        .iter()
        .map(|s| {
            format!(
                "{{\"number\":{},\"program\":{},\"pid\":{},\"sub\":{},\"stream_type\":{},\"es\":{},\"layer\":{},\"language\":{},\"first\":{},\"last\":{},\"pes\":{},\"period\":{},\"seconds\":{:.6},\"why\":{}}}",
                s.number(),
                s.program,
                s.pid,
                s.sub.map_or("null".into(), |x| x.to_string()),
                s.stream_type,
                q(s.es.name()),
                s.layer,
                q(&s.language),
                opt_t(s.first),
                opt_t(s.last),
                s.pes,
                s.period,
                m.seconds(s),
                q(&s.refusal().unwrap_or_default())
            )
        })
        .collect();
    let programs: Vec<String> = m.programs.iter().map(|p| format!("{{\"number\":{},\"pmt_pid\":{},\"pcr_pid\":{},\"t0\":{},\"end\":{}}}", p.number, p.pmt_pid, p.pcr_pid, p.t0, p.end)).collect();
    let form = match m.form {
        mpeg::Form::Ts { size, lead } => format!("{{\"ts\":{size},\"lead\":{lead}}}"),
        mpeg::Form::Ps => "\"ps\"".into(),
        mpeg::Form::OldPs => "\"ps\"".into(),
    };
    let md = media::probe(std::path::Path::new(path)).map(|m| m.to_json()).unwrap_or_else(|e| format!("{{\"error\":{}}}", q(&e)));
    Ok(format!(
        "{{\"form\":{form},\"container\":{},\"first\":{},\"len\":{},\"whole\":{},\"wrapped\":{},\"jumps\":{},\"damage\":{},\"note\":{},\"read_ms\":{ms:.1},\"programs\":[{}],\"streams\":[{}],\"media\":{md}}}",
        q(m.container()),
        m.first,
        m.len,
        m.whole,
        m.wrapped,
        m.jumps,
        damage_json(&m.damage),
        q(&m.note()),
        programs.join(","),
        streams.join(",")
    ))
}

fn packets(path: &str, track: Option<u64>) -> Result<String, String> {
    let mut f = open(path)?;
    let m = mpeg::read(&mut f)?;
    let prog = m.programs.first().map(|p| p.number);
    let si = m
        .streams
        .iter()
        .position(|s| s.es.kind() == mpeg::Kind::Video && track.map_or(Some(s.program) == prog, |t| s.number() == t))
        .ok_or("no video track")?;
    let mut v = mpeg::VideoTrack::open(&m, si);
    let mut rows = Vec::new();
    let mut buf = Vec::new();
    let (mut rai_keys, mut keys) = (0u64, 0u64);
    while let Some(a) = v.next(&mut f)? {
        buf.clear();
        avi::annexb_to_lengths(&a.au.data, &mut buf);
        keys += a.au.key as u64;
        rai_keys += (a.au.key && a.au.rai) as u64;
        rows.push(format!("[{:.3},{},{},\"{:016x}\",{},{}]", a.pts as f64 / 90.0, a.au.key as u8, buf.len(), fnv(&buf), a.exact as u8, a.au.rai as u8));
    }
    let s = &m.streams[si];
    // the demuxer as the player opens it: the codec configuration, size and description
    let mut g = open(path)?;
    let (d, vi) = demux::Demuxer::open_choice(&mut g, Some(s.number()))?;
    Ok(format!(
        "{{\"codec\":{},\"tag\":{},\"width\":{},\"height\":{},\"frame\":{:.9},\"duration\":{:.6},\"describe\":{},\"keys\":{keys},\"keys_with_rai\":{rai_keys},\"damaged_skipped\":{},\"waited_for_key\":{},\"damage\":{},\"jumps\":{},\"packets\":[{}]}}",
        q(vi.codec.name()),
        q(&vi.tag),
        vi.width,
        vi.height,
        vi.frame,
        vi.duration,
        q(&d.describe()),
        v.damaged,
        v.waited,
        damage_json(&v.damage()),
        m.jumps,
        rows.join(",")
    ))
}

fn sound_stream(m: &mpeg::Mpeg, track: Option<u64>) -> Result<usize, String> {
    let prog = m.programs.first().map(|p| p.number);
    m.streams.iter().position(|s| s.es.kind() == mpeg::Kind::Audio && track.map_or(Some(s.program) == prog, |t| s.number() == t)).ok_or_else(|| "no such sound track".into())
}

fn frames(path: &str, track: Option<u64>, out: Option<&str>) -> Result<String, String> {
    let mut f = open(path)?;
    let m = mpeg::read(&mut f)?;
    let si = sound_stream(&m, track)?;
    let mut st = mpeg::SoundTrack::open(&m, si);
    let mut rows = Vec::new();
    let mut es = Vec::new();
    let mut w = match out {
        Some(p) => Some(std::io::BufWriter::new(std::fs::File::create(p).map_err(|e| e.to_string())?)),
        None => None,
    };
    let (mut n, mut bytes) = (0u64, 0u64);
    while let Some((pos, fr)) = st.next(&mut f)? {
        es.clear();
        match (st.frames.lpcm, st.stream.es) {
            (Some(l), mpeg::Es::DvdLpcm) => mpeg::lpcm_plain(&l, &fr.data, &mut es),
            _ => es.extend_from_slice(&fr.data),
        }
        if let Some(w) = w.as_mut() {
            w.write_all(&es).map_err(|e| e.to_string())?;
        } else {
            rows.push(format!("[{pos},{},\"{:016x}\",{}]", es.len(), fnv(&es), fr.pts.is_some() as u8));
        }
        n += 1;
        bytes += es.len() as u64;
    }
    let s = &st.stream;
    Ok(format!(
        "{{\"codec\":{},\"rate\":{},\"frames_out\":{n},\"bytes\":{bytes},\"damaged_skipped\":{},\"damage\":{},\"lpcm\":{},\"frames\":[{}]}}",
        q(s.es.name()),
        st.rate,
        st.damaged,
        damage_json(&st.damage()),
        st.frames.lpcm.map_or("null".into(), |l| format!("[{},{},{}]", l.bits, l.rate, l.channels)),
        rows.join(",")
    ))
}

fn seeks(path: &str, times: &[f64]) -> Result<String, String> {
    let mut f = open(path)?;
    let (mut d, _) = demux::Demuxer::open(&mut f)?;
    let mut rows = Vec::new();
    for &t in times {
        let k = d.seek(&mut f, t)?;
        let mut buf = Vec::new();
        let p = d.next(&mut f, &mut buf)?;
        rows.push(format!("[{t},{k:.6},{},{}]", p.map_or(-1, |p| p.key as i32), p.map_or(-1.0, |p| p.pts as f64 / 1e9)));
    }
    Ok(format!("{{\"seeks\":[{}]}}", rows.join(",")))
}

fn one_case(d: &[u8], fault: bool) -> (bool, bool, bool) {
    let (mut opened, mut video, mut sound_ok) = (false, false, false);
    let mut c = Cursor::new(d);
    if let Ok(m) = mpeg::read_with(&mut c, true) {
        opened = true;
        if fault {
            // the control: an allocation sized by the file, unchecked (held to 1 GB and never written)
            let n = m.streams.first().map_or(0, |s| s.pes as usize);
            let v: Vec<u8> = Vec::with_capacity(n.saturating_mul(4 << 20).min(1 << 30));
            std::hint::black_box(&v);
        }
    }
    let mut c = Cursor::new(d);
    if let Ok((mut dm, _)) = demux::Demuxer::open(&mut c) {
        let mut buf = Vec::new();
        let mut n = 0;
        while let Ok(Some(_)) = dm.next(&mut c, &mut buf) {
            buf.clear();
            n += 1;
            if n == 40 {
                let _ = dm.seek(&mut c, 1.5);
            }
            if n > 200 {
                break;
            }
        }
        video = n > 0;
    }
    if let Ok(mut t) = sound::Track::open(Box::new(Cursor::new(d.to_vec()))) {
        let mut out = sound::Out::default();
        let mut n = 0;
        while let Ok(Some(_)) = t.next(&mut out) {
            out.clear();
            n += 1;
            if n == 20 {
                let _ = t.seek(1.0);
            }
            if n > 64 {
                break;
            }
        }
        sound_ok = n > 0;
    }
    (opened, video, sound_ok)
}

fn fuzz(path: &str, cases: usize, seed: u64, cap: usize, fault: bool) -> Result<(String, bool), String> {
    let src = std::fs::read(path).map_err(|e| e.to_string())?;
    let mut rng = Rng(seed | 1);
    let (mut opened, mut video, mut sound_ok, mut worst, mut over) = (0, 0, 0, 0usize, 0);
    let t = std::time::Instant::now();
    for _ in 0..cases {
        let d = mutate(&src, &mut rng);
        let base = NOW.load(Ordering::Relaxed);
        PEAK.store(base, Ordering::Relaxed);
        let (o, v, s) = one_case(&d, fault);
        let held = PEAK.load(Ordering::Relaxed).saturating_sub(base);
        worst = worst.max(held);
        over += (held > cap) as usize;
        opened += o as usize;
        video += v as usize;
        sound_ok += s as usize;
    }
    let j = format!(
        "{{\"cases\":{cases},\"seed\":{seed},\"opened\":{opened},\"video_read\":{video},\"sound_decoded\":{sound_ok},\"worst_mb\":{:.2},\"cap_mb\":{},\"over_cap\":{over},\"source_mb\":{:.2},\"seconds\":{:.1}}}",
        worst as f64 / 1048576.0,
        cap >> 20,
        src.len() as f64 / 1048576.0,
        t.elapsed().as_secs_f64()
    );
    Ok((j, over > 0))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let opt = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let track = opt("--track").and_then(|v| if let Some(h) = v.strip_prefix("0x") { u64::from_str_radix(h, 16).ok() } else { v.parse().ok() });
    let r = match (args.get(1).map(|s| s.as_str()), args.get(2)) {
        (Some("probe"), Some(p)) => probe(p).map(|j| (j, false)),
        (Some("packets"), Some(p)) => packets(p, track).map(|j| (j, false)),
        (Some("frames"), Some(p)) => frames(p, track, None).map(|j| (j, false)),
        (Some("es"), Some(p)) => match args.iter().skip(3).filter(|a| !a.starts_with("--")).find(|a| Some(a.as_str()) != opt("--track").as_deref()) {
            Some(out) => frames(p, track, Some(out)).map(|j| (j, false)),
            None => Err("usage: ts es FILE --track N OUT".into()),
        },
        (Some("seeks"), Some(p)) => seeks(p, &args[3..].iter().filter_map(|v| v.parse().ok()).collect::<Vec<f64>>()).map(|j| (j, false)),
        (Some("fuzz"), Some(p)) => {
            let cases = args.get(3).and_then(|v| v.parse().ok()).unwrap_or(1000);
            let seed = opt("--seed").and_then(|v| v.parse().ok()).unwrap_or(1);
            let cap = opt("--cap-mb").and_then(|v| v.parse::<usize>().ok()).unwrap_or(256) << 20;
            fuzz(p, cases, seed, cap, opt("--fault").as_deref() == Some("alloc"))
        }
        _ => Err("usage: ts probe|packets|frames|es|seeks|fuzz FILE ... (see the source's head)".into()),
    };
    match r {
        Ok((j, over)) => {
            println!("{j}");
            if over {
                std::process::exit(4);
            }
        }
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}
