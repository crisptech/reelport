//! The AVI reader from the command line (stage 9a: for comparing with FFmpeg and for the fuzz):
//!
//!   avi probe FILE                  the streams, their chunks and keyframes, how the file is indexed, and the
//!                                   media info (one line of JSON)
//!   avi packets FILE [--track N]    the video track's packets in decoding order as the player reads them:
//!                                   decoding time (ms), keyframe flag, size, FNV-1a hash of the data
//!   avi seeks FILE T1 T2 ...        the keyframe each seek lands on (its time and chunk number)
//!   avi fuzz FILE CASES [--seed X] [--cap-mb M] [--fault alloc]
//!                                   damaged copies read in memory: the reader, the video packets and the sound
//!                                   track (opened and decoded up to 64 blocks); the most memory any case held
//!                                   at once (a counting allocator), against a cap (default 256 MB)
//!
//! Exit codes: 0 done; 1 an error (printed); 4 the fuzz's memory cap exceeded. A panic in a release build ends
//! the process (exit code 0xc0000409): the fuzz runs in batches so each crash shows. Control: --fault alloc
//! makes every case allocate what the main header's frame count asks for, unchecked (4 MB a frame, up to 1 GB,
//! never written): the cap must catch it.

use reelport::{avi, demux, media, sound};
use std::alloc::{GlobalAlloc, Layout, System};
use std::io::Cursor;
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

/// A damaged copy: bit flips, cut short, runs overwritten, random words put in the headers or the index (sizes
/// and counts made huge), junk put in, a part taken out.
fn mutate(src: &[u8], rng: &mut Rng) -> Vec<u8> {
    let mut f = src.to_vec();
    let len = f.len();
    let head = len.min(4096);
    match rng.below(8) {
        0 => {
            for _ in 0..1 + rng.below(8) {
                let i = rng.below(len);
                f[i] ^= 1 << rng.below(8);
            }
        }
        1 => f.truncate(rng.below(len)),
        2 => {
            let i = rng.below(len.saturating_sub(4));
            let v = [0xff, 0x00, 0x7f, 0x80][rng.below(4)];
            f[i..i + 4].fill(v);
        }
        3 | 4 => {
            // words in the headers (or the last 10 %: idx1) set to big or odd values
            for _ in 0..1 + rng.below(4) {
                let region = if rng.below(2) == 0 { 0..head.saturating_sub(4) } else { len * 9 / 10..len.saturating_sub(4) };
                if region.is_empty() {
                    continue;
                }
                let i = region.start + rng.below(region.len()) / 2 * 2;
                let v: u32 = [0xFFFF_FFFF, 0x7FFF_FFFF, 0x8000_0000, 0, 1, 0x0100_0000, rng.next() as u32][rng.below(7)];
                f[i..i + 4].copy_from_slice(&v.to_le_bytes());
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
            let n = rng.below(64);
            let junk: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
            f.splice(i..i, junk);
        }
        _ => {
            let a = rng.below(len);
            let n = rng.below(len - a);
            f.drain(a..a + n);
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

fn probe(path: &str) -> Result<String, String> {
    let mut f = std::io::BufReader::new(std::fs::File::open(path).map_err(|e| e.to_string())?);
    let t = std::time::Instant::now();
    let a = avi::read(&mut f)?;
    let ms = t.elapsed().as_secs_f64() * 1e3;
    let streams: Vec<String> = a
        .streams
        .iter()
        .map(|s| {
            let code = if s.kind == avi::Kind::Video { avi::fourcc(&s.compression()) } else { format!("0x{:04x}", s.format_tag()) };
            format!(
                "{{\"number\":{},\"kind\":{},\"codec\":{},\"name\":{},\"chunks\":{},\"empty\":{},\"keys\":{},\"bytes\":{},\"scale\":{},\"rate\":{},\"start\":{},\"length\":{},\"header_seconds\":{:.6}}}",
                s.number,
                q(&format!("{:?}", s.kind)),
                q(&code),
                q(&s.name),
                s.chunks.len(),
                s.chunks.iter().filter(|c| c.size == 0).count(),
                s.chunks.iter().filter(|c| c.key).count(),
                s.bytes(),
                s.scale,
                s.rate,
                s.start,
                s.length,
                s.header_seconds()
            )
        })
        .collect();
    let m = media::probe(std::path::Path::new(path)).map(|m| m.to_json()).unwrap_or_else(|e| format!("{{\"error\":{}}}", q(&e)));
    Ok(format!(
        "{{\"index\":{},\"note\":{},\"opendml\":{},\"riffs\":{},\"dml_frames\":{},\"total_frames\":{},\"read_ms\":{ms:.1},\"describe\":{},\"streams\":[{}],\"media\":{m}}}",
        q(&format!("{:?}", a.index)),
        q(&a.note),
        a.opendml,
        a.riffs,
        a.dml_frames,
        a.main.total_frames,
        q(&a.describe()),
        streams.join(",")
    ))
}

fn packets(path: &str, track: Option<u64>) -> Result<String, String> {
    let mut f = std::io::BufReader::new(std::fs::File::open(path).map_err(|e| e.to_string())?);
    let (mut d, v) = demux::Demuxer::open_choice(&mut f, track)?;
    let mut buf = Vec::new();
    let mut rows = Vec::new();
    while let Some(p) = d.next(&mut f, &mut buf)? {
        rows.push(format!("[{:.3},{},{},\"{:016x}\"]", p.pts as f64 / 1e6, p.key as u8, buf.len(), fnv(&buf)));
        buf.clear();
    }
    Ok(format!(
        "{{\"codec\":{},\"tag\":{},\"width\":{},\"height\":{},\"frame\":{:.9},\"duration\":{:.6},\"describe\":{},\"packets\":[{}]}}",
        q(v.codec.name()),
        q(&v.tag),
        v.width,
        v.height,
        v.frame,
        v.duration,
        q(&d.describe()),
        rows.join(",")
    ))
}

fn seeks(path: &str, times: &[f64]) -> Result<String, String> {
    let mut f = std::io::BufReader::new(std::fs::File::open(path).map_err(|e| e.to_string())?);
    let (mut d, _) = demux::Demuxer::open(&mut f)?;
    let mut rows = Vec::new();
    for &t in times {
        let k = d.seek(&mut f, t)?;
        let mut buf = Vec::new();
        let p = d.next(&mut f, &mut buf)?;
        rows.push(format!("[{t},{k:.6},{}]", p.map_or(-1, |p| p.key as i32)));
    }
    Ok(format!("{{\"seeks\":[{}]}}", rows.join(",")))
}

fn one_case(d: &[u8], fault: bool) -> (bool, bool, bool) {
    let (mut opened, mut video, mut sound_ok) = (false, false, false);
    let mut c = Cursor::new(d);
    if let Ok(a) = avi::read(&mut c) {
        opened = true;
        if fault {
            // the control: an allocation sized by the file, unchecked (held to 1 GB and never written, so the
            // machine does not have to supply it)
            let v: Vec<u8> = Vec::with_capacity((a.main.total_frames as usize).saturating_mul(4 << 20).min(1 << 30));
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
    let r = match (args.get(1).map(|s| s.as_str()), args.get(2)) {
        (Some("probe"), Some(p)) => probe(p).map(|j| (j, false)),
        (Some("packets"), Some(p)) => packets(p, opt("--track").and_then(|v| v.parse().ok())).map(|j| (j, false)),
        (Some("seeks"), Some(p)) => seeks(p, &args[3..].iter().filter_map(|v| v.parse().ok()).collect::<Vec<f64>>()).map(|j| (j, false)),
        (Some("fuzz"), Some(p)) => {
            let cases = args.get(3).and_then(|v| v.parse().ok()).unwrap_or(1000);
            let seed = opt("--seed").and_then(|v| v.parse().ok()).unwrap_or(1);
            let cap = opt("--cap-mb").and_then(|v| v.parse::<usize>().ok()).unwrap_or(256) << 20;
            fuzz(p, cases, seed, cap, opt("--fault").as_deref() == Some("alloc"))
        }
        _ => Err("usage: avi probe|packets|seeks|fuzz FILE ... (see the source's head)".into()),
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
