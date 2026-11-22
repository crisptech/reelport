//! reelport: plays sound and video without FFmpeg. Today: H.264, HEVC, AV1 and VP9 in MP4, Matroska and WebM, decoded
//! on the graphics card (Direct3D 11 video), the pictures staying on the card from the decoder to the screen, shown on the
//! vertical blank against the sound device's clock, which plays the file's sound (WAV, FLAC, Vorbis; see `sound`)
//! or silence. Sound files (WAV, FLAC, Ogg) play without a graphics device.
//!
//! C interface (also usable from Rust and from Python's ctypes):
//!
//! ```c
//! void*    rp_quickstart(const wchar_t* video, const wchar_t* reserved, uint32_t flags); // opens and plays
//! intptr_t rp_window(void* h);                  // the HWND (waits up to 5 s for it; 0 if there is none)
//! int      rp_is_open(void* h);                 // 1 until the window is closed
//! int      rp_wait(void* h, uint32_t ms);       // waits for the window to close: 1 closed, 0 still open
//! void     rp_play(void* h);
//! void     rp_pause(void* h);
//! int      rp_seek(void* h, double seconds);    // keyframe at or before at once, then the exact frame
//! double   rp_position(void* h);                // seconds, from the playback clock
//! size_t   rp_stats(void* h, char* buf, size_t cap); // JSON: frames shown/late/dropped, decoder, seek times
//! void     rp_mark(void* h, const char* name);  // adds a moment to the trace (UTF-8)
//! size_t   rp_trace(void* h, char* buf, size_t cap); // the trace as text; returns its full length
//! void     rp_close(void* h);                   // closes the window, ends the threads, frees h
//! int      rp_decode_frames(const wchar_t* video, double start, uint32_t count, uint32_t flags,
//!                           rp_frame_cb cb, void* ctx);  // test aid: decoded frames back as NV12 or P010
//! size_t   rp_last_error(char* buf, size_t cap);
//! ```
//!
//! `rp_quickstart` returns at once. A render thread loads Direct3D 11 and creates the device while a window
//! thread creates and shows the window, a loader thread opens the file and reads its first sample and a sound
//! thread opens the sound device. The render thread then makes the decoder, decodes the first keyframe,
//! makes a flip-model swap chain and presents it, and plays on. The window answers moves, resizes, Space
//! (pause) and Esc (close) whatever the calling thread is doing.
//!
//! With the environment variable REELPORT_TRACE set to a file path, the trace is written there once the first
//! frame is up and again on every later moment.

pub mod av1;
pub mod clock;
pub mod demux;
pub mod dxva;
pub mod h264;
pub mod hevc;
pub mod mkv;
pub mod mp4;
#[cfg(test)]
mod mutate;
pub mod player;
mod render;
pub mod soft;
pub mod sound;
mod sys;
mod trace;
pub mod vp9;

use std::ffi::{c_char, c_void, CStr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Once};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use sys::*;

/// Options for rp_quickstart's `flags`: 0 for the default path. Most are start-up experiments kept from M1.
pub mod flags {
    /// Control: present black frames instead of the pictures (decoding and timing go on as usual).
    pub const BLACK: u32 = 1;
    /// Create the device only after the window is shown (no overlap).
    pub const SEQUENTIAL: u32 = 2;
    /// Show the window only after the first present (no black window first).
    pub const SHOW_AFTER_PRESENT: u32 = 4;
    /// Device without D3D11_CREATE_DEVICE_VIDEO_SUPPORT (then hardware decoding fails: a control).
    pub const NO_VIDEO_SUPPORT: u32 = 8;
    /// Let the driver use its own worker threads (no SINGLETHREADED | PREVENT_INTERNAL_THREADING_OPTIMIZATIONS,
    /// which are the default since M2: with them off, presents spin-wait for the driver's thread).
    pub const DRIVER_THREADS: u32 = 16;
    /// Ask for feature level 11_0 only (default: 11_1, 11_0).
    pub const LEVEL_11_0: u32 = 32;
    /// Pick the adapter through a DXGI factory first instead of passing none.
    pub const EXPLICIT_ADAPTER: u32 = 64;
    /// The WARP software rasteriser (no hardware decoding there, so playback fails: M1 experiment only).
    pub const WARP: u32 = 128;
    /// WS_EX_NOREDIRECTIONBITMAP: no GDI surface for the window, only the swap chain.
    pub const NO_REDIRECTION: u32 = 256;
    /// Create the window only once the device is ready (device first, no overlap).
    pub const WINDOW_AFTER_DEVICE: u32 = 512;
    /// Decode and draw on the Intel graphics adapter (the first adapter with vendor id 0x8086).
    pub const INTEGRATED_GPU: u32 = 1024;
    /// Decode on the processor with reelport's own H.264 decoder even when the graphics card could (it is
    /// used without this flag when the graphics card cannot decode the stream).
    pub const SOFTWARE: u32 = 2048;
}

pub enum Command {
    Pause,
    Play,
    Toggle,
    Seek(f64, Instant),
}

/// Playback numbers for rp_stats.
#[derive(Default)]
pub struct Stats {
    pub shown: u64,
    pub late: u64,
    pub dropped: u64,
    pub decoded: u64,
    pub skipped: u64,
    pub order_errors: u64,
    pub position: f64,
    pub shown_pts: f64,
    pub duration: f64,
    pub paused: bool,
    pub ended: bool,
    pub seeks: u64,
    pub seek_first_ms: f64,
    pub seek_exact_ms: f64,
    pub seek_landed: f64,
    pub decoder: String,
    pub clock: &'static str,
    pub size: (u32, u32),
    /// The sound track and how it is played ("none (why)" when there is none reelport decodes).
    pub sound: String,
}

fn json_str(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push(' '),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

impl Stats {
    pub fn json(&self) -> String {
        format!(
            "{{\"shown\":{},\"late\":{},\"dropped\":{},\"decoded\":{},\"skipped\":{},\"order_errors\":{},\"position\":{:.4},\"shown_pts\":{:.4},\
             \"duration\":{:.4},\"paused\":{},\"ended\":{},\"seeks\":{},\"seek_first_ms\":{:.2},\"seek_exact_ms\":{:.2},\
             \"seek_landed\":{:.4},\"width\":{},\"height\":{},\"decoder\":{},\"clock\":{},\"sound\":{}}}",
            self.shown,
            self.late,
            self.dropped,
            self.decoded,
            self.skipped,
            self.order_errors,
            self.position,
            self.shown_pts,
            self.duration,
            self.paused,
            self.ended,
            self.seeks,
            self.seek_first_ms,
            self.seek_exact_ms,
            self.seek_landed,
            self.size.0,
            self.size.1,
            json_str(&self.decoder),
            json_str(self.clock),
            json_str(&self.sound),
        )
    }
}

pub struct Shared {
    pub trace: trace::Trace,
    pub flags: u32,
    /// A sound file (WAV, FLAC, Ogg): no render thread, the sound thread plays it and answers the commands.
    pub sound_only: bool,
    trace_file: Option<PathBuf>,
    presented: AtomicBool,
    open: AtomicBool,
    hwnd: AtomicIsize,
    state: Mutex<State>,
    wake: Condvar,
    /// Set on every state change (a command, a resize, closing): wakes the render thread's waits.
    kick: Event,
    pub stats: Mutex<Stats>,
}

#[derive(Default)]
struct State {
    hwnd: HWND,
    window_done: bool,
    shown: bool,
    device_ready: bool,
    source: Option<Result<player::Source, String>>,
    /// Some(None): there is no sound device (the clock uses the performance counter).
    sound: Option<Option<Arc<clock::Sound>>>,
    commands: Vec<Command>,
    resize: Option<(u32, u32)>,
    closing: bool,
}

impl Shared {
    pub fn mark(&self, name: &str) {
        self.trace.mark(name);
        if self.presented.load(Ordering::Acquire) {
            self.write_trace();
        }
    }

    fn write_trace(&self) {
        if let Some(path) = &self.trace_file {
            let tmp = path.with_extension("part");
            if std::fs::write(&tmp, self.trace.text()).is_ok() {
                let _ = std::fs::rename(&tmp, path);
            }
        }
    }

    fn update(&self, f: impl FnOnce(&mut State)) {
        if let Ok(mut s) = self.state.lock() {
            f(&mut s);
        }
        self.wake.notify_all();
        self.kick.set();
    }

    /// Waits until `ready` holds or the window is closing; returns the state lock.
    fn wait_for(&self, ready: impl Fn(&State) -> bool) -> std::sync::MutexGuard<'_, State> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !ready(&s) && !s.closing {
            s = self.wake.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        s
    }

    /// Waits up to `d` for the window to close; true once it is closing.
    fn wait_closing(&self, d: Duration) -> bool {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (s, _) = self.wake.wait_timeout_while(s, d, |s| !s.closing).unwrap_or_else(|e| e.into_inner());
        s.closing
    }

    fn command(&self, c: Command) {
        self.update(|s| s.commands.push(c));
    }

    /// The commands waiting (the sound thread takes them for a sound-only file).
    fn take_commands(&self) -> Vec<Command> {
        self.state.lock().map(|mut s| std::mem::take(&mut s.commands)).unwrap_or_default()
    }
}

pub struct Handle {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
}

// ---- window thread -----------------------------------------------------------------------------------------------
static CLASS: Once = Once::new();
const CLASS_NAME: &str = "reelport-video";

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: usize, l: isize) -> isize {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Shared;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, w, l);
    }
    let shared = &*ptr;
    match msg {
        WM_SIZE => {
            let (cw, ch) = ((l & 0xffff) as u32, ((l >> 16) & 0xffff) as u32);
            shared.update(|s| s.resize = Some((cw, ch)));
            0
        }
        WM_ERASEBKGND if shared.presented.load(Ordering::Acquire) => 1,
        WM_KEYDOWN if w == VK_ESCAPE => {
            shared.mark("esc");
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
            0
        }
        WM_KEYDOWN if w == VK_SPACE => {
            shared.mark("space");
            shared.command(Command::Toggle);
            0
        }
        render::MSG_SHOW => {
            ShowWindow(hwnd, SW_SHOW);
            shared.mark("window shown");
            shared.update(|s| s.shown = true);
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            shared.mark("window closed");
            shared.open.store(false, Ordering::Release);
            shared.update(|s| s.closing = true);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

/// Client area 1280x720 (smaller on a small screen), centred in the primary work area.
fn placement(style: u32, ex: u32) -> (i32, i32, i32, i32) {
    let mut work = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
    // SAFETY: out-parameters only
    unsafe {
        SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut work as *mut RECT).cast(), 0);
    }
    let (ww, wh) = (work.right - work.left, work.bottom - work.top);
    let mut cw = 1280.min(ww * 5 / 6);
    let mut ch = cw * 9 / 16;
    if ch > wh * 5 / 6 {
        ch = wh * 5 / 6;
        cw = ch * 16 / 9;
    }
    let mut r = RECT { left: 0, top: 0, right: cw, bottom: ch };
    // SAFETY: one in/out parameter
    unsafe { AdjustWindowRectEx(&mut r, style, 0, ex) };
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    (work.left + (ww - w) / 2, work.top + (wh - h) / 2, w, h)
}

fn window_thread(shared: Arc<Shared>, title: String) {
    let f = shared.flags;
    // SAFETY: plain Win32 calls; the window's user data points at `shared`, which this thread keeps alive until
    // the window is destroyed (WM_DESTROY clears the pointer)
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        if f & flags::WINDOW_AFTER_DEVICE != 0 && shared.wait_for(|s| s.device_ready).closing {
            return;
        }
        let instance = GetModuleHandleW(std::ptr::null());
        let class = wide(CLASS_NAME);
        CLASS.call_once(|| {
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: wndproc,
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: instance,
                hIcon: 0,
                hCursor: LoadCursorW(0, IDC_ARROW),
                hbrBackground: GetStockObject(BLACK_BRUSH),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class.as_ptr(),
                hIconSm: 0,
            };
            RegisterClassExW(&wc);
        });
        let style = WS_OVERLAPPEDWINDOW;
        let ex = WS_EX_APPWINDOW | if f & flags::NO_REDIRECTION != 0 { WS_EX_NOREDIRECTIONBITMAP } else { 0 };
        let (x, y, w, h) = placement(style, ex);
        let hwnd =
            CreateWindowExW(ex, class.as_ptr(), wide(&title).as_ptr(), style, x, y, w, h, 0, 0, instance, std::ptr::null_mut());
        if hwnd == 0 {
            shared.mark("window failed");
            shared.open.store(false, Ordering::Release);
            shared.update(|s| {
                s.window_done = true;
                s.closing = true;
            });
            return;
        }
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Arc::as_ptr(&shared) as isize);
        shared.hwnd.store(hwnd, Ordering::Release);
        shared.mark("window created");
        let mut closing = false;
        shared.update(|s| {
            s.hwnd = hwnd;
            s.window_done = true;
            closing = s.closing;
        });
        if closing {
            // rp_close came before the window existed (it posts WM_CLOSE only to a window it can see)
            DestroyWindow(hwnd);
        } else if f & flags::SHOW_AFTER_PRESENT == 0 {
            ShowWindow(hwnd, SW_SHOW);
            shared.mark("window shown");
            shared.update(|s| s.shown = true);
        }
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, 0, 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

// ---- render and loader threads -----------------------------------------------------------------------------------
fn render_thread(shared: Arc<Shared>) {
    if let Err(e) = player::run(&shared) {
        shared.mark(&format!("render failed: {e}"));
        shared.write_trace();
    }
}

fn loader_thread(shared: Arc<Shared>, video: PathBuf) {
    let got = player::open(&video, &|m| shared.mark(m));
    if let Err(e) = &got {
        shared.mark(&format!("open failed: {e}"));
    }
    shared.update(|s| s.source = Some(got));
}

/// Whether a file is a sound file (by its first octets): WAV/RF64, FLAC (with or without an ID3 tag) or Ogg.
fn sound_file(path: &std::path::Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 4];
    match std::fs::File::open(path).and_then(|mut f| f.read_exact(&mut head)) {
        Ok(()) => matches!(&head, b"RIFF" | b"RF64" | b"BW64" | b"fLaC" | b"OggS") || head[..3] == *b"ID3",
        Err(_) => false,
    }
}

// ---- C interface -------------------------------------------------------------------------------------------------
unsafe fn wstr(p: *const u16) -> Option<String> {
    if p.is_null() {
        return None;
    }
    let mut n = 0;
    while *p.add(n) != 0 {
        n += 1;
    }
    Some(String::from_utf16_lossy(std::slice::from_raw_parts(p, n)))
}

unsafe fn copy_out(text: &str, buf: *mut u8, cap: usize) -> usize {
    if !buf.is_null() && cap > 0 {
        let n = text.len().min(cap - 1);
        std::ptr::copy_nonoverlapping(text.as_ptr(), buf, n);
        *buf.add(n) = 0;
    }
    text.len()
}

/// Opens the video and starts playing it on the library's own threads; returns at once.
///
/// # Safety
/// `video` is a NUL-terminated UTF-16 path; `reserved` is ignored (M1's raw frame path; pass null).
#[no_mangle]
pub unsafe extern "C" fn rp_quickstart(video: *const u16, reserved: *const u16, flags: u32) -> *mut Handle {
    let entered = trace::now();
    let zero = trace::process_created();
    let _ = reserved;
    let Some(video) = wstr(video) else { return std::ptr::null_mut() };
    let video = PathBuf::from(video);
    let sound_only = sound_file(&video);
    let shared = Arc::new(Shared {
        trace: trace::Trace::new(zero),
        flags,
        sound_only,
        trace_file: std::env::var_os("REELPORT_TRACE").map(PathBuf::from),
        presented: AtomicBool::new(false),
        open: AtomicBool::new(true),
        hwnd: AtomicIsize::new(0),
        state: Mutex::new(State::default()),
        wake: Condvar::new(),
        kick: Event::new(),
        stats: Mutex::new(Stats { clock: "not started", ..Default::default() }),
    });
    shared.trace.mark_at(entered, "dll entered");
    let title = video.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "reelport".into());
    let mut threads = Vec::new();
    let spawn = |name: &str, f: Box<dyn FnOnce() + Send>| std::thread::Builder::new().name(name.into()).spawn(f).ok();
    // a sound file: the sound thread first (it plays it), no graphics device
    if sound_only {
        let s = shared.clone();
        threads.extend(spawn("reelport-sound", Box::new(move || player::sound_thread(s, video))));
        let s = shared.clone();
        threads.extend(spawn("reelport-window", Box::new(move || window_thread(s, title))));
        return Box::into_raw(Box::new(Handle { shared, threads }));
    }
    // the device first: it is the long pole (the driver loads on its first device in a process)
    let s = shared.clone();
    threads.extend(spawn("reelport-render", Box::new(move || render_thread(s))));
    let s = shared.clone();
    threads.extend(spawn("reelport-window", Box::new(move || window_thread(s, title))));
    let s = shared.clone();
    let path = video.clone();
    threads.extend(spawn("reelport-load", Box::new(move || loader_thread(s, path))));
    let s = shared.clone();
    threads.extend(spawn("reelport-sound", Box::new(move || player::sound_thread(s, video))));
    Box::into_raw(Box::new(Handle { shared, threads }))
}

/// # Safety
/// `h` is a handle from rp_quickstart that rp_close has not freed.
#[no_mangle]
pub unsafe extern "C" fn rp_window(h: *mut Handle) -> isize {
    let Some(h) = h.as_ref() else { return 0 };
    for _ in 0..500 {
        let hwnd = h.shared.hwnd.load(Ordering::Acquire);
        if hwnd != 0 || !h.shared.open.load(Ordering::Acquire) {
            return hwnd;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    0
}

/// # Safety
/// As rp_window.
#[no_mangle]
pub unsafe extern "C" fn rp_is_open(h: *mut Handle) -> i32 {
    h.as_ref().map_or(0, |h| h.shared.open.load(Ordering::Acquire) as i32)
}

/// # Safety
/// As rp_window.
#[no_mangle]
pub unsafe extern "C" fn rp_wait(h: *mut Handle, ms: u32) -> i32 {
    let Some(h) = h.as_ref() else { return 1 };
    h.shared.wait_closing(Duration::from_millis(ms as u64)) as i32
}

/// # Safety
/// As rp_window.
#[no_mangle]
pub unsafe extern "C" fn rp_play(h: *mut Handle) {
    if let Some(h) = h.as_ref() {
        h.shared.command(Command::Play);
    }
}

/// # Safety
/// As rp_window.
#[no_mangle]
pub unsafe extern "C" fn rp_pause(h: *mut Handle) {
    if let Some(h) = h.as_ref() {
        h.shared.command(Command::Pause);
    }
}

/// Seeks to `seconds`: the keyframe at or before it is shown at once, then the exact frame (rp_stats gives
/// both times). Returns 0, or -1 for a bad handle or time.
///
/// # Safety
/// As rp_window.
#[no_mangle]
pub unsafe extern "C" fn rp_seek(h: *mut Handle, seconds: f64) -> i32 {
    match h.as_ref() {
        Some(h) if seconds.is_finite() => {
            h.shared.command(Command::Seek(seconds, Instant::now()));
            0
        }
        _ => -1,
    }
}

/// # Safety
/// As rp_window.
#[no_mangle]
pub unsafe extern "C" fn rp_position(h: *mut Handle) -> f64 {
    h.as_ref().and_then(|h| h.shared.stats.lock().ok().map(|s| s.position)).unwrap_or(0.0)
}

/// # Safety
/// As rp_window; `buf` has room for `cap` bytes (or is null with cap 0).
#[no_mangle]
pub unsafe extern "C" fn rp_stats(h: *mut Handle, buf: *mut u8, cap: usize) -> usize {
    let Some(h) = h.as_ref() else { return 0 };
    let text = h.shared.stats.lock().map(|s| s.json()).unwrap_or_default();
    copy_out(&text, buf, cap)
}

/// # Safety
/// As rp_window; `name` is a NUL-terminated UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn rp_mark(h: *mut Handle, name: *const c_char) {
    if let (Some(h), false) = (h.as_ref(), name.is_null()) {
        h.shared.mark(&CStr::from_ptr(name).to_string_lossy());
    }
}

/// # Safety
/// As rp_window; `buf` has room for `cap` bytes (or is null with cap 0).
#[no_mangle]
pub unsafe extern "C" fn rp_trace(h: *mut Handle, buf: *mut u8, cap: usize) -> usize {
    let Some(h) = h.as_ref() else { return 0 };
    copy_out(&h.shared.trace.text(), buf, cap)
}

/// # Safety
/// As rp_window; `h` is freed and must not be used again.
#[no_mangle]
pub unsafe extern "C" fn rp_close(h: *mut Handle) {
    if h.is_null() {
        return;
    }
    let mut h = Box::from_raw(h);
    let mut hwnd = 0;
    h.shared.update(|s| {
        s.closing = true;
        hwnd = s.hwnd;
    });
    if hwnd != 0 && h.shared.open.load(Ordering::Acquire) {
        PostMessageW(hwnd, WM_CLOSE, 0, 0);
    }
    for t in h.threads.drain(..) {
        let _ = t.join();
    }
}

/// Called by rp_decode_frames for each frame: its index, presentation time, the visible picture as NV12
/// (width x height luma bytes, then width x height / 2 interleaved chroma bytes) or, for 10-bit video, as P010
/// (the same layout with two little-endian bytes a sample, the value in the top 10 bits). Return 0 to go on.
pub type FrameCallback = unsafe extern "C" fn(ctx: *mut c_void, index: u32, pts: f64, data: *const u8, len: usize, w: u32, h: u32) -> i32;

thread_local! {
    static LAST_ERROR: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// Test aid: decodes `count` frames from `start` seconds on (display order, the first at or after `start`)
/// with no window, copying each back from the graphics card. Returns the frames delivered, or -1 (then
/// rp_last_error says why).
///
/// # Safety
/// `video` is a NUL-terminated UTF-16 path; `cb` is called on this thread with a buffer valid for the call.
#[no_mangle]
pub unsafe extern "C" fn rp_decode_frames(video: *const u16, start: f64, count: u32, flags: u32, cb: FrameCallback, ctx: *mut c_void) -> i32 {
    let Some(video) = wstr(video) else { return -1 };
    let r = player::decode_frames(std::path::Path::new(&video), start, count, flags, |i, pts, data, w, h| {
        cb(ctx, i, pts, data.as_ptr(), data.len(), w, h) == 0
    });
    match r {
        Ok(n) => n as i32,
        Err(e) => {
            LAST_ERROR.with(|l| *l.borrow_mut() = e);
            -1
        }
    }
}

/// # Safety
/// `buf` has room for `cap` bytes (or is null with cap 0).
#[no_mangle]
pub unsafe extern "C" fn rp_last_error(buf: *mut u8, cap: usize) -> usize {
    LAST_ERROR.with(|l| copy_out(&l.borrow(), buf, cap))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_are_json() {
        let s = Stats { shown: 3, decoder: "a \"b\" \\ c".into(), clock: "x", ..Default::default() };
        let j = s.json();
        assert!(j.starts_with("{\"shown\":3,"));
        assert!(j.contains("\"decoder\":\"a \\\"b\\\" \\\\ c\""));
        assert!(j.ends_with("\"clock\":\"x\",\"sound\":\"\"}"));
    }
}
