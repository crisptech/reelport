//! Memory over many sessions, one after another (a player stepping through a playlist): opens FILE (hidden and
//! muted: no window shown, nothing heard), plays it a moment, closes it; N times. Every K opens it notes the
//! process's private memory, its handles, and its video memory on the first graphics adapter (DXGI's
//! QueryVideoMemoryInfo, local and non-local); then it fits a line to the last half of the notes.
//!
//!   sessions [--opens N] [--every K] [--play S] [--fault texture|nopool] [--max-mb X] [--max-handles H]
//!       [--max-gpu-mb G] FILE
//!
//! One line of JSON. Exit code 4 when a slope over the last half (per 100 opens) passes its mark (private memory X
//! MB, default 40; handles H, default 25; video memory G MB, default 2) or a session is still live at the end; 1
//! when a file does not open. The marks come from the plateau of 300 opens of 1080p H.264: with no leak the private
//! memory wanders by up to 20 MB per 100 opens over a short run and the handles by up to 12, while one leaked
//! decoding device per session (the stage 8 way, on the driver measured) grows the handles by 200. Controls: --fault texture leaves a 1 MB texture behind each session (it must be caught);
//! --fault nopool makes every session make and free its own graphics device, the stage 8 way (the driver's leak
//! must be caught).

use reelport::session::*;
use std::ffi::c_void;
use std::time::{Duration, Instant};

#[repr(C)]
#[derive(Default)]
struct Counters {
    cb: u32,
    faults: u32,
    sizes: [usize; 8],
    private: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Guid(u32, u16, u16, [u8; 8]);

#[repr(C)]
#[derive(Default)]
struct VideoMemory {
    budget: u64,
    usage: u64,
    available: u64,
    reserved: u64,
}

#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentProcess() -> isize;
    fn K32GetProcessMemoryInfo(process: isize, counters: *mut Counters, cb: u32) -> i32;
    fn GetProcessHandleCount(process: isize, count: *mut u32) -> i32;
}

#[link(name = "dxgi")]
extern "system" {
    fn CreateDXGIFactory1(riid: *const Guid, factory: *mut *mut c_void) -> i32;
}

const IID_IDXGIFACTORY1: Guid = Guid(0x770aae78, 0xf26f, 0x4dba, [0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87]);
const IID_IDXGIADAPTER3: Guid = Guid(0x645967a4, 0x1392, 0x4310, [0xa7, 0x98, 0x80, 0x53, 0xce, 0x3e, 0x93, 0xfd]);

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

/// The method at `index` of a COM object's table.
unsafe fn method<F: Copy>(obj: *mut c_void, index: usize) -> F {
    let table = *(obj as *const *const usize);
    std::mem::transmute_copy(&*table.add(index))
}

/// This process's video memory use on the first adapter, local and non-local (MB); None when DXGI cannot say.
fn video_mb() -> Option<(f64, f64)> {
    // SAFETY: DXGI's factory and adapter interfaces through their documented tables (IDXGIFactory1::EnumAdapters1
    // 12, IUnknown::QueryInterface 0 and Release 2, IDXGIAdapter3::QueryVideoMemoryInfo 14)
    unsafe {
        let mut f = std::ptr::null_mut();
        if CreateDXGIFactory1(&IID_IDXGIFACTORY1, &mut f) < 0 {
            return None;
        }
        type Release = unsafe extern "system" fn(*mut c_void) -> u32;
        let enum1: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32 = method(f, 12);
        let mut a = std::ptr::null_mut();
        let ok = enum1(f, 0, &mut a) >= 0;
        method::<Release>(f, 2)(f);
        if !ok {
            return None;
        }
        let qi: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32 = method(a, 0);
        let mut a3 = std::ptr::null_mut();
        let ok = qi(a, &IID_IDXGIADAPTER3, &mut a3) >= 0;
        method::<Release>(a, 2)(a);
        if !ok {
            return None;
        }
        let query: unsafe extern "system" fn(*mut c_void, u32, u32, *mut VideoMemory) -> i32 = method(a3, 14);
        let (mut local, mut other) = (VideoMemory::default(), VideoMemory::default());
        let ok = query(a3, 0, 0, &mut local) >= 0 && query(a3, 0, 1, &mut other) >= 0;
        method::<Release>(a3, 2)(a3);
        ok.then(|| (local.usage as f64 / 1e6, other.usage as f64 / 1e6))
    }
}

/// One note: opens so far, private MB, handles, video MB (local, non-local).
type Note = (usize, f64, u32, Option<(f64, f64)>);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Least-squares slope of y on x, times 100.
fn slope(x: &[f64], y: &[f64]) -> f64 {
    let n = x.len() as f64;
    let (mx, my) = (x.iter().sum::<f64>() / n, y.iter().sum::<f64>() / n);
    let (mut sxy, mut sxx) = (0.0, 0.0);
    for (a, b) in x.iter().zip(y) {
        sxy += (a - mx) * (b - my);
        sxx += (a - mx) * (a - mx);
    }
    if sxx > 0.0 {
        sxy / sxx * 100.0
    } else {
        0.0
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let opt = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let num = |name: &str, d: f64| opt(name).and_then(|v| v.parse::<f64>().ok()).unwrap_or(d);
    let opens = num("--opens", 100.0) as usize;
    let every = (num("--every", 10.0) as usize).max(1);
    let play = num("--play", 0.5);
    let (max_mb, max_handles, max_gpu) = (num("--max-mb", 40.0), num("--max-handles", 25.0), num("--max-gpu-mb", 2.0));
    let fault = opt("--fault").unwrap_or_default();
    let mut file = None;
    let mut i = 1;
    while i < args.len() {
        if args[i].starts_with("--") {
            i += 2;
            continue;
        }
        file = Some(args[i].clone());
        i += 1;
    }
    let Some(file) = file else {
        eprintln!("sessions: no file");
        std::process::exit(1);
    };
    let mut flags = 4096 | 16384; // hidden, muted
    match fault.as_str() {
        "texture" => flags |= 1 << 28,
        "nopool" => flags |= 1 << 27,
        _ => {}
    }
    let path = wide(&file);
    let t0 = Instant::now();
    let mut notes: Vec<Note> = vec![(0, private_mb(), handles(), video_mb())];
    for i in 1..=opens {
        let o = RpOptions { flags, ..Default::default() };
        // SAFETY: a NUL-terminated path and the options
        let h = unsafe { rp_open(path.as_ptr(), &o) };
        if h.is_null() {
            println!("{{\"error\":\"open {i} failed\"}}");
            std::process::exit(1);
        }
        // SAFETY: a live handle
        unsafe { rp_play(h) };
        std::thread::sleep(Duration::from_secs_f64(play));
        // SAFETY: a live handle
        unsafe { rp_close(h) };
        if i % every == 0 {
            notes.push((i, private_mb(), handles(), video_mb()));
        }
    }
    let mut live = [0i64; 4];
    // SAFETY: room for 4
    unsafe { rp_debug_live(live.as_mut_ptr()) };
    let half: Vec<_> = notes.iter().filter(|n| n.0 * 2 >= opens).collect();
    let x: Vec<f64> = half.iter().map(|n| n.0 as f64).collect();
    let mb = slope(&x, &half.iter().map(|n| n.1).collect::<Vec<_>>());
    let hd = slope(&x, &half.iter().map(|n| n.2 as f64).collect::<Vec<_>>());
    let gpu = half.iter().all(|n| n.3.is_some()).then(|| slope(&x, &half.iter().map(|n| n.3.unwrap().0 + n.3.unwrap().1).collect::<Vec<_>>()));
    let mut over = Vec::new();
    if mb > max_mb {
        over.push(format!("private memory {mb:+.2} MB per 100 opens (mark {max_mb})"));
    }
    if hd > max_handles {
        over.push(format!("handles {hd:+.1} per 100 opens (mark {max_handles})"));
    }
    if let Some(g) = gpu {
        if g > max_gpu {
            over.push(format!("video memory {g:+.2} MB per 100 opens (mark {max_gpu})"));
        }
    }
    if live != [0; 4] {
        over.push(format!("live sessions, playbacks, threads, windows {live:?}"));
    }
    let rows: Vec<String> = notes
        .iter()
        .map(|n| match n.3 {
            Some((l, o)) => format!("[{},{:.1},{},{:.1},{:.1}]", n.0, n.1, n.2, l, o),
            None => format!("[{},{:.1},{},null,null]", n.0, n.1, n.2),
        })
        .collect();
    println!(
        "{{\"opens\":{opens},\"every\":{every},\"play_s\":{play},\"fault\":\"{fault}\",\"seconds\":{:.1},\"slope_per_100\":{{\"private_mb\":{mb:.2},\"handles\":{hd:.1},\"video_mb\":{}}},\"over\":[{}],\"live\":{live:?},\"notes\":\"opens, private MB, handles, video local MB, video non-local MB\",\"rows\":[{}]}}",
        t0.elapsed().as_secs_f64(),
        gpu.map_or("null".into(), |g| format!("{g:.2}")),
        over.iter().map(|s| format!("\"{s}\"")).collect::<Vec<_>>().join(","),
        rows.join(",")
    );
    if !over.is_empty() {
        std::process::exit(4);
    }
}
