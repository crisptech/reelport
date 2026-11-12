//! reelport: plays sound and video without FFmpeg. Today it holds the M1 start-up spike: a window that
//! shows a video's first frame on its own threads, before the host (a Python app, say) has finished starting.
//!
//! C interface (also usable from Rust and from Python's ctypes):
//!
//! ```c
//! void*    rp_quickstart(const wchar_t* video, const wchar_t* raw_or_null, uint32_t flags);
//! intptr_t rp_window(void* h);                  // the HWND (waits up to 5 s for it; 0 if there is none)
//! int      rp_is_open(void* h);                 // 1 until the window is closed
//! int      rp_wait(void* h, uint32_t ms);       // waits for the window to close: 1 closed, 0 still open
//! void     rp_mark(void* h, const char* name);  // adds a moment to the trace (UTF-8)
//! size_t   rp_trace(void* h, char* buf, size_t cap); // the trace as text; returns its full length
//! void     rp_close(void* h);                   // closes the window, ends the threads, frees h
//! ```
//!
//! `rp_quickstart` returns at once. A render thread loads Direct3D 11 and creates the device while a window
//! thread creates and shows the window and runs its message loop, and a loader thread reads the frame. The
//! render thread then makes a flip-model swap chain, draws the frame and presents it. The window answers
//! moves, resizes, Space and Esc (Esc closes it) whatever the calling thread is doing.
//!
//! The spike's frame comes from `<video stem>.first.nv12` next to the video (see frame.rs), not from decoding.
//! With the environment variable REELPORT_TRACE set to a file path, the trace is written there once the first
//! frame is up and again on every later moment.

mod frame;
mod render;
mod sys;
mod trace;

use std::ffi::{c_char, CStr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Once};
use std::thread::JoinHandle;
use std::time::Duration;
use sys::*;

/// Options for rp_quickstart's `flags`: experiments and controls of the spike, 0 for the default path.
pub mod flags {
    /// Control: present a black frame instead of the picture.
    pub const BLACK: u32 = 1;
    /// Create the device only after the window is shown (no overlap).
    pub const SEQUENTIAL: u32 = 2;
    /// Show the window only after the first present (no black window first).
    pub const SHOW_AFTER_PRESENT: u32 = 4;
    /// Device without D3D11_CREATE_DEVICE_VIDEO_SUPPORT (hardware decoding needs it).
    pub const NO_VIDEO_SUPPORT: u32 = 8;
    /// SINGLETHREADED | PREVENT_INTERNAL_THREADING_OPTIMIZATIONS.
    pub const NO_DRIVER_THREADS: u32 = 16;
    /// Ask for feature level 11_0 only (default: 11_1, 11_0).
    pub const LEVEL_11_0: u32 = 32;
    /// Pick the adapter through a DXGI factory first instead of passing none.
    pub const EXPLICIT_ADAPTER: u32 = 64;
    /// The WARP software rasteriser instead of the GPU (no GPU driver load; no hardware decoding, so it is
    /// created without VIDEO_SUPPORT).
    pub const WARP: u32 = 128;
    /// WS_EX_NOREDIRECTIONBITMAP: no GDI surface for the window, only the swap chain.
    pub const NO_REDIRECTION: u32 = 256;
    /// Create the window only once the device is ready (device first, no overlap).
    pub const WINDOW_AFTER_DEVICE: u32 = 512;
}

pub struct Shared {
    pub trace: trace::Trace,
    pub flags: u32,
    trace_file: Option<PathBuf>,
    presented: AtomicBool,
    open: AtomicBool,
    hwnd: AtomicIsize,
    state: Mutex<State>,
    wake: Condvar,
}

#[derive(Default)]
struct State {
    hwnd: HWND,
    window_done: bool,
    shown: bool,
    device_ready: bool,
    frame: Option<Result<frame::Frame, String>>,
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
    }

    /// Waits until `ready` holds or the window is closing; returns the state lock.
    fn wait_for(&self, ready: impl Fn(&State) -> bool) -> std::sync::MutexGuard<'_, State> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !ready(&s) && !s.closing {
            s = self.wake.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        s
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
        let hwnd = CreateWindowExW(
            ex,
            class.as_ptr(),
            wide(&title).as_ptr(),
            style,
            x,
            y,
            w,
            h,
            0,
            0,
            instance,
            std::ptr::null_mut(),
        );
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

// ---- render thread -----------------------------------------------------------------------------------------------
fn render_thread(shared: Arc<Shared>) {
    if let Err(e) = render(&shared) {
        shared.mark(&format!("render failed: {e}"));
        shared.write_trace();
    }
}

fn render(shared: &Shared) -> Result<(), String> {
    let f = shared.flags;
    if f & flags::SEQUENTIAL != 0 {
        drop(shared.wait_for(|s| s.shown));
    }
    shared.mark("device start");
    let dev = render::create_device(shared);
    shared.update(|s| s.device_ready = true);
    let mut r = render::Renderer::new(dev?)?;
    shared.mark("device ready");
    let black = f & flags::BLACK != 0;
    let (hwnd, frame) = {
        let mut s = shared.wait_for(|s| s.window_done && (black || s.frame.is_some()));
        if s.closing {
            return Ok(());
        }
        (s.hwnd, s.frame.take())
    };
    if let Some(frame) = frame {
        r.upload(&frame?)?;
        shared.mark("frame uploaded");
    }
    let (w, h) = render::client_size(hwnd);
    r.attach(hwnd, w, h)?;
    shared.mark("swap chain ready");
    r.draw(black, 0)?;
    shared.trace.mark("first present returned");
    shared.presented.store(true, Ordering::Release);
    shared.write_trace();
    if f & flags::SHOW_AFTER_PRESENT != 0 {
        // SAFETY: posting to a window this library made; a closed window just drops the message
        unsafe { PostMessageW(hwnd, render::MSG_SHOW, 0, 0) };
    }
    loop {
        let size = {
            let mut s = shared.wait_for(|s| s.resize.is_some());
            if s.closing {
                return Ok(());
            }
            s.resize.take()
        };
        if let Some((w, h)) = size {
            if w > 0 && h > 0 && r.resize(w, h)? {
                r.draw(black, 1)?;
                shared.mark(&format!("redrawn {w}x{h}"));
            }
        }
    }
}

fn loader_thread(shared: Arc<Shared>, raw: PathBuf) {
    let got = frame::load(&raw);
    shared.mark(if got.is_ok() { "frame read" } else { "frame read failed" });
    shared.update(|s| s.frame = Some(got));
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

/// Starts the window, device and first frame on the library's own threads and returns at once.
///
/// # Safety
/// `video` is a NUL-terminated UTF-16 path; `raw` is one or null (then `<video stem>.first.nv12`).
#[no_mangle]
pub unsafe extern "C" fn rp_quickstart(video: *const u16, raw: *const u16, flags: u32) -> *mut Handle {
    let entered = trace::now();
    let zero = trace::process_created();
    let Some(video) = wstr(video) else { return std::ptr::null_mut() };
    let video = PathBuf::from(video);
    let raw = wstr(raw).map(PathBuf::from).unwrap_or_else(|| frame::raw_path_for(&video));
    let shared = Arc::new(Shared {
        trace: trace::Trace::new(zero),
        flags,
        trace_file: std::env::var_os("REELPORT_TRACE").map(PathBuf::from),
        presented: AtomicBool::new(false),
        open: AtomicBool::new(true),
        hwnd: AtomicIsize::new(0),
        state: Mutex::new(State::default()),
        wake: Condvar::new(),
    });
    shared.trace.mark_at(entered, "dll entered");
    let title = video.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "reelport".into());
    let mut threads = Vec::new();
    // the device first: it is the long pole (the driver loads on its first device in a process)
    let s = shared.clone();
    threads.extend(std::thread::Builder::new().name("reelport-render".into()).spawn(move || render_thread(s)).ok());
    let s = shared.clone();
    threads.extend(std::thread::Builder::new().name("reelport-window".into()).spawn(move || window_thread(s, title)).ok());
    if flags & flags::BLACK == 0 {
        let s = shared.clone();
        threads.extend(std::thread::Builder::new().name("reelport-load".into()).spawn(move || loader_thread(s, raw)).ok());
    }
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
    let s = h.shared.state.lock().unwrap_or_else(|e| e.into_inner());
    let (s, _) = h
        .shared
        .wake
        .wait_timeout_while(s, Duration::from_millis(ms as u64), |s| !s.closing)
        .unwrap_or_else(|e| e.into_inner());
    s.closing as i32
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
    let text = h.shared.trace.text();
    if !buf.is_null() && cap > 0 {
        let n = text.len().min(cap - 1);
        std::ptr::copy_nonoverlapping(text.as_ptr(), buf, n);
        *buf.add(n) = 0;
    }
    text.len()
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
