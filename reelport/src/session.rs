//! Sessions and the C interface (`reelport.h` documents every call). A session is a window (top level, or a
//! child of the host's window), an event thread, and the playback of one file at a time: loading another file
//! ends the old playback's threads and starts new ones, the window staying.
//!
//! Handles are numbers kept in a registry, never pointers: a closed or made-up handle gives RP_E_HANDLE, it
//! is never followed. Every call is safe from any thread. Calls that change playback queue a command and
//! return at once; the getters read what the playback threads last published. The registry lock is held only
//! to look a handle up, so no call waits on another session.
//!
//! Events (state, ticks, the end, errors, track changes, handovers) are made on the session's event thread,
//! which watches the playback every 50 ms. They are handed to a callback on that thread (never while
//! reelport holds a lock; the callback may call any function, rp_close included) or, with no callback,
//! queued for rp_next_event.

use crate::sys::*;
use crate::{clock, flags, media, player, sound, visual, Command, Shared, SoundCmd, Start};
use std::collections::{HashMap, VecDeque};
use std::ffi::{c_char, c_void, CStr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Once, OnceLock};
use std::thread::{JoinHandle, ThreadId};
use std::time::{Duration, Instant};

// ---- codes -------------------------------------------------------------------------------------------------------
pub const RP_OK: i32 = 0;
pub const RP_E_HANDLE: i32 = -1;
pub const RP_E_ARG: i32 = -2;
pub const RP_E_STATE: i32 = -3;
pub const RP_E_UNSUPPORTED: i32 = -4;
pub const RP_E_IO: i32 = -5;
pub const RP_E_TIMEOUT: i32 = -6;
pub const RP_E_BUFFER: i32 = -7;
pub const RP_E_DEVICE: i32 = -8;
pub const RP_E_CLOSED: i32 = -9;
pub const RP_E_NOT_FOUND: i32 = -10;
/// The file (or its video or sound) needs FFmpeg, and no FFmpeg path is set (rp_set_ffmpeg).
pub const RP_E_NEEDS_FFMPEG: i32 = -11;
/// (interface version 9) A web address can't be reached or read: no network, the server refused or failed, a
/// redirect loop, a connection lost for good.
pub const RP_E_NETWORK: i32 = -12;
/// (interface version 9) An https address whose certificate Windows doesn't trust: refused, with no way around it.
pub const RP_E_CERTIFICATE: i32 = -13;
/// (interface version 10) The address is a playlist (PLS, ASX, XSPF, an M3U of addresses), not a stream:
/// rp_read_list reads its entries, and the host plays them in turn.
pub const RP_E_PLAYLIST: i32 = -14;
/// (interface version 11) An RTSP camera asks for a user name and password: none was given (rp_set_credentials, or
/// user:password@ in the address), the one given was refused, or the camera takes only Basic (the password readable
/// on the network) and the host didn't say the user agreed to it. The error's text says which.
pub const RP_E_AUTH: i32 = -15;
/// (interface version 13) The disc's sectors are marked scrambled: refused (disc::dvd::PROTECTED says it).
pub const RP_E_PROTECTED: i32 = -16;

pub const RP_STATE_IDLE: i32 = 0;
pub const RP_STATE_OPENING: i32 = 1;
pub const RP_STATE_PLAYING: i32 = 2;
pub const RP_STATE_PAUSED: i32 = 3;
pub const RP_STATE_STOPPED: i32 = 4;
pub const RP_STATE_ENDED: i32 = 5;
pub const RP_STATE_ERROR: i32 = 6;
pub const RP_STATE_CLOSED: i32 = 7;

pub const RP_EVENT_STATE: i32 = 1;
pub const RP_EVENT_TICK: i32 = 2;
pub const RP_EVENT_EOF: i32 = 3;
pub const RP_EVENT_ERROR: i32 = 4;
pub const RP_EVENT_TRACKS: i32 = 5;
pub const RP_EVENT_HANDOVER: i32 = 6;
pub const RP_EVENT_DEVICE: i32 = 7;
pub const RP_EVENT_INPUT: i32 = 8;
/// (interface version 10) A radio stream's title changed (ICY StreamTitle, or a chained Ogg stream's next title):
/// text is the title (empty when the station cleared it), code is how many titles have come so far, a the position.
pub const RP_EVENT_METADATA: i32 = 9;

/// What an INPUT event is (its code), with RP_HOST_INPUT.
pub const RP_INPUT_KEY: i32 = 1;
pub const RP_INPUT_DOUBLE_CLICK: i32 = 2;
pub const RP_INPUT_MOUSE_MOVE: i32 = 3;
pub const RP_INPUT_WHEEL: i32 = 4;
pub const RP_INPUT_DROP: i32 = 5;
pub const RP_INPUT_FULLSCREEN: i32 = 6;
pub const RP_INPUT_MENU: i32 = 7;

pub const RP_TRACK_VIDEO: i32 = 1;
pub const RP_TRACK_SOUND: i32 = 2;
pub const RP_TRACK_SUBTITLE: i32 = 3;

/// Bumped when a call is added or changes.
pub const RP_API_VERSION: i32 = 19;

/// Mouse moves are sent at most this often (a moving mouse makes hundreds of them a second).
const MOVE_EVERY: Duration = Duration::from_millis(50);
/// In full screen the pointer hides after this long without moving over the picture.
const CURSOR_IDLE: Duration = Duration::from_millis(3000);
const CURSOR_TIMER: usize = 1;
/// A sound file's window before the host covers it: Windows' app theme, dark or light (0x00BBGGRR).
const SOUND_DARK: u32 = 0x001b_1818;
const SOUND_LIGHT: u32 = 0x00f8_f7f7;

const TICK: Duration = Duration::from_millis(250);
const WATCH: Duration = Duration::from_millis(50);
const MAX_EVENTS: usize = 1024;
pub const EVENT_TEXT: usize = 4096;
/// WM_COPYDATA's dwData for a handover: "RPH1".
const HANDOVER_TAG: usize = 0x5250_4831;
const MSG_FULLSCREEN: u32 = WM_APP + 2;
const MSG_OVERLAY: u32 = WM_APP + 3;
const MSG_TITLE: u32 = WM_APP + 4;
const CLASS_NAME: &str = "reelport-video";
const OVERLAY_CLASS: &str = "reelport-overlay";
const HANDOVER_CLASS: &str = "reelport-handover";
/// What the window calls say in a session whose pictures go to the host.
const NO_WINDOW: &str = "the pictures go to the host (RP_HOST_FRAMES): there is no window";

// ---- counts of live objects (leak checks) --------------------------------------------------------------------------
pub static LIVE_SESSIONS: AtomicUsize = AtomicUsize::new(0);
pub static LIVE_PLAYBACKS: AtomicUsize = AtomicUsize::new(0);
pub static LIVE_THREADS: AtomicUsize = AtomicUsize::new(0);
pub static LIVE_WINDOWS: AtomicUsize = AtomicUsize::new(0);
/// Commands lost over every playback so far (the storm test's control must make this grow).
pub static LOST_COMMANDS: AtomicU64 = AtomicU64::new(0);

/// Counts itself in a live-object count while it exists.
pub struct Live(&'static AtomicUsize);

impl Live {
    pub fn new(count: &'static AtomicUsize) -> Live {
        count.fetch_add(1, Ordering::AcqRel);
        Live(count)
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// A named thread, counted while it runs.
pub fn spawn(name: &str, f: Box<dyn FnOnce() + Send>) -> Option<JoinHandle<()>> {
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let _live = Live::new(&LIVE_THREADS);
            f()
        })
        .ok()
}

// ---- errors --------------------------------------------------------------------------------------------------------
thread_local! {
    static LAST_ERROR: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    static LAST_CODE: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
}

pub(crate) fn set_error(msg: &str) {
    let msg = crate::disc::dvd::plain(msg);
    LAST_ERROR.with(|l| *l.borrow_mut() = msg.to_string());
    LAST_CODE.with(|c| c.set(error_code(msg)));
}

/// The code an error event or a failed call gives for a reason: a web address's (RP_E_NETWORK, RP_E_NOT_FOUND,
/// RP_E_CERTIFICATE), RP_E_NEEDS_FFMPEG, else RP_E_IO.
pub fn error_code(text: &str) -> i32 {
    if let Some(c) = crate::net::code_of(text) {
        c
    } else if text.contains(crate::ffmpeg::NEEDED) {
        RP_E_NEEDS_FFMPEG
    } else {
        RP_E_IO
    }
}

/// Records why a call failed (for rp_last_error on this thread) and returns the code.
pub(crate) fn fail(code: i32, msg: &str) -> i32 {
    set_error(msg);
    LAST_CODE.with(|c| c.set(code));
    code
}

fn code_text(code: i32) -> &'static str {
    match code {
        RP_E_HANDLE => "not a live handle (closed, or never made)",
        RP_E_ARG => "an argument is out of range",
        RP_E_STATE => "not possible in the session's present state",
        RP_E_UNSUPPORTED => "not supported for this file or window",
        RP_E_IO => "the file can't be read",
        RP_E_TIMEOUT => "timed out",
        RP_E_BUFFER => "the buffer is too small",
        RP_E_DEVICE => "the device failed",
        RP_E_CLOSED => "the session is closing",
        RP_E_NOT_FOUND => "not found",
        RP_E_NEEDS_FFMPEG => "the file needs FFmpeg",
        RP_E_NETWORK => "the address can't be reached or read",
        RP_E_CERTIFICATE => "the site's certificate isn't trusted",
        RP_E_PLAYLIST => "the address is a playlist: read its entries",
        RP_E_AUTH => "the camera asks for a user name and password",
        RP_E_PROTECTED => crate::disc::dvd::PROTECTED,
        _ => "",
    }
}

// ---- events --------------------------------------------------------------------------------------------------------
/// An event as the C interface hands it out (`rp_event` in reelport.h).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct RpEvent {
    pub kind: i32,
    pub code: i32,
    pub a: f64,
    pub b: f64,
    /// UTF-8, NUL-terminated (cut at a character boundary to fit).
    pub text: [u8; EVENT_TEXT],
}

impl RpEvent {
    fn zeroed() -> RpEvent {
        RpEvent { kind: 0, code: 0, a: 0.0, b: 0.0, text: [0; EVENT_TEXT] }
    }
}

#[derive(Clone, Debug)]
struct Ev {
    kind: i32,
    code: i32,
    a: f64,
    b: f64,
    text: String,
}

impl Ev {
    fn write(&self, out: &mut RpEvent) {
        out.kind = self.kind;
        out.code = self.code;
        out.a = self.a;
        out.b = self.b;
        let mut n = self.text.len().min(EVENT_TEXT - 1);
        while !self.text.is_char_boundary(n) {
            n -= 1;
        }
        out.text[..n].copy_from_slice(&self.text.as_bytes()[..n]);
        out.text[n] = 0;
    }
}

pub type EventCallback = unsafe extern "C" fn(ctx: *mut c_void, ev: *const RpEvent);

struct Queue {
    items: VecDeque<Ev>,
    cb: Option<(EventCallback, usize)>,
    /// The callback is running on the event thread.
    busy: bool,
    closed: bool,
    dropped: u64,
    thread: Option<ThreadId>,
}

/// A session's events: a queue, and the callback they go to when one is set.
pub struct Events {
    q: Mutex<Queue>,
    cv: Condvar,
}

impl Events {
    fn new() -> Events {
        Events { q: Mutex::new(Queue { items: VecDeque::new(), cb: None, busy: false, closed: false, dropped: 0, thread: None }), cv: Condvar::new() }
    }

    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.q.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Queues an event (the playback threads' track, device and error events).
    pub fn emit(&self, kind: i32, code: i32, a: f64, b: f64, text: &str) {
        self.push(kind, code, a, b, text);
    }

    fn push(&self, kind: i32, code: i32, a: f64, b: f64, text: &str) {
        let mut q = self.lock();
        if q.closed {
            return;
        }
        if q.items.len() >= MAX_EVENTS {
            // the oldest tick goes first, else the oldest event
            let i = q.items.iter().position(|e| e.kind == RP_EVENT_TICK).unwrap_or(0);
            q.items.remove(i);
            q.dropped += 1;
        }
        q.items.push_back(Ev { kind, code, a, b, text: text.to_string() });
        drop(q);
        self.cv.notify_all();
    }

    /// Wakes the event thread (something changed).
    pub fn notify(&self) {
        self.cv.notify_all();
    }

    fn close(&self) {
        self.lock().closed = true;
        self.cv.notify_all();
    }

    fn on_event_thread(&self) -> bool {
        self.lock().thread == Some(std::thread::current().id())
    }
}

/// What the event thread last saw when nothing is loaded, and when it last sent a tick.
#[derive(Default)]
struct Watch {
    idle_state: i32,
    last_tick: Option<Instant>,
    /// The radio title last sent, and for which file (its Shared's address).
    title: Option<(usize, u64)>,
}

fn state_of(win: &Win, shared: Option<&Shared>) -> i32 {
    if win.closed() {
        return RP_STATE_CLOSED;
    }
    let Some(s) = shared else { return RP_STATE_IDLE };
    if s.error.lock().map(|e| e.is_some()).unwrap_or(false) {
        return RP_STATE_ERROR;
    }
    // a DVD's navigation going on: the next part opening, or the one played at its end (a still, a menu), plays on
    let held = s.nav && win.nav_hold.load(Ordering::Acquire);
    if !s.presented() {
        return if held && win.nav_shown.load(Ordering::Acquire) { RP_STATE_PLAYING } else { RP_STATE_OPENING };
    }
    let Ok(st) = s.stats.lock() else { return RP_STATE_ERROR };
    if st.stopped {
        RP_STATE_STOPPED
    } else if st.ended && held {
        RP_STATE_PLAYING
    } else if st.ended {
        RP_STATE_ENDED
    } else if st.paused {
        RP_STATE_PAUSED
    } else {
        RP_STATE_PLAYING
    }
}

fn times(shared: Option<&Shared>) -> (f64, f64) {
    shared.and_then(|s| s.stats.lock().ok().map(|st| (st.position, st.duration))).unwrap_or((0.0, 0.0))
}

/// The file's first picture or sound was out before anyone looked at its state (a short file on a busy PC), so its
/// opening is still to be told. `prev` is -1 until the first look; a DVD's next part goes on without one.
fn opened_unseen(prev: i32, st: i32, nav: bool) -> bool {
    prev == -1 && !nav && matches!(st, RP_STATE_PLAYING | RP_STATE_PAUSED | RP_STATE_ENDED | RP_STATE_STOPPED)
}

/// Sends the playback's state when it changed (with the end and an error), and the tracks once the file is
/// up. The playback threads call it after every update, so no state is missed however short; the event thread
/// calls it too (a closed window, a failure before the threads ran).
pub fn publish(s: &Shared) {
    let win = &s.win;
    if !win.current.lock().is_ok_and(|c| c.as_ref().is_some_and(|c| std::ptr::eq(Arc::as_ptr(c), s))) {
        // a file being replaced says nothing more
        return;
    }
    let st = state_of(win, Some(s));
    let prev = s.last_state.swap(st, Ordering::AcqRel);
    if prev != st && prev != RP_STATE_CLOSED {
        let (pos, dur) = times(Some(s));
        if opened_unseen(prev, st, s.nav) {
            s.events.push(RP_EVENT_STATE, RP_STATE_OPENING, 0.0, dur, "");
        }
        if st == RP_STATE_ERROR && !s.error_sent.swap(true, Ordering::AcqRel) {
            let text = s.error.lock().ok().and_then(|e| e.clone()).unwrap_or_default();
            let code = error_code(&text);
            s.events.push(RP_EVENT_ERROR, code, pos, dur, crate::disc::dvd::plain(&text));
        }
        s.events.push(RP_EVENT_STATE, st, pos, dur, "");
        if st == RP_STATE_ENDED {
            s.events.push(RP_EVENT_EOF, 0, pos, dur, "");
        }
    }
    if s.presented() && !s.tracks_sent.swap(true, Ordering::AcqRel) {
        let (pos, dur) = times(Some(s));
        s.events.push(RP_EVENT_TRACKS, 0, pos, dur, "");
    }
}

impl Watch {
    fn check(&mut self, win: &Win, ev: &Events) {
        let cur = win.shared();
        match &cur {
            Some(s) => publish(s),
            None => {
                let st = state_of(win, None);
                if st != self.idle_state {
                    ev.push(RP_EVENT_STATE, st, 0.0, 0.0, "");
                    self.idle_state = st;
                }
            }
        }
        if let Some(s) = cur.as_deref() {
            // a radio stream's new title (the ICY block or Ogg comments it came in were read by the network
            // thread or the sound thread; sent from here, at most 50 ms later)
            if let Some(r) = crate::net::station(&s.path) {
                let key = (s as *const Shared as usize, r.titles_seen);
                if r.titles_seen > 0 && self.title != Some(key) {
                    self.title = Some(key);
                    let (pos, _) = times(Some(s));
                    ev.push(RP_EVENT_METADATA, r.titles_seen.min(i32::MAX as u64) as i32, pos, 0.0, r.title.as_deref().unwrap_or(""));
                }
            }
        }
        let st = state_of(win, cur.as_deref());
        if st == RP_STATE_PLAYING && self.last_tick.is_none_or(|t| t.elapsed() >= TICK) {
            let (pos, dur) = times(cur.as_deref());
            ev.push(RP_EVENT_TICK, 0, pos, dur, "");
            self.last_tick = Some(Instant::now());
        }
    }
}

fn event_thread(win: Arc<Win>, ev: Arc<Events>) {
    ev.lock().thread = Some(std::thread::current().id());
    let mut watch = Watch { idle_state: -1, ..Default::default() };
    loop {
        // hand what is queued to the callback, outside the lock
        let (batch, cb) = {
            let mut q = ev.lock();
            match q.cb {
                Some(cb) if !q.items.is_empty() => {
                    q.busy = true;
                    (q.items.drain(..).collect::<Vec<_>>(), Some(cb))
                }
                _ => (Vec::new(), None),
            }
        };
        if let Some((f, ctx)) = cb {
            let mut out = RpEvent::zeroed();
            for (i, e) in batch.iter().enumerate() {
                // the callback may have been replaced, or the session closed, by the call before (from the
                // callback itself): then it is not called again, and what is left goes back to the queue
                let still = {
                    let mut q = ev.lock();
                    let same = !q.closed && q.cb.is_some_and(|(g, c)| g as usize == f as usize && c == ctx);
                    if !same {
                        for e in batch[i..].iter().rev() {
                            q.items.push_front(e.clone());
                        }
                        q.busy = false;
                    }
                    same
                };
                if !still {
                    break;
                }
                e.write(&mut out);
                // SAFETY: the host's callback with the context it gave; the event lives for the call
                unsafe { f(ctx as *mut c_void, &out) };
            }
            ev.lock().busy = false;
            ev.cv.notify_all();
        }
        watch.check(&win, &ev);
        let q = ev.lock();
        if q.closed {
            break;
        }
        if q.items.is_empty() || q.cb.is_none() {
            let _ = ev.cv.wait_timeout(q, WATCH);
        }
    }
}

// ---- the window ----------------------------------------------------------------------------------------------------
#[derive(Default)]
struct WinState {
    made: bool,
    closed: bool,
    /// rp_close came before the window existed.
    close_asked: bool,
}

/// A session's window: made on its own thread, which answers it whatever the host's threads are doing.
pub struct Win {
    pub hwnd: AtomicIsize,
    /// Until the window is destroyed (or could not be made).
    pub open: AtomicBool,
    st: Mutex<WinState>,
    cv: Condvar,
    /// The playback the window feeds (resizes, keys) and shows.
    pub current: Mutex<Option<Arc<Shared>>>,
    pub parent: isize,
    pub flags: u32,
    /// The child window's place in its parent (x, y, width, height), when the host gave one.
    rect: Option<(i32, i32, i32, i32)>,
    title: Mutex<String>,
    fullscreen: AtomicBool,
    saved: Mutex<Option<(isize, RECT)>>,
    overlay_rect: Mutex<Option<(i32, i32, i32, i32)>>,
    pub overlay: AtomicIsize,
    handover: AtomicIsize,
    events: Arc<Events>,
    /// The window thread's own input bookkeeping (only it touches this).
    input: Mutex<InputState>,
    /// RP_HOST_FRAMES: there is no window; the pictures go to the host through this (it outlives the files
    /// loaded, so the box and the frame numbers carry on).
    pub(crate) frames: Option<Arc<crate::render::FrameOut>>,
    /// A DVD's navigation drives the parts played: while it goes on, a part's end (and a later part's opening)
    /// reads as playing; `nav_shown`: a part has shown a picture.
    pub nav_hold: AtomicBool,
    pub nav_shown: AtomicBool,
    _live: Live,
}

/// Where the mouse was last seen and sent, and whether the pointer is hidden (full screen, idle).
struct InputState {
    seen: (i32, i32),
    moved: Instant,
    sent: Option<Instant>,
    cursor_hidden: bool,
}

impl Win {
    /// What the window shows is drawn anew, its ground too.
    pub fn repaint(&self) {
        #[cfg(windows)]
        unsafe {
            InvalidateRect(self.hwnd.load(Ordering::Acquire), std::ptr::null(), 1);
        }
    }

    fn new(parent: isize, flags: u32, rect: Option<(i32, i32, i32, i32)>, events: Arc<Events>) -> Win {
        Win {
            hwnd: AtomicIsize::new(0),
            open: AtomicBool::new(true),
            st: Mutex::new(WinState::default()),
            cv: Condvar::new(),
            current: Mutex::new(None),
            parent,
            flags,
            rect,
            title: Mutex::new("reelport".into()),
            fullscreen: AtomicBool::new(false),
            saved: Mutex::new(None),
            overlay_rect: Mutex::new(None),
            overlay: AtomicIsize::new(0),
            handover: AtomicIsize::new(0),
            events,
            input: Mutex::new(InputState { seen: (i32::MIN, i32::MIN), moved: Instant::now(), sent: None, cursor_hidden: false }),
            frames: (flags & flags::HOST_FRAMES != 0).then(|| {
                let (w, h) = rect.map_or((0, 0), |r| (r.2.max(0) as u32, r.3.max(0) as u32));
                Arc::new(crate::render::FrameOut::new((w, h)))
            }),
            nav_hold: AtomicBool::new(false),
            nav_shown: AtomicBool::new(false),
            _live: Live::new(&LIVE_WINDOWS),
        }
    }

    /// RP_HOST_FRAMES: no window will be made; the playback goes on without one.
    fn set_hosted(&self) {
        let cur = self.current.lock().unwrap_or_else(|e| e.into_inner());
        self.lock_st().made = true;
        self.cv.notify_all();
        if let Some(s) = cur.as_ref() {
            s.set_window(0);
            s.set_shown();
        }
    }

    fn hosted(&self) -> bool {
        self.frames.is_some()
    }

    fn host_input(&self) -> bool {
        self.flags & flags::HOST_INPUT != 0
    }

    /// An INPUT event for the host (nothing without RP_HOST_INPUT).
    fn input_event(&self, code: i32, a: f64, b: f64, text: &str) {
        if self.host_input() {
            self.events.push(RP_EVENT_INPUT, code, a, b, text);
        }
    }

    fn lock_input(&self) -> MutexGuard<'_, InputState> {
        self.input.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_st(&self) -> MutexGuard<'_, WinState> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn shared(&self) -> Option<Arc<Shared>> {
        self.current.lock().ok().and_then(|c| c.clone())
    }

    fn closed(&self) -> bool {
        self.lock_st().closed
    }

    /// The window thread made the window (0: it could not).
    fn set_made(&self, hwnd: HWND) {
        let cur = self.current.lock().unwrap_or_else(|e| e.into_inner());
        self.hwnd.store(hwnd, Ordering::Release);
        if hwnd == 0 {
            self.open.store(false, Ordering::Release);
        }
        {
            let mut st = self.lock_st();
            st.made = true;
            st.closed |= hwnd == 0;
        }
        self.cv.notify_all();
        if let Some(s) = cur.as_ref() {
            s.set_window(hwnd);
        }
    }

    fn set_destroyed(&self) {
        self.open.store(false, Ordering::Release);
        self.lock_st().closed = true;
        self.cv.notify_all();
        if let Some(s) = self.shared() {
            s.close();
        }
        self.events.notify();
    }

    /// Makes `shared` the playback the window shows.
    fn attach(&self, shared: &Arc<Shared>) {
        let mut cur = self.current.lock().unwrap_or_else(|e| e.into_inner());
        *cur = Some(shared.clone());
        let st = self.lock_st();
        if st.made {
            let hwnd = if st.closed { 0 } else { self.hwnd.load(Ordering::Acquire) };
            shared.set_window(hwnd);
            if hwnd != 0 || (self.hosted() && !st.closed) {
                shared.set_shown();
            }
        }
    }

    fn detach(&self) -> Option<Arc<Shared>> {
        self.current.lock().ok().and_then(|mut c| c.take())
    }

    /// Waits up to `d` for the window to be made; its handle (0 when there is none).
    fn wait_made(&self, d: Duration) -> HWND {
        let st = self.lock_st();
        let _ = self.cv.wait_timeout_while(st, d, |s| !s.made).unwrap_or_else(|e| e.into_inner());
        self.hwnd.load(Ordering::Acquire)
    }

    /// Waits up to `d` for the window to close; true once it has.
    fn wait_closed(&self, d: Duration) -> bool {
        let st = self.lock_st();
        let (st, _) = self.cv.wait_timeout_while(st, d, |s| !s.closed).unwrap_or_else(|e| e.into_inner());
        st.closed
    }

    fn post(&self, msg: u32, w: usize) {
        let hwnd = self.hwnd.load(Ordering::Acquire);
        if hwnd != 0 && self.open.load(Ordering::Acquire) {
            // SAFETY: posting to the window this session made; a destroyed window drops the message
            unsafe { PostMessageW(hwnd, msg, w, 0) };
        }
    }

    /// Asks the window thread to destroy the window (at once, or as soon as the window is made).
    fn close(&self) {
        let made = {
            let mut st = self.lock_st();
            st.close_asked = true;
            st.made
        };
        if self.hosted() {
            // no window to destroy: closed now
            self.set_destroyed();
        } else if made {
            self.post(WM_CLOSE, 0);
        }
    }

    fn set_title(&self, title: &str) {
        if let Ok(mut t) = self.title.lock() {
            *t = title.to_string();
        }
        self.post(MSG_TITLE, 0);
    }

    fn top_level(&self) -> bool {
        self.parent == 0
    }
}

static CLASSES: Once = Once::new();

unsafe fn register_classes(instance: isize) {
    CLASSES.call_once(|| {
        // the video window takes the program's own icon (its first icon group), when it has one
        let (big, small) = program_icons(instance);
        for (name, proc_) in [(CLASS_NAME, wndproc as unsafe extern "system" fn(HWND, u32, usize, isize) -> isize), (OVERLAY_CLASS, DefWindowProcW), (HANDOVER_CLASS, handover_proc)] {
            let class = wide(name);
            let video = name == CLASS_NAME;
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW | if video { CS_DBLCLKS } else { 0 },
                lpfnWndProc: proc_,
                cbClsExtra: 0,
                cbWndExtra: 0,
                hInstance: instance,
                hIcon: if video { big } else { 0 },
                hCursor: LoadCursorW(0, IDC_ARROW),
                hbrBackground: GetStockObject(BLACK_BRUSH),
                lpszMenuName: std::ptr::null(),
                lpszClassName: class.as_ptr(),
                hIconSm: if video { small } else { 0 },
            };
            RegisterClassExW(&wc);
        }
    });
}

/// The first icon group of the program (the .exe), large and small; 0 where there is none.
unsafe fn program_icons(instance: isize) -> (isize, isize) {
    /// The first resource name: an integer id, or a copied string.
    enum Name {
        None,
        Id(usize),
        Text(Vec<u16>),
    }
    unsafe extern "system" fn first(_module: isize, _kind: *const u16, name: *const u16, out: isize) -> i32 {
        let out = &mut *(out as *mut Name);
        if (name as usize) >> 16 == 0 {
            *out = Name::Id(name as usize);
        } else {
            let mut n = 0;
            while *name.add(n) != 0 && n < 256 {
                n += 1;
            }
            let mut v = std::slice::from_raw_parts(name, n).to_vec();
            v.push(0);
            *out = Name::Text(v);
        }
        0 // the first is enough
    }
    let mut found = Name::None;
    EnumResourceNamesW(instance, RT_GROUP_ICON as *const u16, first, &mut found as *mut Name as isize);
    let name: *const u16 = match &found {
        Name::None => return (0, 0),
        Name::Id(id) => *id as *const u16,
        Name::Text(v) => v.as_ptr(),
    };
    let big = LoadImageW(instance, name, IMAGE_ICON, GetSystemMetrics(SM_CXICON), GetSystemMetrics(SM_CYICON), 0);
    let small = LoadImageW(instance, name, IMAGE_ICON, GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON), 0);
    (big, small)
}

/// Whether Windows' apps are set to the dark theme (Settings, Personalisation, Colours).
pub(crate) fn apps_dark() -> bool {
    let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");
    let value = wide("AppsUseLightTheme");
    let mut data = 1u32;
    let mut size = 4u32;
    // SAFETY: a DWORD read into a local
    let r = unsafe { RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), value.as_ptr(), RRF_RT_REG_DWORD, std::ptr::null_mut(), (&mut data as *mut u32).cast(), &mut size) };
    r == 0 && data == 0
}

/// The title bar follows the app theme (DWM's dark mode attribute; nothing on Windows that lacks it).
unsafe fn theme_title_bar(hwnd: HWND) {
    type SetAttribute = unsafe extern "system" fn(HWND, u32, *const c_void, u32) -> i32;
    static DWM: OnceLock<usize> = OnceLock::new();
    let f = *DWM.get_or_init(|| {
        let m = LoadLibraryW(wide("dwmapi.dll").as_ptr());
        if m == 0 { 0 } else { GetProcAddress(m, c"DwmSetWindowAttribute".as_ptr().cast()) as usize }
    });
    if f != 0 {
        let f: SetAttribute = std::mem::transmute(f);
        let on: i32 = apps_dark() as i32;
        f(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, (&on as *const i32).cast(), 4);
    }
}

/// The files dropped on the window, in order (shell32 is loaded on the first drop only).
unsafe fn dropped_files(drop: isize) -> Vec<String> {
    type Query = unsafe extern "system" fn(isize, u32, *mut u16, u32) -> u32;
    type Finish = unsafe extern "system" fn(isize);
    static SHELL: OnceLock<(usize, usize)> = OnceLock::new();
    let (q, fin) = *SHELL.get_or_init(|| {
        let m = LoadLibraryW(wide("shell32.dll").as_ptr());
        if m == 0 {
            return (0, 0);
        }
        (GetProcAddress(m, c"DragQueryFileW".as_ptr().cast()) as usize, GetProcAddress(m, c"DragFinish".as_ptr().cast()) as usize)
    });
    let mut out = Vec::new();
    if q != 0 {
        let q: Query = std::mem::transmute(q);
        let n = q(drop, u32::MAX, std::ptr::null_mut(), 0);
        for i in 0..n.min(4096) {
            let len = q(drop, i, std::ptr::null_mut(), 0);
            let mut buf = vec![0u16; len as usize + 1];
            let got = q(drop, i, buf.as_mut_ptr(), len + 1);
            out.push(String::from_utf16_lossy(&buf[..got as usize]));
        }
    }
    if fin != 0 {
        let fin: Finish = std::mem::transmute(fin);
        fin(drop);
    }
    out
}

/// Shift 1, Ctrl 2, Alt 4: the modifier keys held now.
unsafe fn modifiers() -> f64 {
    let held = |k| (GetKeyState(k) as u16 & 0x8000) != 0;
    (held(VK_SHIFT) as u32 | (held(VK_CONTROL) as u32) << 1 | (held(VK_MENU) as u32) << 2) as f64
}

/// Client coordinates packed in a mouse message's lParam (signed 16-bit each).
fn point_of(l: isize) -> (i32, i32) {
    ((l & 0xffff) as u16 as i16 as i32, ((l >> 16) & 0xffff) as u16 as i16 as i32)
}

/// Hides or shows the pointer over the window (full screen, idle).
unsafe fn set_cursor_hidden(win: &Win, hwnd: HWND, hidden: bool) {
    let was = std::mem::replace(&mut win.lock_input().cursor_hidden, hidden);
    if was == hidden {
        return;
    }
    let mut p = POINT::default();
    if GetCursorPos(&mut p) != 0 && WindowFromPoint(p) == hwnd {
        SetCursor(if hidden { 0 } else { LoadCursorW(0, IDC_ARROW) });
    }
}

/// Puts the overlay window over its rectangle of the video window (client coordinates), or hides it.
unsafe fn place_overlay(win: &Win, hwnd: HWND) {
    let want = win.overlay_rect.lock().ok().and_then(|r| *r).filter(|r| r.2 > 0 && r.3 > 0);
    let mut ov = win.overlay.load(Ordering::Acquire);
    let Some((x, y, w, h)) = want else {
        if ov != 0 {
            ShowWindow(ov, SW_HIDE);
        }
        return;
    };
    if ov == 0 {
        let owner = GetAncestor(hwnd, GA_ROOT);
        let instance = GetModuleHandleW(std::ptr::null());
        ov = CreateWindowExW(WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE, wide(OVERLAY_CLASS).as_ptr(), wide("reelport overlay").as_ptr(), WS_POPUP, 0, 0, 1, 1, owner, 0, instance, std::ptr::null_mut());
        if ov == 0 {
            return;
        }
        win.overlay.store(ov, Ordering::Release);
    }
    let mut p = [x, y];
    ClientToScreen(hwnd, &mut p);
    let show = if win.flags & flags::HIDDEN == 0 { SWP_SHOWWINDOW } else { 0 };
    SetWindowPos(ov, HWND_TOP, p[0], p[1], w, h, SWP_NOACTIVATE | show);
}

unsafe fn apply_fullscreen(win: &Win, hwnd: HWND, on: bool) {
    if !win.top_level() {
        return;
    }
    let mut saved = win.saved.lock().unwrap_or_else(|e| e.into_inner());
    let visible = if win.flags & flags::HIDDEN == 0 { WS_VISIBLE } else { 0 };
    if on != saved.is_some() {
        win.input_event(RP_INPUT_FULLSCREEN, on as i32 as f64, 0.0, "");
        if on {
            win.lock_input().moved = Instant::now();
            SetTimer(hwnd, CURSOR_TIMER, 500, std::ptr::null());
        } else {
            KillTimer(hwnd, CURSOR_TIMER);
            set_cursor_hidden(win, hwnd, false);
        }
    }
    if on && saved.is_none() {
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        let mut r = RECT::default();
        GetWindowRect(hwnd, &mut r);
        *saved = Some((style, r));
        let mut mi = MONITORINFO { size: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut mi);
        SetWindowLongPtrW(hwnd, GWL_STYLE, ((style as u32 & !WS_OVERLAPPEDWINDOW) | WS_POPUP | visible) as isize);
        let m = mi.monitor;
        SetWindowPos(hwnd, HWND_TOP, m.left, m.top, m.right - m.left, m.bottom - m.top, SWP_FRAMECHANGED | SWP_NOOWNERZORDER);
    } else if !on {
        if let Some((style, r)) = saved.take() {
            SetWindowLongPtrW(hwnd, GWL_STYLE, style);
            SetWindowPos(hwnd, 0, r.left, r.top, r.right - r.left, r.bottom - r.top, SWP_FRAMECHANGED | SWP_NOZORDER | SWP_NOOWNERZORDER);
        }
    }
    drop(saved);
    place_overlay(win, hwnd);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: usize, l: isize) -> isize {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Win;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, w, l);
    }
    let win = &*ptr;
    match msg {
        WM_SIZE => {
            let (cw, ch) = ((l & 0xffff) as u32, ((l >> 16) & 0xffff) as u32);
            if let Some(s) = win.shared() {
                s.resize(cw, ch);
            }
            place_overlay(win, hwnd);
            0
        }
        WM_MOVE => {
            place_overlay(win, hwnd);
            0
        }
        WM_ERASEBKGND => {
            match win.shared() {
                // a sound file has no picture: its window is the app theme's grey, never black
                Some(s) if s.sound_only() => {
                    let mut r = RECT::default();
                    GetClientRect(hwnd, &mut r);
                    let brush = CreateSolidBrush(if apps_dark() { SOUND_DARK } else { SOUND_LIGHT });
                    FillRect(w as isize, &r, brush);
                    DeleteObject(brush);
                    1
                }
                Some(s) if s.presented() => 1,
                _ => DefWindowProcW(hwnd, msg, w, l),
            }
        }
        WM_KEYDOWN if w == VK_ESCAPE && win.top_level() && (win.fullscreen.load(Ordering::Acquire) || !win.host_input()) => {
            if win.fullscreen.swap(false, Ordering::AcqRel) {
                apply_fullscreen(win, hwnd, false);
            } else {
                if let Some(s) = win.shared() {
                    s.mark("esc");
                }
                PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
            0
        }
        WM_KEYDOWN if w == VK_SPACE && win.top_level() => {
            // a held Space toggles once, not on every repeat
            if (l >> 30) & 1 == 0 {
                if let Some(s) = win.shared() {
                    s.mark("space");
                    s.command(Command::Toggle);
                }
            }
            0
        }
        WM_KEYDOWN | WM_SYSKEYDOWN if win.host_input() => {
            win.input_event(RP_INPUT_KEY, w as f64, modifiers(), "");
            if msg == WM_SYSKEYDOWN {
                DefWindowProcW(hwnd, msg, w, l) // Alt+F4 and the window menu still work
            } else {
                0
            }
        }
        WM_LBUTTONDBLCLK if win.host_input() => {
            let (x, y) = point_of(l);
            win.input_event(RP_INPUT_DOUBLE_CLICK, x as f64, y as f64, "");
            0
        }
        WM_MOUSEMOVE => {
            let p = point_of(l);
            let now = Instant::now();
            let (send, was_hidden) = {
                let mut st = win.lock_input();
                if st.seen == p {
                    // Windows also sends a move when a window appears under a still mouse
                    (false, false)
                } else {
                    st.seen = p;
                    st.moved = now;
                    let send = st.sent.is_none_or(|t| now.duration_since(t) >= MOVE_EVERY);
                    if send {
                        st.sent = Some(now);
                    }
                    (send, st.cursor_hidden)
                }
            };
            if was_hidden {
                set_cursor_hidden(win, hwnd, false);
            }
            if send {
                win.input_event(RP_INPUT_MOUSE_MOVE, p.0 as f64, p.1 as f64, "");
            }
            0
        }
        WM_MOUSEWHEEL if win.host_input() => {
            let delta = ((w >> 16) & 0xffff) as u16 as i16;
            win.input_event(RP_INPUT_WHEEL, delta as f64 / 120.0, modifiers(), "");
            0
        }
        WM_CONTEXTMENU if win.host_input() => {
            let (x, y) = point_of(l);
            win.input_event(RP_INPUT_MENU, x as f64, y as f64, "");
            0
        }
        WM_DROPFILES => {
            for path in dropped_files(w as isize) {
                win.input_event(RP_INPUT_DROP, 0.0, 0.0, &path);
            }
            0
        }
        WM_SETCURSOR if (l & 0xffff) == HTCLIENT && win.lock_input().cursor_hidden => {
            SetCursor(0);
            1
        }
        WM_TIMER if w == CURSOR_TIMER => {
            let idle = win.lock_input().moved.elapsed() >= CURSOR_IDLE;
            if idle && win.fullscreen.load(Ordering::Acquire) {
                set_cursor_hidden(win, hwnd, true);
            }
            0
        }
        WM_SETTINGCHANGE => {
            // the app theme changed: the title bar and a sound file's grey follow it
            if l != 0 && win.top_level() {
                let mut n = 0;
                let p = l as *const u16;
                while *p.add(n) != 0 && n < 64 {
                    n += 1;
                }
                if String::from_utf16_lossy(std::slice::from_raw_parts(p, n)) == "ImmersiveColorSet" {
                    theme_title_bar(hwnd);
                    InvalidateRect(hwnd, std::ptr::null(), 1);
                }
            }
            DefWindowProcW(hwnd, msg, w, l)
        }
        crate::render::MSG_SHOW => {
            if win.flags & flags::HIDDEN == 0 {
                ShowWindow(hwnd, SW_SHOW);
            }
            if let Some(s) = win.shared() {
                s.mark("window shown");
                s.set_shown();
            }
            0
        }
        MSG_FULLSCREEN => {
            apply_fullscreen(win, hwnd, w != 0);
            0
        }
        MSG_OVERLAY => {
            place_overlay(win, hwnd);
            0
        }
        MSG_TITLE => {
            let t = win.title.lock().map(|t| t.clone()).unwrap_or_default();
            SetWindowTextW(hwnd, wide(&t).as_ptr());
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            if let Some(s) = win.shared() {
                s.mark("window closed");
            }
            crate::droptarget::revoke(hwnd);
            let ov = win.overlay.swap(0, Ordering::AcqRel);
            if ov != 0 {
                DestroyWindow(ov);
            }
            win.set_destroyed();
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

/// The message-only window that takes handovers (WM_COPYDATA with a UTF-16 path).
unsafe extern "system" fn handover_proc(hwnd: HWND, msg: u32, w: usize, l: isize) -> isize {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Win;
    if msg == WM_COPYDATA && !ptr.is_null() && l != 0 {
        let cds = &*(l as *const COPYDATASTRUCT);
        if cds.data == HANDOVER_TAG && !cds.ptr.is_null() && cds.len.is_multiple_of(2) && cds.len <= 65536 {
            let units = std::slice::from_raw_parts(cds.ptr as *const u16, cds.len as usize / 2);
            let end = units.iter().position(|&u| u == 0).unwrap_or(units.len());
            let path = String::from_utf16_lossy(&units[..end]);
            (*ptr).events.push(RP_EVENT_HANDOVER, 0, 0.0, 0.0, &path);
            return 1;
        }
        return 0;
    }
    DefWindowProcW(hwnd, msg, w, l)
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

fn window_thread(win: Arc<Win>) {
    let f = win.flags;
    // SAFETY: plain Win32 calls; the windows' user data points at `win`, which this thread keeps alive until the
    // window is destroyed (WM_DESTROY clears the pointer) and the handover window with it
    unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        if f & flags::WINDOW_AFTER_DEVICE != 0 {
            if let Some(s) = win.shared() {
                if s.wait_device() {
                    win.set_made(0);
                    return;
                }
            }
        }
        let instance = GetModuleHandleW(std::ptr::null());
        register_classes(instance);
        let class = wide(CLASS_NAME);
        let title = win.title.lock().map(|t| t.clone()).unwrap_or_default();
        let hidden = f & flags::HIDDEN != 0;
        let redirect = if f & flags::NO_REDIRECTION != 0 { WS_EX_NOREDIRECTIONBITMAP } else { 0 };
        let redirect = redirect | if f & flags::HOST_INPUT != 0 { WS_EX_ACCEPTFILES } else { 0 };
        let hwnd = if win.parent != 0 {
            let style = WS_CHILD | WS_CLIPSIBLINGS | WS_CLIPCHILDREN | if hidden { 0 } else { WS_VISIBLE };
            let (x, y, w, h) = win.rect.unwrap_or_else(|| {
                let mut r = RECT::default();
                GetClientRect(win.parent, &mut r);
                (0, 0, r.right - r.left, r.bottom - r.top)
            });
            CreateWindowExW(redirect, class.as_ptr(), wide(&title).as_ptr(), style, x, y, w.max(1), h.max(1), win.parent, 0, instance, std::ptr::null_mut())
        } else {
            let style = WS_OVERLAPPEDWINDOW;
            let ex = WS_EX_APPWINDOW | redirect;
            let (x, y, w, h) = placement(style, ex);
            CreateWindowExW(ex, class.as_ptr(), wide(&title).as_ptr(), style, x, y, w, h, 0, 0, instance, std::ptr::null_mut())
        };
        if hwnd == 0 {
            if let Some(s) = win.shared() {
                s.mark("window failed");
            }
            win.set_made(0);
            return;
        }
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Arc::as_ptr(&win) as isize);
        if win.parent == 0 {
            theme_title_bar(hwnd);
        }
        if f & flags::HOST_INPUT != 0 {
            // files from Explorer and links from a browser (OLE); where OLE can't start, WM_DROPFILES takes files
            let w = Arc::downgrade(&win);
            crate::droptarget::register(
                hwnd,
                Box::new(move |items| {
                    if let Some(win) = w.upgrade() {
                        for i in items {
                            win.input_event(RP_INPUT_DROP, 0.0, 0.0, &i);
                        }
                    }
                }),
            );
        }
        let mut handover = 0;
        if f & flags::ACCEPT_HANDOVER != 0 {
            handover = CreateWindowExW(0, wide(HANDOVER_CLASS).as_ptr(), std::ptr::null(), 0, 0, 0, 0, 0, HWND_MESSAGE, 0, instance, std::ptr::null_mut());
            if handover != 0 {
                SetWindowLongPtrW(handover, GWLP_USERDATA, Arc::as_ptr(&win) as isize);
                win.handover.store(handover, Ordering::Release);
            }
        }
        if let Some(s) = win.shared() {
            s.mark("window created");
        }
        win.set_made(hwnd);
        let close_asked = win.lock_st().close_asked;
        if close_asked {
            // rp_close came before the window existed
            DestroyWindow(hwnd);
        } else if win.parent != 0 || f & flags::SHOW_AFTER_PRESENT == 0 {
            if win.parent == 0 && !hidden {
                ShowWindow(hwnd, SW_SHOW);
            }
            if let Some(s) = win.shared() {
                s.mark("window shown");
                s.set_shown();
            }
        }
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, 0, 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if handover != 0 {
            SetWindowLongPtrW(handover, GWLP_USERDATA, 0);
            DestroyWindow(handover);
        }
    }
}

// ---- sessions --------------------------------------------------------------------------------------------------------
pub struct Session {
    pub win: Arc<Win>,
    pub events: Arc<Events>,
    flags: u32,
    playback: Mutex<Vec<JoinHandle<()>>>,
    window_thread: Mutex<Option<JoinHandle<()>>>,
    event_thread: Mutex<Option<JoinHandle<()>>>,
    /// Serialises loads and the close.
    load_lock: Mutex<()>,
    /// What the next file starts with (speed, equalizer, volume, mute; the sound output).
    controls: Mutex<sound::Controls>,
    device: Mutex<Option<String>>,
    media: Mutex<Option<(PathBuf, Arc<media::Media>)>>,
    /// An RTSP camera's credentials for the loads that follow (rp_set_credentials); in memory only.
    credentials: Mutex<Option<Arc<crate::rtsp::Credentials>>>,
    /// The visualizer (rp_visual_attach) and its drawing thread.
    visual: Mutex<Option<(Arc<visual::Ctl>, JoinHandle<()>)>>,
    /// The last chapter call's target and when: a previous or next asked before the position has caught up counts
    /// from there.
    chapter_jump: Mutex<Option<(f64, Instant)>>,
    /// A DVD opened as a whole: its navigation (dvdnav.rs).
    dvd: Mutex<Option<Arc<dvdnav::DvdNav>>>,
    /// The disc whose title or playlist is loaded, as read (disc_title): kept until another file is loaded.
    disc: Mutex<Option<HeldDisc>>,
    /// The session itself (for the navigation's thread).
    me: OnceLock<std::sync::Weak<Session>>,
    closed: AtomicBool,
    _live: Live,
}

mod dvdnav;

fn registry() -> &'static Mutex<HashMap<u64, Arc<Session>>> {
    static R: OnceLock<Mutex<HashMap<u64, Arc<Session>>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// A new handle number (sessions and discs share the sequence, so one is never taken for the other).
pub(crate) fn next_id() -> u64 {
    NEXT_ID.fetch_add(1, Ordering::AcqRel)
}

fn lookup(h: *mut c_void) -> Result<Arc<Session>, i32> {
    let id = h as usize as u64;
    let s = registry().lock().unwrap_or_else(|e| e.into_inner()).get(&id).cloned();
    s.ok_or_else(|| fail(RP_E_HANDLE, code_text(RP_E_HANDLE)))
}

/// Options for rp_open (`rp_options` in reelport.h).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct RpOptions {
    /// sizeof(rp_options): fields past it are taken as their defaults.
    pub size: u32,
    pub flags: u32,
    /// The host window to make the video window a child of (0: a window of its own).
    pub parent: isize,
    /// The child window's place in the parent's client area (width or height 0: all of it).
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    /// Seconds to start from.
    pub start: f64,
    /// Tracks to play (0: the first the file has).
    pub video_track: i64,
    pub sound_track: i64,
    /// 0 to 2 (1 is the file's own level); outside that: 1.
    pub volume: f64,
    /// 0.25 to 4; 0: 1.
    pub speed: f64,
}

impl Default for RpOptions {
    fn default() -> RpOptions {
        RpOptions { size: std::mem::size_of::<RpOptions>() as u32, flags: 0, parent: 0, x: 0, y: 0, width: 0, height: 0, start: 0.0, video_track: 0, sound_track: 0, volume: 1.0, speed: 1.0 }
    }
}

impl RpOptions {
    /// The options a host passed, fields it did not have taken as their defaults.
    unsafe fn from_host(p: *const RpOptions) -> RpOptions {
        let mut o = RpOptions::default();
        if p.is_null() {
            return o;
        }
        let n = ((*p).size as usize).min(std::mem::size_of::<RpOptions>());
        std::ptr::copy_nonoverlapping(p as *const u8, &mut o as *mut RpOptions as *mut u8, n);
        let d = RpOptions::default();
        let has = |off: usize, len: usize| off + len <= n;
        if !has(std::mem::offset_of!(RpOptions, volume), 8) || !(0.0..=2.0).contains(&o.volume) {
            o.volume = d.volume;
        }
        if !has(std::mem::offset_of!(RpOptions, speed), 8) || o.speed == 0.0 {
            o.speed = d.speed;
        }
        o
    }
}

fn track_choice(v: i64) -> Option<u64> {
    (v > 0).then_some(v as u64)
}

/// A disc read for a session: kept while the session plays it, so the opens that follow (the check here, the sound
/// check, the loader's, a title switch) find it read (dvd_of and bluray_of keep a disc only while something holds it).
type HeldDisc = Arc<dyn std::any::Any + Send + Sync>;

/// A DVD's path made the title path it plays (the default title when none is named), the title opened once to check
/// it is there and may be played (refused discs: RP_E_PROTECTED), and the disc as read; None for a path that is no
/// DVD.
fn disc_title(p: &Path) -> Result<Option<(PathBuf, HeldDisc)>, (i32, String)> {
    let code = |e: String| (crate::net::code_of(&e).unwrap_or(if e.contains("has no title") || e.contains("has no playlist") { RP_E_NOT_FOUND } else { RP_E_IO }), e);
    if crate::disc::bd::is_bluray(p) {
        // a Blu-ray: the playlist its first play reaches (a BD-J disc: its main feature), else the one named; the
        // disc is read once (bluray_of), then found by resolve, open_reader and the loader
        let d = crate::disc::bd::bluray_of(p).map_err(code)?;
        let t = crate::disc::bd::resolve(p).map_err(code)?;
        crate::disc::bd::open_reader(&t).map_err(code)?;
        return Ok(Some((t, d)));
    }
    if !crate::disc::dvd::is_disc(p) {
        return Ok(None);
    }
    let d = crate::disc::dvd::dvd_of(p).map_err(code)?;
    let t = crate::disc::dvd::resolve(p).map_err(code)?;
    crate::disc::dvd::open_reader(&t).map_err(code)?;
    Ok(Some((t, d)))
}

impl Session {
    /// Makes a session and its window; plays `path` if there is one.
    fn open(path: Option<PathBuf>, o: &RpOptions) -> Result<Arc<Session>, (i32, String)> {
        // Mac and Linux: there is no window of reelport's own, every session's pictures are the host's
        let o = &RpOptions { flags: o.flags | if cfg!(windows) { 0 } else { flags::HOST_FRAMES }, ..*o };
        // a DVD named as a whole: its navigation decides the first part
        let mut nav = None;
        let mut held = None;
        let path = match path {
            Some(p) if dvdnav::navigable(&p) => {
                let (n, first) = dvdnav::DvdNav::begin(&p, o.flags)?;
                let path = first.path.clone();
                nav = Some((n, first));
                Some(path)
            }
            Some(p) => Some(match disc_title(&p)? {
                Some((t, d)) => {
                    held = Some(d);
                    t
                }
                None => p,
            }),
            None => None,
        };
        if !o.start.is_finite() || o.start < 0.0 {
            return Err((RP_E_ARG, "the start time is not a time".into()));
        }
        if !(sound::stretch::MIN_SPEED..=sound::stretch::MAX_SPEED).contains(&o.speed) {
            return Err((RP_E_ARG, format!("speed {} is outside 0.25 to 4", o.speed)));
        }
        if let Some(p) = &path {
            if let Some(u) = crate::net::url_of(p) {
                // an address is read on the playback's threads; here only its form is checked
                crate::net::Target::parse(u).map_err(|e| (RP_E_ARG, e))?;
            } else if crate::tslive::is_udp(&p.to_string_lossy()) {
                crate::tslive::udp_target(&p.to_string_lossy()).map_err(|e| (RP_E_ARG, e))?;
            } else if crate::rtsp::is_rtsp(&p.to_string_lossy()) {
                crate::rtsp::Url::parse(&p.to_string_lossy()).map_err(|e| (if e == crate::rtsp::RTSPS { RP_E_UNSUPPORTED } else { RP_E_ARG }, e))?;
            } else if crate::disc::is_disc(p) {
                // checked by disc_title
            } else if let Err(e) = std::fs::metadata(p) {
                return Err((RP_E_IO, format!("can't open {}: {e}", p.display())));
            }
        }
        let events = Arc::new(Events::new());
        let rect = (o.width > 0 && o.height > 0).then_some((o.x, o.y, o.width, o.height));
        let win = Arc::new(Win::new(o.parent, o.flags, rect, events.clone()));
        let controls = sound::Controls { speed: sound::stretch::round_speed(o.speed).unwrap_or(1.0), volume: o.volume, mute: o.flags & flags::START_MUTED != 0, ..Default::default() };
        let s = Arc::new(Session {
            win: win.clone(),
            events: events.clone(),
            flags: o.flags,
            playback: Mutex::new(Vec::new()),
            window_thread: Mutex::new(None),
            event_thread: Mutex::new(None),
            load_lock: Mutex::new(()),
            controls: Mutex::new(controls),
            device: Mutex::new(None),
            media: Mutex::new(None),
            credentials: Mutex::new(None),
            visual: Mutex::new(None),
            chapter_jump: Mutex::new(None),
            dvd: Mutex::new(None),
            disc: Mutex::new(held),
            me: OnceLock::new(),
            closed: AtomicBool::new(false),
            _live: Live::new(&LIVE_SESSIONS),
        });
        let _ = s.me.set(Arc::downgrade(&s));
        // the playback threads first: the graphics device is the long pole
        if let Some(p) = path {
            let name = crate::net::file_name(&p);
            if !name.is_empty() {
                *win.title.lock().unwrap_or_else(|e| e.into_inner()) = name;
            }
            let start = match &nav {
                Some((_, first)) => {
                    win.nav_hold.store(true, Ordering::Release);
                    Start { controls, ..first.clone() }
                }
                None => Start { path: p, flags: o.flags, at: o.start, video: track_choice(o.video_track), sound: track_choice(o.sound_track), controls, device: None, credentials: None, nav: false },
            };
            let shared = Arc::new(Shared::new(win.clone(), events.clone(), start));
            win.attach(&shared);
            *s.playback.lock().unwrap_or_else(|e| e.into_inner()) = crate::spawn_playback(&shared);
        }
        if let Some((n, first)) = nav {
            *s.dvd.lock().unwrap_or_else(|e| e.into_inner()) = Some(dvdnav::DvdNav::run(&s, n, &first));
        }
        if win.hosted() {
            win.set_hosted();
        } else {
            let w = win.clone();
            *s.window_thread.lock().unwrap_or_else(|e| e.into_inner()) = spawn("reelport-window", Box::new(move || window_thread(w)));
        }
        let (w, e) = (win, events);
        *s.event_thread.lock().unwrap_or_else(|e| e.into_inner()) = spawn("reelport-events", Box::new(move || event_thread(w, e)));
        Ok(s)
    }

    fn shared(&self) -> Option<Arc<Shared>> {
        self.win.shared()
    }

    /// The playback, or RP_E_STATE when nothing is loaded.
    fn playing(&self) -> Result<Arc<Shared>, i32> {
        if self.closed.load(Ordering::Acquire) {
            return Err(fail(RP_E_CLOSED, code_text(RP_E_CLOSED)));
        }
        self.shared().ok_or_else(|| fail(RP_E_STATE, "nothing is loaded"))
    }

    fn join_playback(&self) {
        let threads = std::mem::take(&mut *self.playback.lock().unwrap_or_else(|e| e.into_inner()));
        for t in threads {
            let _ = t.join();
        }
    }

    /// Ends the playing file's threads and plays `start` instead, in the same window. A file of its own ends a disc's
    /// navigation; a DVD named as a whole starts one.
    fn load(&self, start: Start) -> i32 {
        if start.nav {
            return self.load_inner(start);
        }
        // opened anew (not the navigation's next part): the disc kept from the last open is let go first, so a drive
        // whose disc was changed is read again (tests/test_disc.py, a disc opened again in the same player)
        *self.disc.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.stop_dvd();
        if !dvdnav::navigable(&start.path) || self.closed.load(Ordering::Acquire) {
            return self.load_inner(start);
        }
        let (n, first) = match dvdnav::DvdNav::begin(&start.path, self.flags | start.flags) {
            Ok(x) => x,
            Err((code, e)) => return fail(code, &e),
        };
        let Some(me) = self.me.get().and_then(|w| w.upgrade()) else { return fail(RP_E_CLOSED, code_text(RP_E_CLOSED)) };
        self.win.nav_hold.store(true, Ordering::Release);
        let r = self.load_inner(first.clone());
        if r == RP_OK {
            *self.dvd.lock().unwrap_or_else(|e| e.into_inner()) = Some(dvdnav::DvdNav::run(&me, n, &first));
        } else {
            self.win.nav_hold.store(false, Ordering::Release);
        }
        r
    }

    /// The disc's navigation ended (its thread joined).
    fn stop_dvd(&self) {
        let d = self.dvd.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(d) = d {
            d.end();
        }
        self.win.nav_hold.store(false, Ordering::Release);
    }

    fn dvd(&self) -> Option<Arc<dvdnav::DvdNav>> {
        self.dvd.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn load_inner(&self, mut start: Start) -> i32 {
        if self.closed.load(Ordering::Acquire) {
            return fail(RP_E_CLOSED, code_text(RP_E_CLOSED));
        }
        if !start.at.is_finite() || start.at < 0.0 {
            return fail(RP_E_ARG, "the start time is not a time");
        }
        match disc_title(&start.path) {
            Ok(Some((t, d))) => {
                start.path = t;
                *self.disc.lock().unwrap_or_else(|e| e.into_inner()) = Some(d);
            }
            // a file of its own: the disc read before is let go
            Ok(None) => *self.disc.lock().unwrap_or_else(|e| e.into_inner()) = None,
            Err((code, e)) => return fail(code, &e),
        }
        if crate::disc::is_disc(&start.path) {
            // a title or playlist: checked by disc_title
        } else if let Some(u) = crate::net::url_of(&start.path) {
            if let Err(e) = crate::net::Target::parse(u) {
                return fail(RP_E_ARG, &e);
            }
        } else if crate::tslive::is_udp(&start.path.to_string_lossy()) {
            if let Err(e) = crate::tslive::udp_target(&start.path.to_string_lossy()) {
                return fail(RP_E_ARG, &e);
            }
        } else if crate::rtsp::is_rtsp(&start.path.to_string_lossy()) {
            if let Err(e) = crate::rtsp::Url::parse(&start.path.to_string_lossy()) {
                return fail(if e == crate::rtsp::RTSPS { RP_E_UNSUPPORTED } else { RP_E_ARG }, &e);
            }
        } else if let Err(e) = std::fs::metadata(&start.path) {
            return fail(RP_E_IO, &format!("can't open {}: {e}", start.path.display()));
        }
        let _g = self.load_lock.lock().unwrap_or_else(|e| e.into_inner());
        if self.closed.load(Ordering::Acquire) {
            return fail(RP_E_CLOSED, code_text(RP_E_CLOSED));
        }
        if self.win.closed() {
            return fail(RP_E_CLOSED, "the window is closed");
        }
        if let Some(old) = self.win.detach() {
            if (crate::net::just_failed(&old.path) || crate::hls::was_list(&old.path)) && crate::net::is_url(&start.path) {
                // what is replaced failed (say it was a list, whose first entry this is) and holds no connection a
                // provider would count: the new address is asked for now, not once the old threads have ended (they
                // may still be making the graphics device, 0.2 s)
                let path = start.path.clone();
                let _ = std::thread::Builder::new().name("reelport-ahead".into()).spawn(move || crate::hls::ask_ahead(&path));
            }
            old.close();
        }
        self.join_playback();
        start.controls = *self.controls.lock().unwrap_or_else(|e| e.into_inner());
        start.device = self.device.lock().unwrap_or_else(|e| e.into_inner()).clone();
        start.credentials = self.credentials.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let name = crate::net::file_name(&start.path);
        if !name.is_empty() {
            self.win.set_title(&name);
        }
        let shared = Arc::new(Shared::new(self.win.clone(), self.events.clone(), start));
        self.win.attach(&shared);
        *self.playback.lock().unwrap_or_else(|e| e.into_inner()) = crate::spawn_playback(&shared);
        self.events.notify();
        RP_OK
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.stop_dvd();
        *self.disc.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.stop_visual();
        {
            let _g = self.load_lock.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(old) = self.win.detach() {
                old.close();
            }
            self.join_playback();
        }
        self.win.close();
        if let Some(t) = self.window_thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = t.join();
        }
        self.events.close();
        let t = self.event_thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(t) = t {
            // from inside the callback the event thread ends by itself once the callback returns
            if t.thread().id() != std::thread::current().id() {
                let _ = t.join();
            }
        }
    }

    /// Ends the visualizer's thread (its graphics device goes back to the pool).
    fn stop_visual(&self) {
        let v = self.visual.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some((ctl, thread)) = v {
            ctl.stop.store(true, Ordering::Release);
            ctl.kick.set();
            let _ = thread.join();
        }
    }

    fn visual_ctl(&self) -> Result<Arc<visual::Ctl>, i32> {
        let v = self.visual.lock().unwrap_or_else(|e| e.into_inner());
        v.as_ref().map(|(c, _)| c.clone()).ok_or_else(|| fail(RP_E_STATE, "no visualizer (rp_visual_attach first)"))
    }

    /// Changes the controls of the playing file and of the files loaded after it.
    fn set_controls(&self, f: impl Fn(&mut sound::Controls)) {
        if let Ok(mut c) = self.controls.lock() {
            f(&mut c);
        }
        if let Some(s) = self.shared() {
            s.set_controls(f);
        }
    }

    fn controls(&self) -> sound::Controls {
        *self.controls.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The playing file's media info (probed once per file). A slow address is waited for until another file plays or
    /// the session closes, and holds up nobody who asks about that other file.
    fn media(&self) -> Result<Arc<media::Media>, i32> {
        let s = self.playing()?;
        let kept = || self.media.lock().unwrap_or_else(|e| e.into_inner()).as_ref().filter(|(p, _)| *p == s.path).map(|(_, m)| m.clone());
        if let Some(info) = kept() {
            return Ok(info);
        }
        let _one = s.probing.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(info) = kept() {
            return Ok(info);
        }
        let info = Arc::new(s.on_its_behalf(|| crate::ffmpeg::probe_media(&s.path)).map_err(|e| fail(RP_E_IO, &e))?);
        if self.shared().is_some_and(|now| Arc::ptr_eq(&now, &s)) {
            *self.media.lock().unwrap_or_else(|e| e.into_inner()) = Some((s.path.clone(), info.clone()));
        }
        Ok(info)
    }
}

// ---- the C interface: helpers --------------------------------------------------------------------------------------
pub(crate) unsafe fn wstr(p: *const u16) -> Option<String> {
    if p.is_null() {
        return None;
    }
    let mut n = 0;
    while *p.add(n) != 0 {
        n += 1;
        if n > 1 << 16 {
            return None;
        }
    }
    Some(String::from_utf16_lossy(std::slice::from_raw_parts(p, n)))
}

unsafe fn cstr(p: *const c_char) -> Option<String> {
    (!p.is_null()).then(|| CStr::from_ptr(p).to_string_lossy().into_owned())
}

/// Copies `text` (UTF-8, NUL-terminated, cut to fit) into `buf`; returns its full length in octets.
pub(crate) unsafe fn copy_out(text: &str, buf: *mut u8, cap: usize) -> usize {
    if !buf.is_null() && cap > 0 {
        let mut n = text.len().min(cap - 1);
        while !text.is_char_boundary(n) {
            n -= 1;
        }
        std::ptr::copy_nonoverlapping(text.as_ptr(), buf, n);
        *buf.add(n) = 0;
    }
    text.len()
}

/// The handle as the host sees it.
fn handle_of(id: u64) -> *mut c_void {
    id as usize as *mut c_void
}

fn register(s: Arc<Session>) -> *mut c_void {
    let id = NEXT_ID.fetch_add(1, Ordering::AcqRel);
    registry().lock().unwrap_or_else(|e| e.into_inner()).insert(id, s);
    handle_of(id)
}

macro_rules! session {
    ($h:expr) => {
        match lookup($h) {
            Ok(s) => s,
            Err(code) => return code,
        }
    };
}

macro_rules! playing {
    ($s:expr) => {
        match $s.playing() {
            Ok(p) => p,
            Err(code) => return code,
        }
    };
}

// ---- the C interface: sessions ---------------------------------------------------------------------------------------
/// The interface's version (RP_API_VERSION).
#[no_mangle]
pub extern "C" fn rp_api_version() -> i32 {
    RP_API_VERSION
}

/// Opens a session: its window, and `path` playing (null: an empty session to rp_load into). Returns the
/// handle, or null (rp_last_error says why).
///
/// # Safety
/// `path` is null or a NUL-terminated UTF-16 path; `opts` is null or points at an rp_options whose `size`
/// says how much of it there is.
#[no_mangle]
pub unsafe extern "C" fn rp_open(path: *const u16, opts: *const RpOptions) -> *mut c_void {
    let o = RpOptions::from_host(opts);
    let path = wstr(path).map(PathBuf::from);
    match Session::open(path, &o) {
        Ok(s) => register(s),
        Err((code, e)) => {
            fail(code, &e);
            std::ptr::null_mut()
        }
    }
}

/// Opens and plays a file (rp_open with these flags and every other option at its default).
///
/// # Safety
/// `video` is a NUL-terminated UTF-16 path; `reserved` is ignored (pass null).
#[no_mangle]
pub unsafe extern "C" fn rp_quickstart(video: *const u16, reserved: *const u16, flags: u32) -> *mut c_void {
    let entered = crate::trace::now();
    let _ = reserved;
    if video.is_null() {
        set_error("no path");
        return std::ptr::null_mut();
    }
    let o = RpOptions { flags, ..Default::default() };
    let h = rp_open(video, &o);
    if let Ok(s) = lookup(h) {
        if let Some(sh) = s.shared() {
            sh.trace.mark_at(entered, "dll entered");
        }
    }
    h
}

/// Plays another file in the session's window (the old file's threads end first). `start` in seconds;
/// `flags`: RP_START_PAUSED, RP_START_MUTED and the start-up flags.
///
/// # Safety
/// `path` is a NUL-terminated UTF-16 path.
#[no_mangle]
pub unsafe extern "C" fn rp_load(h: *mut c_void, path: *const u16, start: f64, flags: u32) -> i32 {
    let s = session!(h);
    let Some(path) = wstr(path) else { return fail(RP_E_ARG, "no path") };
    let flags = flags | (s.flags & (flags::HIDDEN | flags::ACCEPT_HANDOVER | flags::HOST_FRAMES));
    if flags & flags::START_MUTED != 0 {
        s.set_controls(|c| c.mute = true);
    }
    s.load(Start { path: PathBuf::from(path), flags, at: start, video: None, sound: None, controls: Default::default(), device: None, credentials: None, nav: false })
}

/// (interface version 11) The user name and password an RTSP camera is asked with by this session's loads from now
/// on (rp_load; a load already playing keeps what it had): kept in memory only, never written anywhere, never in an
/// error, a title or the statistics. Digest is used whenever the camera offers it; Basic, which sends the password
/// readable on the network, only with `flags` 1 (the user agreed to that). `user` null or "" forgets them.
///
/// # Safety
/// `h` is any value; `user` and `password` are null or NUL-terminated UTF-16.
#[no_mangle]
pub unsafe extern "C" fn rp_set_credentials(h: *mut c_void, user: *const u16, password: *const u16, flags: u32) -> i32 {
    let s = session!(h);
    let c = wstr(user).filter(|u| !u.is_empty()).map(|u| Arc::new(crate::rtsp::Credentials { user: u, password: wstr(password).unwrap_or_default(), allow_basic: flags & 1 != 0 }));
    *s.credentials.lock().unwrap_or_else(|e| e.into_inner()) = c;
    RP_OK
}

/// Closes the session: the window, the threads; the handle is dead afterwards (RP_E_HANDLE).
///
/// # Safety
/// `h` is any value; only a live handle is acted on.
#[no_mangle]
pub unsafe extern "C" fn rp_close(h: *mut c_void) -> i32 {
    let id = h as usize as u64;
    let s = registry().lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
    match s {
        Some(s) => {
            s.close();
            RP_OK
        }
        None => fail(RP_E_HANDLE, code_text(RP_E_HANDLE)),
    }
}

/// Hands `path` to a session in another process (or this one) opened with RP_ACCEPT_HANDOVER: it gets a
/// HANDOVER event with the path. RP_OK when one took it, RP_E_NOT_FOUND when there is none.
///
/// # Safety
/// `path` is a NUL-terminated UTF-16 path.
#[no_mangle]
pub unsafe extern "C" fn rp_handover(path: *const u16, timeout_ms: u32) -> i32 {
    let Some(p) = wstr(path) else { return fail(RP_E_ARG, "no path") };
    let units = wide(&p);
    let cds = COPYDATASTRUCT { data: HANDOVER_TAG, len: (units.len() * 2) as u32, ptr: units.as_ptr().cast() };
    let class = wide(HANDOVER_CLASS);
    let mut after = 0;
    for _ in 0..64 {
        let w = FindWindowExW(HWND_MESSAGE, after, class.as_ptr(), std::ptr::null());
        if w == 0 {
            break;
        }
        let mut result = 0usize;
        let ok = SendMessageTimeoutW(w, WM_COPYDATA, 0, &cds as *const COPYDATASTRUCT as isize, SMTO_BLOCK | SMTO_ABORTIFHUNG, timeout_ms.max(1), &mut result);
        if ok != 0 && result == 1 {
            return RP_OK;
        }
        after = w;
    }
    fail(RP_E_NOT_FOUND, "no reelport session takes handovers")
}

// ---- playback ------------------------------------------------------------------------------------------------------
fn command(h: *mut c_void, c: Command) -> i32 {
    let s = session!(h);
    let p = playing!(s);
    p.command(c);
    RP_OK
}

/// # Safety
/// `h` is any value; only a live handle is acted on (the same for every call below).
#[no_mangle]
pub unsafe extern "C" fn rp_play(h: *mut c_void) -> i32 {
    command(h, Command::Play)
}

/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_pause(h: *mut c_void) -> i32 {
    command(h, Command::Pause)
}

/// Pauses at the start (state STOPPED until the next play or seek).
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_stop(h: *mut c_void) -> i32 {
    command(h, Command::Stop)
}

fn seek_time(t: f64) -> Result<f64, i32> {
    if t.is_finite() && t >= 0.0 {
        Ok(t)
    } else {
        Err(fail(RP_E_ARG, "the seek time is not a time"))
    }
}

/// Seeks to the exact frame: the keyframe at or before `seconds` is shown at once, then the frame for it. A newer
/// seek or stop replaces one still on its way (left out when queued behind it, or given up while it decodes on), and
/// once this returns no frame for the host drawn for an earlier position is handed over.
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_seek(h: *mut c_void, seconds: f64) -> i32 {
    match seek_time(seconds) {
        Ok(t) => command(h, Command::Seek(t, Instant::now())),
        Err(c) => c,
    }
}

/// Seeks to the keyframe at or before `seconds` only (fast, for dragging a slider).
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_seek_fast(h: *mut c_void, seconds: f64) -> i32 {
    match seek_time(seconds) {
        Ok(t) => command(h, Command::SeekFast(t, Instant::now())),
        Err(c) => c,
    }
}

/// One frame on (`n` = 1) or back (-1), pausing. Video only.
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_frame_step(h: *mut c_void, n: i32) -> i32 {
    if n != 1 && n != -1 {
        return fail(RP_E_ARG, "steps are 1 or -1");
    }
    let s = session!(h);
    let p = playing!(s);
    if p.sound_only() {
        return fail(RP_E_UNSUPPORTED, "a sound file has no frames to step");
    }
    p.command(Command::Step(n));
    RP_OK
}

/// The state (RP_STATE_...), or a negative code.
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_state(h: *mut c_void) -> i32 {
    let s = session!(h);
    state_of(&s.win, s.shared().as_deref())
}

/// Position and duration in seconds (either pointer may be null).
///
/// # Safety
/// As rp_play; the pointers are null or writable.
#[no_mangle]
pub unsafe extern "C" fn rp_get_times(h: *mut c_void, position: *mut f64, duration: *mut f64) -> i32 {
    let s = session!(h);
    let (p, d) = times(s.shared().as_deref());
    if !position.is_null() {
        *position = p;
    }
    if !duration.is_null() {
        *duration = d;
    }
    RP_OK
}

/// Seconds, from the playback clock (0 for a dead handle).
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_position(h: *mut c_void) -> f64 {
    lookup(h).map(|s| times(s.shared().as_deref()).0).unwrap_or(0.0)
}

/// # Safety
/// As rp_play; `buf` has room for `cap` octets (or is null with cap 0).
#[no_mangle]
pub unsafe extern "C" fn rp_stats(h: *mut c_void, buf: *mut u8, cap: usize) -> usize {
    let Ok(s) = lookup(h) else { return 0 };
    // a DVD title's or Blu-ray playlist's chapters (for the chapter playing), from the media info
    let chapters = s.shared().filter(|p| crate::disc::dvd::is_title(&p.path) || crate::disc::bd::is_playlist(&p.path)).and_then(|_| s.media().ok());
    // a disc's navigation: its registers, domain and buttons
    let nav = s.dvd().map(|d| d.stats());
    let text = s
        .shared()
        .and_then(|p| {
            p.stats.lock().ok().map(|st| {
                // the web part (network, bytes_read, ...) and a disc's before the closing brace
                let j = st.json();
                let disc = match &chapters {
                    Some(m) if crate::disc::bd::is_playlist(&p.path) => crate::disc::bd::stats_json(&p.path, st.position, &m.chapters),
                    Some(m) => crate::disc::dvd::stats_json(&p.path, st.position, &m.chapters, nav.clone()),
                    None => String::new(),
                };
                // read from where rp_state reads it: whoever has seen RP_STATE_ERROR finds the reason here
                let error = p.error.lock().ok().and_then(|e| e.as_deref().map(crate::json_str)).unwrap_or_else(|| "null".into());
                format!("{},\"error\":{error}{}{}{disc}}}", &j[..j.len() - 1], crate::net::stats_json(&p.path), crate::hls::stats_json(&p.path, st.position))
            })
        })
        .unwrap_or_default();
    copy_out(&text, buf, cap)
}

/// # Safety
/// As rp_play; `name` is a NUL-terminated UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn rp_mark(h: *mut c_void, name: *const c_char) {
    if let (Ok(s), Some(n)) = (lookup(h), cstr(name)) {
        if let Some(p) = s.shared() {
            p.mark(&n);
        }
    }
}

/// # Safety
/// As rp_stats.
#[no_mangle]
pub unsafe extern "C" fn rp_trace(h: *mut c_void, buf: *mut u8, cap: usize) -> usize {
    let Ok(s) = lookup(h) else { return 0 };
    let text = s.shared().map(|p| p.trace.text()).unwrap_or_default();
    copy_out(&text, buf, cap)
}

// ---- sound: volume, speed, equalizer, outputs ------------------------------------------------------------------------
/// Volume 0 to 2 (1: the file's own level; above 1 the limiter keeps the peaks under full scale).
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_set_volume(h: *mut c_void, volume: f64) -> i32 {
    if !(0.0..=2.0).contains(&volume) {
        return fail(RP_E_ARG, "the volume is 0 to 2");
    }
    let s = session!(h);
    s.set_controls(|c| c.volume = volume);
    RP_OK
}

/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_set_mute(h: *mut c_void, mute: i32) -> i32 {
    let s = session!(h);
    s.set_controls(|c| c.mute = mute != 0);
    RP_OK
}

/// # Safety
/// As rp_play; the pointers are null or writable.
#[no_mangle]
pub unsafe extern "C" fn rp_get_volume(h: *mut c_void, volume: *mut f64, mute: *mut i32) -> i32 {
    let s = session!(h);
    let c = s.controls();
    if !volume.is_null() {
        *volume = c.volume;
    }
    if !mute.is_null() {
        *mute = c.mute as i32;
    }
    RP_OK
}

/// Speed 0.25 to 4 with the pitch kept, rounded to steps of 0.05; changes while playing carry on without a
/// gap. The picture follows the sound.
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_set_speed(h: *mut c_void, speed: f64) -> i32 {
    if !(sound::stretch::MIN_SPEED..=sound::stretch::MAX_SPEED).contains(&speed) {
        return fail(RP_E_ARG, "the speed is 0.25 to 4");
    }
    let s = session!(h);
    let sp = sound::stretch::round_speed(speed).unwrap_or(1.0);
    s.set_controls(|c| c.speed = sp);
    RP_OK
}

/// # Safety
/// As rp_play; `speed` is writable.
#[no_mangle]
pub unsafe extern "C" fn rp_get_speed(h: *mut c_void, speed: *mut f64) -> i32 {
    let s = session!(h);
    if speed.is_null() {
        return fail(RP_E_ARG, "no place for the speed");
    }
    *speed = s.controls().speed;
    RP_OK
}

/// The equalizer: on or off, the preamp (dB, -20 to 20) and the ten bands (dB, -20 to 20; null: all 0).
///
/// # Safety
/// As rp_play; `bands` is null or points at 10 doubles.
#[no_mangle]
pub unsafe extern "C" fn rp_eq_set(h: *mut c_void, enabled: i32, preamp: f64, bands: *const f64) -> i32 {
    let mut b = [0.0; sound::eq::BANDS];
    if !bands.is_null() {
        b.copy_from_slice(std::slice::from_raw_parts(bands, sound::eq::BANDS));
    }
    let range = -sound::eq::RANGE_DB..=sound::eq::RANGE_DB;
    if !range.contains(&preamp) || !b.iter().all(|g| range.contains(g)) {
        return fail(RP_E_ARG, "equalizer levels are -20 to 20 dB");
    }
    let s = session!(h);
    let set = sound::eq::Settings { enabled: enabled != 0, preamp, bands: b };
    s.set_controls(|c| c.eq = set);
    RP_OK
}

/// # Safety
/// As rp_play; the pointers are null or writable (`bands`: 10 doubles).
#[no_mangle]
pub unsafe extern "C" fn rp_eq_get(h: *mut c_void, enabled: *mut i32, preamp: *mut f64, bands: *mut f64) -> i32 {
    let s = session!(h);
    let e = s.controls().eq;
    if !enabled.is_null() {
        *enabled = e.enabled as i32;
    }
    if !preamp.is_null() {
        *preamp = e.preamp;
    }
    if !bands.is_null() {
        std::slice::from_raw_parts_mut(bands, sound::eq::BANDS).copy_from_slice(&e.bands);
    }
    RP_OK
}

/// The ten band centres in Hz (`freqs`: room for 10 doubles); returns 10.
///
/// # Safety
/// `freqs` is null or points at room for 10 doubles.
#[no_mangle]
pub unsafe extern "C" fn rp_eq_bands(freqs: *mut f64) -> i32 {
    if !freqs.is_null() {
        std::slice::from_raw_parts_mut(freqs, sound::eq::BANDS).copy_from_slice(&sound::eq::FREQS);
    }
    sound::eq::BANDS as i32
}

/// The named presets: how many there are.
#[no_mangle]
pub extern "C" fn rp_eq_preset_count() -> i32 {
    sound::eq::PRESETS.len() as i32
}

/// Preset `i`: its name (UTF-8), preamp and bands (any pointer may be null).
///
/// # Safety
/// `name` has room for `cap` octets (or is null); `preamp` is null or writable; `bands` is null or room for 10.
#[no_mangle]
pub unsafe extern "C" fn rp_eq_preset(i: i32, name: *mut u8, cap: usize, preamp: *mut f64, bands: *mut f64) -> i32 {
    let Some(p) = usize::try_from(i).ok().and_then(|i| sound::eq::PRESETS.get(i)) else { return fail(RP_E_ARG, "no such preset") };
    copy_out(p.name, name, cap);
    if !preamp.is_null() {
        *preamp = p.preamp;
    }
    if !bands.is_null() {
        std::slice::from_raw_parts_mut(bands, sound::eq::BANDS).copy_from_slice(&p.bands);
    }
    RP_OK
}

fn devices_json() -> Result<String, String> {
    let list = clock::devices()?;
    let items: Vec<String> = list.iter().map(|d| format!("{{\"id\":{},\"name\":{},\"default\":{}}}", media::json_str(&d.id), media::json_str(&d.name), d.default)).collect();
    Ok(format!("[{}]", items.join(",")))
}

/// The sound outputs as JSON: [{"id": ..., "name": ..., "default": true}, ...]. Returns the full length (0 on
/// an error, which rp_last_error gives).
///
/// # Safety
/// `buf` has room for `cap` octets (or is null with cap 0).
#[no_mangle]
pub unsafe extern "C" fn rp_devices_json(buf: *mut u8, cap: usize) -> usize {
    match devices_json() {
        Ok(t) => copy_out(&t, buf, cap),
        Err(e) => {
            set_error(&e);
            0
        }
    }
}

/// Plays on the output with endpoint ID `id` (UTF-8; null or "": the default output), for this file and the
/// next ones. The switch takes a few milliseconds; a DEVICE event follows (an ERROR event if it failed).
///
/// # Safety
/// As rp_play; `id` is null or a NUL-terminated UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn rp_set_device(h: *mut c_void, id: *const c_char) -> i32 {
    let s = session!(h);
    let id = cstr(id).filter(|i| !i.is_empty());
    if let Some(i) = &id {
        match clock::devices() {
            Ok(list) if list.iter().any(|d| &d.id == i) => {}
            Ok(_) => return fail(RP_E_NOT_FOUND, "no sound output with that ID"),
            Err(e) => return fail(RP_E_DEVICE, &e),
        }
    }
    *s.device.lock().unwrap_or_else(|e| e.into_inner()) = id.clone();
    if let Some(p) = s.shared() {
        p.sound_command(SoundCmd::Device(id));
    }
    RP_OK
}

/// The output asked for ("" for the default). Returns the full length.
///
/// # Safety
/// As rp_stats.
#[no_mangle]
pub unsafe extern "C" fn rp_device(h: *mut c_void, buf: *mut u8, cap: usize) -> usize {
    let Ok(s) = lookup(h) else { return 0 };
    let id = s.device.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_default();
    copy_out(&id, buf, cap)
}

// ---- tracks, chapters, media info ------------------------------------------------------------------------------------
fn selected(s: &Session, m: &media::Media) -> (Option<u64>, Option<u64>) {
    let p = s.shared();
    let first = |k: media::Kind| m.tracks.iter().find(|t| t.kind == k && t.playable).map(|t| t.id);
    let video = p.as_ref().and_then(|p| p.video_choice).or_else(|| first(media::Kind::Video)).filter(|_| p.as_ref().is_some_and(|p| !p.sound_only()));
    let sound = p.as_ref().and_then(|p| p.stats.lock().ok().map(|st| st.sound_track)).filter(|&id| id > 0).or_else(|| first(media::Kind::Sound));
    (video, sound)
}

/// The playing file's media info as JSON (container, duration, title, tags, chapters, tracks).
///
/// # Safety
/// As rp_stats.
#[no_mangle]
pub unsafe extern "C" fn rp_media_json(h: *mut c_void, buf: *mut u8, cap: usize) -> usize {
    let Ok(s) = lookup(h) else { return 0 };
    match s.media() {
        Ok(m) => copy_out(&m.to_json(), buf, cap),
        Err(_) => 0,
    }
}

/// The playing file's video and sound tracks as JSON, each with "selected".
///
/// # Safety
/// As rp_stats.
#[no_mangle]
pub unsafe extern "C" fn rp_tracks_json(h: *mut c_void, buf: *mut u8, cap: usize) -> usize {
    let Ok(s) = lookup(h) else { return 0 };
    let Ok(m) = s.media() else { return 0 };
    let (v, a) = selected(&s, &m);
    let items: Vec<String> = m
        .tracks
        .iter()
        .map(|t| {
            let sel = match t.kind {
                media::Kind::Video => v == Some(t.id),
                media::Kind::Sound => a == Some(t.id),
                media::Kind::Subtitle => s.shared().is_some_and(|p| p.subs.track() == t.id as i64),
            };
            t.to_json(sel)
        })
        .collect();
    copy_out(&format!("[{}]", items.join(",")), buf, cap)
}

/// Plays track `id` (its number from the track list) of `kind` (RP_TRACK_VIDEO, RP_TRACK_SOUND or
/// RP_TRACK_SUBTITLE). A sound track changes in place; a video track restarts the picture at the position; a text
/// subtitle track is read from the file on a thread of its own and shown from then on (subtitle id 0: none). A
/// TRACKS event follows (an ERROR event when a subtitle track can't be read).
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_select_track(h: *mut c_void, kind: i32, id: i64) -> i32 {
    let s = session!(h);
    let want = match kind {
        RP_TRACK_VIDEO => media::Kind::Video,
        RP_TRACK_SOUND => media::Kind::Sound,
        RP_TRACK_SUBTITLE => media::Kind::Subtitle,
        _ => return fail(RP_E_ARG, "the kind is RP_TRACK_VIDEO, RP_TRACK_SOUND or RP_TRACK_SUBTITLE"),
    };
    if want == media::Kind::Subtitle && id <= 0 {
        let p = playing!(s);
        p.subs.set(None, 0);
        p.events.emit(RP_EVENT_TRACKS, 0, 0.0, 0.0, "");
        return RP_OK;
    }
    let m = match s.media() {
        Ok(m) => m,
        Err(c) => return c,
    };
    let Some(t) = m.tracks.iter().find(|t| t.kind == want && t.id as i64 == id) else { return fail(RP_E_NOT_FOUND, "no such track") };
    if !t.playable {
        return fail(RP_E_UNSUPPORTED, &format!("reelport does not play that track ({})", t.why));
    }
    let p = playing!(s);
    match want {
        media::Kind::Sound => {
            p.sound_command(SoundCmd::Track(t.id));
            RP_OK
        }
        media::Kind::Subtitle => {
            if p.sound_only() {
                return fail(RP_E_UNSUPPORTED, "the file plays as sound only");
            }
            // a pass over the file: not on the host's thread
            let (path, track) = (p.path.clone(), t.id);
            let shared = p.clone();
            let picture = matches!(t.codec.as_str(), "hdmv_pgs_subtitle" | "dvd_subtitle" | "dvb_subtitle" | "xsub");
            let read = move || match std::panic::catch_unwind(|| {
                if picture {
                    crate::subs::picture::read_track(std::path::Path::new(&path), track).map(|p| crate::subs::live::Source::Pictures(crate::subs::picture::decode(&p)))
                } else {
                    crate::subs::embedded::read_track(&path, track).map(crate::subs::live::Source::of)
                }
            }) {
                Ok(Ok(source)) => {
                    if !shared.closing() {
                        shared.subs.set(Some(source), track as i64);
                        shared.events.emit(RP_EVENT_TRACKS, 0, 0.0, 0.0, "");
                    }
                }
                Ok(Err(e)) => shared.events.emit(RP_EVENT_ERROR, RP_E_IO, 0.0, 0.0, &format!("subtitle track {track}: {e}")),
                Err(_) => shared.events.emit(RP_EVENT_ERROR, RP_E_IO, 0.0, 0.0, &format!("subtitle track {track}: reelport failed reading it")),
            };
            match spawn("reelport-subs-read", Box::new(read)) {
                Some(_) => RP_OK,
                None => fail(RP_E_STATE, "no thread to read the subtitle track on"),
            }
        }
        media::Kind::Video => {
            if p.sound_only() {
                return fail(RP_E_UNSUPPORTED, "the file plays as sound only");
            }
            let (pos, paused) = p.stats.lock().map(|st| (st.position, st.paused)).unwrap_or((0.0, false));
            let sound = p.stats.lock().ok().map(|st| st.sound_track).filter(|&i| i > 0);
            let flags = (p.flags & !flags::START_PAUSED) | if paused { flags::START_PAUSED } else { 0 };
            s.load(Start { path: p.path.clone(), flags, at: pos, video: Some(t.id), sound, controls: Default::default(), device: None, credentials: None, nav: p.nav })
        }
    }
}

/// Shows the subtitle file at `path` over the video from now on, in place of any shown (ASS and SSA as written,
/// the other text formats in reelport's own look, a Blu-ray .sup or a VobSub .idx or .sub as its pictures); null
/// path: none. `code_page` as rp_subs_read's. The file is read
/// before this returns (a 50,000-line SubRip file in about 0.1 s). A TRACKS event follows.
///
/// # Safety
/// As rp_play; `path` is null or a NUL-terminated UTF-16 path.
#[no_mangle]
pub unsafe extern "C" fn rp_subs_load(h: *mut c_void, path: *const u16, code_page: u32) -> i32 {
    let s = session!(h);
    let p = playing!(s);
    if p.sound_only() {
        return fail(RP_E_UNSUPPORTED, "the file plays as sound only");
    }
    let Some(path) = wstr(path) else {
        p.subs.set(None, 0);
        p.events.emit(RP_EVENT_TRACKS, 0, 0.0, 0.0, "");
        return RP_OK;
    };
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => return fail(RP_E_IO, &format!("can't read the subtitles: {e}")),
    };
    // picture subtitles: a Blu-ray .sup (PGS); a VobSub pair, picked by its .idx or its .sub (an MPEG program stream)
    let file = std::path::Path::new(&path);
    let pictures = if bytes.starts_with(b"PG") {
        Some(std::panic::catch_unwind(|| Ok(crate::subs::picture::read_sup(&bytes))))
    } else if bytes.starts_with(b"# VobSub index file") || path.to_ascii_lowercase().ends_with(".idx") {
        Some(std::panic::catch_unwind(|| crate::subs::picture::read_vobsub(file)))
    } else if bytes.starts_with(&[0, 0, 1, 0xBA]) && file.with_extension("idx").is_file() {
        Some(std::panic::catch_unwind(|| crate::subs::picture::read_vobsub(&file.with_extension("idx"))))
    } else {
        None
    };
    match pictures {
        Some(Ok(Ok(pics))) => {
            p.subs.set(Some(crate::subs::live::Source::Pictures(pics)), -1);
            p.events.emit(RP_EVENT_TRACKS, 0, 0.0, 0.0, "");
            return RP_OK;
        }
        Some(Ok(Err(e))) => return fail(RP_E_IO, &format!("can't read the subtitles: {e}")),
        Some(Err(_)) => return fail(RP_E_IO, "reelport failed reading these subtitles"),
        None => {}
    }
    // the video's length (where the last lyric of an LRC file ends) and frame rate (MicroDVD frame numbers)
    let m = s.media().ok();
    let fps = m.as_ref().and_then(|m| m.tracks.iter().find(|t| t.kind == media::Kind::Video && t.fps > 0.0).map(|t| t.fps));
    let options = crate::subs::Options {
        code_page: (code_page != 0).then_some(code_page),
        fps,
        duration_ms: m.as_ref().map(|m| m.duration * 1000.0).filter(|d| *d > 0.0),
    };
    match std::panic::catch_unwind(|| crate::subs::read(&bytes, &options)) {
        Ok(Ok(track)) => {
            p.subs.set(Some(crate::subs::live::Source::of(track)), -1);
            p.events.emit(RP_EVENT_TRACKS, 0, 0.0, 0.0, "");
            RP_OK
        }
        Ok(Err(crate::subs::Error::NotText)) => fail(RP_E_UNSUPPORTED, "these subtitles are not text in any encoding reelport knows"),
        Ok(Err(crate::subs::Error::UnknownFormat)) => fail(RP_E_UNSUPPORTED, "this is not a subtitle format reelport reads"),
        Err(_) => fail(RP_E_IO, "reelport failed reading these subtitles"),
    }
}

/// Shows every subtitle `ms` milliseconds later than its time (negative: sooner), the file or track shown now and
/// any shown later in this playback; 0 puts them back. Each file opened starts at 0.
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_subs_delay(h: *mut c_void, ms: f64) -> i32 {
    let s = session!(h);
    let p = playing!(s);
    if !ms.is_finite() || ms.abs() > 3_600_000.0 {
        return fail(RP_E_ARG, "the delay is a number of ms within an hour either way");
    }
    p.subs.set_delay(ms);
    RP_OK
}

/// Keeps subtitles above the bottom `px` pixels of the window while the host's controls cover them there (0: where
/// they are). They move only as far as they need to; a paused picture is drawn again with them moved.
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_subs_lift(h: *mut c_void, px: u32) -> i32 {
    let s = session!(h);
    let p = playing!(s);
    if p.subs.lift() != px {
        p.subs.set_lift(px);
        if p.subs.active() {
            p.command(Command::Redraw);
        }
    }
    RP_OK
}

/// How many chapters the playing file has (or a negative code).
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_chapter_count(h: *mut c_void) -> i32 {
    let s = session!(h);
    match s.media() {
        Ok(m) => m.chapters.len() as i32,
        Err(c) => c,
    }
}

/// Chapter `i`: start and end in seconds, title (UTF-8; any pointer may be null).
///
/// # Safety
/// As rp_play; `start`/`end` null or writable; `title` has room for `cap` octets (or is null).
#[no_mangle]
pub unsafe extern "C" fn rp_chapter_get(h: *mut c_void, i: i32, start: *mut f64, end: *mut f64, title: *mut u8, cap: usize) -> i32 {
    let s = session!(h);
    let m = match s.media() {
        Ok(m) => m,
        Err(c) => return c,
    };
    let Some(c) = usize::try_from(i).ok().and_then(|i| m.chapters.get(i)) else { return fail(RP_E_ARG, "no such chapter") };
    if !start.is_null() {
        *start = c.start;
    }
    if !end.is_null() {
        *end = c.end;
    }
    copy_out(&c.title, title, cap);
    RP_OK
}

/// How far into a chapter a "previous" still goes to the chapter before (as players usually do), seconds.
const PREVIOUS_WITHIN: f64 = 1.0;
/// How long a chapter call's target stands for the position.
const CHAPTER_JUMP_HELD: f64 = 1.0;

/// (interface version 13) Goes to chapter `i` (0-based, as rp_chapter_get counts): the exact frame of its start.
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_chapter(h: *mut c_void, i: i32) -> i32 {
    let s = session!(h);
    let m = match s.media() {
        Ok(m) => m,
        Err(c) => return c,
    };
    let Some(c) = usize::try_from(i).ok().and_then(|i| m.chapters.get(i)) else { return fail(RP_E_NOT_FOUND, "no such chapter") };
    *s.chapter_jump.lock().unwrap_or_else(|e| e.into_inner()) = Some((c.start, Instant::now()));
    command(h, Command::Seek(c.start, Instant::now()))
}

/// The chapter a step from the position goes to: +1 the next, -1 the previous (this chapter's start when more than
/// PREVIOUS_WITHIN into it).
fn chapter_step(s: &Session, step: i32) -> Result<usize, i32> {
    let m = s.media()?;
    if m.chapters.is_empty() {
        return Err(fail(RP_E_NOT_FOUND, "the file has no chapters"));
    }
    let mut pos = times(s.shared().as_deref()).0;
    if let Some((t, at)) = *s.chapter_jump.lock().unwrap_or_else(|e| e.into_inner()) {
        if at.elapsed().as_secs_f64() < CHAPTER_JUMP_HELD {
            pos = t;
        }
    }
    let here = m.chapters.iter().rposition(|c| c.start <= pos + 1e-3).unwrap_or(0);
    if step > 0 {
        if here + 1 >= m.chapters.len() {
            return Err(fail(RP_E_NOT_FOUND, "this is the last chapter"));
        }
        Ok(here + 1)
    } else if pos - m.chapters[here].start <= PREVIOUS_WITHIN && here > 0 {
        Ok(here - 1)
    } else {
        Ok(here)
    }
}

/// (interface version 13) The next chapter (RP_E_NOT_FOUND in the last one).
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_chapter_next(h: *mut c_void) -> i32 {
    let s = session!(h);
    match chapter_step(&s, 1) {
        Ok(i) => rp_chapter(h, i as i32),
        Err(c) => c,
    }
}

/// (interface version 13) The previous chapter when within 1 s of this one's start, else this chapter's start.
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_chapter_prev(h: *mut c_void) -> i32 {
    let s = session!(h);
    match chapter_step(&s, -1) {
        Ok(i) => rp_chapter(h, i as i32),
        Err(c) => c,
    }
}

/// (interface version 13) Plays title `n` (1-based) of the DVD playing, in the same window, from its start.
/// RP_E_UNSUPPORTED: not a disc; RP_E_NOT_FOUND: no such title.
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_title(h: *mut c_void, n: i32) -> i32 {
    let s = session!(h);
    let p = playing!(s);
    if crate::disc::bd::is_playlist(&p.path) {
        // a Blu-ray's title n: the playlist its HDMV commands play (a BD-J title: RP_E_UNSUPPORTED)
        let d = match crate::disc::bd::bluray_of(&p.path) {
            Ok(d) => d,
            Err(e) => return fail(error_code(&e), &e),
        };
        let count = d.index.titles.len();
        let Some(n) = u32::try_from(n).ok().filter(|&n| n >= 1 && n as usize <= count) else {
            return fail(RP_E_NOT_FOUND, &format!("the disc has no title {n} (it has {count})"));
        };
        let mut vm = crate::disc::bd::Hdmv::new(&d);
        let pl = match vm.title(n) {
            Ok(crate::disc::bd::Next::Play { playlist, .. }) => playlist,
            Ok(crate::disc::bd::Next::Stop(why)) => return fail(RP_E_UNSUPPORTED, &format!("title {n} plays no playlist ({why})")),
            Err(e) => return fail(RP_E_IO, &e),
        };
        drop(p);
        return play_playlist(&s, pl);
    }
    if !crate::disc::dvd::is_title(&p.path) {
        return fail(RP_E_UNSUPPORTED, "not a disc's title");
    }
    let d = match crate::disc::dvd::dvd_of(&p.path) {
        Ok(d) => d,
        Err(e) => return fail(error_code(&e), &e),
    };
    let Some(n) = u32::try_from(n).ok().filter(|&n| n >= 1 && n <= d.title_count()) else {
        return fail(RP_E_NOT_FOUND, &format!("the disc has no title {n} (it has {})", d.title_count()));
    };
    // a disc played by its navigation: the title through it (its commands go on after it)
    if let Some(nav) = s.dvd() {
        drop(p);
        return nav.title(&s, n);
    }
    let path = crate::disc::dvd::title_path(&p.path, n);
    let flags = s.flags & (flags::HIDDEN | flags::ACCEPT_HANDOVER | flags::HOST_FRAMES);
    drop(p);
    s.load(Start { path, flags, at: 0.0, video: None, sound: None, controls: Default::default(), device: None, credentials: None, nav: false })
}

/// Plays playlist `n` of the Blu-ray playing, in the same window, from its start.
fn play_playlist(s: &Arc<Session>, n: u32) -> i32 {
    let Some(p) = s.shared() else { return fail(RP_E_STATE, "nothing is loaded") };
    if !crate::disc::bd::is_playlist(&p.path) {
        return fail(RP_E_UNSUPPORTED, "not a Blu-ray's playlist");
    }
    let d = match crate::disc::bd::bluray_of(&p.path) {
        Ok(d) => d,
        Err(e) => return fail(error_code(&e), &e),
    };
    if let Err(e) = d.playlist(n) {
        return fail(RP_E_NOT_FOUND, &e);
    }
    let path = crate::disc::bd::playlist_path(&p.path, n);
    let flags = s.flags & (flags::HIDDEN | flags::ACCEPT_HANDOVER | flags::HOST_FRAMES);
    drop(p);
    s.load(Start { path, flags, at: 0.0, video: None, sound: None, controls: Default::default(), device: None, credentials: None, nav: false })
}

/// (interface version 15) Plays playlist `n` (its file's number: 00003.mpls is 3) of the Blu-ray playing, in the
/// same window, from its start. RP_E_UNSUPPORTED: not a Blu-ray; RP_E_NOT_FOUND: no such playlist.
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_playlist(h: *mut c_void, n: i32) -> i32 {
    let s = session!(h);
    let Ok(n) = u32::try_from(n) else { return fail(RP_E_NOT_FOUND, &format!("the disc has no playlist {n}")) };
    play_playlist(&s, n)
}

/// (interface version 13) The DVD playing's titles (rp_disc_titles_json's JSON, with "playing": the title playing).
/// (interface version 15) A Blu-ray's playlists (bd::Bluray::json), with "playing": the playlist playing.
///
/// # Safety
/// As rp_play; `buf` has room for `cap` octets (or is null with cap 0).
#[no_mangle]
pub unsafe extern "C" fn rp_titles_json(h: *mut c_void, buf: *mut u8, cap: usize) -> usize {
    let Ok(s) = lookup(h) else { return 0 };
    let Some(p) = s.shared() else {
        fail(RP_E_STATE, "nothing is loaded");
        return 0;
    };
    if crate::disc::bd::is_playlist(&p.path) {
        let n = crate::disc::bd::split(&p.path).1.unwrap_or(0);
        return match crate::disc::bd::bluray_of(&p.path) {
            Ok(d) => {
                let j = d.json();
                copy_out(&format!("{},\"playing\":{n}}}", &j[..j.len() - 1]), buf, cap)
            }
            Err(e) => {
                fail(error_code(&e), &e);
                0
            }
        };
    }
    if !crate::disc::dvd::is_title(&p.path) {
        fail(RP_E_UNSUPPORTED, "not a disc's title");
        return 0;
    }
    // the title playing (in a menu, the navigation's title register)
    let n = match (crate::disc::dvd::split(&p.path).1, s.dvd()) {
        (Some(n), _) => n,
        (None, Some(d)) => d.stats().1,
        (None, None) => 0,
    };
    match crate::disc::dvd::dvd_of(&p.path).and_then(|d| d.json()) {
        Ok(j) => copy_out(&format!("{},\"playing\":{n}}}", &j[..j.len() - 1]), buf, cap),
        Err(e) => {
            fail(error_code(&e), &e);
            0
        }
    }
}

/// (interface version 14) A remote's keys for a DVD played as a whole (opened by its own path, its menus played).
pub const RP_DVD_UP: i32 = 1;
pub const RP_DVD_DOWN: i32 = 2;
pub const RP_DVD_LEFT: i32 = 3;
pub const RP_DVD_RIGHT: i32 = 4;
pub const RP_DVD_ACTIVATE: i32 = 5;
pub const RP_DVD_TITLE_MENU: i32 = 6;
pub const RP_DVD_ROOT_MENU: i32 = 7;
pub const RP_DVD_RESUME: i32 = 8;

/// The navigation of the DVD played as a whole, or RP_E_UNSUPPORTED.
fn dvd_nav(s: &Session) -> Result<Arc<dvdnav::DvdNav>, i32> {
    s.dvd().ok_or_else(|| fail(RP_E_UNSUPPORTED, "not a DVD played as a whole (open the disc's own path to play its menus)"))
}

/// (interface version 14) A remote's key (RP_DVD_*) for the DVD played as a whole: the arrows select the button they
/// point to, activate runs the selected button's command, the menu keys go to the title menu or the root menu (from
/// a title, keeping where it was), resume goes back there. Runs before it returns (a new part of the disc is loaded
/// in the same window). RP_E_NOT_FOUND: nothing for that key here (no buttons, no such menu, no place to go back to).
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_dvd_key(h: *mut c_void, key: i32) -> i32 {
    let s = session!(h);
    let k = match key {
        RP_DVD_UP => crate::disc::nav::Key::Up,
        RP_DVD_DOWN => crate::disc::nav::Key::Down,
        RP_DVD_LEFT => crate::disc::nav::Key::Left,
        RP_DVD_RIGHT => crate::disc::nav::Key::Right,
        RP_DVD_ACTIVATE => crate::disc::nav::Key::Activate,
        RP_DVD_TITLE_MENU => crate::disc::nav::Key::TitleMenu,
        RP_DVD_ROOT_MENU => crate::disc::nav::Key::RootMenu,
        RP_DVD_RESUME => crate::disc::nav::Key::Resume,
        _ => return fail(RP_E_ARG, "the key is one of RP_DVD_UP to RP_DVD_RESUME"),
    };
    match dvd_nav(&s) {
        Ok(d) => d.key(&s, k),
        Err(c) => c,
    }
}

/// (interface version 14) The pointer at (x, y) in the picture's stored pixels (720 x 480 or 720 x 576 on a DVD):
/// the button there is selected (and with `activate` not 0, activated). Returns the button's number, 0 when no
/// button is there, or an error code.
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_dvd_point(h: *mut c_void, x: i32, y: i32, activate: i32) -> i32 {
    let s = session!(h);
    match dvd_nav(&s) {
        Ok(d) => d.point(&s, x, y, activate != 0),
        Err(c) => c,
    }
}

/// (interface version 14) Goes to a menu of the DVD played as a whole: 2 title, 3 root, 4 subpicture, 5 audio,
/// 6 angle, 7 chapter (from a title, keeping where it was for resume). RP_E_NOT_FOUND: the disc has none.
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_dvd_menu(h: *mut c_void, menu: i32) -> i32 {
    let s = session!(h);
    let Some(m) = u8::try_from(menu).ok().filter(|m| (2..=7).contains(m)) else { return fail(RP_E_ARG, "the menu is 2 (title) to 7 (chapter)") };
    match dvd_nav(&s) {
        Ok(d) => d.menu(&s, m),
        Err(c) => c,
    }
}

// ---- pictures ------------------------------------------------------------------------------------------------------
/// The picture on screen as BGRA (4 octets a pixel, rows top down, no padding) into `buf`; its size into
/// `width` and `height`. RP_E_BUFFER (size given) when `buf` is null or smaller than width x height x 4.
///
/// # Safety
/// As rp_play; `buf` has room for `cap` octets (or is null); `width`/`height` are null or writable.
#[no_mangle]
pub unsafe extern "C" fn rp_snapshot(h: *mut c_void, buf: *mut u8, cap: usize, width: *mut u32, height: *mut u32) -> i32 {
    let s = session!(h);
    let p = playing!(s);
    if p.sound_only() {
        return fail(RP_E_UNSUPPORTED, "a sound file has no picture");
    }
    let failed = |p: &Shared| p.error.lock().map(|e| e.is_some()).unwrap_or(true) || p.closing();
    if failed(&p) {
        return fail(RP_E_STATE, "the file is not playing (it failed, or is closing)");
    }
    let (tx, rx) = std::sync::mpsc::channel();
    p.command(Command::Snapshot(tx));
    // up to 5 s for the render thread, given up at once if playback fails meanwhile
    let deadline = Instant::now() + Duration::from_secs(5);
    let snap = loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(Ok(snap)) => break snap,
            Ok(Err(e)) => return fail(RP_E_STATE, &e),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return fail(RP_E_STATE, "the file is not playing"),
            Err(_) if failed(&p) => return fail(RP_E_STATE, "the file is not playing (it failed, or is closing)"),
            Err(_) if Instant::now() >= deadline => return fail(RP_E_TIMEOUT, "no picture within 5 s"),
            Err(_) => {}
        }
    };
    if !width.is_null() {
        *width = snap.width;
    }
    if !height.is_null() {
        *height = snap.height;
    }
    if buf.is_null() || cap < snap.bgra.len() {
        return fail(RP_E_BUFFER, &format!("the picture needs {} octets", snap.bgra.len()));
    }
    std::ptr::copy_nonoverlapping(snap.bgra.as_ptr(), buf, snap.bgra.len());
    RP_OK
}

// ---- frames for the host, pause at a time (interface version 5) ---------------------------------------------------
/// A frame's description (`rp_frame` in reelport.h).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct RpFrame {
    /// sizeof(rp_frame), set by the host.
    pub size: u32,
    pub width: u32,
    pub height: u32,
    /// Octets from one row to the next in the host's buffer: width * 4.
    pub stride: u32,
    pub pts: f64,
    pub seq: u64,
    pub skipped: u64,
    /// RP_FRAME_PREVIEW: a seek's keyframe, shown on the way to the seek's own frame (which follows).
    pub flags: u32,
    pub reserved: u32,
}

pub const RP_FRAME_PREVIEW: u32 = 1;

/// An rp_frame without `flags` (the first interface 5 builds): it is filled up to `skipped`.
const RP_FRAME_SHORT: usize = std::mem::offset_of!(RpFrame, flags);

unsafe fn write_frame(info: *mut RpFrame, f: &crate::render::FrameInfo) {
    if info.is_null() || ((*info).size as usize) < RP_FRAME_SHORT {
        return;
    }
    let full = RpFrame {
        size: (*info).size,
        width: f.width,
        height: f.height,
        stride: f.width * 4,
        pts: f.pts,
        seq: f.seq,
        skipped: f.skipped,
        flags: if f.preview { RP_FRAME_PREVIEW } else { 0 },
        reserved: 0,
    };
    let n = ((*info).size as usize).min(std::mem::size_of::<RpFrame>());
    std::ptr::copy_nonoverlapping((&full as *const RpFrame).cast::<u8>(), info.cast::<u8>(), n);
}

/// Copies the newest frame not taken yet (RP_HOST_FRAMES) into `buf`: BGRA, rows top down, width * 4 octets each.
/// 1: copied (`info` says what it is); 0: no new frame since the last one taken; RP_E_BUFFER: `buf` is null or
/// smaller than width * height * 4 (`info` says the size; the frame stays waiting).
///
/// # Safety
/// As rp_play; `buf` has room for `cap` octets (or is null); `info` is null or an rp_frame whose `size` is set.
#[no_mangle]
pub unsafe extern "C" fn rp_frame_take(h: *mut c_void, buf: *mut u8, cap: usize, info: *mut RpFrame) -> i32 {
    let s = session!(h);
    let Some(out) = s.win.frames.as_ref() else { return fail(RP_E_UNSUPPORTED, "the session was not opened with RP_HOST_FRAMES") };
    match out.take(buf, cap) {
        Ok(Some(f)) => {
            write_frame(info, &f);
            1
        }
        Ok(None) => 0,
        Err(f) => {
            write_frame(info, &f);
            fail(RP_E_BUFFER, &format!("the frame needs {} octets", f.width as usize * f.height as usize * 4))
        }
    }
}

/// The box frames for the host are scaled to fit (aspect kept, never above the video's own size; 0 for no
/// limit). The frame on show is drawn again at the new size when its size changes.
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_frames_size(h: *mut c_void, width: u32, height: u32) -> i32 {
    let s = session!(h);
    let Some(out) = s.win.frames.as_ref() else { return fail(RP_E_UNSUPPORTED, "the session was not opened with RP_HOST_FRAMES") };
    *out.size.lock().unwrap_or_else(|e| e.into_inner()) = (width, height);
    if let Some(p) = s.shared() {
        p.resize(width, height);
    }
    RP_OK
}

/// An auto-reset event set whenever a new frame waits (RP_HOST_FRAMES; 0 otherwise); on Mac and Linux a file descriptor
/// that can be read from whenever one waits (rp_frame_take reads it empty; the host only watches it). The session owns it: it is
/// valid until rp_close.
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_frames_event(h: *mut c_void) -> isize {
    lookup(h).ok().and_then(|s| s.win.frames.as_ref().map(|f| f.bell.handle())).unwrap_or(0)
}

/// Frames drawn for the host so far and how many of them were replaced before it took them.
///
/// # Safety
/// As rp_play; the pointers are null or writable.
#[no_mangle]
pub unsafe extern "C" fn rp_frames_counts(h: *mut c_void, drawn: *mut u64, skipped: *mut u64) -> i32 {
    let s = session!(h);
    let Some(out) = s.win.frames.as_ref() else { return fail(RP_E_UNSUPPORTED, "the session was not opened with RP_HOST_FRAMES") };
    let (d, k) = out.counts();
    if !drawn.is_null() {
        *drawn = d;
    }
    if !skipped.is_null() {
        *skipped = k;
    }
    RP_OK
}

/// While playing, pauses on the first frame at or after `seconds` (a negative time: no such pause). A seek, a
/// step, a stop or a pause clears it, and so does reaching it. Video only.
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_pause_at(h: *mut c_void, seconds: f64) -> i32 {
    if seconds.is_nan() {
        return fail(RP_E_ARG, "the time is not a time");
    }
    let s = session!(h);
    let p = playing!(s);
    if p.sound_only() {
        return fail(RP_E_UNSUPPORTED, "a sound file has no frames to pause on");
    }
    p.command(Command::PauseAt((seconds >= 0.0).then_some(seconds)));
    RP_OK
}

// ---- web addresses (interface version 9) -------------------------------------------------------------------------------
/// The user agent sent with web requests (printable ASCII, 1 to 128 characters); null or "" goes back to
/// "reelport/<version>". RP_E_ARG for anything else.
///
/// # Safety
/// `agent` is null or a NUL-terminated UTF-16 string.
#[no_mangle]
pub unsafe extern "C" fn rp_set_user_agent(agent: *const u16) -> i32 {
    let a = wstr(agent).filter(|a| !a.is_empty());
    match crate::net::set_user_agent(a.as_deref()) {
        Ok(()) => RP_OK,
        Err(e) => fail(RP_E_ARG, &e),
    }
}

// ---- FFmpeg, the fallback decoder (interface version 8) ---------------------------------------------------------------
/// Where ffmpeg.exe is (ffprobe.exe beside it says what files hold): files, video tracks and sound tracks reelport
/// can't read or decode itself are decoded by it from now on (sessions opened before keep what they have). Null or
/// "" turns that off: such a file then fails with RP_E_NEEDS_FFMPEG. RP_E_NOT_FOUND when there is no file at `path`.
///
/// # Safety
/// `path` is null or a NUL-terminated UTF-16 path.
#[no_mangle]
pub unsafe extern "C" fn rp_set_ffmpeg(path: *const u16) -> i32 {
    match wstr(path).filter(|p| !p.is_empty()) {
        None => {
            crate::ffmpeg::set_path(None);
            RP_OK
        }
        Some(p) => {
            let p = std::path::PathBuf::from(p);
            if !p.is_file() {
                return fail(RP_E_NOT_FOUND, &format!("there is no FFmpeg at {}", p.display()));
            }
            crate::ffmpeg::set_path(Some(p));
            RP_OK
        }
    }
}

/// The FFmpeg path set (UTF-8; "" when none), copied as rp_last_error copies; returns its length.
///
/// # Safety
/// `buf` has room for `cap` octets (or is null with cap 0).
#[no_mangle]
pub unsafe extern "C" fn rp_ffmpeg(buf: *mut u8, cap: usize) -> usize {
    let p = crate::ffmpeg::path().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    copy_out(&p, buf, cap)
}

// ---- files without a session: probe and timeline pictures (interface version 5) -----------------------------------
/// Makes the graphics device that sessions opened with `flags` will use, ahead of time, and keeps it for the
/// next one (the first device of a process takes about 200 ms; a session opened while this runs waits for it and
/// takes it). Blocks while the device is made: call it from a thread of the host's own. 1 when a device was made,
/// 0 when one was kept already, RP_E_DEVICE when none can be made (rp_last_error says why).
#[no_mangle]
pub extern "C" fn rp_warm(flags: u32) -> i32 {
    match crate::render::warm(flags) {
        Ok(made) => made as i32,
        Err(e) => fail(RP_E_DEVICE, &format!("no graphics device: {e}")),
    }
}

/// (interface version 10) The entries of the playlist at `path` (a file or an address: PLS, ASX, XSPF, an M3U of
/// addresses), lists inside it read in their place (8 deep at most), as UTF-8 JSON: {"kind", "title", "entries":
/// [{"url", "title", "creator", "length"}], "skipped", "depth_limited"}. 0 when it can't be read or holds nothing
/// reelport plays (rp_last_error says why). Returns the full length; `buf` gets as much as fits.
/// (13f) IPTV lists: an entry also has "tvg_id", "tvg_name", "logo", "chno" and "group" when the list gives them; the
/// list "attributes" ([[name, value]] of its #EXTM3U line), "options_ignored" and "local_left_out" when there are any.
/// When `buf` is too small, the JSON is kept for the next call with the same path (that call takes it: a big list
/// from the web is not fetched twice).
///
/// # Safety
/// `path` is a NUL-terminated UTF-16 path; `buf` has room for `cap` octets (or is null with cap 0).
#[no_mangle]
pub unsafe extern "C" fn rp_read_list(path: *const u16, buf: *mut u8, cap: usize) -> usize {
    static KEPT: Mutex<Option<(String, String, Instant)>> = Mutex::new(None);
    let Some(p) = wstr(path) else {
        set_error("no path");
        return 0;
    };
    let kept = match KEPT.lock().unwrap_or_else(|e| e.into_inner()).take() {
        Some((at, json, when)) if at == p && when.elapsed() < Duration::from_secs(30) => Some(json),
        _ => None,
    };
    if let Some(json) = kept {
        return copy_out(&json, buf, cap);
    }
    match crate::lists::read(&p) {
        Ok(l) => {
            let json = l.json();
            if json.len() >= cap {
                *KEPT.lock().unwrap_or_else(|e| e.into_inner()) = Some((p, json.clone(), Instant::now()));
            }
            copy_out(&json, buf, cap)
        }
        Err(e) => {
            set_error(&e);
            0
        }
    }
}

/// What the file at `path` holds, as rp_media_json gives it (container, duration, title, tags, chapters, tracks
/// with codec, size, frame rate, rotation, sound rate and channels, whether reelport plays each and why not), read
/// without a session or a graphics device. 0 when reelport can't read the file (rp_last_error says why).
///
/// # Safety
/// `path` is a NUL-terminated UTF-16 path; `buf` has room for `cap` octets (or is null with cap 0).
#[no_mangle]
pub unsafe extern "C" fn rp_probe_json(path: *const u16, buf: *mut u8, cap: usize) -> usize {
    let Some(p) = wstr(path) else {
        set_error("no path");
        return 0;
    };
    match crate::ffmpeg::probe_media(std::path::Path::new(&p)) {
        Ok(m) => copy_out(&m.to_json(), buf, cap),
        Err(e) => {
            set_error(&format!("reelport can't read this file: {e}"));
            0
        }
    }
}

/// `count` pictures spread along a video, `height` pixels tall, for a timeline (no window; the graphics card
/// decodes and scales): picture i is the frame nearest the middle of the i-th share of the length, or for a video
/// over 60 s the keyframe nearest it. Each goes to `cb` (on this thread, the buffer valid for the call) as BGRA,
/// rows top down, width * 4 octets each, with its time; return 0 from it to go on. Returns how many were made, or a
/// negative code (RP_E_IO: reelport can't read or decode the file; rp_last_error says why).
///
/// # Safety
/// `path` is a NUL-terminated UTF-16 path; `cb` is a valid callback for `ctx`.
#[no_mangle]
pub unsafe extern "C" fn rp_strip(path: *const u16, count: u32, height: u32, flags: u32, cb: FrameCallback, ctx: *mut c_void) -> i32 {
    let Some(p) = wstr(path) else { return fail(RP_E_ARG, "no path") };
    if count == 0 || count > 1000 || !(2..=4320).contains(&height) {
        return fail(RP_E_ARG, "count is 1 to 1000 and height 2 to 4320");
    }
    let r = player::strip(std::path::Path::new(&p), count, height, flags, |i, pts, data, w, h| cb(ctx, i, pts, data.as_ptr(), data.len(), w, h) == 0);
    match r {
        Ok(n) => n as i32,
        Err(e) => fail(crate::net::code_of(&e).unwrap_or(RP_E_IO), &format!("reelport can't make this file's pictures: {e}")),
    }
}

// ---- the visualizer ------------------------------------------------------------------------------------------------
/// Draws the visualizer into `hwnd` (a window of the host's, kept and sized by it; reelport only makes a swap chain
/// on it), from the sound the session plays; `flags`: RP_VISUAL_LOG, RP_VISUAL_HOST (`hwnd` 0: no window, the host
/// says its size with rp_visual_size and takes the frames with rp_visual_snapshot). Again with another window moves it
/// there; with 0 and without RP_VISUAL_HOST it stops and lets its graphics device go. It draws only while a file plays and the window is visible.
///
/// # Safety
/// As rp_play; `hwnd` is 0 or a window that outlives the visualizer (or rp_visual_attach(h, 0, 0) comes first).
#[no_mangle]
pub unsafe extern "C" fn rp_visual_attach(h: *mut c_void, hwnd: isize, flags: u32) -> i32 {
    let s = session!(h);
    if s.closed.load(Ordering::Acquire) {
        return fail(RP_E_CLOSED, code_text(RP_E_CLOSED));
    }
    let host = flags & visual::HOST != 0;
    if hwnd == 0 && !host {
        s.stop_visual();
        return RP_OK;
    }
    if host && hwnd != 0 || !host && IsWindow(hwnd) == 0 {
        return fail(RP_E_ARG, "not a window");
    }
    let mut v = s.visual.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((ctl, _)) = v.as_ref() {
        if ctl.flags == flags {
            ctl.hwnd.store(hwnd, Ordering::Release);
            ctl.changed();
            return RP_OK;
        }
    }
    let old = v.take();
    let ctl = Arc::new(visual::Ctl::new(hwnd, flags));
    if let Some((c, t)) = old {
        // the same choices carry over to the new one
        ctl.style.store(c.style.load(Ordering::Acquire), Ordering::Release);
        *ctl.colours.lock().unwrap_or_else(|e| e.into_inner()) = *c.colours.lock().unwrap_or_else(|e| e.into_inner());
        c.stop.store(true, Ordering::Release);
        c.kick.set();
        let _ = t.join();
    }
    let (c, w) = (ctl.clone(), s.win.clone());
    match spawn("reelport-visual", Box::new(move || visual::run(c, w))) {
        Some(t) => {
            *v = Some((ctl, t));
            RP_OK
        }
        None => fail(RP_E_DEVICE, "the visualizer's thread could not start"),
    }
}

/// With RP_VISUAL_HOST: the size of the frames (pixels) and the screen's scale (1 at 96 DPI). None are drawn before.
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_visual_size(h: *mut c_void, width: u32, height: u32, scale: f32) -> i32 {
    if width > 16384 || height > 16384 || !(0.25..=16.0).contains(&scale) {
        return fail(RP_E_ARG, "the size is up to 16384 x 16384 and the scale 0.25 to 16");
    }
    let s = session!(h);
    let ctl = match s.visual_ctl() {
        Ok(c) => c,
        Err(e) => return e,
    };
    *ctl.size.lock().unwrap_or_else(|e| e.into_inner()) = (width, height, scale);
    ctl.changed();
    RP_OK
}

/// RP_VISUAL_OFF, RP_VISUAL_BARS or RP_VISUAL_LEVELS.
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_visual_style(h: *mut c_void, style: i32) -> i32 {
    if !(visual::OFF..=visual::LEVELS).contains(&style) {
        return fail(RP_E_ARG, "the style is 0 (off), 1 (bars) or 2 (levels)");
    }
    let s = session!(h);
    let ctl = match s.visual_ctl() {
        Ok(c) => c,
        Err(e) => return e,
    };
    ctl.style.store(style, Ordering::Release);
    ctl.changed();
    RP_OK
}

/// The colours, light and dark (null: Latheport's own), and which to use (RP_THEME_SYSTEM follows Windows'
/// app theme, RP_THEME_LIGHT, RP_THEME_DARK).
///
/// # Safety
/// As rp_play; `light` and `dark` are null or point at an rp_visual_colours.
#[no_mangle]
pub unsafe extern "C" fn rp_visual_colours(h: *mut c_void, light: *const visual::Colours, dark: *const visual::Colours, theme: i32) -> i32 {
    if !(visual::THEME_SYSTEM..=visual::THEME_DARK).contains(&theme) {
        return fail(RP_E_ARG, "the theme is 0 (Windows' own), 1 (light) or 2 (dark)");
    }
    let s = session!(h);
    let ctl = match s.visual_ctl() {
        Ok(c) => c,
        Err(e) => return e,
    };
    let l = if light.is_null() { visual::Colours::LIGHT } else { *light };
    let d = if dark.is_null() { visual::Colours::DARK } else { *dark };
    *ctl.colours.lock().unwrap_or_else(|e| e.into_inner()) = (l, d, theme);
    ctl.changed();
    RP_OK
}

/// JSON: the style, frames drawn (and redraws while paused), whether it is drawing, the window's size, the
/// sound's rate and channels, the bands (centres in Hz) and the last frame's band levels (dB) and channel peaks
/// (dBFS), the look-ahead, the graphics adapter, the last error.
///
/// # Safety
/// As rp_stats.
#[no_mangle]
pub unsafe extern "C" fn rp_visual_stats(h: *mut c_void, buf: *mut u8, cap: usize) -> usize {
    let Ok(s) = lookup(h) else { return 0 };
    let Ok(ctl) = s.visual_ctl() else { return 0 };
    copy_out(&ctl.stats_json(), buf, cap)
}

/// With RP_VISUAL_LOG: the frames drawn since the last call, a JSON object a line (n, present count, when drawn
/// and the sound clock then, the media time the drawn sound ends at, the look-ahead, the frame's peak and loudest
/// band, when DXGI says it reached the screen). Taken frames leave the log; a call with buf NULL takes none.
///
/// # Safety
/// As rp_stats.
#[no_mangle]
pub unsafe extern "C" fn rp_visual_log(h: *mut c_void, buf: *mut u8, cap: usize) -> usize {
    let Ok(s) = lookup(h) else { return 0 };
    let Ok(ctl) = s.visual_ctl() else { return 0 };
    if buf.is_null() || cap == 0 {
        return 0;
    }
    copy_out(&ctl.take_log(), buf, cap)
}

/// The next frame the visualizer draws (one is drawn for it, also while paused), as BGRA like rp_snapshot.
///
/// # Safety
/// As rp_snapshot.
#[no_mangle]
pub unsafe extern "C" fn rp_visual_snapshot(h: *mut c_void, buf: *mut u8, cap: usize, width: *mut u32, height: *mut u32) -> i32 {
    let s = session!(h);
    let ctl = match s.visual_ctl() {
        Ok(c) => c,
        Err(e) => return e,
    };
    let (w, hh, px) = match ctl.snapshot(Duration::from_secs(2)) {
        Ok(v) => v,
        Err(e) => return fail(RP_E_TIMEOUT, &e),
    };
    if !width.is_null() {
        *width = w;
    }
    if !height.is_null() {
        *height = hh;
    }
    if buf.is_null() || cap < px.len() {
        return fail(RP_E_BUFFER, &format!("the picture needs {} octets", px.len()));
    }
    std::ptr::copy_nonoverlapping(px.as_ptr(), buf, px.len());
    RP_OK
}

// ---- events --------------------------------------------------------------------------------------------------------
/// Sends events to `cb` on the session's event thread (null: queue them for rp_next_event again). When it
/// returns, the old callback is not running and will not be called again (unless this is called from the
/// callback itself).
///
/// # Safety
/// As rp_play; `cb` is null or a function that stays valid until it is replaced or the session is closed.
#[no_mangle]
pub unsafe extern "C" fn rp_set_callback(h: *mut c_void, cb: Option<EventCallback>, ctx: *mut c_void) -> i32 {
    let s = session!(h);
    let inside = s.events.on_event_thread();
    let mut q = s.events.lock();
    q.cb = cb.map(|f| (f, ctx as usize));
    if !inside {
        while q.busy {
            q = s.events.cv.wait(q).unwrap_or_else(|e| e.into_inner());
        }
    }
    drop(q);
    s.events.notify();
    RP_OK
}

/// The next event, waiting up to `timeout_ms`: RP_OK, RP_E_TIMEOUT when none came, RP_E_STATE when a callback
/// takes the events, RP_E_CLOSED when the session closed while waiting.
///
/// # Safety
/// As rp_play; `ev` points at a writable rp_event.
#[no_mangle]
pub unsafe extern "C" fn rp_next_event(h: *mut c_void, ev: *mut RpEvent, timeout_ms: u32) -> i32 {
    if ev.is_null() {
        return fail(RP_E_ARG, "no place for the event");
    }
    let s = session!(h);
    let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
    let mut q = s.events.lock();
    loop {
        if q.cb.is_some() {
            return fail(RP_E_STATE, "a callback takes the events");
        }
        if let Some(e) = q.items.pop_front() {
            e.write(&mut *ev);
            return RP_OK;
        }
        if q.closed {
            return fail(RP_E_CLOSED, code_text(RP_E_CLOSED));
        }
        let now = Instant::now();
        if now >= deadline {
            return RP_E_TIMEOUT;
        }
        q = s.events.cv.wait_timeout(q, deadline - now).unwrap_or_else(|e| e.into_inner()).0;
    }
}

// ---- the window ----------------------------------------------------------------------------------------------------
/// The video window's HWND (waits up to 5 s for it; 0 if there is none).
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_window(h: *mut c_void) -> isize {
    lookup(h).map(|s| s.win.wait_made(Duration::from_secs(5))).unwrap_or(0)
}

/// 1 until the window is closed (0 also for a dead handle).
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_is_open(h: *mut c_void) -> i32 {
    lookup(h).map_or(0, |s| (!s.win.closed()) as i32)
}

/// Waits up to `ms` for the window to close: 1 closed (or a dead handle), 0 still open.
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_wait(h: *mut c_void, ms: u32) -> i32 {
    match lookup(h) {
        Ok(s) => s.win.wait_closed(Duration::from_millis(ms as u64)) as i32,
        Err(_) => 1,
    }
}

/// Moves and sizes the window: a child window within its parent's client area, a window of its own on the
/// screen (its outer rectangle). Done on the window's thread, after this returns.
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_set_rect(h: *mut c_void, x: i32, y: i32, width: i32, height: i32) -> i32 {
    if width <= 0 || height <= 0 {
        return fail(RP_E_ARG, "the size is not above 0");
    }
    let s = session!(h);
    if s.win.hosted() {
        return fail(RP_E_UNSUPPORTED, NO_WINDOW);
    }
    let hwnd = s.win.wait_made(Duration::from_secs(5));
    if hwnd == 0 || s.win.closed() {
        return fail(RP_E_STATE, "there is no window");
    }
    SetWindowPos(hwnd, 0, x, y, width, height, SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
    RP_OK
}

/// Full screen on (1) or off (0) on the window's monitor; Esc also leaves it. Windows of their own only (a
/// host makes its own window full screen and sizes the child with rp_set_rect).
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_set_fullscreen(h: *mut c_void, on: i32) -> i32 {
    let s = session!(h);
    if s.win.hosted() {
        return fail(RP_E_UNSUPPORTED, NO_WINDOW);
    }
    if !s.win.top_level() {
        return fail(RP_E_UNSUPPORTED, "a child window follows its host: size it with rp_set_rect");
    }
    if s.win.wait_made(Duration::from_secs(5)) == 0 {
        return fail(RP_E_STATE, "there is no window");
    }
    s.win.fullscreen.store(on != 0, Ordering::Release);
    s.win.post(MSG_FULLSCREEN, (on != 0) as usize);
    RP_OK
}

/// 1 when full screen was asked for, 0 when not (or a negative code).
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_fullscreen(h: *mut c_void) -> i32 {
    let s = session!(h);
    s.win.fullscreen.load(Ordering::Acquire) as i32
}

/// Keeps a window of reelport's over a rectangle of the video window (client coordinates; width or height 0
/// hides it), for the host's controls: the host puts its own window into it as a child (rp_overlay_window
/// gives its HWND). It follows the video window as it moves; a host whose child video window moves with
/// its own window calls this again then.
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_set_overlay(h: *mut c_void, x: i32, y: i32, width: i32, height: i32) -> i32 {
    if width < 0 || height < 0 {
        return fail(RP_E_ARG, "the size is below 0");
    }
    let s = session!(h);
    if s.win.hosted() {
        return fail(RP_E_UNSUPPORTED, NO_WINDOW);
    }
    if s.win.wait_made(Duration::from_secs(5)) == 0 || s.win.closed() {
        return fail(RP_E_STATE, "there is no window");
    }
    *s.win.overlay_rect.lock().unwrap_or_else(|e| e.into_inner()) = (width > 0 && height > 0).then_some((x, y, width, height));
    s.win.post(MSG_OVERLAY, 0);
    RP_OK
}

/// The overlay window's HWND (0 until rp_set_overlay has made it; it is made on the window thread, so wait
/// for it a little after the first rp_set_overlay).
///
/// # Safety
/// As rp_play.
#[no_mangle]
pub unsafe extern "C" fn rp_overlay_window(h: *mut c_void) -> isize {
    lookup(h).map(|s| s.win.overlay.load(Ordering::Acquire)).unwrap_or(0)
}

// ---- errors, tests -------------------------------------------------------------------------------------------------
/// Why the last call on this thread failed (UTF-8). Returns the full length.
///
/// # Safety
/// `buf` has room for `cap` octets (or is null with cap 0).
#[no_mangle]
pub unsafe extern "C" fn rp_last_error(buf: *mut u8, cap: usize) -> usize {
    LAST_ERROR.with(|l| copy_out(&l.borrow(), buf, cap))
}

/// The code of the last failed call on this thread (RP_OK when none): what an int32_t function returned, and for
/// a size_t function's failure (rp_probe_json gives 0) the code its reason carries (RP_E_NOT_FOUND, RP_E_NETWORK,
/// RP_E_CERTIFICATE, RP_E_NEEDS_FFMPEG, else RP_E_IO).
#[no_mangle]
pub extern "C" fn rp_last_code() -> i32 {
    LAST_CODE.with(|c| c.get())
}

/// Counts of live objects (leak checks): sessions, playbacks, threads, windows. Returns 4.
///
/// # Safety
/// `out` is null or room for 4 int64.
#[no_mangle]
pub unsafe extern "C" fn rp_debug_live(out: *mut i64) -> i32 {
    if !out.is_null() {
        let v = [&LIVE_SESSIONS, &LIVE_PLAYBACKS, &LIVE_THREADS, &LIVE_WINDOWS].map(|c| c.load(Ordering::Acquire) as i64);
        std::slice::from_raw_parts_mut(out, 4).copy_from_slice(&v);
    }
    4
}

/// Storm-test aid: commands lost (queued, then neither taken nor left waiting) over every playback closed so
/// far in this process.
#[no_mangle]
pub extern "C" fn rp_debug_lost_commands() -> u64 {
    LOST_COMMANDS.load(Ordering::Acquire)
}

/// Storm-test aid: commands queued and taken by the playing file's threads (what was queued and not yet
/// taken is still waiting).
///
/// # Safety
/// As rp_play; the pointers are null or writable.
#[no_mangle]
pub unsafe extern "C" fn rp_debug_commands(h: *mut c_void, queued: *mut u64, taken: *mut u64, waiting: *mut u64) -> i32 {
    let s = session!(h);
    let p = playing!(s);
    let (q, t, w) = p.command_counts();
    for (ptr, v) in [(queued, q), (taken, t), (waiting, w)] {
        if !ptr.is_null() {
            *ptr = v;
        }
    }
    RP_OK
}

/// Test aid for the storm's leak control: keeps the session alive past rp_close (a leak on purpose).
pub fn test_leak_session(h: *mut c_void) {
    if let Ok(s) = lookup(h) {
        std::mem::forget(s);
    }
}

/// Called by rp_decode_frames for each frame: its index, presentation time, the visible picture as NV12
/// (width x height luma bytes, then width x height / 2 interleaved chroma bytes) or, for 10-bit video, as P010
/// (the same layout with two little-endian bytes a sample, the value in the top 10 bits). Return 0 to go on.
pub type FrameCallback = unsafe extern "C" fn(ctx: *mut c_void, index: u32, pts: f64, data: *const u8, len: usize, w: u32, h: u32) -> i32;

/// Test aid: decodes `count` frames from `start` seconds on (display order, the first at or after `start`)
/// with no window, copying each back from the graphics card. Returns the frames delivered, or -1 (then
/// rp_last_error says why).
///
/// # Safety
/// `video` is a NUL-terminated UTF-16 path; `cb` is called on this thread with a buffer valid for the call.
#[no_mangle]
pub unsafe extern "C" fn rp_decode_frames(video: *const u16, start: f64, count: u32, flags: u32, cb: FrameCallback, ctx: *mut c_void) -> i32 {
    let Some(video) = wstr(video) else { return -1 };
    let r = player::decode_frames(std::path::Path::new(&video), start, count, flags, |i, pts, data, w, h| cb(ctx, i, pts, data.as_ptr(), data.len(), w, h) == 0);
    match r {
        Ok(n) => n as i32,
        Err(e) => {
            set_error(&e);
            -1
        }
    }
}

#[cfg(test)]
mod disc_open_tests {
    use super::*;

    /// A copy of one of the repository's disc fixtures under a name of its own (the read counts are by path).
    fn copy(fixture: &str, name: &str) -> PathBuf {
        let to = std::env::temp_dir().join(format!("rp-14g-{}-{name}", std::process::id()));
        std::fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").join(fixture), &to).unwrap();
        to
    }

    #[test]
    fn a_disc_is_read_once_on_its_way_to_the_first_picture() {
        for (fixture, named) in [("bd-tiny.iso", None), ("dvd-tiny.iso", None), ("dvd-tiny.iso", Some(1))] {
            let disc = copy(fixture, &format!("{}-{}", named.unwrap_or(0), fixture));
            // a title named (as Recent keeps it) or the disc's own first one
            let asked = match named {
                Some(n) => crate::disc::dvd::title_path(&disc, n),
                None => disc.clone(),
            };
            // what rp_open does, then the sound check (Shared::new) and the loader's open (net::open) after it
            let (path, held) = disc_title(&asked).unwrap().unwrap_or_else(|| panic!("{fixture}: no disc"));
            let _ = crate::sound::is_sound_file(&path);
            let _ = crate::net::open(&path);
            assert_eq!(crate::disc::reads(&disc), 1, "{fixture} {named:?}: read more than once");
            // the control: once the session lets it go, the next open reads it again
            drop(held);
            let _ = crate::net::open(&path);
            assert_eq!(crate::disc::reads(&disc), 2, "{fixture} {named:?}: not read again");
            std::fs::remove_file(&disc).unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_opening_nobody_saw_is_still_told_once() {
        for st in [RP_STATE_PLAYING, RP_STATE_PAUSED, RP_STATE_ENDED, RP_STATE_STOPPED] {
            assert!(opened_unseen(-1, st, false));
            assert!(!opened_unseen(RP_STATE_OPENING, st, false), "told already");
            assert!(!opened_unseen(-1, st, true), "a DVD's next part");
        }
        for st in [RP_STATE_OPENING, RP_STATE_ERROR, RP_STATE_CLOSED] {
            assert!(!opened_unseen(-1, st, false));
        }
    }
}
