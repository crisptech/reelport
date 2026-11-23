//! The session interface under a storm: N threads make M random calls each on a few sessions playing small
//! files (hidden and muted), with sessions closed and opened under them, made-up handles and loads in between.
//!
//!   storm [--threads N] [--calls M] [--sessions S] [--rounds R] [--seed X] [--fault split|leak|texture] FILE...
//!
//! Checks, as one line of JSON: no call stuck for 20 s (a deadlock: exit code 2), every command accounted for
//! (queued = taken + waiting once the storm is over: exit code 3 when not), no live session, playback, thread
//! or window left after each round, the process's private memory after the last round within 12 MB of the highest
//! level of the rounds before it (the plateau: from one round to the next it swings by up to 30 MB with no leak, so
//! the first round alone is no level to hold it to; over ten runs with no leak the last round came at most 7 MB
//! over it), and its handle count within 64 of the first round's (exit code 4 when not). A crash shows in the exit code (0xc0000409 for a panic in a release build). Controls: --fault
//! split queues commands with a split read-modify-write (lost commands must be found); --fault leak keeps one
//! session alive past rp_close (the leak must be found); --fault texture leaves a 1 MB texture behind each session
//! (the memory growth must be found).

use reelport::session::*;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

#[repr(C)]
#[derive(Default)]
struct Counters {
    cb: u32,
    faults: u32,
    sizes: [usize; 8],
    private: usize,
}

#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentProcess() -> isize;
    fn K32GetProcessMemoryInfo(process: isize, counters: *mut Counters, cb: u32) -> i32;
    fn GetProcessHandleCount(process: isize, count: *mut u32) -> i32;
}

fn private_mb() -> f64 {
    let mut c = Counters { cb: std::mem::size_of::<Counters>() as u32, ..Default::default() };
    // SAFETY: this process's counters into a PROCESS_MEMORY_COUNTERS_EX-shaped struct of the size given
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    c.private as f64 / 1e6
}

fn handles() -> u32 {
    let mut n = 0;
    // SAFETY: one out-parameter
    unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut n) };
    n
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn live() -> [i64; 4] {
    let mut v = [0i64; 4];
    // SAFETY: room for 4
    unsafe { rp_debug_live(v.as_mut_ptr()) };
    v
}

const NAMES: [&str; 34] = [
    "play", "pause", "stop", "seek", "seek_fast", "step", "speed", "volume", "mute", "eq", "times", "state", "stats", "position", "event", "tracks", "media", "chapters",
    "rect", "overlay", "overlay_window", "fullscreen", "window", "is_open", "commands", "device", "devices", "select_track", "snapshot", "load", "reopen", "bad_handle",
    "eq_get", "chapter_get",
];

/// Picks a call by weight (index into NAMES).
fn pick(rng: &mut Rng) -> usize {
    const W: [u64; 34] = [40, 40, 10, 40, 30, 15, 30, 30, 20, 30, 40, 40, 20, 30, 20, 8, 8, 8, 10, 10, 10, 5, 10, 10, 10, 2, 1, 5, 1, 2, 2, 20, 10, 8];
    let total: u64 = W.iter().sum();
    let mut r = rng.below(total);
    for (i, &w) in W.iter().enumerate() {
        if r < w {
            return i;
        }
        r -= w;
    }
    0
}

struct Shared {
    handles: Mutex<Vec<usize>>,
    files: Vec<Vec<u16>>,
    flags: u32,
    calls: AtomicU64,
    errors: AtomicU64,
    opened: AtomicU64,
    closed: AtomicU64,
}

fn open(sh: &Shared, rng: &mut Rng) -> usize {
    let f = &sh.files[rng.below(sh.files.len() as u64) as usize];
    let o = RpOptions { flags: sh.flags, ..Default::default() };
    // SAFETY: a NUL-terminated path and the options
    let h = unsafe { rp_open(f.as_ptr(), &o) } as usize;
    sh.opened.fetch_add(1, Ordering::Relaxed);
    h
}

/// One call; returns its code (or 0 for calls that give none).
unsafe fn call(sh: &Shared, rng: &mut Rng, which: usize) -> i32 {
    let slot = {
        let hs = sh.handles.lock().unwrap();
        rng.below(hs.len() as u64) as usize
    };
    let h = sh.handles.lock().unwrap()[slot] as *mut c_void;
    let mut buf = vec![0u8; 256];
    let (mut a, mut b) = (0.0, 0.0);
    match NAMES[which] {
        "play" => rp_play(h),
        "pause" => rp_pause(h),
        "stop" => rp_stop(h),
        "seek" => rp_seek(h, rng.unit() * 2.0 - 0.1),
        "seek_fast" => rp_seek_fast(h, rng.unit() * 1.6),
        "step" => rp_frame_step(h, if rng.below(2) == 0 { 1 } else { -1 }),
        "speed" => rp_set_speed(h, 0.2 + rng.unit() * 4.0),
        "volume" => rp_set_volume(h, rng.unit() * 2.2),
        "mute" => rp_set_mute(h, (rng.below(4) != 0) as i32),
        "eq" => {
            let bands: Vec<f64> = (0..10).map(|_| rng.unit() * 40.0 - 20.0).collect();
            rp_eq_set(h, (rng.below(3) != 0) as i32, rng.unit() * 10.0 - 5.0, bands.as_ptr())
        }
        "eq_get" => {
            let mut bands = [0.0; 10];
            let (mut e, mut p) = (0, 0.0);
            rp_eq_get(h, &mut e, &mut p, bands.as_mut_ptr())
        }
        "times" => rp_get_times(h, &mut a, &mut b),
        "state" => rp_state(h),
        "stats" => {
            rp_stats(h, buf.as_mut_ptr(), buf.len());
            0
        }
        "position" => {
            rp_position(h);
            0
        }
        "event" => {
            let mut ev = Box::new(std::mem::zeroed::<RpEvent>());
            rp_next_event(h, &mut *ev, rng.below(4) as u32)
        }
        "tracks" => {
            rp_tracks_json(h, buf.as_mut_ptr(), buf.len());
            0
        }
        "media" => {
            rp_media_json(h, buf.as_mut_ptr(), buf.len());
            0
        }
        "chapters" => rp_chapter_count(h),
        "chapter_get" => rp_chapter_get(h, rng.below(4) as i32, &mut a, &mut b, buf.as_mut_ptr(), buf.len()),
        "rect" => rp_set_rect(h, rng.below(200) as i32, rng.below(200) as i32, 1 + rng.below(800) as i32, 1 + rng.below(600) as i32),
        "overlay" => rp_set_overlay(h, rng.below(100) as i32, rng.below(100) as i32, rng.below(300) as i32, rng.below(60) as i32),
        "overlay_window" => {
            rp_overlay_window(h);
            0
        }
        "fullscreen" => rp_set_fullscreen(h, rng.below(2) as i32),
        "window" => {
            rp_window(h);
            0
        }
        "is_open" => rp_is_open(h),
        "commands" => {
            let (mut q, mut t, mut w) = (0, 0, 0);
            rp_debug_commands(h, &mut q, &mut t, &mut w)
        }
        "device" => rp_set_device(h, std::ptr::null()),
        "devices" => {
            rp_devices_json(buf.as_mut_ptr(), buf.len());
            0
        }
        "select_track" => rp_select_track(h, RP_TRACK_SOUND, 2 + rng.below(2) as i64),
        "snapshot" => {
            let (mut w, mut hh) = (0u32, 0u32);
            let mut px = vec![0u8; 64 * 48 * 4];
            rp_snapshot(h, px.as_mut_ptr(), px.len(), &mut w, &mut hh)
        }
        "load" => {
            let f = &sh.files[rng.below(sh.files.len() as u64) as usize];
            rp_load(h, f.as_ptr(), rng.unit(), sh.flags)
        }
        "reopen" => {
            // close a session under the other threads, then put a new one in its place (the slot holds 0, a
            // dead handle, meanwhile, so no two threads replace the same session)
            let old = std::mem::replace(&mut sh.handles.lock().unwrap()[slot], 0);
            if old == 0 {
                return 0;
            }
            let r = rp_close(old as *mut c_void);
            if r == 0 {
                sh.closed.fetch_add(1, Ordering::Relaxed);
            }
            let new = open(sh, rng);
            sh.handles.lock().unwrap()[slot] = new;
            r
        }
        "bad_handle" => {
            let bogus = [0usize, 1, usize::MAX, 0xdead_beef, h as usize + 1_000_000];
            rp_play(bogus[rng.below(bogus.len() as u64) as usize] as *mut c_void)
        }
        _ => 0,
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let opt = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let threads: usize = opt("--threads").and_then(|v| v.parse().ok()).unwrap_or(6);
    let calls: u64 = opt("--calls").and_then(|v| v.parse().ok()).unwrap_or(2000);
    let sessions: usize = opt("--sessions").and_then(|v| v.parse().ok()).unwrap_or(3);
    let rounds: usize = opt("--rounds").and_then(|v| v.parse().ok()).unwrap_or(3);
    let seed: u64 = opt("--seed").and_then(|v| v.parse().ok()).unwrap_or(0x5707_0001);
    let fault = opt("--fault").unwrap_or_default();
    let mut files = Vec::new();
    let mut i = 1;
    while i < args.len() {
        if args[i].starts_with("--") {
            i += 2;
            continue;
        }
        files.push(wide(&args[i]));
        i += 1;
    }
    if files.is_empty() {
        eprintln!("storm: no files");
        std::process::exit(1);
    }
    let mut flags = 4096 | 16384; // hidden, muted
    if fault == "texture" {
        flags |= 1 << 28;
    }
    if fault == "split" {
        flags |= 1 << 30;
    }
    let t0 = Instant::now();
    let mut per_round = Vec::new();
    let (mut lost_total, mut leaks, mut stuck) = (0u64, Vec::new(), None::<String>);
    let mut call_total = 0u64;
    let mut lost_before = rp_debug_lost_commands();
    let mut err_total = 0u64;
    let (mut opened, mut closed) = (0u64, 0u64);
    for round in 0..rounds {
        let sh = Arc::new(Shared { handles: Mutex::new(Vec::new()), files: files.clone(), flags, calls: AtomicU64::new(0), errors: AtomicU64::new(0), opened: AtomicU64::new(0), closed: AtomicU64::new(0) });
        let mut rng = Rng(seed ^ ((round as u64 + 1) * 0x9E37_79B9_7F4A_7C15));
        for _ in 0..sessions {
            let h = open(&sh, &mut rng);
            sh.handles.lock().unwrap().push(h);
        }
        // the watchdog: a call running for 20 s is a deadlock
        let busy: Arc<Vec<(AtomicU64, AtomicUsize)>> = Arc::new((0..threads).map(|_| (AtomicU64::new(0), AtomicUsize::new(usize::MAX))).collect());
        let done = Arc::new(AtomicBool::new(false));
        let watch = {
            let (busy, done) = (busy.clone(), done.clone());
            std::thread::spawn(move || {
                let start = Instant::now();
                while !done.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(250));
                    let now = start.elapsed().as_millis() as u64;
                    for (i, (since, what)) in busy.iter().enumerate() {
                        let s = since.load(Ordering::Acquire);
                        let w = what.load(Ordering::Acquire);
                        if w != usize::MAX && s > 0 && now.saturating_sub(s) > 20_000 {
                            println!("{{\"deadlock\":true,\"thread\":{i},\"call\":\"{}\"}}", NAMES[w]);
                            std::process::exit(2);
                        }
                    }
                }
                start
            })
        };
        let watch_start = Instant::now();
        let mut workers = Vec::new();
        for t in 0..threads {
            let (sh, busy) = (sh.clone(), busy.clone());
            let mut rng = Rng(seed.wrapping_add((round * 1000 + t) as u64 * 7919) | 1);
            workers.push(std::thread::spawn(move || {
                for n in 0..calls {
                    let which = pick(&mut rng);
                    busy[t].1.store(which, Ordering::Release);
                    busy[t].0.store(watch_start.elapsed().as_millis() as u64 + 1, Ordering::Release);
                    // SAFETY: the C interface takes any handle value
                    let r = unsafe { call(&sh, &mut rng, which) };
                    busy[t].1.store(usize::MAX, Ordering::Release);
                    sh.calls.fetch_add(1, Ordering::Relaxed);
                    if r < 0 {
                        sh.errors.fetch_add(1, Ordering::Relaxed);
                    }
                    if n % 16 == 15 {
                        // a breath now and then: the storm keeps the machine's load moderate
                        std::thread::sleep(Duration::from_micros(500));
                    }
                }
            }));
        }
        for w in workers {
            if w.join().is_err() {
                stuck = Some("a worker panicked".into());
            }
        }
        done.store(true, Ordering::Release);
        let _ = watch.join();
        // every command accounted for, once the playback threads have taken what they will
        std::thread::sleep(Duration::from_millis(600));
        let hs: Vec<usize> = sh.handles.lock().unwrap().clone();
        let mut lost = 0u64;
        for &h in &hs {
            let (mut q, mut t, mut w) = (0, 0, 0);
            // SAFETY: a handle from rp_open (or one closed: then an error, skipped)
            if unsafe { rp_debug_commands(h as *mut c_void, &mut q, &mut t, &mut w) } == 0 {
                lost += q.saturating_sub(t + w);
            }
        }

        if fault == "leak" && round == 0 {
            if let Some(&h) = hs.first() {
                test_leak_session(h as *mut c_void);
            }
        }
        for &h in &hs {
            // SAFETY: any handle value
            if unsafe { rp_close(h as *mut c_void) } == 0 {
                sh.closed.fetch_add(1, Ordering::Relaxed);
            }
        }
        // the threads of the sessions closed are joined by rp_close; give stray ones a moment
        let mut l = live();
        for _ in 0..20 {
            if l == [0; 4] {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
            l = live();
        }
        if l != [0; 4] {
            leaks.push(format!("round {round}: live sessions, playbacks, threads, windows {l:?}"));
        }
        call_total += sh.calls.load(Ordering::Relaxed);
        err_total += sh.errors.load(Ordering::Relaxed);
        opened += sh.opened.load(Ordering::Relaxed);
        closed += sh.closed.load(Ordering::Relaxed);
        // what every playback of the round lost (counted as each one is dropped)
        let lost_all = rp_debug_lost_commands() - lost_before;
        lost_before += lost_all;
        lost_total += lost_all.max(lost);
        per_round.push((private_mb(), handles(), lost_all.max(lost)));
    }
    let (_, h0, _) = per_round[0];
    let (m1, h1, _) = *per_round.last().unwrap();
    let plateau = per_round[..per_round.len() - 1].iter().map(|r| r.0).fold(f64::MIN, f64::max);
    let grew = (m1 - plateau, h1 as i64 - h0 as i64);
    if rounds > 1 && (grew.0 > 12.0 || grew.1 > 64) {
        leaks.push(format!("private memory {:+.1} MB over the highest round before the last, handles {:+} from the first round to the last", grew.0, grew.1));
    }
    let rounds_json: Vec<String> = per_round.iter().map(|(m, h, l)| format!("{{\"private_mb\":{m:.1},\"handles\":{h},\"lost_commands\":{l}}}")).collect();
    println!(
        "{{\"threads\":{threads},\"calls_per_thread\":{calls},\"sessions\":{sessions},\"rounds\":{rounds},\"fault\":\"{fault}\",\"calls\":{call_total},\"errors\":{err_total},\"opened\":{opened},\"closed\":{closed},\"lost_commands\":{lost_total},\"leaks\":{},\"seconds\":{:.1},\"per_round\":[{}]}}",
        if leaks.is_empty() { "[]".to_string() } else { format!("[\"{}\"]", leaks.join("\",\"")) },
        t0.elapsed().as_secs_f64(),
        rounds_json.join(",")
    );
    if let Some(s) = stuck {
        eprintln!("{s}");
        std::process::exit(2);
    }
    if lost_total > 0 {
        std::process::exit(3);
    }
    if !leaks.is_empty() {
        std::process::exit(4);
    }
}
