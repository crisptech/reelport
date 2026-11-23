//! Session fuzz: damaged copies of test files played through the C interface (hidden, muted) with random calls,
//! then closed.
//!
//!   fuzz OUT_DIR CASES [--seed X] [--ms M] [--fault panic|leak] FILE...
//!
//! Each case damages one file (bit flips, cut short, runs of bytes overwritten, junk put in, a part taken out),
//! writes it to OUT_DIR (the same few names over and over), opens it and makes random calls for M ms (default
//! 300), then closes it. One line of JSON: cases, how many opened, reached PLAYING or PAUSED, ended in ERROR,
//! were refused at rp_open; the slowest close; the live objects left. Exit codes: 0 all well, 2 a close or a
//! call stuck for 20 s, 4 objects left alive; a panic in a release build ends the process with 0xc0000409.
//! Controls: --fault panic makes the sixth case's render thread panic (the exit code must show it); --fault
//! leak keeps the third case's session alive past rp_close (exit code 4).

use reelport::session::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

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
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

fn mutate(src: &[u8], rng: &mut Rng) -> Vec<u8> {
    let mut f = src.to_vec();
    match rng.below(6) {
        0 => {
            for _ in 0..1 + rng.below(8) {
                let i = rng.below(f.len());
                f[i] ^= 1 << rng.below(8);
            }
        }
        1 => f.truncate(rng.below(f.len())),
        2 => {
            let i = rng.below(f.len().saturating_sub(4));
            let v = [0xff, 0x00, 0x7f, 0x80][rng.below(4)];
            f[i..i + 4].fill(v);
        }
        3 => {
            for _ in 0..1 + rng.below(32) {
                let i = rng.below(f.len());
                f[i] = rng.next() as u8;
            }
        }
        4 => {
            let i = rng.below(f.len());
            let n = rng.below(64);
            let junk: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
            f.splice(i..i, junk);
        }
        _ => {
            let a = rng.below(f.len());
            let n = rng.below(f.len() - a);
            f.drain(a..a + n);
        }
    }
    f
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let opt = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let out = std::path::PathBuf::from(&args[1]);
    let cases: usize = args[2].parse().unwrap_or(100);
    let seed: u64 = opt("--seed").and_then(|v| v.parse().ok()).unwrap_or(0xF022_0001);
    let ms: u64 = opt("--ms").and_then(|v| v.parse().ok()).unwrap_or(300);
    let fault = opt("--fault").unwrap_or_default();
    let mut files = Vec::new();
    let mut i = 3;
    while i < args.len() {
        if args[i].starts_with("--") {
            i += 2;
            continue;
        }
        let ext = std::path::Path::new(&args[i]).extension().map(|e| e.to_string_lossy().into_owned()).unwrap_or_default();
        files.push((std::fs::read(&args[i]).expect("a test file"), ext));
        i += 1;
    }
    let _ = std::fs::create_dir_all(&out);
    // the watchdog: a call (or a close) running for 20 s
    let since = Arc::new(AtomicU64::new(0));
    let what = Arc::new(AtomicU64::new(0));
    let t0 = Instant::now();
    {
        let (since, what) = (since.clone(), what.clone());
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(250));
            let s = since.load(Ordering::Acquire);
            if s > 0 && (t0.elapsed().as_millis() as u64).saturating_sub(s) > 20_000 {
                println!("{{\"stuck\":true,\"case\":{}}}", what.load(Ordering::Acquire));
                std::process::exit(2);
            }
        });
    }
    let mut rng = Rng(seed);
    let (mut opened, mut refused, mut played, mut errors) = (0, 0, 0, 0);
    let mut slowest_close = 0.0f64;
    let mut states = [0usize; 8];
    for case in 0..cases {
        let (src, ext) = &files[case % files.len()];
        let damaged = mutate(src, &mut rng);
        let path = out.join(format!("case{}.{ext}", case % 4));
        if std::fs::write(&path, &damaged).is_err() {
            continue;
        }
        let w = wide(&path.to_string_lossy());
        what.store(case as u64, Ordering::Release);
        since.store(t0.elapsed().as_millis() as u64 + 1, Ordering::Release);
        let panic = if fault == "panic" && case == 5 { 1 << 29 } else { 0 };
        let o = RpOptions { flags: 4096 | 16384 | panic, ..Default::default() };
        // SAFETY: a NUL-terminated path and the options
        let h = unsafe { rp_open(w.as_ptr(), &o) };
        if h.is_null() {
            refused += 1;
            since.store(0, Ordering::Release);
            continue;
        }
        opened += 1;
        let end = Instant::now() + Duration::from_millis(ms);
        let mut best = RP_STATE_OPENING;
        let mut buf = vec![0u8; 4096];
        while Instant::now() < end {
            since.store(t0.elapsed().as_millis() as u64 + 1, Ordering::Release);
            // SAFETY: a live handle and buffers of the sizes given
            unsafe {
                match rng.below(12) {
                    0 => rp_seek(h, rng.unit() * 2.0),
                    1 => rp_seek_fast(h, rng.unit() * 2.0),
                    2 => rp_set_speed(h, 0.25 + rng.unit() * 3.75),
                    3 => rp_pause(h),
                    4 => rp_play(h),
                    5 => rp_frame_step(h, 1),
                    6 => rp_tracks_json(h, buf.as_mut_ptr(), buf.len()) as i32,
                    7 => rp_media_json(h, buf.as_mut_ptr(), buf.len()) as i32,
                    8 => rp_select_track(h, RP_TRACK_SOUND, 1 + rng.below(4) as i64),
                    9 => {
                        let (mut ww, mut hh) = (0u32, 0u32);
                        rp_snapshot(h, std::ptr::null_mut(), 0, &mut ww, &mut hh)
                    }
                    10 => rp_eq_set(h, 1, 0.0, std::ptr::null()),
                    _ => rp_stop(h),
                };
                let st = rp_state(h);
                if (0..8).contains(&st) {
                    best = best.max(if st == RP_STATE_ERROR { RP_STATE_ERROR } else { st.min(RP_STATE_ENDED) });
                    states[st as usize] += 1;
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if matches!(best, RP_STATE_PLAYING..=RP_STATE_ENDED) {
            played += 1;
        }
        // SAFETY: a live handle
        if unsafe { rp_state(h) } == RP_STATE_ERROR {
            errors += 1;
        }
        if fault == "leak" && case == 2 {
            test_leak_session(h);
        }
        let c0 = Instant::now();
        // SAFETY: a live handle, closed once
        unsafe { rp_close(h) };
        slowest_close = slowest_close.max(c0.elapsed().as_secs_f64() * 1000.0);
        since.store(0, Ordering::Release);
    }
    let mut l = [0i64; 4];
    for _ in 0..20 {
        // SAFETY: room for 4
        unsafe { rp_debug_live(l.as_mut_ptr()) };
        if l == [0; 4] {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    println!(
        "{{\"cases\":{cases},\"opened\":{opened},\"refused_at_open\":{refused},\"played\":{played},\"ended_in_error\":{errors},\"slowest_close_ms\":{slowest_close:.1},\"state_samples\":{:?},\"live\":{:?},\"seconds\":{:.1}}}",
        states,
        l,
        t0.elapsed().as_secs_f64()
    );
    if l != [0; 4] {
        std::process::exit(4);
    }
}
