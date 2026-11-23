//! The FLV reader from the command line (stage 11: for comparing with FFmpeg and for the fuzz):
//!
//!   flv probe FILE                  the header, metadata, codecs, first time, end times, the keyframes index (or
//!                                   why it was rejected), damage seen at open, the note, and the media info (JSON)
//!   flv packets FILE                the video frames in decoding order as the player reads them: presentation and
//!                                   decoding time (ms, as in the file), keyframe flag, size and FNV-1a hash of the
//!                                   data the decoder gets; then the damage skipped and what was left out
//!   flv frames FILE                 the sound tags' data: time (ms, as in the file), size, FNV-1a hash
//!   flv es FILE OUT                 the sound data written whole (tags joined, headers off)
//!   flv seeks FILE T1 T2 ...        the keyframe each seek lands on (its time and keyframe flag)
//!   flv sseeks FILE T1 T2 ...       where the sound track lands for each seek (the first tag's time, ms from the
//!                                   start) with no tags back
//!   flv fuzz FILE CASES [--seed X] [--cap-mb M] [--fault alloc]
//!                                   damaged copies read in memory: the reader, the video frames (with a seek) and
//!                                   the sound track (opened and decoded up to 64 blocks, with a seek); the most
//!                                   memory any case held at once (a counting allocator) against a cap (default
//!                                   256 MB); the messages met, counted by kind (digits masked), and the cases
//!                                   whose note said damage at open
//!
//! Exit codes: 0 done; 1 an error (printed); 4 the fuzz's memory cap exceeded. A panic in a release build ends
//! the process (exit code 0xc0000409): the fuzz runs in batches so each crash shows. Control: --fault alloc
//! makes every case allocate 64 MB for each video time the scan read at the start, unchecked (up to 1 GB, never
//! written): the cap must catch it.

use reelport::{demux, flv, media, sound};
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

/// The tag starts of an undamaged file (by its back-pointers, from the first tag).
fn tag_starts(f: &[u8]) -> Vec<usize> {
    let mut v = Vec::new();
    let mut p = 13;
    while p + 11 <= f.len() && v.len() < 1 << 16 {
        v.push(p);
        let size = ((f[p + 1] as usize) << 16) | ((f[p + 2] as usize) << 8) | f[p + 3] as usize;
        p += 11 + size + 4;
    }
    v
}

/// A damaged copy: bit flips, cut short, runs overwritten, words in the first 64 KB (the header, the metadata,
/// the configurations) set to big or odd values, junk put in, a part taken out, whole tags dropped or repeated,
/// tag sizes, times, types or back-pointers changed, the metadata's numbers changed.
fn mutate(src: &[u8], starts: &[usize], rng: &mut Rng) -> Vec<u8> {
    let mut f = src.to_vec();
    let len = f.len();
    let head = len.min(64 << 10);
    let pick = |rng: &mut Rng| starts[rng.below(starts.len())];
    match rng.below(12) {
        0 => {
            for _ in 0..1 + rng.below(8) {
                let i = rng.below(len);
                f[i] ^= 1 << rng.below(8);
            }
        }
        1 => f.truncate(rng.below(len)),
        2 => {
            let i = rng.below(len.saturating_sub(4));
            let v = [0xff, 0x00, 0x09, 0x08][rng.below(4)];
            f[i..i + 4].fill(v);
        }
        3 | 4 => {
            for _ in 0..1 + rng.below(4) {
                let i = rng.below(head.saturating_sub(4));
                let v: u32 = [0xFFFF_FFFF, 0x7FFF_FFFF, 0x8000_0000, 0, 1, 0x0900_0000, 0x0A00_0000, rng.next() as u32][rng.below(8)];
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
            // whole tags dropped or repeated (from the back so earlier starts stay right)
            let mut picks: Vec<usize> = (0..1 + rng.below(16)).map(|_| rng.below(starts.len())).collect();
            picks.sort_unstable();
            picks.dedup();
            for &k in picks.iter().rev() {
                let s = starts[k];
                let e = starts.get(k + 1).copied().unwrap_or(len);
                if rng.below(2) == 0 {
                    f.drain(s..e);
                } else {
                    let t: Vec<u8> = f[s..e].to_vec();
                    f.splice(s..s, t);
                }
            }
        }
        9 => {
            // tag sizes or back-pointers set to odd values
            for _ in 0..1 + rng.below(8) {
                let s = pick(rng);
                let v: u32 = [0, 1, 0xFF_FFFF, 0x80_0000, rng.next() as u32 & 0xFF_FFFF][rng.below(5)];
                if rng.below(2) == 0 {
                    f[s + 1..s + 4].copy_from_slice(&v.to_be_bytes()[1..]);
                } else if s >= 4 {
                    f[s - 4..s].copy_from_slice(&v.to_be_bytes());
                }
            }
        }
        10 => {
            // tag times jumping, types changed, encrypted flags set
            for _ in 0..1 + rng.below(8) {
                let s = pick(rng);
                match rng.below(3) {
                    0 => f[s + 4..s + 8].copy_from_slice(&(rng.next() as u32).to_be_bytes()),
                    1 => f[s] = [8, 9, 18, 15, 0x28, 0x29, 7][rng.below(7)],
                    _ => f[s + 11] = rng.next() as u8,
                }
            }
        }
        _ => {
            // the metadata's numbers (doubles after a 0 type octet) set to odd values
            let at: Vec<usize> = (13..head.saturating_sub(9)).filter(|&i| f[i] == 0 && f[i - 1] != 0).take(4096).collect();
            for _ in 0..1 + rng.below(8) {
                if at.is_empty() {
                    break;
                }
                let i = at[rng.below(at.len())] + 1;
                let v: f64 = [f64::NAN, f64::INFINITY, -1.0, 1e300, 0.0, 4294967296.0][rng.below(6)];
                f[i..i + 8].copy_from_slice(&v.to_be_bytes());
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

fn opt_n(v: Option<i64>) -> String {
    v.map_or("null".into(), |t| t.to_string())
}

fn damage_json(d: &flv::Damage) -> String {
    format!(
        "{{\"resyncs\":{},\"skipped\":{},\"bad_back\":{},\"sizes_fixed\":{},\"bad_tags\":{},\"cut\":{},\"gaps\":{}}}",
        d.resyncs, d.skipped, d.bad_back, d.sizes_fixed, d.bad_tags, d.cut, d.gaps
    )
}

fn open(path: &str) -> Result<std::io::BufReader<std::fs::File>, String> {
    Ok(std::io::BufReader::with_capacity(1 << 16, std::fs::File::open(path).map_err(|e| e.to_string())?))
}

fn probe(path: &str) -> Result<String, String> {
    let mut f = open(path)?;
    let t = std::time::Instant::now();
    let x = flv::read(&mut f)?;
    let ms = t.elapsed().as_secs_f64() * 1e3;
    let video = x.video.as_ref().map_or("null".into(), |v| {
        format!(
            "{{\"codec\":{},\"tag\":{},\"config_bytes\":{},\"first_times\":{},\"others\":{},\"why\":{}}}",
            q(&v.codec.name()),
            q(&v.codec.tag()),
            v.config.as_ref().map_or("null".into(), |c| c.len().to_string()),
            v.times.len(),
            v.others,
            q(&x.video_refusal().unwrap_or_default())
        )
    });
    let audio = x.audio.as_ref().map_or("null".into(), |a| {
        format!(
            "{{\"format\":{},\"name\":{},\"rate\":{},\"bits16\":{},\"stereo\":{},\"config\":{},\"why\":{}}}",
            a.head.format,
            q(&flv::sound_name(a.head.format)),
            a.head.rate,
            a.head.bits16,
            a.head.stereo,
            a.config.as_ref().map_or("null".into(), |c| format!("\"{}\"", c.iter().map(|b| format!("{b:02x}")).collect::<String>())),
            q(&x.sound_refusal().unwrap_or_default())
        )
    });
    let index = match &x.index {
        flv::Index::Keyframes(v) => format!("{{\"entries\":{}}}", v.len()),
        flv::Index::None => "null".into(),
        flv::Index::Rejected(w) => format!("{{\"rejected\":{}}}", q(w)),
    };
    let m = &x.meta;
    let num = |v: Option<f64>| v.map_or("null".into(), |x| format!("{x}"));
    let md = media::probe(std::path::Path::new(path)).map(|m| m.to_json()).unwrap_or_else(|e| format!("{{\"error\":{}}}", q(&e)));
    Ok(format!(
        "{{\"version\":{},\"flags\":{},\"first\":{},\"len\":{},\"t0\":{},\"last_video\":{},\"last_audio\":{},\"duration\":{:.6},\"frame\":{:.9},\
         \"meta\":{{\"found\":{},\"duration\":{},\"width\":{},\"height\":{},\"framerate\":{},\"videocodecid\":{},\"audiocodecid\":{},\"keyframes\":{},\"error\":{}}},\
         \"index\":{index},\"video\":{video},\"audio\":{audio},\"encrypted\":{},\"damage\":{},\"note\":{},\"read_ms\":{ms:.2},\"media\":{md}}}",
        x.version,
        x.flags,
        x.first,
        x.len,
        x.t0,
        opt_n(x.last_video),
        opt_n(x.last_audio),
        x.duration(),
        x.frame(),
        m.found,
        num(m.duration),
        num(m.width),
        num(m.height),
        num(m.framerate),
        num(m.videocodecid),
        num(m.audiocodecid),
        m.keyframes.as_ref().map_or("null".into(), |k| k.0.len().to_string()),
        q(m.error.as_deref().unwrap_or("")),
        x.encrypted,
        damage_json(&x.damage),
        q(&x.note())
    ))
}

fn packets(path: &str) -> Result<String, String> {
    let mut f = open(path)?;
    let x = flv::read(&mut f)?;
    let mut v = flv::VideoTrack::open(&x);
    let mut rows = Vec::new();
    let mut buf = Vec::new();
    while let Some(p) = v.next(&mut f, &mut buf)? {
        rows.push(format!("[{},{},{},{},\"{:016x}\"]", p.pts + x.t0, p.dts + x.t0, p.key as u8, buf.len(), fnv(&buf)));
        buf.clear();
    }
    // the demuxer as the player opens it: the codec configuration, size and description
    let mut g = open(path)?;
    let (d, vi) = demux::Demuxer::open(&mut g)?;
    Ok(format!(
        "{{\"codec\":{},\"tag\":{},\"width\":{},\"height\":{},\"frame\":{:.9},\"duration\":{:.6},\"t0\":{},\"describe\":{},\"waited\":{},\"losses\":{},\"left_out\":{},\"config_changes\":{},\"jumps\":{},\"damage\":{},\"packets\":[{}]}}",
        q(vi.codec.name()),
        q(&vi.tag),
        vi.width,
        vi.height,
        vi.frame,
        vi.duration,
        x.t0,
        q(&d.describe()),
        v.waited,
        v.losses,
        v.left_out,
        v.config_changes,
        v.jumps(),
        damage_json(&v.damage()),
        rows.join(",")
    ))
}

fn frames(path: &str, out: Option<&str>) -> Result<String, String> {
    let mut f = open(path)?;
    let x = flv::read(&mut f)?;
    if x.audio.is_none() {
        return Err("no sound track".into());
    }
    let mut st = flv::SoundTrack::open(&x);
    let mut rows = Vec::new();
    let mut w = match out {
        Some(p) => Some(std::io::BufWriter::new(std::fs::File::create(p).map_err(|e| e.to_string())?)),
        None => None,
    };
    let (mut n, mut bytes) = (0u64, 0u64);
    let mut buf = Vec::new();
    while let Some(t) = st.next(&mut f, &mut buf)? {
        if let Some(w) = w.as_mut() {
            w.write_all(&buf).map_err(|e| e.to_string())?;
        } else {
            rows.push(format!("[{},{},\"{:016x}\"]", t + x.t0, buf.len(), fnv(&buf)));
        }
        n += 1;
        bytes += buf.len() as u64;
        buf.clear();
    }
    Ok(format!(
        "{{\"format\":{},\"name\":{},\"t0\":{},\"frames_out\":{n},\"bytes\":{bytes},\"losses\":{},\"left_out\":{},\"config_changes\":{},\"damage\":{},\"frames\":[{}]}}",
        st.head.format,
        q(&flv::sound_name(st.head.format)),
        x.t0,
        st.losses,
        st.left_out,
        st.config_changes,
        damage_json(&st.damage()),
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
    Ok(format!("{{\"describe\":{},\"seeks\":[{}]}}", q(&d.describe()), rows.join(",")))
}

fn sound_seeks(path: &str, times: &[f64]) -> Result<String, String> {
    let mut f = open(path)?;
    let x = flv::read(&mut f)?;
    let mut st = flv::SoundTrack::open(&x);
    let mut rows = Vec::new();
    let mut buf = Vec::new();
    for &t in times {
        st.seek(&mut f, (t * 1000.0) as i64, 0)?;
        let got = st.next(&mut f, &mut buf)?;
        buf.clear();
        rows.push(format!("[{t},{}]", opt_n(got)));
    }
    Ok(format!("{{\"seeks\":[{}]}}", rows.join(",")))
}

/// A message's kind: digits masked, cut to 70 characters.
fn kind(what: &str, e: &str) -> String {
    let k: String = e.chars().map(|c| if c.is_ascii_digit() { '#' } else { c }).take(70).collect();
    format!("{what}: {k}")
}

fn one_case(d: &[u8], fault: bool, said: &mut Vec<String>) -> (bool, bool, bool) {
    let (mut opened, mut video, mut sound_ok) = (false, false, false);
    let mut c = Cursor::new(d);
    match flv::read(&mut c) {
        Err(e) => said.push(kind("open", &e)),
        Ok(x) if !x.note().is_empty() => said.push("note: damage or a rejected index said at open".into()),
        Ok(_) => {}
    }
    let mut c = Cursor::new(d);
    if let Ok(x) = flv::read(&mut c) {
        opened = true;
        if fault {
            // the control: an allocation sized by the file, unchecked (held to 1 GB and never written)
            let n = x.video.as_ref().map_or(0, |v| v.times.len()) + 1;
            let v: Vec<u8> = Vec::with_capacity(n.saturating_mul(64 << 20).min(1 << 30));
            std::hint::black_box(&v);
        }
    }
    let mut c = Cursor::new(d);
    match demux::Demuxer::open(&mut c) {
        Ok((mut dm, _)) => {
            let mut buf = Vec::new();
            let mut n = 0;
            loop {
                match dm.next(&mut c, &mut buf) {
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(e) => {
                        said.push(kind("video", &e));
                        break;
                    }
                }
                buf.clear();
                n += 1;
                if n == 40 {
                    if let Err(e) = dm.seek(&mut c, 1.5) {
                        said.push(kind("video seek", &e));
                    }
                }
                if n > 200 {
                    break;
                }
            }
            video = n > 0;
        }
        Err(e) => said.push(kind("video open", &e)),
    }
    match sound::Track::open(Box::new(Cursor::new(d.to_vec()))) {
        Ok(mut t) => {
            let mut out = sound::Out::default();
            let mut n = 0;
            loop {
                match t.next(&mut out) {
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(e) => {
                        said.push(kind("sound", &e));
                        break;
                    }
                }
                out.clear();
                n += 1;
                if n == 20 {
                    if let Err(e) = t.seek(1.0) {
                        said.push(kind("sound seek", &e));
                    }
                }
                if n > 64 {
                    break;
                }
            }
            sound_ok = n > 0;
        }
        Err(e) => said.push(kind("sound open", &e)),
    }
    (opened, video, sound_ok)
}

fn fuzz(path: &str, cases: usize, seed: u64, cap: usize, fault: bool) -> Result<(String, bool), String> {
    let src = std::fs::read(path).map_err(|e| e.to_string())?;
    let starts = tag_starts(&src);
    if starts.is_empty() {
        return Err("no tags".into());
    }
    let mut rng = Rng(seed | 1);
    let (mut opened, mut video, mut sound_ok, mut worst, mut over) = (0, 0, 0, 0usize, 0);
    let mut kinds: std::collections::BTreeMap<String, usize> = Default::default();
    let mut said = Vec::with_capacity(16);
    let t = std::time::Instant::now();
    for _ in 0..cases {
        let d = mutate(&src, &starts, &mut rng);
        said.clear();
        let base = NOW.load(Ordering::Relaxed);
        PEAK.store(base, Ordering::Relaxed);
        let (o, v, s) = one_case(&d, fault, &mut said);
        let held = PEAK.load(Ordering::Relaxed).saturating_sub(base);
        for k in said.drain(..) {
            *kinds.entry(k).or_default() += 1;
        }
        worst = worst.max(held);
        over += (held > cap) as usize;
        opened += o as usize;
        video += v as usize;
        sound_ok += s as usize;
    }
    let j = format!(
        "{{\"cases\":{cases},\"seed\":{seed},\"opened\":{opened},\"video_read\":{video},\"sound_decoded\":{sound_ok},\"worst_mb\":{:.2},\"cap_mb\":{},\"over_cap\":{over},\"source_mb\":{:.2},\"seconds\":{:.1},\"messages\":{},\"kinds\":{{{}}}}}",
        worst as f64 / 1048576.0,
        cap >> 20,
        src.len() as f64 / 1048576.0,
        t.elapsed().as_secs_f64(),
        kinds.values().sum::<usize>(),
        kinds.iter().map(|(k, n)| format!("{}:{n}", q(k))).collect::<Vec<_>>().join(",")
    );
    Ok((j, over > 0))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let opt = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let times = || args[3..].iter().filter_map(|v| v.parse().ok()).collect::<Vec<f64>>();
    let r = match (args.get(1).map(|s| s.as_str()), args.get(2)) {
        (Some("probe"), Some(p)) => probe(p).map(|j| (j, false)),
        (Some("packets"), Some(p)) => packets(p).map(|j| (j, false)),
        (Some("frames"), Some(p)) => frames(p, None).map(|j| (j, false)),
        (Some("es"), Some(p)) => match args.get(3) {
            Some(out) => frames(p, Some(out)).map(|j| (j, false)),
            None => Err("usage: flv es FILE OUT".into()),
        },
        (Some("seeks"), Some(p)) => seeks(p, &times()).map(|j| (j, false)),
        (Some("sseeks"), Some(p)) => sound_seeks(p, &times()).map(|j| (j, false)),
        (Some("fuzz"), Some(p)) => {
            let cases = args.get(3).and_then(|v| v.parse().ok()).unwrap_or(1000);
            let seed = opt("--seed").and_then(|v| v.parse().ok()).unwrap_or(1);
            let cap = opt("--cap-mb").and_then(|v| v.parse::<usize>().ok()).unwrap_or(256) << 20;
            fuzz(p, cases, seed, cap, opt("--fault").as_deref() == Some("alloc"))
        }
        _ => Err("usage: flv probe|packets|frames|es|seeks|sseeks|fuzz FILE ... (see the source's head)".into()),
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
