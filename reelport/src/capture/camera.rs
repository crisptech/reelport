//! Cameras and capture cards through Media Foundation, called by hand like the rest of reelport: the device list
//! (MFEnumDeviceSources), each device's formats (its media source's stream types), and an open camera: a thread that
//! reads frames with a source reader and shows each one through the same Direct3D 11 renderer as playback, the moment
//! it comes (no clock to wait for). NV12 goes to the renderer's texture as it is, YUY2 is repacked to NV12 on the way
//! (no conversion step), and anything else (MJPEG above all) is decoded by Windows' own decoder inside the source
//! reader, which hands over NV12. On Linux the cameras are Video4Linux's (capture/camera/v4l2.rs): NV12 and YUYV
//! frames, handed to snapshots the same way; no window.

#[cfg(not(windows))]
mod v4l2;

use super::{plain, switches, Error, Kind, What};
use crate::render::{self, Renderer};
use crate::sys::*;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

const MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE: GUID = GUID(0xc60ac5fe, 0x252a, 0x478f, [0xa0, 0xef, 0xbc, 0x8f, 0xa5, 0xf7, 0xca, 0xd3]);
const MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID: GUID = GUID(0x8ac3587a, 0x4ae7, 0x42d8, [0x99, 0xe0, 0x0a, 0x60, 0x13, 0xee, 0xf9, 0x0f]);
const MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME: GUID = GUID(0x60d0e559, 0x52f8, 0x4fa2, [0xbb, 0xce, 0xac, 0xdb, 0x34, 0xa8, 0xec, 0x01]);
const MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK: GUID = GUID(0x58f0aad8, 0x22bf, 0x4f8a, [0xbb, 0x3d, 0xd2, 0xc4, 0x97, 0x8c, 0x6e, 0x2f]);
const MF_MT_MAJOR_TYPE: GUID = GUID(0x48eba18e, 0xf8c9, 0x4687, [0xbf, 0x11, 0x0a, 0x74, 0xc9, 0xf9, 0x6a, 0x8f]);
const MF_MT_SUBTYPE: GUID = GUID(0xf7e34c9a, 0x42e8, 0x4714, [0xb7, 0x4b, 0xcb, 0x29, 0xd7, 0x2c, 0x35, 0xe5]);
const MF_MT_FRAME_SIZE: GUID = GUID(0x1652c33d, 0xd6b2, 0x4012, [0xb8, 0x34, 0x72, 0x03, 0x08, 0x49, 0xa3, 0x7d]);
const MF_MT_FRAME_RATE: GUID = GUID(0xc459a2e8, 0x3d2c, 0x4e44, [0xb1, 0x32, 0xfe, 0xe5, 0x15, 0x6c, 0x7b, 0xb0]);
const MF_MT_DEFAULT_STRIDE: GUID = GUID(0x644b4e48, 0x1e02, 0x4516, [0xb0, 0xeb, 0xc0, 0x1c, 0xa9, 0xd4, 0x9a, 0xc6]);
const MF_MT_YUV_MATRIX: GUID = GUID(0x3e23d450, 0x2c75, 0x4d25, [0xa0, 0x0e, 0xb9, 0x16, 0x70, 0xd1, 0x23, 0x27]);
const MF_MT_VIDEO_NOMINAL_RANGE: GUID = GUID(0xc21b8ee5, 0xb956, 0x4071, [0x8d, 0xaf, 0x32, 0x5e, 0xdf, 0x5c, 0xab, 0x11]);
const MF_MEDIATYPE_VIDEO: GUID = GUID(0x73646976, 0, 0x10, [0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]);
const MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING: GUID = GUID(0x0f81da2c, 0xb537, 0x4672, [0xa8, 0xb2, 0xa6, 0x81, 0xb1, 0x73, 0x07, 0xa3]);
const MF_LOW_LATENCY: GUID = GUID(0x9c27891a, 0xed7a, 0x40e1, [0x88, 0xe8, 0xb2, 0x27, 0x27, 0xa0, 0x24, 0xee]);
const IID_IMF2DBUFFER: GUID = GUID(0x7dc9d5f9, 0x9ed9, 0x44ec, [0x9b, 0xbf, 0x06, 0x00, 0xbb, 0x58, 0x9f, 0xbb]);
/// MF_SOURCE_READER_FIRST_VIDEO_STREAM and MF_SOURCE_READER_ALL_STREAMS.
const FIRST_VIDEO: u32 = 0xFFFF_FFFC;
const ALL_STREAMS: u32 = 0xFFFF_FFFE;
/// MF_SOURCE_READERF_*
const READ_ERROR: u32 = 0x1;
const READ_END: u32 = 0x2;
const READ_TYPE_CHANGED: u32 = 0x20;

/// A FOURCC as Media Foundation's video subtype GUID ({FOURCC-0000-0010-8000-00AA00389B71}).
pub fn subtype_of(fourcc: &[u8; 4]) -> GUID {
    GUID(u32::from_le_bytes(*fourcc), 0, 0x10, [0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71])
}

/// A subtype's name: its FOURCC, or RGB32 / RGB24 / ARGB32 for the Direct3D format numbers Media Foundation uses
/// for those.
pub fn subtype_name(g: &GUID) -> String {
    match g.0 {
        22 => "RGB32".into(),
        21 => "ARGB32".into(),
        20 => "RGB24".into(),
        n => {
            let b = n.to_le_bytes();
            if b.iter().all(|c| c.is_ascii_graphic() || *c == b' ') {
                String::from_utf8_lossy(&b).trim().to_string()
            } else {
                format!("{n:#x}")
            }
        }
    }
}

// ---- Media Foundation, loaded when first used ------------------------------------------------------------------
pub(crate) struct Mf {
    create_attributes: unsafe extern "system" fn(*mut *mut c_void, u32) -> i32,
    pub(crate) create_media_type: unsafe extern "system" fn(*mut *mut c_void) -> i32,
    enum_device_sources: unsafe extern "system" fn(*mut c_void, *mut *mut *mut c_void, *mut u32) -> i32,
    create_device_source: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32,
    reader_from_source: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> i32,
    /// For recording (record.rs): MFCreateSample, MFCreateMemoryBuffer, MFCreateSinkWriterFromURL.
    pub(crate) create_sample: unsafe extern "system" fn(*mut *mut c_void) -> i32,
    pub(crate) create_memory_buffer: unsafe extern "system" fn(u32, *mut *mut c_void) -> i32,
    pub(crate) sink_writer_from_url: unsafe extern "system" fn(*const u16, *mut c_void, *mut c_void, *mut *mut c_void) -> i32,
}

pub(crate) fn mf() -> Result<&'static Mf, Error> {
    if cfg!(not(windows)) {
        return Err(Error::new(Kind::Device, "This needs Media Foundation, which only Windows has."));
    }
    static MF: OnceLock<Result<Mf, String>> = OnceLock::new();
    MF.get_or_init(|| {
        // SAFETY: system DLLs loaded by name; the exports have the documented signatures
        unsafe {
            let load = |dll: &str| {
                let h = LoadLibraryW(wide(dll).as_ptr());
                if h == 0 {
                    Err(format!("{dll} is missing (Media Foundation is not installed: on Windows N editions it is the Media Feature Pack)"))
                } else {
                    Ok(h)
                }
            };
            let (plat, mf, rw) = (load("mfplat.dll")?, load("mf.dll")?, load("mfreadwrite.dll")?);
            let get = |h: isize, name: &str| -> Result<*mut c_void, String> {
                let c = std::ffi::CString::new(name).unwrap_or_default();
                let p = GetProcAddress(h, c.as_ptr().cast());
                if p.is_null() {
                    Err(format!("{name} not found"))
                } else {
                    Ok(p)
                }
            };
            let startup = std::mem::transmute::<*mut c_void, unsafe extern "system" fn(u32, u32) -> i32>(get(plat, "MFStartup")?);
            let hr = startup(0x0002_0070, 0);
            if hr < 0 {
                return Err(format!("MFStartup failed ({:#010x})", hr as u32));
            }
            Ok(Mf {
                create_attributes: std::mem::transmute::<*mut c_void, unsafe extern "system" fn(*mut *mut c_void, u32) -> i32>(get(plat, "MFCreateAttributes")?),
                create_media_type: std::mem::transmute::<*mut c_void, unsafe extern "system" fn(*mut *mut c_void) -> i32>(get(plat, "MFCreateMediaType")?),
                enum_device_sources: std::mem::transmute::<*mut c_void, unsafe extern "system" fn(*mut c_void, *mut *mut *mut c_void, *mut u32) -> i32>(get(mf, "MFEnumDeviceSources")?),
                create_device_source: std::mem::transmute::<*mut c_void, unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32>(get(mf, "MFCreateDeviceSource")?),
                reader_from_source: std::mem::transmute::<*mut c_void, unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> i32>(get(rw, "MFCreateSourceReaderFromMediaSource")?),
                create_sample: std::mem::transmute::<*mut c_void, unsafe extern "system" fn(*mut *mut c_void) -> i32>(get(plat, "MFCreateSample")?),
                create_memory_buffer: std::mem::transmute::<*mut c_void, unsafe extern "system" fn(u32, *mut *mut c_void) -> i32>(get(plat, "MFCreateMemoryBuffer")?),
                sink_writer_from_url: std::mem::transmute::<*mut c_void, unsafe extern "system" fn(*const u16, *mut c_void, *mut c_void, *mut *mut c_void) -> i32>(get(rw, "MFCreateSinkWriterFromURL")?),
            })
        }
    })
    .as_ref()
    .map_err(|e| Error::new(Kind::Device, e.clone()))
}

// ---- attribute helpers (IMFAttributes slots) ----------------------------------------------------------------------
pub(crate) unsafe fn attrs(n: u32) -> Result<Com, Error> {
    let mut a = Com::null();
    let hr = (mf()?.create_attributes)(&mut a.0, n);
    if hr < 0 || a.is_null() {
        return Err(Error::new(Kind::Device, format!("MFCreateAttributes failed ({:#010x})", hr as u32)));
    }
    Ok(a)
}

pub(crate) unsafe fn set_guid(a: &Com, key: &GUID, v: &GUID) -> i32 {
    let f: unsafe extern "system" fn(*mut c_void, *const GUID, *const GUID) -> i32 = a.method(24);
    f(a.0, key, v)
}

pub(crate) unsafe fn set_u32(a: &Com, key: &GUID, v: u32) -> i32 {
    let f: unsafe extern "system" fn(*mut c_void, *const GUID, u32) -> i32 = a.method(21);
    f(a.0, key, v)
}

pub(crate) unsafe fn set_u64(a: &Com, key: &GUID, v: u64) -> i32 {
    let f: unsafe extern "system" fn(*mut c_void, *const GUID, u64) -> i32 = a.method(22);
    f(a.0, key, v)
}

unsafe fn set_string(a: &Com, key: &GUID, v: &str) -> i32 {
    let f: unsafe extern "system" fn(*mut c_void, *const GUID, *const u16) -> i32 = a.method(25);
    f(a.0, key, wide(v).as_ptr())
}

unsafe fn get_u32(a: &Com, key: &GUID) -> Option<u32> {
    let f: unsafe extern "system" fn(*mut c_void, *const GUID, *mut u32) -> i32 = a.method(7);
    let mut v = 0;
    (f(a.0, key, &mut v) >= 0).then_some(v)
}

unsafe fn get_u64(a: &Com, key: &GUID) -> Option<u64> {
    let f: unsafe extern "system" fn(*mut c_void, *const GUID, *mut u64) -> i32 = a.method(8);
    let mut v = 0;
    (f(a.0, key, &mut v) >= 0).then_some(v)
}

unsafe fn get_guid(a: &Com, key: &GUID) -> Option<GUID> {
    let f: unsafe extern "system" fn(*mut c_void, *const GUID, *mut GUID) -> i32 = a.method(10);
    let mut v = GUID::default();
    (f(a.0, key, &mut v) >= 0).then_some(v)
}

pub(crate) unsafe fn get_string(a: &Com, key: &GUID) -> Option<String> {
    let f: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut u16, *mut u32) -> i32 = a.method(13);
    let (mut p, mut n) = (null_mut(), 0u32);
    if f(a.0, key, &mut p, &mut n) < 0 || p.is_null() {
        return None;
    }
    let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n as usize));
    CoTaskMemFree(p.cast());
    Some(s)
}

// ---- the device list and formats ----------------------------------------------------------------------------------
/// A camera or capture card Windows lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Info {
    /// The device's symbolic link: stable while it stays plugged into the same port (what `open` takes).
    pub id: String,
    pub name: String,
}

/// The video devices that capture, in their number's order.
#[cfg(not(windows))]
pub fn list() -> Result<Vec<Info>, Error> {
    v4l2::list()
}

/// The video cameras and capture cards Windows lists, in its order.
#[cfg(windows)]
pub fn list() -> Result<Vec<Info>, Error> {
    // SAFETY: COM and Media Foundation calls with valid out-parameters; the array and its objects are released
    unsafe {
        CoInitializeEx(null_mut(), COINIT_MULTITHREADED);
        let a = attrs(1)?;
        set_guid(&a, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID);
        let (mut arr, mut n) = (null_mut::<*mut c_void>(), 0u32);
        let hr = (mf()?.enum_device_sources)(a.0, &mut arr, &mut n);
        if hr < 0 {
            return Err(plain(What::Camera, hr, "listing the cameras", true, || switches(What::Camera)));
        }
        let mut out = Vec::new();
        for i in 0..n as usize {
            let act = Com(*arr.add(i));
            let id = get_string(&act, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK);
            let name = get_string(&act, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME);
            if let Some(id) = id {
                out.push(Info { name: name.unwrap_or_else(|| id.clone()), id });
            }
        }
        if !arr.is_null() {
            CoTaskMemFree(arr.cast());
        }
        Ok(out)
    }
}

/// One format a device offers.
#[derive(Clone, Debug, PartialEq)]
pub struct Format {
    /// Its place in the device's own list.
    pub index: u32,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    /// "NV12", "YUY2", "MJPG", "RGB24" ...
    pub subtype: String,
}

impl Format {
    pub fn fps(&self) -> f64 {
        self.fps_num as f64 / self.fps_den.max(1) as f64
    }

    /// How it reaches the screen: "direct" (NV12), "repacked" (YUY2 to NV12 on the way), or "decoded" (by Windows'
    /// decoder in the source reader: MJPEG, RGB and the rest).
    pub fn path(&self) -> &'static str {
        match self.subtype.as_str() {
            "NV12" => "direct",
            "YUY2" => "repacked",
            _ => "decoded",
        }
    }

    unsafe fn of(index: u32, t: &Com) -> Format {
        let size = get_u64(t, &MF_MT_FRAME_SIZE).unwrap_or(0);
        let rate = get_u64(t, &MF_MT_FRAME_RATE).unwrap_or(0);
        let sub = get_guid(t, &MF_MT_SUBTYPE).unwrap_or_default();
        Format {
            index,
            width: (size >> 32) as u32,
            height: size as u32,
            fps_num: (rate >> 32) as u32,
            fps_den: rate as u32,
            subtype: subtype_name(&sub),
        }
    }
}

/// An opened device's media source (shut down when dropped).
struct Source(Com);

impl Drop for Source {
    fn drop(&mut self) {
        // SAFETY: IMFMediaSource::Shutdown on a live source
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void) -> i32 = self.0.method(12);
            f(self.0 .0);
        }
    }
}

unsafe fn open_source(id: &str) -> Result<Source, Error> {
    CoInitializeEx(null_mut(), COINIT_MULTITHREADED);
    let a = attrs(2)?;
    set_guid(&a, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID);
    set_string(&a, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, id);
    let mut s = Com::null();
    let hr = (mf()?.create_device_source)(a.0, &mut s.0);
    if hr < 0 || s.is_null() {
        return Err(plain(What::Camera, hr, "opening the camera", true, || switches(What::Camera)));
    }
    Ok(Source(s))
}

/// The source's first stream's media type handler.
unsafe fn handler(src: &Source) -> Result<Com, Error> {
    let fail = |hr: i32, what: &str| plain(What::Camera, hr, what, true, || switches(What::Camera));
    let make_pd: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 = src.0.method(8);
    let mut pd = Com::null();
    let hr = make_pd(src.0 .0, &mut pd.0);
    if hr < 0 {
        return Err(fail(hr, "reading the camera's formats"));
    }
    let get_sd: unsafe extern "system" fn(*mut c_void, u32, *mut i32, *mut *mut c_void) -> i32 = pd.method(34);
    let (mut sel, mut sd) = (0, Com::null());
    let hr = get_sd(pd.0, 0, &mut sel, &mut sd.0);
    if hr < 0 {
        return Err(fail(hr, "reading the camera's streams"));
    }
    let get_h: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 = sd.method(34);
    let mut h = Com::null();
    let hr = get_h(sd.0, &mut h.0);
    if hr < 0 {
        return Err(fail(hr, "reading the camera's formats"));
    }
    Ok(h)
}

unsafe fn native_types(h: &Com) -> Vec<(Format, Com)> {
    let count: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32 = h.method(4);
    let by_index: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32 = h.method(5);
    let mut n = 0;
    count(h.0, &mut n);
    let mut out = Vec::new();
    for i in 0..n.min(512) {
        let mut t = Com::null();
        if by_index(h.0, i, &mut t.0) >= 0 && !t.is_null() {
            out.push((Format::of(i, &t), t));
        }
    }
    out
}

/// The test pattern's id (M15 15g): a camera inside reelport whose frames are drawn by `pattern` (numbered, with a
/// CRC'd block code) and handed on exactly as a device's frames are: shown, recorded, snapshotted. Frame n is timed
/// at n / fps seconds of the performance counter, so every whole second has a frame (and the test tone,
/// `mic::TONE`, a click there). It is never in the device list; a host opens it by this id.
pub const PATTERN: &str = "reelport:pattern";

/// The test pattern's formats: 1280x720 at 30 fps and 1920x1080 at 30 and 60 fps, each in NV12 and YUY2.
pub fn pattern_formats() -> Vec<Format> {
    let mut v = Vec::new();
    for (w, h, fps) in [(1280, 720, 30), (1920, 1080, 30), (1920, 1080, 60)] {
        for sub in ["NV12", "YUY2"] {
            v.push(Format { index: v.len() as u32, width: w, height: h, fps_num: fps, fps_den: 1, subtype: sub.into() });
        }
    }
    v
}

/// The formats a device offers, in its own order.
pub fn formats(id: &str) -> Result<Vec<Format>, Error> {
    if id == PATTERN {
        return Ok(pattern_formats());
    }
    #[cfg(not(windows))]
    return v4l2::formats(id);
    // SAFETY: Media Foundation calls on objects made here
    #[cfg(windows)]
    unsafe {
        let src = open_source(id)?;
        let h = handler(&src)?;
        Ok(native_types(&h).into_iter().map(|(f, _)| f).collect())
    }
}

/// What a host asks for: 0 (or an empty subtype) for "any". Among the formats that match, the largest picture up to
/// 1920x1080 wins, then the highest frame rate, then NV12 before YUY2 before MJPEG before the rest.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Want {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub subtype: String,
}

/// What a host asked for, in words ("800x600 at 60 fps in YUY2", "a format at 60 fps").
pub fn describe(want: &Want) -> String {
    let mut s = match (want.width, want.height) {
        (0, 0) => "a format".to_string(),
        (w, 0) => format!("a {w}-wide format"),
        (0, h) => format!("a {h}-high format"),
        (w, h) => format!("{w}x{h}"),
    };
    if want.fps > 0.0 {
        s += &format!(" at {} fps", want.fps);
    }
    if !want.subtype.is_empty() {
        s += &format!(" in {}", want.subtype);
    }
    s
}

/// The index into `list` of the format to use, or None when none matches.
pub fn choose(list: &[Format], want: &Want) -> Option<usize> {
    let rank = |s: &str| match s {
        "NV12" => 0,
        "YUY2" => 1,
        "MJPG" => 2,
        _ => 3,
    };
    list.iter()
        .enumerate()
        .filter(|(_, f)| {
            (want.width == 0 || f.width == want.width)
                && (want.height == 0 || f.height == want.height)
                && (want.fps <= 0.0 || (f.fps() - want.fps).abs() < 0.05 * want.fps.max(1.0))
                && (want.subtype.is_empty() || f.subtype.eq_ignore_ascii_case(&want.subtype))
                && f.width > 0
                && f.height > 0
        })
        .max_by(|(_, a), (_, b)| {
            let key = |f: &Format| {
                let area = f.width as u64 * f.height as u64;
                let fits = area <= 1920 * 1080;
                (fits, if fits { area } else { u64::MAX - area }, (f.fps() * 1000.0) as u64, 3 - rank(&f.subtype))
            };
            key(a).cmp(&key(b))
        })
        .map(|(i, _)| i)
}

// ---- an open camera ---------------------------------------------------------------------------------------------
/// RP_HIDDEN: the window is made but never shown.
pub const HIDDEN: u32 = 4096;
/// Test switch: YUY2 frames go to the texture as they are, not repacked (the picture is wrong: the control for the
/// YUY2 test).
pub const TEST_NO_REPACK: u32 = 1 << 30;
/// Test switch: frames are read but never shown (the control for the first-picture and shown counts).
pub const TEST_NO_PRESENT: u32 = 1 << 29;

/// One frame as the camera thread saw it: the sample's own time, when it arrived, and when it was presented
/// (performance-counter seconds; 0 when not shown).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Logged {
    pub time: f64,
    pub arrived: f64,
    pub shown: f64,
}

#[derive(Default)]
pub struct Counts {
    pub frames: u64,
    pub shown: u64,
    /// Frames whose time came more than 1.5 periods after the one before (frames the camera or the pipeline lost).
    pub gaps: u64,
    pub type_changes: u64,
    pub opened_at: f64,
    pub first_frame: f64,
    pub first_shown: f64,
    pub last: Logged,
    pub log: VecDeque<Logged>,
    pub error: Option<Error>,
    pub ended: bool,
}

/// The picture asked for by a snapshot: NV12, `w` x `h`.
pub struct Picture {
    pub w: u32,
    pub h: u32,
    pub nv12: Vec<u8>,
    pub matrix: u8,
    pub full_range: bool,
}

pub struct Shared {
    pub counts: Mutex<Counts>,
    stop: AtomicBool,
    hwnd: AtomicIsize,
    pub format: Format,
    /// The type the reader hands over: "NV12" or "YUY2".
    pub output: String,
    snap: Mutex<(u32, Option<Picture>)>,
    snap_cv: Condvar,
    flags: u32,
    pub window_closed: AtomicBool,
    pub live_threads: AtomicU32,
    /// The recording the frames also go to (rp_record_start), if any.
    pub recorder: Mutex<Option<Arc<super::record::Recorder>>>,
}

pub struct Camera {
    pub shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// Cameras open now and their threads running (a leak check: both are 0 once every camera is closed).
pub static LIVE: AtomicU32 = AtomicU32::new(0);
pub static THREADS: AtomicU32 = AtomicU32::new(0);

/// The size of the window a camera opens: its picture fitted into 1280x720 (never larger than the picture).
fn window_size(w: u32, h: u32) -> (u32, u32) {
    render::fit_size((w, h), (1280, 720))
}

struct Opened {
    /// The source reader and its device (None for the test pattern).
    reader: Option<Com>,
    _source: Option<Source>,
    format: Format,
    output: String,
    width: u32,
    height: u32,
    matrix: u8,
    full_range: bool,
}

/// The test pattern opened at the format `want` picks (`PATTERN`).
fn open_pattern(want: &Want) -> Result<Opened, Error> {
    let list = pattern_formats();
    let Some(k) = choose(&list, want) else {
        return Err(Error::new(Kind::Format, format!("The test pattern doesn't offer {}; it offers {} formats.", describe(want), list.len())));
    };
    let f = list[k].clone();
    Ok(Opened { reader: None, _source: None, output: f.subtype.clone(), width: f.width, height: f.height, matrix: 1, full_range: false, format: f })
}

unsafe fn open_reader(id: &str, want: &Want) -> Result<Opened, Error> {
    if id == PATTERN {
        return open_pattern(want);
    }
    let fail = |hr: i32, what: &str| plain(What::Camera, hr, what, true, || switches(What::Camera));
    let src = open_source(id)?;
    let h = handler(&src)?;
    let types = native_types(&h);
    let list: Vec<Format> = types.iter().map(|(f, _)| f.clone()).collect();
    let Some(k) = choose(&list, want) else {
        let asked = describe(want);
        return Err(Error::new(Kind::Format, format!("The camera doesn't offer {asked}; it offers {} formats (rp_camera_formats_json lists them).", list.len())));
    };
    let (format, native) = (&types[k].0, &types[k].1);
    let set: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32 = h.method(6);
    let hr = set(h.0, native.0);
    if hr < 0 {
        return Err(fail(hr, "choosing the format"));
    }
    let decode = format.path() == "decoded";
    let a = attrs(3)?;
    set_u32(&a, &MF_LOW_LATENCY, 1);
    if decode {
        set_u32(&a, &MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1);
    }
    let mut reader = Com::null();
    let hr = (mf()?.reader_from_source)(src.0 .0, a.0, &mut reader.0);
    if hr < 0 || reader.is_null() {
        return Err(fail(hr, "starting the camera"));
    }
    let select: unsafe extern "system" fn(*mut c_void, u32, i32) -> i32 = reader.method(4);
    select(reader.0, ALL_STREAMS, 0);
    select(reader.0, FIRST_VIDEO, 1);
    let set_out: unsafe extern "system" fn(*mut c_void, u32, *mut u32, *mut c_void) -> i32 = reader.method(7);
    let hr = if decode {
        let mut t = Com::null();
        let hr = (mf()?.create_media_type)(&mut t.0);
        if hr < 0 {
            return Err(fail(hr, "making the output format"));
        }
        set_guid(&t, &MF_MT_MAJOR_TYPE, &MF_MEDIATYPE_VIDEO);
        set_guid(&t, &MF_MT_SUBTYPE, &subtype_of(b"NV12"));
        set_u64(&t, &MF_MT_FRAME_SIZE, ((format.width as u64) << 32) | format.height as u64);
        set_u64(&t, &MF_MT_FRAME_RATE, ((format.fps_num as u64) << 32) | format.fps_den as u64);
        set_out(reader.0, FIRST_VIDEO, null_mut(), t.0)
    } else {
        set_out(reader.0, FIRST_VIDEO, null_mut(), native.0)
    };
    if hr < 0 {
        return Err(if decode {
            Error::new(Kind::Format, format!("Windows has no decoder for the camera's {} format ({:#010x}).", format.subtype, hr as u32))
        } else {
            fail(hr, "choosing the format")
        });
    }
    let (output, width, height, matrix, full_range) = output_type(&reader)?;
    Ok(Opened { reader: Some(reader), _source: Some(src), format: format.clone(), output, width, height, matrix, full_range })
}

/// The reader's output: subtype, size, colour matrix (H.264's numbering: 1 BT.709, 6 BT.601, 2 unknown) and range.
unsafe fn output_type(reader: &Com) -> Result<(String, u32, u32, u8, bool), Error> {
    let get: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32 = reader.method(6);
    let mut t = Com::null();
    let hr = get(reader.0, FIRST_VIDEO, &mut t.0);
    if hr < 0 {
        return Err(plain(What::Camera, hr, "reading the format", true, || switches(What::Camera)));
    }
    let size = get_u64(&t, &MF_MT_FRAME_SIZE).unwrap_or(0);
    let sub = subtype_name(&get_guid(&t, &MF_MT_SUBTYPE).unwrap_or_default());
    // MFVideoTransferMatrix: 1 BT.709, 2 BT.601; MFNominalRange: 1 full (0-255), 2 limited (16-235)
    let matrix = match get_u32(&t, &MF_MT_YUV_MATRIX) {
        Some(1) => 1,
        Some(2) => 6,
        _ => 2,
    };
    let full_range = get_u32(&t, &MF_MT_VIDEO_NOMINAL_RANGE) == Some(1);
    let _ = get_u32(&t, &MF_MT_DEFAULT_STRIDE);
    if sub != "NV12" && sub != "YUY2" {
        return Err(Error::new(Kind::Format, format!("The camera's frames came as {sub}, which reelport doesn't show.")));
    }
    Ok((sub, (size >> 32) as u32, size as u32, matrix, full_range))
}

windows_api! {
    #[link(name = "user32")]
    extern "system" {
        fn PeekMessageW(msg: *mut MSG, hwnd: HWND, min: u32, max: u32, remove: u32) -> i32;
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, w: usize, l: isize) -> isize {
    match msg {
        WM_ERASEBKGND => {
            // black until the first frame is presented (without this the new window showed white for the half second
            // the camera takes to start)
            let mut r = RECT::default();
            GetClientRect(hwnd, &mut r);
            FillRect(w as isize, &r, GetStockObject(BLACK_BRUSH));
            1
        }
        WM_CLOSE => {
            let p = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Shared;
            if !p.is_null() {
                (*p).window_closed.store(true, Ordering::Release);
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

/// The window a camera shows in when the host gives none.
unsafe fn make_window(shared: &Arc<Shared>, w: u32, h: u32) -> HWND {
    static CLASS: OnceLock<Vec<u16>> = OnceLock::new();
    let class = CLASS.get_or_init(|| {
        let name = wide("reelport camera");
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: wndproc,
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: GetModuleHandleW(null()),
            hIcon: 0,
            hCursor: LoadCursorW(0, IDC_ARROW),
            hbrBackground: GetStockObject(BLACK_BRUSH),
            lpszMenuName: null(),
            lpszClassName: name.as_ptr(),
            hIconSm: 0,
        };
        RegisterClassExW(&wc);
        name
    });
    SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    let (cw, ch) = window_size(w, h);
    let mut r = RECT { left: 0, top: 0, right: cw as i32, bottom: ch as i32 };
    AdjustWindowRectEx(&mut r, WS_OVERLAPPEDWINDOW, 0, WS_EX_APPWINDOW);
    let title = wide("Camera");
    let hwnd = CreateWindowExW(
        WS_EX_APPWINDOW,
        class.as_ptr(),
        title.as_ptr(),
        WS_OVERLAPPEDWINDOW,
        40,
        40,
        r.right - r.left,
        r.bottom - r.top,
        0,
        0,
        GetModuleHandleW(null()),
        null_mut(),
    );
    if hwnd != 0 {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Arc::as_ptr(shared) as isize);
    }
    hwnd
}

/// A frame as the source reader hands it over: its octets from the first row, rows `pitch` apart; NV12's chroma
/// starts after `luma_rows` rows (a decoder may pad 1080 to 1088).
pub struct Src<'a> {
    pub data: &'a [u8],
    pub pitch: usize,
    pub yuy2: bool,
    pub luma_rows: usize,
}

impl Src<'_> {
    /// Whether a `w` x `h` frame fits in the octets.
    pub fn holds(&self, w: usize, h: usize) -> bool {
        let row = if self.yuy2 { 2 * w } else { w };
        if self.pitch < row || h == 0 {
            return false;
        }
        let rows = if self.yuy2 { h } else { self.luma_rows.max(h) + h / 2 };
        self.pitch * (rows - 1) + row <= self.data.len()
    }
}

/// The luma rows an NV12 buffer of `len` octets with rows `pitch` apart was made with (at least `h`).
pub fn luma_rows(len: usize, pitch: usize, h: usize) -> usize {
    ((len / pitch.max(1)) * 2 / 3).max(h)
}

/// Copies a `w` x `h` frame into NV12: luma row y at `y * dp` of `luma`, chroma row y at `y * dp` of `chroma`. NV12
/// rows go as they are; YUY2 is repacked on the way (luma from every other octet, chroma from the even rows: U at
/// 4k+1 and V at 4k+3 for the pixel pair k). The frame must hold (`Src::holds`).
pub fn to_nv12(src: &Src, w: usize, h: usize, luma: &mut [u8], chroma: &mut [u8], dp: usize) {
    for y in 0..h {
        let s = &src.data[y * src.pitch..];
        let d = &mut luma[y * dp..y * dp + w];
        if src.yuy2 {
            for (x, o) in d.iter_mut().enumerate() {
                *o = s[2 * x];
            }
            if y % 2 == 0 {
                let c = &mut chroma[y / 2 * dp..y / 2 * dp + w];
                for (i, o) in c.iter_mut().enumerate() {
                    *o = s[4 * (i / 2) + 1 + 2 * (i % 2)];
                }
            }
        } else {
            d.copy_from_slice(&s[..w]);
        }
    }
    if !src.yuy2 {
        let at = src.pitch * src.luma_rows;
        for y in 0..h / 2 {
            chroma[y * dp..y * dp + w].copy_from_slice(&src.data[at + y * src.pitch..][..w]);
        }
    }
}

/// Copies a frame into the NV12 texture (`to_nv12`).
unsafe fn upload(context: &Com, tex: &Com, src: &Src, w: u32, h: u32) -> Result<(), String> {
    let map: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32, u32, *mut D3D11_MAPPED_SUBRESOURCE) -> i32 = context.method(slot::CTX_MAP);
    let mut m = D3D11_MAPPED_SUBRESOURCE { pData: null_mut(), RowPitch: 0, DepthPitch: 0 };
    let hr = map(context.0, tex.0, 0, D3D11_MAP_WRITE_DISCARD, 0, &mut m);
    if hr < 0 || m.pData.is_null() {
        return Err(format!("Map (camera frame) failed ({:#010x})", hr as u32));
    }
    let dp = m.RowPitch as usize;
    let (w, h) = (w as usize, h as usize);
    if dp >= w {
        let dst = m.pData as *mut u8;
        // the texture is w x h NV12: h luma rows, then h / 2 chroma rows, all `dp` apart
        let luma = std::slice::from_raw_parts_mut(dst, dp * h);
        let chroma = std::slice::from_raw_parts_mut(dst.add(dp * h), dp * (h / 2));
        to_nv12(src, w, h, luma, chroma, dp);
    }
    let unmap: unsafe extern "system" fn(*mut c_void, *mut c_void, u32) = context.method(slot::CTX_UNMAP);
    unmap(context.0, tex.0, 0);
    Ok(())
}

impl Camera {
    /// Opens camera `id` at the format `want` picks and starts showing it: in `hwnd` (the host's window, drawn into
    /// whole) or, for 0, in a window of its own. Returns once the camera has taken the format (errors here are the
    /// device's: not found, refused, busy, the format); the first frame follows.
    pub fn open(id: &str, want: &Want, hwnd: HWND, flags: u32) -> Result<Camera, Error> {
        let opened_at = qpc_seconds();
        let (tx, rx) = std::sync::mpsc::channel::<Result<Arc<Shared>, Error>>();
        let (id, want) = (id.to_string(), want.clone());
        THREADS.fetch_add(1, Ordering::AcqRel);
        let thread = std::thread::Builder::new()
            .name("reelport camera".into())
            .spawn(move || {
                #[cfg(not(windows))]
                v4l2::run(&v4l2::Kernel, &id, &want, hwnd, flags, opened_at, tx);
                // SAFETY: Media Foundation and Direct3D calls on objects this thread makes and owns
                #[cfg(windows)]
                unsafe {
                    run(&id, &want, hwnd, flags, opened_at, tx)
                };
                THREADS.fetch_sub(1, Ordering::AcqRel);
            })
            .map_err(|e| {
                THREADS.fetch_sub(1, Ordering::AcqRel);
                Error::new(Kind::Device, format!("no thread for the camera ({e})"))
            })?;
        match rx.recv() {
            Ok(Ok(shared)) => {
                LIVE.fetch_add(1, Ordering::AcqRel);
                Ok(Camera { shared, thread: Some(thread) })
            }
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                Err(Error::new(Kind::Device, "the camera thread ended before the camera opened"))
            }
        }
    }

    /// The next frame as NV12 (waits up to `timeout` seconds for it).
    pub fn snapshot(&self, timeout: f64) -> Option<Picture> {
        let s = &self.shared;
        let mut g = s.snap.lock().unwrap_or_else(|e| e.into_inner());
        g.0 += 1;
        g.1 = None;
        let end = std::time::Instant::now() + std::time::Duration::from_secs_f64(timeout.max(0.0));
        while g.1.is_none() {
            let now = std::time::Instant::now();
            if now >= end || s.counts.lock().unwrap_or_else(|e| e.into_inner()).ended {
                g.0 = g.0.saturating_sub(1);
                return None;
            }
            g = s.snap_cv.wait_timeout(g, end - now).unwrap_or_else(|e| e.into_inner()).0;
        }
        g.1.take()
    }

    pub fn hwnd(&self) -> HWND {
        self.shared.hwnd.load(Ordering::Acquire)
    }
}

impl Drop for Camera {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        LIVE.fetch_sub(1, Ordering::AcqRel);
    }
}

/// What the camera thread shows frames with.
struct Show<'a> {
    s: &'a Shared,
    renderer: &'a mut Renderer,
    tex: &'a render::Upload,
    hwnd: HWND,
    size: (u32, u32),
    w: u32,
    h: u32,
    matrix: u8,
    full_range: bool,
}

/// One frame from the device or the test pattern: shown (its time given to the renderer), handed to the recording
/// when there is one, and kept for a snapshot that waits. Returns when it was presented (0: not shown).
unsafe fn deliver(v: &mut Show, src: &Src, time: f64) -> f64 {
    let (wu, hu) = (v.w as usize, v.h as usize);
    if !src.holds(wu, hu) {
        return 0.0;
    }
    let s = v.s;
    let mut shown = 0.0;
    // the control for the YUY2 test: the octets taken for NV12 as they are
    let raw = Src { data: src.data, pitch: src.pitch, yuy2: false, luma_rows: 0 };
    let up = upload(&v.renderer.device().context, &v.tex.texture, if s.flags & TEST_NO_REPACK != 0 && src.yuy2 { &raw } else { src }, v.w, v.h);
    if up.is_ok() && s.flags & TEST_NO_PRESENT == 0 {
        let cs = render::client_size(v.hwnd);
        if cs != v.size && cs.0 > 0 && cs.1 > 0 {
            let _ = v.renderer.resize(cs.0, cs.1);
            v.size = cs;
        }
        if v.renderer.draw(Some(0), 0, time).is_ok() {
            shown = qpc_seconds();
        }
    }
    keep(s, src, time, v.w, v.h, v.matrix, v.full_range);
    shown
}

/// A frame handed to the recording when there is one, and kept for a snapshot that waits.
fn keep(s: &Shared, src: &Src, time: f64, w: u32, h: u32, matrix: u8, full_range: bool) {
    let (wu, hu) = (w as usize, h as usize);
    let rec = s.recorder.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(r) = rec {
        r.push_video(src, wu, hu, time);
    }
    if s.snap.lock().unwrap_or_else(|e| e.into_inner()).0 > 0 {
        let mut nv12 = vec![0u8; wu * hu * 3 / 2];
        let (luma, chroma) = nv12.split_at_mut(wu * hu);
        to_nv12(src, wu, hu, luma, chroma, wu);
        let mut g = s.snap.lock().unwrap_or_else(|e| e.into_inner());
        if g.0 > 0 {
            g.0 -= 1;
            g.1 = Some(Picture { w, h, nv12, matrix, full_range });
            s.snap_cv.notify_all();
        }
    }
}

/// The test pattern's frame `n` (timed at `t`) drawn into `buf`, which holds a frame.
fn draw_pattern(buf: &mut [u8], w: usize, h: usize, yuy2: bool, n: u64, t: f64) -> Src<'_> {
    let us = (t * 1e6).round() as u64 as u32;
    let pitch = if yuy2 {
        super::pattern::draw_yuy2(buf, w, h, 2 * w, n as u32, us);
        2 * w
    } else {
        super::pattern::draw_nv12(buf, w, h, w, n as u32, us);
        w
    };
    Src { data: buf, pitch, yuy2, luma_rows: h }
}

/// A frame's numbers: counted, its gap (if its time came more than 1.5 periods after the last), the log.
fn count(s: &Shared, time: f64, arrived: f64, shown: f64, last_time: &mut Option<f64>, period: f64) {
    let mut c = s.counts.lock().unwrap_or_else(|e| e.into_inner());
    c.frames += 1;
    if c.first_frame == 0.0 {
        c.first_frame = arrived;
    }
    if shown > 0.0 {
        c.shown += 1;
        if c.first_shown == 0.0 {
            c.first_shown = shown;
        }
    }
    if let Some(t) = *last_time {
        if time - t > 1.5 * period {
            c.gaps += 1;
        }
    }
    *last_time = Some(time);
    let l = Logged { time, arrived, shown };
    c.last = l;
    c.log.push_back(l);
    while c.log.len() > 4096 {
        c.log.pop_front();
    }
}

/// The camera thread: opens the device, makes the window and the renderer, then reads and shows frames until it is
/// stopped, its window is closed or the device fails.
#[cfg_attr(not(windows), allow(dead_code))]
unsafe fn run(id: &str, want: &Want, host: HWND, flags: u32, opened_at: f64, tx: std::sync::mpsc::Sender<Result<Arc<Shared>, Error>>) {
    CoInitializeEx(null_mut(), COINIT_MULTITHREADED);
    // the device made while the camera opens (the first device of a process takes about 200 ms here)
    let device = std::thread::spawn(|| render::create_device(0, &|_| {}));
    let o = match open_reader(id, want) {
        Ok(o) => o,
        Err(e) => {
            let _ = tx.send(Err(e));
            drop(device.join());
            return;
        }
    };
    let shared = Arc::new(Shared {
        counts: Mutex::new(Counts { opened_at, ..Counts::default() }),
        stop: AtomicBool::new(false),
        hwnd: AtomicIsize::new(0),
        format: o.format.clone(),
        output: o.output.clone(),
        snap: Mutex::new((0, None)),
        snap_cv: Condvar::new(),
        flags,
        window_closed: AtomicBool::new(false),
        live_threads: AtomicU32::new(0),
        recorder: Mutex::new(None),
    });
    let own = host == 0;
    let hwnd = if own { make_window(&shared, o.width, o.height) } else { host };
    shared.hwnd.store(hwnd, Ordering::Release);
    let renderer = device
        .join()
        .map_err(|_| "the device thread failed".to_string())
        .and_then(|d| d)
        .and_then(Renderer::new)
        .and_then(|mut r| {
            let (cw, ch) = render::client_size(hwnd);
            r.attach(hwnd, cw, ch)?;
            let tex = render::Upload::new(&r.device().device, (o.width & !1, o.height & !1))?;
            let colour = render::colour_bits(o.matrix, o.full_range, (0, 0, o.width & !1, o.height & !1), (o.width & !1, o.height & !1), 8);
            r.set_source(&tex.texture, 1, DXGI_FORMAT_NV12, &colour, (o.width & !1, o.height & !1))?;
            Ok((r, tex))
        });
    let (mut renderer, tex) = match renderer {
        Ok(v) => v,
        Err(e) => {
            if own && hwnd != 0 {
                DestroyWindow(hwnd);
            }
            let _ = tx.send(Err(Error::new(Kind::Device, format!("The graphics card couldn't show the camera ({e})."))));
            return;
        }
    };
    // the window shows black at once (a black frame presented before it is shown: no white window while the camera
    // starts), then the camera's frames
    let _ = renderer.draw(None, 0, 0.0);
    if own && flags & HIDDEN == 0 {
        ShowWindow(hwnd, SW_SHOW);
    }
    let _ = tx.send(Ok(shared.clone()));
    let s = &*shared;
    let yuy2 = o.output == "YUY2";
    let (w, h) = (o.width & !1, o.height & !1);
    let period = o.format.fps_den.max(1) as f64 / o.format.fps_num.max(1) as f64;
    let mut v = Show { s, renderer: &mut renderer, tex: &tex, hwnd, size: render::client_size(hwnd), w, h, matrix: o.matrix, full_range: o.full_range };
    let mut last_time = None::<f64>;
    // the test pattern: frame n at n / fps seconds (the next one after now), drawn into a buffer of its own
    let (num, den) = (o.format.fps_num.max(1) as f64, o.format.fps_den.max(1) as f64);
    let mut n = (qpc_seconds() * num / den).ceil() as u64 + 1;
    let mut drawn = if o.reader.is_none() { vec![0u8; if yuy2 { 2 * w as usize * h as usize } else { w as usize * h as usize * 3 / 2 }] } else { Vec::new() };
    loop {
        if own {
            let mut msg: MSG = std::mem::zeroed();
            while PeekMessageW(&mut msg, 0, 0, 0, 1) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if s.stop.load(Ordering::Acquire) || s.window_closed.load(Ordering::Acquire) {
            break;
        }
        let Some(reader) = &o.reader else {
            // the test pattern
            let t = n as f64 * den / num;
            let now = qpc_seconds();
            if t - now > 0.0005 {
                std::thread::sleep(std::time::Duration::from_secs_f64((t - now).min(0.01)));
                continue;
            }
            if now - t > 3.0 * period {
                // fell behind (the PC was busy): on from now, the frames missed are a gap
                n = (now * num / den).floor() as u64;
                continue;
            }
            let src = draw_pattern(&mut drawn, w as usize, h as usize, yuy2, n, t);
            let arrived = qpc_seconds();
            let shown = deliver(&mut v, &src, t);
            count(s, t, arrived, shown, &mut last_time, period);
            n += 1;
            continue;
        };
        let read: unsafe extern "system" fn(*mut c_void, u32, u32, *mut u32, *mut u32, *mut i64, *mut *mut c_void) -> i32 = reader.method(9);
        let (mut stream, mut rflags, mut ts, mut sample) = (0u32, 0u32, 0i64, Com::null());
        let hr = read(reader.0, FIRST_VIDEO, 0, &mut stream, &mut rflags, &mut ts, &mut sample.0);
        let arrived = qpc_seconds();
        if s.stop.load(Ordering::Acquire) {
            break;
        }
        if hr < 0 || rflags & (READ_ERROR | READ_END) != 0 {
            let hr = if hr < 0 { hr } else { 0xC00D_3EA2u32 as i32 };
            let e = plain(What::Camera, hr, "reading a frame", false, || switches(What::Camera));
            let mut c = s.counts.lock().unwrap_or_else(|e| e.into_inner());
            c.error = Some(e);
            c.ended = true;
            break;
        }
        if rflags & READ_TYPE_CHANGED != 0 {
            s.counts.lock().unwrap_or_else(|e| e.into_inner()).type_changes += 1;
        }
        if sample.is_null() {
            continue;
        }
        let time = ts as f64 / 1e7;
        // the frame's octets: a 2D buffer's own pitch when it has one, else rows of the picture's width
        let to_contiguous: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 = sample.method(41);
        let mut buf = Com::null();
        if to_contiguous(sample.0, &mut buf.0) < 0 || buf.is_null() {
            continue;
        }
        let mut shown = 0.0;
        let two_d = buf.query(&IID_IMF2DBUFFER).ok();
        let (mut p, mut len) = (null_mut::<u8>(), 0u32);
        let pitch: isize;
        let locked = if let Some(b2) = &two_d {
            let lock: unsafe extern "system" fn(*mut c_void, *mut *mut u8, *mut i32) -> i32 = b2.method(3);
            let mut pi = 0i32;
            let ok = lock(b2.0, &mut p, &mut pi) >= 0;
            pitch = pi as isize;
            let cur: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32 = buf.method(5);
            cur(buf.0, &mut len);
            ok
        } else {
            let lock: unsafe extern "system" fn(*mut c_void, *mut *mut u8, *mut u32, *mut u32) -> i32 = buf.method(3);
            let ok = lock(buf.0, &mut p, null_mut(), &mut len) >= 0;
            pitch = if yuy2 { 2 * o.width as isize } else { o.width as isize };
            ok
        };
        if locked && !p.is_null() && pitch > 0 && len > 0 {
            let (hu, pu) = (h as usize, pitch as usize);
            let data = std::slice::from_raw_parts(p as *const u8, len as usize);
            // NV12's chroma follows the luma rows the buffer was made with (a decoder may pad 1080 to 1088)
            let src = Src { data, pitch: pu, yuy2, luma_rows: if yuy2 { hu } else { luma_rows(len as usize, pu, hu) } };
            shown = deliver(&mut v, &src, time);
        }
        if locked {
            if let Some(b2) = &two_d {
                let unlock: unsafe extern "system" fn(*mut c_void) -> i32 = b2.method(4);
                unlock(b2.0);
            } else {
                let unlock: unsafe extern "system" fn(*mut c_void) -> i32 = buf.method(4);
                unlock(buf.0);
            }
        }
        count(s, time, arrived, shown, &mut last_time, period);
    }
    s.counts.lock().unwrap_or_else(|e| e.into_inner()).ended = true;
    s.snap_cv.notify_all();
    drop(o);
    drop(renderer);
    drop(tex);
    if own && hwnd != 0 {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        DestroyWindow(hwnd);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(index: u32, w: u32, h: u32, fps: u32, sub: &str) -> Format {
        Format { index, width: w, height: h, fps_num: fps, fps_den: 1, subtype: sub.into() }
    }

    #[test]
    fn the_format_chosen_is_the_largest_up_to_1080p_then_the_fastest_then_nv12() {
        let list = [
            f(0, 640, 480, 30, "YUY2"),
            f(1, 1280, 720, 30, "MJPG"),
            f(2, 1920, 1080, 30, "MJPG"),
            f(3, 1920, 1080, 30, "NV12"),
            f(4, 1920, 1080, 60, "MJPG"),
            f(5, 3840, 2160, 30, "MJPG"),
        ];
        assert_eq!(choose(&list, &Want::default()), Some(4));
        assert_eq!(choose(&list, &Want { fps: 30.0, ..Want::default() }), Some(3));
        assert_eq!(choose(&list, &Want { width: 1280, height: 720, ..Want::default() }), Some(1));
        assert_eq!(choose(&list, &Want { subtype: "yuy2".into(), ..Want::default() }), Some(0));
        assert_eq!(choose(&list, &Want { width: 3840, ..Want::default() }), Some(5));
        // nothing offered matches: refused, never a near one
        assert_eq!(choose(&list, &Want { width: 800, height: 600, ..Want::default() }), None);
        assert_eq!(choose(&list, &Want { width: 1280, height: 720, fps: 60.0, ..Want::default() }), None);
        assert_eq!(choose(&[], &Want::default()), None);
        assert_eq!(describe(&Want { width: 800, height: 600, fps: 60.0, subtype: "YUY2".into() }), "800x600 at 60 fps in YUY2");
        assert_eq!(describe(&Want { fps: 1000.0, ..Want::default() }), "a format at 1000 fps");
    }

    fn read_nv12(luma: &[u8], w: usize, h: usize) -> Option<(u32, u32)> {
        super::super::pattern::read(|fx, fy| luma[(fy * h as f64) as usize * w + (fx * w as f64) as usize])
    }

    #[test]
    fn a_yuy2_frame_is_repacked_to_nv12_exactly() {
        use super::super::pattern;
        let (w, h) = (1280usize, 720usize);
        let pitch = 2 * w + 64; // a padded pitch, as drivers hand over
        let mut yuy2 = vec![0u8; pitch * h];
        pattern::draw_yuy2(&mut yuy2, w, h, pitch, 31, 4_000_000);
        let src = Src { data: &yuy2, pitch, yuy2: true, luma_rows: h };
        assert!(src.holds(w, h));
        let (mut luma, mut chroma) = (vec![0u8; w * h], vec![0u8; w * h / 2]);
        to_nv12(&src, w, h, &mut luma, &mut chroma, w);
        assert_eq!(read_nv12(&luma, w, h), Some((31, 4_000_000)));
        assert!(chroma.iter().all(|&c| c == 128), "the pattern's chroma is neutral");
        // the control: the same octets taken as NV12 (no repack) do not read
        let raw = Src { data: &yuy2, pitch, yuy2: false, luma_rows: 0 };
        to_nv12(&raw, w, h, &mut luma, &mut chroma, w);
        assert_eq!(read_nv12(&luma, w, h), None);
    }

    #[test]
    fn nv12_chroma_is_found_after_a_decoders_padded_rows() {
        let (w, h, rows) = (64usize, 36usize, 48usize);
        // luma 50 everywhere, chroma 200 at the padded place (48 + 24 rows in all, as a decoder pads), 7 where an
        // unpadded copy would look
        let mut buf = vec![50u8; w * rows + w * rows / 2];
        buf[w * h..w * rows].fill(7);
        buf[w * rows..].fill(200);
        assert_eq!(luma_rows(buf.len(), w, h), rows);
        let src = Src { data: &buf, pitch: w, yuy2: false, luma_rows: luma_rows(buf.len(), w, h) };
        assert!(src.holds(w, h));
        let (mut luma, mut chroma) = (vec![0u8; w * h], vec![0u8; w * h / 2]);
        to_nv12(&src, w, h, &mut luma, &mut chroma, w);
        assert!(luma.iter().all(|&v| v == 50) && chroma.iter().all(|&v| v == 200));
        // the control: chroma taken right after the picture's own rows is the padding
        let unpadded = Src { luma_rows: h, ..src };
        to_nv12(&unpadded, w, h, &mut luma, &mut chroma, w);
        assert!(chroma.contains(&7));
        // a buffer one octet short is refused
        let short = Src { data: &buf[..w * (rows + h / 2) - 1], pitch: w, yuy2: false, luma_rows: rows };
        assert!(!short.holds(w, h));
    }

    #[test]
    fn the_test_pattern_offers_720p30_and_1080p30_and_60_in_nv12_and_yuy2() {
        let list = pattern_formats();
        assert_eq!(list.len(), 6);
        // by default the largest, fastest, NV12: 1920x1080 at 60 fps in NV12
        let k = choose(&list, &Want::default()).unwrap();
        assert_eq!((list[k].width, list[k].height, list[k].fps(), list[k].subtype.as_str()), (1920, 1080, 60.0, "NV12"));
        let k = choose(&list, &Want { width: 1280, subtype: "YUY2".into(), ..Want::default() }).unwrap();
        assert_eq!((list[k].height, list[k].path()), (720, "repacked"));
        assert_eq!(formats(PATTERN).unwrap(), list);
        assert!(matches!(open_pattern(&Want { width: 640, ..Want::default() }), Err(Error { kind: Kind::Format, .. })));
    }

    #[test]
    fn subtypes_have_their_fourcc_names() {
        assert_eq!(subtype_name(&subtype_of(b"NV12")), "NV12");
        assert_eq!(subtype_name(&subtype_of(b"MJPG")), "MJPG");
        assert_eq!(subtype_name(&GUID(22, 0, 0x10, [0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71])), "RGB32");
        assert_eq!(f(0, 1, 1, 1, "YUY2").path(), "repacked");
        assert_eq!(f(0, 1, 1, 1, "MJPG").path(), "decoded");
        assert_eq!(f(0, 1, 1, 1, "NV12").path(), "direct");
    }
}
