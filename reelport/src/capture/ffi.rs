//! The C interface for cameras and microphones (reelport.h, CAMERAS AND MICROPHONES): handles are numbers in a
//! registry, as sessions' and discs' are.

use super::camera::{self, Camera, Want};
use super::mic::{self, Mic};
use super::record::{self, Recorder};
use super::{png, Error};
use crate::session::{copy_out, fail, next_id, RP_E_ARG, RP_E_BUFFER, RP_E_HANDLE, RP_E_TIMEOUT, RP_OK};
use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr};
use std::fmt::Write;
use std::sync::{Arc, Mutex, OnceLock};

fn cameras() -> &'static Mutex<HashMap<u64, Arc<Camera>>> {
    static R: OnceLock<Mutex<HashMap<u64, Arc<Camera>>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

fn mics() -> &'static Mutex<HashMap<u64, Arc<Mic>>> {
    static R: OnceLock<Mutex<HashMap<u64, Arc<Mic>>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

fn camera_of(h: *mut c_void) -> Result<Arc<Camera>, i32> {
    let c = cameras().lock().unwrap_or_else(|e| e.into_inner()).get(&(h as usize as u64)).cloned();
    c.ok_or_else(|| fail(RP_E_HANDLE, "not a live camera handle (closed, or never made)"))
}

fn mic_of(h: *mut c_void) -> Result<Arc<Mic>, i32> {
    let m = mics().lock().unwrap_or_else(|e| e.into_inner()).get(&(h as usize as u64)).cloned();
    m.ok_or_else(|| fail(RP_E_HANDLE, "not a live microphone handle (closed, or never made)"))
}

fn failed(e: &Error) -> i32 {
    fail(e.code(), &e.text)
}

unsafe fn cstr(p: *const c_char) -> Option<String> {
    (!p.is_null()).then(|| CStr::from_ptr(p).to_string_lossy().into_owned())
}

/// A JSON string (quotes and escapes).
pub fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if (c as u32) < 0x20 => {
                let _ = write!(o, "\\u{:04x}", c as u32);
            }
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn num(v: f64) -> String {
    if v.is_finite() {
        format!("{v}")
    } else {
        "null".into()
    }
}

/// The performance counter in seconds: the clock camera frame times and microphone times are on (Python's
/// time.perf_counter reads the same).
#[no_mangle]
pub extern "C" fn rp_clock() -> f64 {
    super::clock()
}

/// The cameras and capture cards: [{"id","name"}].
///
/// # Safety
/// `buf` has room for `cap` octets (or is null with cap 0).
#[no_mangle]
pub unsafe extern "C" fn rp_cameras_json(buf: *mut u8, cap: usize) -> usize {
    match camera::list() {
        Ok(list) => {
            let items: Vec<String> = list.iter().map(|c| format!("{{\"id\":{},\"name\":{}}}", json_str(&c.id), json_str(&c.name))).collect();
            copy_out(&format!("[{}]", items.join(",")), buf, cap)
        }
        Err(e) => {
            failed(&e);
            0
        }
    }
}

fn formats_json(list: &[camera::Format]) -> String {
    let items: Vec<String> = list
        .iter()
        .map(|f| {
            format!(
                "{{\"index\":{},\"width\":{},\"height\":{},\"fps\":{},\"fps_num\":{},\"fps_den\":{},\"subtype\":{},\"path\":{}}}",
                f.index,
                f.width,
                f.height,
                num((f.fps() * 1000.0).round() / 1000.0),
                f.fps_num,
                f.fps_den,
                json_str(&f.subtype),
                json_str(f.path())
            )
        })
        .collect();
    format!("[{}]", items.join(","))
}

/// A camera's formats: [{"index","width","height","fps","fps_num","fps_den","subtype","path"}] ("path": "direct" for
/// NV12, "repacked" for YUY2, "decoded" for MJPEG and the rest).
///
/// # Safety
/// `id` is a NUL-terminated UTF-8 string; `buf` as rp_cameras_json.
#[no_mangle]
pub unsafe extern "C" fn rp_camera_formats_json(id: *const c_char, buf: *mut u8, cap: usize) -> usize {
    let Some(id) = cstr(id).filter(|s| !s.is_empty()) else {
        fail(RP_E_ARG, "no camera id");
        return 0;
    };
    match camera::formats(&id) {
        Ok(list) => copy_out(&formats_json(&list), buf, cap),
        Err(e) => {
            failed(&e);
            0
        }
    }
}

/// rp_camera_options (reelport.h).
#[repr(C)]
pub struct RpCameraOptions {
    pub size: u32,
    pub flags: u32,
    pub hwnd: isize,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub subtype: [u8; 8],
}

/// Opens a camera and shows it (see reelport.h). Null on failure: rp_last_error says why in plain words and
/// rp_last_code gives RP_E_NOT_FOUND, RP_E_BUSY, RP_E_DENIED, RP_E_UNSUPPORTED (the format) or RP_E_DEVICE.
///
/// # Safety
/// `id` is a NUL-terminated UTF-8 string; `opts` is null or points at an rp_camera_options of `size` octets.
#[no_mangle]
pub unsafe extern "C" fn rp_camera_open(id: *const c_char, opts: *const RpCameraOptions) -> *mut c_void {
    let Some(id) = cstr(id).filter(|s| !s.is_empty()) else {
        fail(RP_E_ARG, "no camera id");
        return std::ptr::null_mut();
    };
    let mut want = Want::default();
    let (mut flags, mut hwnd) = (0, 0);
    if !opts.is_null() {
        let o = &*opts;
        if (o.size as usize) < std::mem::size_of::<RpCameraOptions>() {
            fail(RP_E_ARG, "rp_camera_options.size is smaller than the structure");
            return std::ptr::null_mut();
        }
        flags = o.flags;
        hwnd = o.hwnd;
        want.width = o.width;
        want.height = o.height;
        want.fps = o.fps;
        let n = o.subtype.iter().position(|&c| c == 0).unwrap_or(8);
        want.subtype = String::from_utf8_lossy(&o.subtype[..n]).trim().to_string();
    }
    match Camera::open(&id, &want, hwnd, flags) {
        Ok(c) => {
            let h = next_id();
            cameras().lock().unwrap_or_else(|e| e.into_inner()).insert(h, Arc::new(c));
            h as usize as *mut c_void
        }
        Err(e) => {
            failed(&e);
            std::ptr::null_mut()
        }
    }
}

/// Stops the camera and closes its window (the handle is dead afterwards).
#[no_mangle]
pub extern "C" fn rp_camera_close(h: *mut c_void) -> i32 {
    let c = cameras().lock().unwrap_or_else(|e| e.into_inner()).remove(&(h as usize as u64));
    match c {
        Some(c) => {
            drop(c);
            RP_OK
        }
        None => fail(RP_E_HANDLE, "not a live camera handle (closed, or never made)"),
    }
}

/// RP_STATE_OPENING until the first frame is shown, RP_STATE_PLAYING, RP_STATE_ERROR when the camera failed (unplugged,
/// taken by another app: rp_camera_stats' "error" and "code" say which), RP_STATE_CLOSED when its own window was closed.
#[no_mangle]
pub extern "C" fn rp_camera_state(h: *mut c_void) -> i32 {
    let c = match camera_of(h) {
        Ok(c) => c,
        Err(code) => return code,
    };
    let k = c.shared.counts.lock().unwrap_or_else(|e| e.into_inner());
    if k.error.is_some() {
        6
    } else if c.shared.window_closed.load(std::sync::atomic::Ordering::Acquire) {
        7
    } else if k.first_shown > 0.0 || k.shown > 0 || (cfg!(not(windows)) && k.frames > 0) {
        // (off Windows nothing is shown: playing once frames come)
        2
    } else {
        1
    }
}

/// The camera's numbers as JSON (see reelport.h).
///
/// # Safety
/// `buf` has room for `cap` octets (or is null with cap 0).
#[no_mangle]
pub unsafe extern "C" fn rp_camera_stats(h: *mut c_void, buf: *mut u8, cap: usize) -> usize {
    let c = match camera_of(h) {
        Ok(c) => c,
        Err(_) => return 0,
    };
    let s = &c.shared;
    let k = s.counts.lock().unwrap_or_else(|e| e.into_inner());
    let since = |t: f64| if t > 0.0 { num(((t - k.opened_at) * 1e6).round() / 1e3) } else { "null".into() };
    let f = &s.format;
    let (err, code) = match &k.error {
        Some(e) => (json_str(&e.text), e.code().to_string()),
        None => ("null".into(), "0".into()),
    };
    let t = format!(
        "{{\"width\":{},\"height\":{},\"fps\":{},\"subtype\":{},\"path\":{},\"output\":{},\"frames\":{},\"shown\":{},\"gaps\":{},\"type_changes\":{},\"first_frame_ms\":{},\"first_shown_ms\":{},\"last_time\":{},\"last_arrived\":{},\"last_shown\":{},\"hwnd\":{},\"error\":{},\"code\":{}}}",
        f.width,
        f.height,
        num((f.fps() * 1000.0).round() / 1000.0),
        json_str(&f.subtype),
        json_str(f.path()),
        json_str(&s.output),
        k.frames,
        k.shown,
        k.gaps,
        k.type_changes,
        since(k.first_frame),
        since(k.first_shown),
        num(k.last.time),
        num(k.last.arrived),
        num(k.last.shown),
        c.hwnd(),
        err,
        code
    );
    copy_out(&t, buf, cap)
}

/// The frames since the last call, oldest first: [[time, arrived, shown], ...] in performance-counter seconds (the
/// frame's own time as the camera stamped it, when reelport got it, when it was presented; shown 0: not shown). At most
/// the last 4,096 are kept.
///
/// # Safety
/// As rp_camera_stats.
#[no_mangle]
pub unsafe extern "C" fn rp_camera_log(h: *mut c_void, buf: *mut u8, cap: usize) -> usize {
    let c = match camera_of(h) {
        Ok(c) => c,
        Err(_) => return 0,
    };
    let mut k = c.shared.counts.lock().unwrap_or_else(|e| e.into_inner());
    let mut t = String::from("[");
    for (i, l) in k.log.iter().enumerate() {
        if i > 0 {
            t.push(',');
        }
        let _ = write!(t, "[{:.7},{:.7},{:.7}]", l.time, l.arrived, l.shown);
    }
    t.push(']');
    if !buf.is_null() && cap > t.len() {
        k.log.clear();
    }
    copy_out(&t, buf, cap)
}

/// The next frame the camera sends, as BGRA (top row first, 4 octets a pixel) at its stored size. RP_E_BUFFER with
/// the size written when `cap` is too small (the frame is kept for the next call); RP_E_TIMEOUT when no frame came in 5
/// seconds.
///
/// # Safety
/// `buf` has room for `cap` octets; `width` and `height` are null or writable.
#[no_mangle]
pub unsafe extern "C" fn rp_camera_snapshot(h: *mut c_void, buf: *mut u8, cap: usize, width: *mut u32, height: *mut u32) -> i32 {
    let c = match camera_of(h) {
        Ok(c) => c,
        Err(code) => return code,
    };
    let s = &c.shared;
    let (w, hh) = (s.format.width & !1, s.format.height & !1);
    for (p, v) in [(width, w), (height, hh)] {
        if !p.is_null() {
            *p = v;
        }
    }
    let need = w as usize * hh as usize * 4;
    if buf.is_null() || cap < need {
        return fail(RP_E_BUFFER, "the buffer is too small for the frame (width x height x 4)");
    }
    let Some(pic) = c.snapshot(5.0) else {
        return fail(RP_E_TIMEOUT, "no frame came from the camera in 5 seconds");
    };
    let out = std::slice::from_raw_parts_mut(buf, need);
    to_bgra(&pic, out);
    RP_OK
}

/// The next frame the camera sends, for a host that shows it itself (no window: the only way off Windows): BGRA, made
/// smaller to fit `max_width` x `max_height` (never larger; the shape kept), its size to `width` and `height`. A call
/// made before the next frame comes gets that one, so none is passed over. RP_E_BUFFER when `cap` is too small for the size written; RP_E_TIMEOUT after 5 seconds.
///
/// # Safety
/// As rp_camera_snapshot.
#[no_mangle]
pub unsafe extern "C" fn rp_camera_frame(h: *mut c_void, max_width: u32, max_height: u32, buf: *mut u8, cap: usize, width: *mut u32, height: *mut u32) -> i32 {
    let c = match camera_of(h) {
        Ok(c) => c,
        Err(code) => return code,
    };
    let stored = (c.shared.format.width & !1, c.shared.format.height & !1);
    let (w, hh) = fit(stored, (max_width, max_height));
    for (p, v) in [(width, w), (height, hh)] {
        if !p.is_null() {
            *p = v;
        }
    }
    let need = w as usize * hh as usize * 4;
    if buf.is_null() || cap < need {
        return fail(RP_E_BUFFER, "the buffer is too small for the frame (width x height x 4)");
    }
    let Some(pic) = c.snapshot(5.0) else {
        return fail(RP_E_TIMEOUT, "no frame came from the camera in 5 seconds");
    };
    crate::cpu3d::shade::at_size(&pic.nv12, (pic.w, pic.h), (pic.matrix, pic.full_range), (w, hh), std::slice::from_raw_parts_mut(buf, need));
    RP_OK
}

/// `size` made smaller to fit `room`, its shape kept (never larger, at least a pixel).
fn fit((w, h): (u32, u32), room: (u32, u32)) -> (u32, u32) {
    let by = (room.0 as f64 / w as f64).min(room.1 as f64 / h as f64);
    if by >= 1.0 {
        return (w, h);
    }
    let at = |v: u32| ((v as f64 * by).round() as u32).max(1);
    (at(w), at(h))
}

/// NV12 to BGRA with the picture's matrix and range (nearest chroma).
pub fn to_bgra(p: &camera::Picture, out: &mut [u8]) {
    let (w, h) = (p.w as usize, p.h as usize);
    let (kr, kb) = crate::render::luma_weights(p.matrix, p.w, p.h);
    let kg = 1.0 - kr - kb;
    for y in 0..h {
        for x in 0..w {
            let yy = p.nv12[y * w + x] as f64;
            let ci = w * h + (y / 2) * w + (x / 2) * 2;
            let (cb, cr) = (p.nv12[ci] as f64 - 128.0, p.nv12[ci + 1] as f64 - 128.0);
            let (l, cs) = if p.full_range { (yy, 1.0) } else { ((yy - 16.0) * 255.0 / 219.0, 255.0 / 224.0) };
            let r = l + 2.0 * (1.0 - kr) * cr * cs;
            let b = l + 2.0 * (1.0 - kb) * cb * cs;
            let g = (l - kr * r - kb * b) / kg;
            let o = &mut out[(y * w + x) * 4..][..4];
            o[0] = b.round().clamp(0.0, 255.0) as u8;
            o[1] = g.round().clamp(0.0, 255.0) as u8;
            o[2] = r.round().clamp(0.0, 255.0) as u8;
            o[3] = 255;
        }
    }
}

/// The microphones: [{"id","name","default"}].
///
/// # Safety
/// As rp_cameras_json.
#[no_mangle]
pub unsafe extern "C" fn rp_mics_json(buf: *mut u8, cap: usize) -> usize {
    match mic::list() {
        Ok(list) => {
            let items: Vec<String> = list.iter().map(|m| format!("{{\"id\":{},\"name\":{},\"default\":{}}}", json_str(&m.id), json_str(&m.name), m.default)).collect();
            copy_out(&format!("[{}]", items.join(",")), buf, cap)
        }
        Err(e) => {
            failed(&e);
            0
        }
    }
}

/// Opens a microphone (`id` from rp_mics_json; null or "": the default one) in its own format and starts capturing.
/// RP_MIC_LOOPBACK (1): what the default output plays instead (a test aid). Null on failure (rp_last_error).
///
/// # Safety
/// `id` is null or a NUL-terminated UTF-8 string.
#[no_mangle]
pub unsafe extern "C" fn rp_mic_open(id: *const c_char, flags: u32) -> *mut c_void {
    let id = cstr(id).filter(|s| !s.is_empty());
    match Mic::open(id.as_deref(), flags) {
        Ok(m) => {
            let h = next_id();
            mics().lock().unwrap_or_else(|e| e.into_inner()).insert(h, Arc::new(m));
            h as usize as *mut c_void
        }
        Err(e) => {
            failed(&e);
            std::ptr::null_mut()
        }
    }
}

#[no_mangle]
pub extern "C" fn rp_mic_close(h: *mut c_void) -> i32 {
    let m = mics().lock().unwrap_or_else(|e| e.into_inner()).remove(&(h as usize as u64));
    match m {
        Some(m) => {
            drop(m);
            RP_OK
        }
        None => fail(RP_E_HANDLE, "not a live microphone handle (closed, or never made)"),
    }
}

/// Peak and RMS over the last 50 ms (0 to 1). The microphone's error code once it failed (unplugged: RP_E_GONE).
///
/// # Safety
/// `peak` and `rms` are null or writable.
#[no_mangle]
pub unsafe extern "C" fn rp_mic_level(h: *mut c_void, peak: *mut f64, rms: *mut f64) -> i32 {
    let m = match mic_of(h) {
        Ok(m) => m,
        Err(code) => return code,
    };
    if let Some(e) = &m.shared.queue.lock().unwrap_or_else(|e| e.into_inner()).error {
        return failed(e);
    }
    let (p, r) = m.level();
    for (ptr, v) in [(peak, p), (rms, r)] {
        if !ptr.is_null() {
            *ptr = v;
        }
    }
    RP_OK
}

/// Copies up to `frames` frames captured and not yet read (32-bit floats, channels interleaved, the microphone's own
/// rate and channel count: rp_mic_stats) into `buf`; returns the frames copied and writes the performance-counter time
/// of the first of them to `first_time`.
///
/// # Safety
/// `buf` has room for `frames` x channels floats; `first_time` is null or writable.
#[no_mangle]
pub unsafe extern "C" fn rp_mic_read(h: *mut c_void, buf: *mut f32, frames: usize, first_time: *mut f64) -> usize {
    let Ok(m) = mic_of(h) else { return 0 };
    if buf.is_null() {
        return 0;
    }
    let (data, t) = m.read(frames);
    std::ptr::copy_nonoverlapping(data.as_ptr(), buf, data.len());
    if !first_time.is_null() {
        *first_time = t;
    }
    data.len() / m.shared.format.channels.max(1) as usize
}

/// The microphone's numbers: {"rate","channels","bits","float","loopback","frames","queued","glitches","overrun",
/// "first_time","last_time","error","code"}.
///
/// # Safety
/// As rp_camera_stats.
#[no_mangle]
pub unsafe extern "C" fn rp_mic_stats(h: *mut c_void, buf: *mut u8, cap: usize) -> usize {
    let Ok(m) = mic_of(h) else { return 0 };
    let f = m.shared.format;
    let q = m.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
    let (err, code) = match &q.error {
        Some(e) => (json_str(&e.text), e.code().to_string()),
        None => ("null".into(), "0".into()),
    };
    let t = format!(
        "{{\"rate\":{},\"channels\":{},\"bits\":{},\"float\":{},\"loopback\":{},\"frames\":{},\"queued\":{},\"glitches\":{},\"overrun\":{},\"first_time\":{},\"last_time\":{},\"delay_ms\":{},\"error\":{},\"code\":{}}}",
        f.rate,
        f.channels,
        f.bits,
        f.float,
        m.shared.loopback,
        q.frames,
        q.queued,
        q.glitches,
        q.overrun,
        num(q.first_time),
        num(q.last_time),
        if q.delay_n > 0 { num((q.delay_sum / q.delay_n as f64 * 1e6).round() / 1e3) } else { "null".into() },
        err,
        code
    );
    copy_out(&t, buf, cap)
}

/// Leak check: cameras and microphones open now, and their threads still running (all four 0 once every handle is
/// closed).
///
/// # Safety
/// `out` is null or has room for 4 values.
#[no_mangle]
pub unsafe extern "C" fn rp_debug_capture(out: *mut i64) -> i32 {
    use std::sync::atomic::Ordering::Acquire;
    if !out.is_null() {
        let v = [camera::LIVE.load(Acquire), camera::THREADS.load(Acquire), mic::LIVE.load(Acquire), mic::THREADS.load(Acquire)].map(|v| v as i64);
        std::slice::from_raw_parts_mut(out, 4).copy_from_slice(&v);
    }
    4
}

// ---- recording (interface version 17) -------------------------------------------------------------------------------
/// A recording and what feeds it (taken off both again when it stops).
struct Recording {
    rec: Arc<Recorder>,
    camera: Arc<camera::Shared>,
    mic: Option<Arc<mic::Shared>>,
}

fn recordings() -> &'static Mutex<HashMap<u64, Arc<Recording>>> {
    static R: OnceLock<Mutex<HashMap<u64, Arc<Recording>>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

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

/// rp_record_options (reelport.h).
#[repr(C)]
pub struct RpRecordOptions {
    pub size: u32,
    pub flags: u32,
    pub video_bitrate: u32,
    pub reserved: u32,
}

/// Starts recording camera `c` (and microphone `m`, or null for no sound) into `path`, an .mp4 that isn't there yet.
/// Null on failure (rp_last_error says why).
///
/// # Safety
/// `path` is a NUL-terminated UTF-16 string; `opts` is null or points at an rp_record_options of `size` octets.
#[no_mangle]
pub unsafe extern "C" fn rp_record_start(c: *mut c_void, m: *mut c_void, path: *const u16, opts: *const RpRecordOptions) -> *mut c_void {
    let cam = match camera_of(c) {
        Ok(c) => c,
        Err(_) => return std::ptr::null_mut(),
    };
    let mic = if m.is_null() {
        None
    } else {
        match mic_of(m) {
            Ok(m) => Some(m),
            Err(_) => return std::ptr::null_mut(),
        }
    };
    let Some(path) = wstr(path).filter(|s| !s.is_empty()) else {
        fail(RP_E_ARG, "no file to record into");
        return std::ptr::null_mut();
    };
    let (mut flags, mut bps) = (0, 0);
    if !opts.is_null() {
        let o = &*opts;
        if (o.size as usize) < std::mem::size_of::<RpRecordOptions>() {
            fail(RP_E_ARG, "rp_record_options.size is smaller than the structure");
            return std::ptr::null_mut();
        }
        flags = o.flags;
        bps = o.video_bitrate;
    }
    let f = &cam.shared.format;
    let spec = record::Spec {
        width: f.width & !1,
        height: f.height & !1,
        fps_num: f.fps_num,
        fps_den: f.fps_den.max(1),
        video_bps: bps,
        audio: mic.as_ref().map(|m| (m.shared.format.rate, m.shared.format.channels)),
        flags,
    };
    match Recorder::start(&path, spec) {
        Ok(r) => {
            let r = Arc::new(r);
            *cam.shared.recorder.lock().unwrap_or_else(|e| e.into_inner()) = Some(r.clone());
            if let Some(m) = &mic {
                *m.shared.tap.lock().unwrap_or_else(|e| e.into_inner()) = Some(r.clone());
            }
            let h = next_id();
            let entry = Recording { rec: r, camera: cam.shared.clone(), mic: mic.map(|m| m.shared.clone()) };
            recordings().lock().unwrap_or_else(|e| e.into_inner()).insert(h, Arc::new(entry));
            h as usize as *mut c_void
        }
        Err(e) => {
            failed(&e);
            std::ptr::null_mut()
        }
    }
}

fn stats_json(r: &Recorder, k: &record::Counts) -> String {
    let (err, code) = match &k.error {
        Some(e) => (json_str(&e.text), e.code().to_string()),
        None => ("null".into(), "0".into()),
    };
    let bytes = std::fs::metadata(&r.path).map(|m| m.len()).unwrap_or(0);
    let s = &r.spec;
    format!(
        "{{\"path\":{},\"width\":{},\"height\":{},\"fps\":{},\"sound\":{},\"encoder\":{},\"hardware\":{},\"fragmented\":{},\"frames\":{},\"dropped\":{},\"audio_frames\":{},\"silence_added\":{},\"audio_trimmed\":{},\"seconds\":{},\"bytes\":{},\"finished\":{},\"error\":{},\"code\":{}}}",
        json_str(&r.path),
        s.width,
        s.height,
        num((s.fps_num as f64 / s.fps_den.max(1) as f64 * 1000.0).round() / 1000.0),
        s.audio.is_some(),
        json_str(&k.encoder),
        k.hardware,
        s.flags & record::TEST_PLAIN_MP4 == 0,
        k.frames,
        k.dropped,
        k.audio_frames,
        num((k.silence_added * 1e4).round() / 1e4),
        num((k.audio_trimmed * 1e4).round() / 1e4),
        num((k.seconds * 1e6).round() / 1e6),
        bytes,
        k.finished,
        err,
        code
    )
}

/// The recording's numbers as JSON (see reelport.h).
///
/// # Safety
/// `buf` has room for `cap` octets (or is null with cap 0).
#[no_mangle]
pub unsafe extern "C" fn rp_record_stats(h: *mut c_void, buf: *mut u8, cap: usize) -> usize {
    let r = recordings().lock().unwrap_or_else(|e| e.into_inner()).get(&(h as usize as u64)).cloned();
    let Some(r) = r else {
        fail(RP_E_HANDLE, "not a live recording handle (stopped, or never made)");
        return 0;
    };
    let k = r.rec.counts.lock().unwrap_or_else(|e| e.into_inner()).clone();
    copy_out(&stats_json(&r.rec, &k), buf, cap)
}

/// Stops the recording and finishes the file (returns once it is written); the handle is dead afterwards. The
/// numbers at the end go to `buf` as rp_record_stats gives them (the returned length; 0 for a dead handle).
///
/// # Safety
/// As rp_record_stats.
#[no_mangle]
pub unsafe extern "C" fn rp_record_stop(h: *mut c_void, buf: *mut u8, cap: usize) -> usize {
    let r = recordings().lock().unwrap_or_else(|e| e.into_inner()).remove(&(h as usize as u64));
    let Some(r) = r else {
        fail(RP_E_HANDLE, "not a live recording handle (stopped, or never made)");
        return 0;
    };
    {
        let mut g = r.camera.recorder.lock().unwrap_or_else(|e| e.into_inner());
        if g.as_ref().is_some_and(|x| Arc::ptr_eq(x, &r.rec)) {
            *g = None;
        }
    }
    if let Some(m) = &r.mic {
        let mut g = m.tap.lock().unwrap_or_else(|e| e.into_inner());
        if g.as_ref().is_some_and(|x| Arc::ptr_eq(x, &r.rec)) {
            *g = None;
        }
    }
    let k = r.rec.stop();
    copy_out(&stats_json(&r.rec, &k), buf, cap)
}

/// Recordings writing now (a leak check: 0 once every one has stopped).
#[no_mangle]
pub extern "C" fn rp_debug_recordings() -> i32 {
    record::LIVE.load(std::sync::atomic::Ordering::Acquire) as i32
}

/// The camera's next frame written to `path` as PNG (a file that isn't there yet).
///
/// # Safety
/// `path` is a NUL-terminated UTF-16 string.
#[no_mangle]
pub unsafe extern "C" fn rp_camera_snapshot_png(h: *mut c_void, path: *const u16) -> i32 {
    let c = match camera_of(h) {
        Ok(c) => c,
        Err(code) => return code,
    };
    let Some(path) = wstr(path).filter(|s| !s.is_empty()) else {
        return fail(RP_E_ARG, "no file for the snapshot");
    };
    let Some(pic) = c.snapshot(5.0) else {
        return fail(RP_E_TIMEOUT, "no frame came from the camera in 5 seconds");
    };
    let mut bgra = vec![0u8; pic.w as usize * pic.h as usize * 4];
    to_bgra(&pic, &mut bgra);
    match png::write(&path, &bgra, pic.w, pic.h) {
        Ok(()) => RP_OK,
        Err(e) => failed(&e),
    }
}

/// Test aid: the test pattern's frame `n` (sent at `us` microseconds, low 32 bits) drawn as NV12, `w` x `h`, into
/// `buf` (w x h x 3 / 2 octets): the frames a recording of the test pattern is measured against.
///
/// # Safety
/// `buf` has room for `cap` octets.
#[no_mangle]
pub unsafe extern "C" fn rp_pattern_frame(w: u32, h: u32, n: u32, us: u32, buf: *mut u8, cap: usize) -> i32 {
    let (wu, hu) = (w as usize & !1, h as usize & !1);
    let need = wu * hu * 3 / 2;
    if buf.is_null() || cap < need || wu == 0 || hu == 0 {
        return fail(RP_E_BUFFER, "the buffer is too small for the frame (width x height x 3 / 2)");
    }
    super::pattern::draw_nv12(std::slice::from_raw_parts_mut(buf, need), wu, hu, wu, n, us);
    RP_OK
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_at_its_own_size_is_the_snapshot() {
        // soft colours that change from row to row, both kinds of levels
        let (w, h) = (64u32, 48u32);
        let mut nv12: Vec<u8> = (0..w * h).map(|i| 100 + (i % w) as u8 / 2 + (i / w) as u8 / 4).collect();
        nv12.extend((0..w * h / 2).map(|i| if i % 2 == 0 { 80 + 4 * (i / w) as u8 } else { 170 - 4 * (i / w) as u8 }));
        for full_range in [false, true] {
            let pic = camera::Picture { w, h, nv12: nv12.clone(), matrix: 6, full_range };
            let (mut want, mut got) = (vec![0u8; (w * h * 4) as usize], vec![0u8; (w * h * 4) as usize]);
            to_bgra(&pic, &mut want);
            crate::cpu3d::shade::at_size(&nv12, (w, h), (6, full_range), (w, h), &mut got);
            // (colours between two rows are mixed there and taken from the nearest here: a quarter of a row's step)
            let worst = want.iter().zip(&got).map(|(a, b)| a.abs_diff(*b)).max().unwrap();
            assert!(worst <= 4, "{worst} (full levels: {full_range})");
        }
    }

    #[test]
    fn a_frame_for_the_host_keeps_its_shape_and_colours() {
        assert_eq!(fit((1920, 1080), (1000, 5000)), (1000, 563));
        assert_eq!(fit((1920, 1080), (5000, 540)), (960, 540));
        assert_eq!(fit((640, 480), (641, 481)), (640, 480));
        assert_eq!(fit((640, 480), (0, 0)), (1, 1));
        // red on the left, blue on the right, green below (BT.601, limited and full levels)
        for (full, colours) in [(false, [(81u8, 90u8, 240u8), (41, 240, 110), (145, 54, 34)]), (true, [(76, 85, 255), (29, 255, 107), (150, 44, 21)])] {
            let (w, h) = (64usize, 48usize);
            let which = |x: usize, y: usize| if y >= 24 { 2 } else { x / 32 };
            let mut nv12: Vec<u8> = (0..w * h).map(|i| colours[which(i % w, i / w)].0).collect();
            for i in 0..w * h / 4 {
                let v = colours[which(i % 32 * 2, i / 32 * 2)];
                nv12.extend([v.1, v.2]);
            }
            let mut out = vec![0u8; 32 * 24 * 4];
            crate::cpu3d::shade::at_size(&nv12, (64, 48), (6, full), (32, 24), &mut out);
            for (x, y, want) in [(8, 6, [0, 0, 255]), (24, 6, [255, 0, 0]), (8, 18, [0, 255, 0]), (31, 23, [0, 255, 0])] {
                let got = &out[4 * (y * 32 + x)..][..3];
                assert!(got.iter().zip(want).all(|(a, b)| a.abs_diff(b) <= 3), "{full} {x},{y}: {got:?}");
            }
        }
    }

    #[test]
    fn json_text_is_escaped_and_formats_list_every_field() {
        assert_eq!(json_str("a\"b\\c\nd"), "\"a\\\"b\\\\c\\u000ad\"");
        let f = camera::Format { index: 3, width: 1920, height: 1080, fps_num: 30000, fps_den: 1001, subtype: "MJPG".into() };
        assert_eq!(
            formats_json(&[f]),
            "[{\"index\":3,\"width\":1920,\"height\":1080,\"fps\":29.97,\"fps_num\":30000,\"fps_den\":1001,\"subtype\":\"MJPG\",\"path\":\"decoded\"}]"
        );
    }

    #[test]
    fn grey_white_and_black_convert_to_their_rgb() {
        let (w, h) = (4u32, 2u32);
        let mut nv12 = vec![128u8; 12];
        nv12[0] = 235;
        nv12[1] = 16;
        let pic = camera::Picture { w, h, nv12, matrix: 6, full_range: false };
        let mut out = vec![0u8; 32];
        to_bgra(&pic, &mut out);
        assert_eq!(&out[0..4], &[255, 255, 255, 255]);
        assert_eq!(&out[4..8], &[0, 0, 0, 255]);
        assert_eq!(out[8], 130); // grey 128: (128 - 16) * 255 / 219
    }
}
