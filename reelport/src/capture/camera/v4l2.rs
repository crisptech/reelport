//! Cameras and capture cards on Linux through Video4Linux (the kernel's V4L2 interface, /dev/video*): the list
//! (devices that capture and stream), their formats (pixel formats, frame sizes, frame intervals), and an open camera: a
//! thread that streams into memory-mapped buffers and hands each frame on as the Windows path does, to a waiting
//! snapshot and to a recording. NV12, YUYV ("YUY2") and MJPEG frames are taken (the last decoded only for the frames somebody asks
//! for); other formats are listed but not opened. No window is drawn off Windows: a host takes the frames (rp_camera_frame). Frames carry the driver's
//! time when it is on the steady clock (`qpc_seconds` reads it), else the time they arrived.
//!
//! The kernel is reached through `System` and `Driver`, which the tests replace with a stand-in camera. The structures
//! are handled as octets at the offsets of the 64-bit layout.

use super::{choose, count, describe, draw_pattern, keep, open_pattern, Counts, Format, Info, Shared, Src, Want, PATTERN};
use crate::capture::{Error, Kind};
use crate::soft::mjpeg;
use crate::sys::qpc_seconds;
use std::collections::VecDeque;
use std::ffi::{c_char, c_int, c_long, c_ulong, c_void};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

#[cfg(not(target_pointer_width = "64"))]
compile_error!("the V4L2 structures here are the 64-bit ones");

// ---- the kernel's numbers ---------------------------------------------------------------------------------------------

/// An ioctl number as the kernel makes them: direction (1 write, 2 read), the structure's size, 'V' and the number.
pub(crate) const fn ioc(direction: u32, number: u32, size: usize) -> u32 {
    (direction << 30) | ((size as u32) << 16) | ((b'V' as u32) << 8) | number
}

pub(crate) const CAPABILITY: usize = 104;
pub(crate) const FMTDESC: usize = 64;
pub(crate) const FORMAT: usize = 208;
pub(crate) const REQUESTBUFFERS: usize = 20;
pub(crate) const BUFFER: usize = 88;
pub(crate) const STREAMPARM: usize = 204;
pub(crate) const FRMSIZEENUM: usize = 44;
pub(crate) const FRMIVALENUM: usize = 52;

pub(crate) const QUERYCAP: u32 = ioc(2, 0, CAPABILITY);
pub(crate) const ENUM_FMT: u32 = ioc(3, 2, FMTDESC);
pub(crate) const G_FMT: u32 = ioc(3, 4, FORMAT);
pub(crate) const S_FMT: u32 = ioc(3, 5, FORMAT);
pub(crate) const REQBUFS: u32 = ioc(3, 8, REQUESTBUFFERS);
pub(crate) const QUERYBUF: u32 = ioc(3, 9, BUFFER);
pub(crate) const QBUF: u32 = ioc(3, 15, BUFFER);
pub(crate) const DQBUF: u32 = ioc(3, 17, BUFFER);
pub(crate) const STREAMON: u32 = ioc(1, 18, 4);
pub(crate) const STREAMOFF: u32 = ioc(1, 19, 4);
pub(crate) const G_PARM: u32 = ioc(3, 21, STREAMPARM);
pub(crate) const S_PARM: u32 = ioc(3, 22, STREAMPARM);
pub(crate) const ENUM_FRAMESIZES: u32 = ioc(3, 74, FRMSIZEENUM);
pub(crate) const ENUM_FRAMEINTERVALS: u32 = ioc(3, 75, FRMIVALENUM);

pub(crate) const CAP_VIDEO_CAPTURE: u32 = 0x1;
pub(crate) const CAP_STREAMING: u32 = 0x0400_0000;
pub(crate) const CAP_DEVICE_CAPS: u32 = 0x8000_0000;
pub(crate) const BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
pub(crate) const MEMORY_MMAP: u32 = 1;
pub(crate) const BUF_FLAG_ERROR: u32 = 0x40;
pub(crate) const BUF_FLAG_TIMESTAMP_MASK: u32 = 0xE000;
pub(crate) const BUF_FLAG_TIMESTAMP_MONOTONIC: u32 = 0x2000;
/// v4l2_pix_format.priv: the fields after it are filled in.
pub(crate) const PIX_PRIV_MAGIC: u32 = 0xFEED_CAFE;

pub(crate) const EPERM: i32 = 1;
pub(crate) const ENOENT: i32 = 2;
pub(crate) const EINTR: i32 = 4;
pub(crate) const EIO: i32 = 5;
pub(crate) const ENXIO: i32 = 6;
pub(crate) const EAGAIN: i32 = 11;
pub(crate) const EACCES: i32 = 13;
pub(crate) const EBUSY: i32 = 16;
pub(crate) const ENODEV: i32 = 19;
pub(crate) const EINVAL: i32 = 22;
pub(crate) const ENOTTY: i32 = 25;
pub(crate) const ENOSPC: i32 = 28;

pub(crate) const fn fourcc(c: &[u8; 4]) -> u32 {
    u32::from_le_bytes(*c)
}

/// The name reelport gives a pixel format (as Windows names the same ones).
pub(crate) fn subtype(pixel: u32) -> String {
    match &pixel.to_le_bytes() {
        b"YUYV" => "YUY2".into(),
        b"MJPG" | b"JPEG" => "MJPG".into(),
        b if b.iter().all(|c| c.is_ascii_graphic() || *c == b' ') => String::from_utf8_lossy(b).trim().to_string(),
        _ => format!("{pixel:#x}"),
    }
}

/// Whether frames in this format can be taken here.
fn taken(subtype: &str) -> bool {
    matches!(subtype, "NV12" | "YUY2" | "MJPG")
}

// ---- structures as octets ---------------------------------------------------------------------------------------------

pub(crate) fn get32(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4).and_then(|v| v.try_into().ok()).map_or(0, u32::from_ne_bytes)
}

pub(crate) fn put32(b: &mut [u8], at: usize, v: u32) {
    if let Some(d) = b.get_mut(at..at + 4) {
        d.copy_from_slice(&v.to_ne_bytes());
    }
}

fn get64(b: &[u8], at: usize) -> i64 {
    b.get(at..at + 8).and_then(|v| v.try_into().ok()).map_or(0, i64::from_ne_bytes)
}

/// Text in a field of fixed length, ending at its first 0.
fn text(b: &[u8], at: usize, len: usize) -> String {
    let f = b.get(at..at + len).unwrap_or_default();
    String::from_utf8_lossy(&f[..f.iter().position(|&c| c == 0).unwrap_or(f.len())]).trim().to_string()
}

// ---- the seam -----------------------------------------------------------------------------------------------------------

/// One opened video device.
pub(crate) trait Driver {
    /// The ioctl `request` with its structure in `arg`; Err: the errno.
    fn ioctl(&mut self, request: u32, arg: &mut [u8]) -> Result<(), i32>;
    /// Maps buffer `index`: `length` octets at `offset`.
    fn map(&mut self, index: u32, offset: u32, length: usize) -> Result<(), i32>;
    /// A mapped buffer's octets (empty for one that isn't).
    fn buffer(&self, index: u32) -> &[u8];
    /// Waits up to `ms` for a frame or trouble; true: there is something to take.
    fn wait(&mut self, ms: i32) -> Result<bool, i32>;
}

/// The video devices of a system.
pub(crate) trait System: Send + Sync {
    /// The ids `open` takes, in order.
    fn nodes(&self) -> Vec<String>;
    fn open(&self, id: &str) -> Result<Box<dyn Driver>, i32>;
}

// ---- the real kernel ----------------------------------------------------------------------------------------------------

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: i16,
    revents: i16,
}

extern "C" {
    fn open(path: *const c_char, flags: c_int, ...) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn mmap(addr: *mut c_void, length: usize, protect: c_int, flags: c_int, fd: c_int, offset: c_long) -> *mut c_void;
    fn munmap(addr: *mut c_void, length: usize) -> c_int;
    fn poll(fds: *mut PollFd, count: c_ulong, ms: c_int) -> c_int;
}

const O_RDWR: c_int = 2;
const O_NONBLOCK: c_int = 0o4000;
const O_CLOEXEC: c_int = 0o2000000;
const PROT_READ_WRITE: c_int = 3;
const MAP_SHARED: c_int = 1;
const POLLIN: i16 = 1;

fn errno() -> i32 {
    std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
}

/// An open device file and what is mapped of it.
struct Node {
    fd: c_int,
    maps: Vec<(u32, *mut c_void, usize)>,
}

impl Driver for Node {
    fn ioctl(&mut self, request: u32, arg: &mut [u8]) -> Result<(), i32> {
        // the structure the kernel writes is the size in the number: never more than the buffer
        if arg.len() < ((request >> 16) & 0x3FFF) as usize {
            return Err(EINVAL);
        }
        loop {
            // SAFETY: a structure of at least the request's size, alive for the call
            let r = unsafe { ioctl(self.fd, request as c_ulong, arg.as_mut_ptr()) };
            if r >= 0 {
                return Ok(());
            }
            let e = errno();
            if e != EINTR {
                return Err(e);
            }
        }
    }

    fn map(&mut self, index: u32, offset: u32, length: usize) -> Result<(), i32> {
        if length == 0 || length > 1 << 30 {
            return Err(EINVAL);
        }
        // SAFETY: a new mapping at a place the kernel chooses, of the buffer the driver described
        let p = unsafe { mmap(std::ptr::null_mut(), length, PROT_READ_WRITE, MAP_SHARED, self.fd, offset as c_long) };
        if p as isize == -1 {
            return Err(errno());
        }
        self.maps.push((index, p, length));
        Ok(())
    }

    fn buffer(&self, index: u32) -> &[u8] {
        match self.maps.iter().find(|m| m.0 == index) {
            // SAFETY: a live mapping of `length` octets; the driver doesn't write a buffer that is dequeued
            Some(&(_, p, length)) => unsafe { std::slice::from_raw_parts(p as *const u8, length) },
            None => &[],
        }
    }

    fn wait(&mut self, ms: i32) -> Result<bool, i32> {
        let mut p = PollFd { fd: self.fd, events: POLLIN, revents: 0 };
        // SAFETY: one descriptor's structure
        let r = unsafe { poll(&mut p, 1, ms) };
        match r {
            0 => Ok(false),
            r if r > 0 => Ok(true),
            _ if errno() == EINTR => Ok(false),
            _ => Err(errno()),
        }
    }
}

impl Drop for Node {
    fn drop(&mut self) {
        // SAFETY: the mappings and the descriptor are this value's own, and no slice of them outlives it
        unsafe {
            for &(_, p, length) in &self.maps {
                munmap(p, length);
            }
            close(self.fd);
        }
    }
}

/// /dev/video*, under the stable names udev gives them where it does (by the device's own name, else by its port).
pub(crate) struct Kernel;

impl System for Kernel {
    fn nodes(&self) -> Vec<String> {
        let entries = |d: &str| -> Vec<std::path::PathBuf> { std::fs::read_dir(d).map(|r| r.flatten().map(|e| e.path()).collect()).unwrap_or_default() };
        let mut numbered: Vec<(u32, std::path::PathBuf)> = entries("/dev")
            .into_iter()
            .filter_map(|p| Some((p.file_name()?.to_str()?.strip_prefix("video")?.parse().ok()?, p)))
            .collect();
        numbered.sort();
        let mut links: Vec<(std::path::PathBuf, std::path::PathBuf)> = Vec::new();
        for dir in ["/dev/v4l/by-id", "/dev/v4l/by-path"] {
            let mut found = entries(dir);
            found.sort();
            links.extend(found.into_iter().filter_map(|l| Some((std::fs::canonicalize(&l).ok()?, l))));
        }
        numbered.iter().map(|(_, p)| links.iter().find(|l| l.0 == *p).map_or(p, |l| &l.1).to_string_lossy().into_owned()).collect()
    }

    fn open(&self, id: &str) -> Result<Box<dyn Driver>, i32> {
        if !id.starts_with("/dev/") || id.contains('\0') {
            return Err(ENOENT);
        }
        let path = [id.as_bytes(), &[0]].concat();
        // SAFETY: a NUL-terminated path
        let fd = unsafe { open(path.as_ptr().cast(), O_RDWR | O_NONBLOCK | O_CLOEXEC) };
        if fd < 0 {
            return Err(errno());
        }
        Ok(Box::new(Node { fd, maps: Vec::new() }))
    }
}

// ---- errors ---------------------------------------------------------------------------------------------------------------

/// What an errno from opening or reading a camera means, in plain words (`opening`: before any frame came).
pub(crate) fn trouble(e: i32, doing: &str, opening: bool) -> Error {
    match e {
        EBUSY => Error::new(Kind::Busy, "The camera is in use by another app. Close that app (or stop it using the camera) and try again."),
        EACCES | EPERM => Error::new(Kind::Denied, format!("This user may not open the camera ({doing}: permission denied). On most Linux systems, being in the \"video\" group allows it.")),
        ENOENT | ENXIO | ENODEV if opening => Error::new(Kind::NotFound, "The camera isn't connected (or was just unplugged)."),
        ENOENT | ENXIO | ENODEV => Error::new(Kind::Gone, "The camera was unplugged or switched off while in use."),
        ENOTTY => Error::new(Kind::NotFound, "That device isn't a camera."),
        EINVAL => Error::new(Kind::Format, format!("The camera refused that format ({doing}).")),
        ENOSPC => Error::new(Kind::Device, "There isn't enough USB bandwidth left for this camera and format. Try a smaller format or another port."),
        _ => Error::new(Kind::Device, format!("The camera failed ({doing}: error {e}).")),
    }
}

// ---- the list and formats ---------------------------------------------------------------------------------------------------

/// A device's name, when it captures and streams.
fn camera_name(d: &mut dyn Driver) -> Result<Option<String>, i32> {
    let mut c = [0u8; CAPABILITY];
    d.ioctl(QUERYCAP, &mut c)?;
    let all = get32(&c, 84);
    // (one physical device may have several nodes: each says for itself what it does)
    let caps = if all & CAP_DEVICE_CAPS != 0 { get32(&c, 88) } else { all };
    Ok((caps & CAP_VIDEO_CAPTURE != 0 && caps & CAP_STREAMING != 0).then(|| text(&c, 16, 32)))
}

pub(crate) fn list_on(system: &dyn System) -> Result<Vec<Info>, Error> {
    let mut out = Vec::new();
    let mut refused = None;
    for id in system.nodes().into_iter().take(64) {
        match system.open(&id) {
            Ok(mut d) => {
                if let Ok(Some(name)) = camera_name(d.as_mut()) {
                    out.push(Info { name: if name.is_empty() { id.clone() } else { name }, id });
                }
            }
            Err(e @ (EACCES | EPERM)) => refused = Some(e),
            Err(_) => {}
        }
    }
    match refused {
        Some(e) if out.is_empty() => Err(trouble(e, "listing the cameras", true)),
        _ => Ok(out),
    }
}

pub(crate) fn list() -> Result<Vec<Info>, Error> {
    list_on(&Kernel)
}

fn open_camera(system: &dyn System, id: &str) -> Result<Box<dyn Driver>, Error> {
    let mut d = system.open(id).map_err(|e| trouble(e, "opening the camera", true))?;
    match camera_name(d.as_mut()) {
        Ok(Some(_)) => Ok(d),
        Ok(None) => Err(Error::new(Kind::NotFound, "That device isn't a camera (it doesn't capture pictures).")),
        Err(e) => Err(trouble(e, "asking the camera", true)),
    }
}

/// The interval structure's value at `at` as frames per second (numerator, denominator).
fn rate_at(b: &[u8], at: usize) -> Option<(u32, u32)> {
    let (num, den) = (get32(b, at), get32(b, at + 4));
    (num > 0 && den > 0).then_some((den, num))
}

fn current_rate(d: &mut dyn Driver) -> Option<(u32, u32)> {
    let mut p = [0u8; STREAMPARM];
    put32(&mut p, 0, BUF_TYPE_VIDEO_CAPTURE);
    d.ioctl(G_PARM, &mut p).ok()?;
    rate_at(&p, 12)
}

/// The frame rates a format and size runs at.
fn rates(d: &mut dyn Driver, pixel: u32, w: u32, h: u32) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    for i in 0..64 {
        let mut b = [0u8; FRMIVALENUM];
        put32(&mut b, 0, i);
        put32(&mut b, 4, pixel);
        put32(&mut b, 8, w);
        put32(&mut b, 12, h);
        if d.ioctl(ENUM_FRAMEINTERVALS, &mut b).is_err() {
            break;
        }
        if get32(&b, 16) == 1 {
            out.extend(rate_at(&b, 20));
            continue;
        }
        // a range: its ends and the usual rates in it
        let (Some(fast), Some(slow)) = (rate_at(&b, 20), rate_at(&b, 28)) else { break };
        let value = |r: (u32, u32)| r.0 as f64 / r.1 as f64;
        out.push(fast);
        out.extend([60, 30, 25, 24, 15, 10, 5].map(|f| (f, 1)).into_iter().filter(|&r| value(r) < value(fast) && value(r) >= value(slow)));
        break;
    }
    if out.is_empty() {
        out.push(current_rate(d).unwrap_or((30, 1)));
    }
    out
}

fn sensible(w: u32, h: u32) -> bool {
    (2..=16384).contains(&w) && (2..=16384).contains(&h) && w as u64 * h as u64 <= 1 << 26
}

/// The frame sizes of a pixel format.
fn sizes(d: &mut dyn Driver, pixel: u32) -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    for i in 0..64 {
        let mut b = [0u8; FRMSIZEENUM];
        put32(&mut b, 0, i);
        put32(&mut b, 4, pixel);
        if d.ioctl(ENUM_FRAMESIZES, &mut b).is_err() {
            break;
        }
        if get32(&b, 8) == 1 {
            out.push((get32(&b, 12), get32(&b, 16)));
            continue;
        }
        // a range: the usual sizes in it, and the largest
        let (min_w, max_w, step_w) = (get32(&b, 12), get32(&b, 16), get32(&b, 20).max(1));
        let (min_h, max_h, step_h) = (get32(&b, 24), get32(&b, 28), get32(&b, 32).max(1));
        let fits = |v: u32, min: u32, max: u32, step: u32| v >= min && v <= max && (v - min).is_multiple_of(step);
        let usual = [(320, 240), (640, 480), (800, 600), (1280, 720), (1280, 960), (1920, 1080), (2560, 1440), (3840, 2160)];
        out.extend(usual.into_iter().filter(|&(w, h)| fits(w, min_w, max_w, step_w) && fits(h, min_h, max_h, step_h)));
        if !out.contains(&(max_w, max_h)) {
            out.push((max_w, max_h));
        }
        break;
    }
    if out.is_empty() {
        // no list of sizes: the one it is set to
        let mut f = [0u8; FORMAT];
        put32(&mut f, 0, BUF_TYPE_VIDEO_CAPTURE);
        if d.ioctl(G_FMT, &mut f).is_ok() {
            out.push((get32(&f, 8), get32(&f, 12)));
        }
    }
    out.retain(|&(w, h)| sensible(w, h));
    out
}

/// Every format the device offers, with the pixel format number of each.
fn offered(d: &mut dyn Driver) -> Result<Vec<(Format, u32)>, i32> {
    let mut out: Vec<(Format, u32)> = Vec::new();
    for i in 0..32 {
        let mut b = [0u8; FMTDESC];
        put32(&mut b, 0, i);
        put32(&mut b, 4, BUF_TYPE_VIDEO_CAPTURE);
        match d.ioctl(ENUM_FMT, &mut b) {
            Ok(()) => {}
            // the end of the list
            Err(EINVAL) => break,
            Err(e) => return Err(e),
        }
        let pixel = get32(&b, 44);
        for (w, h) in sizes(d, pixel) {
            for (fps_num, fps_den) in rates(d, pixel, w, h) {
                if out.len() >= 512 {
                    return Ok(out);
                }
                let f = Format { index: out.len() as u32, width: w, height: h, fps_num, fps_den, subtype: subtype(pixel) };
                out.push((f, pixel));
            }
        }
    }
    Ok(out)
}

pub(crate) fn formats_on(system: &dyn System, id: &str) -> Result<Vec<Format>, Error> {
    let mut d = open_camera(system, id)?;
    let all = offered(d.as_mut()).map_err(|e| trouble(e, "reading the camera's formats", true))?;
    Ok(all.into_iter().map(|f| f.0).collect())
}

pub(crate) fn formats(id: &str) -> Result<Vec<Format>, Error> {
    formats_on(&Kernel, id)
}

// ---- an open camera -------------------------------------------------------------------------------------------------------

/// A camera set up and streaming.
pub(crate) struct Streaming {
    d: Box<dyn Driver>,
    pub format: Format,
    /// Octets from one row to the next.
    pitch: usize,
    buffers: u32,
    pub matrix: u8,
    pub full_range: bool,
}

/// The colour matrix (H.264's numbering: 1 BT.709, 6 BT.601, 2 unknown) and range a v4l2_pix_format says.
fn colour(f: &[u8]) -> (u8, bool) {
    // (offsets in v4l2_format: the pixel format structure begins at 8)
    let (space, private) = (get32(f, 32), get32(f, 36));
    let (encoding, range) = if private == PIX_PRIV_MAGIC { (get32(f, 44), get32(f, 48)) } else { (0, 0) };
    // V4L2_YCBCR_ENC_601 1, _709 2; V4L2_COLORSPACE_SMPTE170M 1, _REC709 3, _JPEG 7, _SRGB 8
    let matrix = match (encoding, space) {
        (1, _) => 6,
        (2, _) => 1,
        (_, 3) => 1,
        (_, 1 | 7 | 8) => 6,
        _ => 2,
    };
    // V4L2_QUANTIZATION_FULL_RANGE 1, _LIM_RANGE 2
    (matrix, range == 1 || (range == 0 && space == 7))
}

/// Opens camera `id` in the format `want` picks, its buffers mapped and queued and the stream on.
pub(crate) fn start(system: &dyn System, id: &str, want: &Want) -> Result<Streaming, Error> {
    let mut d = open_camera(system, id)?;
    let all = offered(d.as_mut()).map_err(|e| trouble(e, "reading the camera's formats", true))?;
    let usable: Vec<Format> = all.iter().filter(|f| taken(&f.0.subtype)).map(|f| f.0.clone()).collect();
    let Some(k) = choose(&usable, want) else {
        let asked = describe(want);
        let list: Vec<Format> = all.iter().map(|f| f.0.clone()).collect();
        let text = match choose(&list, want) {
            Some(k) => format!("The camera offers {asked} only as {}, which reelport can't decode on Linux yet (it takes NV12, YUY2 and MJPEG).", list[k].subtype),
            None => format!("The camera doesn't offer {asked}; it offers {} formats (rp_camera_formats_json lists them).", list.len()),
        };
        return Err(Error::new(Kind::Format, text));
    };
    let format = usable[k].clone();
    let pixel = all[format.index as usize].1;
    let (w, h) = (format.width, format.height);
    let fail = |e: i32, doing: &str| trouble(e, doing, true);

    let mut f = [0u8; FORMAT];
    put32(&mut f, 0, BUF_TYPE_VIDEO_CAPTURE);
    put32(&mut f, 8, w);
    put32(&mut f, 12, h);
    put32(&mut f, 16, pixel);
    // V4L2_FIELD_NONE: whole frames
    put32(&mut f, 20, 1);
    put32(&mut f, 36, PIX_PRIV_MAGIC);
    d.ioctl(S_FMT, &mut f).map_err(|e| fail(e, "choosing the format"))?;
    if (get32(&f, 8), get32(&f, 12), get32(&f, 16)) != (w, h, pixel) {
        let got = format!("{}x{} {}", get32(&f, 8), get32(&f, 12), subtype(get32(&f, 16)));
        return Err(Error::new(Kind::Format, format!("The camera set {got} when asked for {w}x{h} {}.", format.subtype)));
    }
    let row = if format.subtype == "YUY2" { 2 * w } else { w };
    let jpeg = format.subtype == "MJPG";
    let pitch = match get32(&f, 24) {
        // (compressed pictures have no rows, whatever is said)
        0 => row,
        _ if jpeg => row,
        p if p >= row && p <= 1 << 17 => p,
        p => return Err(Error::new(Kind::Device, format!("The camera's rows are {p} octets apart for {row} of picture."))),
    };
    let (matrix, full_range) = colour(&f);
    // JPEG's levels are full unless the driver says otherwise in so many words
    let full_range = full_range || (jpeg && !(get32(&f, 36) == PIX_PRIV_MAGIC && get32(&f, 48) == 2));

    let mut p = [0u8; STREAMPARM];
    put32(&mut p, 0, BUF_TYPE_VIDEO_CAPTURE);
    put32(&mut p, 12, format.fps_den);
    put32(&mut p, 16, format.fps_num);
    match d.ioctl(S_PARM, &mut p) {
        // (a device with one rate has nothing to set)
        Ok(()) | Err(EINVAL | ENOTTY) => {}
        Err(e) => return Err(fail(e, "choosing the frame rate")),
    }

    let mut r = [0u8; REQUESTBUFFERS];
    put32(&mut r, 0, 4);
    put32(&mut r, 4, BUF_TYPE_VIDEO_CAPTURE);
    put32(&mut r, 8, MEMORY_MMAP);
    d.ioctl(REQBUFS, &mut r).map_err(|e| fail(e, "asking for buffers"))?;
    let buffers = get32(&r, 0);
    if !(1..=32).contains(&buffers) {
        return Err(Error::new(Kind::Device, format!("The camera gave {buffers} buffers.")));
    }
    for i in 0..buffers {
        let mut b = buffer_of(i);
        d.ioctl(QUERYBUF, &mut b).map_err(|e| fail(e, "describing a buffer"))?;
        d.map(i, get32(&b, 64), get32(&b, 72) as usize).map_err(|e| fail(e, "mapping a buffer"))?;
        d.ioctl(QBUF, &mut buffer_of(i)).map_err(|e| fail(e, "queueing a buffer"))?;
    }
    d.ioctl(STREAMON, &mut BUF_TYPE_VIDEO_CAPTURE.to_ne_bytes()).map_err(|e| fail(e, "starting the camera"))?;
    Ok(Streaming { d, format, pitch: pitch as usize, buffers, matrix, full_range })
}

/// A v4l2_buffer asking about buffer `index`.
fn buffer_of(index: u32) -> [u8; BUFFER] {
    let mut b = [0u8; BUFFER];
    put32(&mut b, 0, index);
    put32(&mut b, 4, BUF_TYPE_VIDEO_CAPTURE);
    put32(&mut b, 60, MEMORY_MMAP);
    b
}

/// What one look at the camera gave.
pub(crate) enum Next {
    /// Nothing yet.
    Wait,
    /// A frame was handed to `each` (or dropped as damaged).
    Frame,
}

impl Streaming {
    /// Waits briefly for the next frame and hands it (and its time and arrival) to `each`.
    pub(crate) fn next(&mut self, each: impl FnOnce(&Src, f64, f64)) -> Result<Next, i32> {
        if !self.d.wait(20)? {
            return Ok(Next::Wait);
        }
        let mut b = buffer_of(0);
        match self.d.ioctl(DQBUF, &mut b) {
            Ok(()) => {}
            Err(EAGAIN) => return Ok(Next::Wait),
            Err(e) => return Err(e),
        }
        let arrived = qpc_seconds();
        let index = get32(&b, 0);
        if index >= self.buffers {
            return Err(EINVAL);
        }
        let flags = get32(&b, 12);
        let stamped = get64(&b, 24) as f64 + get64(&b, 32) as f64 / 1e6;
        // the driver's time when it counts on our clock and is about now
        let time = if flags & BUF_FLAG_TIMESTAMP_MASK == BUF_FLAG_TIMESTAMP_MONOTONIC && (arrived - stamped).abs() < 2.0 { stamped } else { arrived };
        let data = self.d.buffer(index);
        let data = &data[..(get32(&b, 8) as usize).min(data.len())];
        let h = self.format.height as usize & !1;
        let src = Src { data, pitch: self.pitch, yuy2: self.format.subtype == "YUY2", luma_rows: self.format.height as usize };
        let whole = if self.format.subtype == "MJPG" {
            mjpeg::info(data).is_ok_and(|i| (i.width, i.height) == (self.format.width as usize, self.format.height as usize))
        } else {
            src.holds(self.format.width as usize & !1, h)
        };
        if flags & BUF_FLAG_ERROR == 0 && whole {
            each(&src, time, arrived);
        }
        self.d.ioctl(QBUF, &mut buffer_of(index))?;
        Ok(Next::Frame)
    }
}

impl Drop for Streaming {
    fn drop(&mut self) {
        let _ = self.d.ioctl(STREAMOFF, &mut BUF_TYPE_VIDEO_CAPTURE.to_ne_bytes());
    }
}

fn shared(format: Format, opened_at: f64, flags: u32) -> Arc<Shared> {
    Arc::new(Shared {
        counts: Mutex::new(Counts { opened_at, log: VecDeque::new(), ..Counts::default() }),
        stop: AtomicBool::new(false),
        hwnd: AtomicIsize::new(0),
        output: format.subtype.clone(),
        format,
        snap: Mutex::new((0, None)),
        snap_cv: Condvar::new(),
        flags,
        window_closed: AtomicBool::new(false),
        live_threads: AtomicU32::new(0),
        recorder: Mutex::new(None),
    })
}

fn ended(s: &Shared, error: Option<Error>) {
    let mut c = s.counts.lock().unwrap_or_else(|e| e.into_inner());
    c.error = error;
    c.ended = true;
    drop(c);
    s.snap_cv.notify_all();
}

/// A camera's JPEG pictures as NV12.
#[derive(Default)]
struct Unpacked {
    jpeg: mjpeg::Decoder,
    picture: mjpeg::Frame,
    nv12: Vec<u8>,
}

impl Unpacked {
    /// The picture in `data`; None for a damaged one.
    fn nv12(&mut self, data: &[u8]) -> Option<Src<'_>> {
        self.jpeg.decode(data, &mut self.picture, 1).ok()?;
        let (w, h) = (self.picture.width.next_multiple_of(2), self.picture.height);
        self.nv12.resize(w * (h + h.div_ceil(2)), 128);
        let (y, uv) = self.nv12.split_at_mut(w * h);
        self.picture.to_nv12(y, w, uv, w).ok()?;
        Some(Src { data: &self.nv12, pitch: w, yuy2: false, luma_rows: h })
    }
}

/// How long a camera may give only read faults before it has failed.
const PATIENCE: Duration = Duration::from_secs(3);

/// The camera thread's work: opens the device (or the test pattern), says so to `tx`, and takes frames until stopped or
/// the device fails.
pub(super) fn run(system: &dyn System, id: &str, want: &Want, host: isize, flags: u32, opened_at: f64, tx: Sender<Result<Arc<Shared>, Error>>) {
    if host != 0 {
        let _ = tx.send(Err(Error::new(Kind::Device, "Showing a camera in a window works on Windows only: open it without one and take its frames.")));
        return;
    }
    if id == PATTERN {
        match open_pattern(want) {
            Ok(o) => {
                let s = shared(o.format, opened_at, flags);
                let _ = tx.send(Ok(s.clone()));
                run_pattern(&s, o.matrix, o.full_range);
                ended(&s, None);
            }
            Err(e) => {
                let _ = tx.send(Err(e));
            }
        }
        return;
    }
    let mut camera = match start(system, id, want) {
        Ok(c) => c,
        Err(e) => {
            let _ = tx.send(Err(e));
            return;
        }
    };
    let s = shared(camera.format.clone(), opened_at, flags);
    let _ = tx.send(Ok(s.clone()));
    let (w, h) = (camera.format.width & !1, camera.format.height & !1);
    let period = camera.format.fps_den.max(1) as f64 / camera.format.fps_num.max(1) as f64;
    let (matrix, full_range) = (camera.matrix, camera.full_range);
    let mut last_time = None;
    let mut jpeg = (camera.format.subtype == "MJPG").then(Unpacked::default);
    let mut good = Instant::now();
    let mut error = None;
    while !s.stop.load(Ordering::Acquire) {
        let next = camera.next(|src, time, arrived| {
            match &mut jpeg {
                None => keep(&s, src, time, w, h, matrix, full_range),
                Some(j) if s.snap.lock().unwrap_or_else(|e| e.into_inner()).0 > 0 || s.recorder.lock().unwrap_or_else(|e| e.into_inner()).is_some() => {
                    if let Some(src) = j.nv12(src.data) {
                        keep(&s, &src, time, w, h, matrix, full_range);
                    }
                }
                Some(_) => {}
            }
            count(&s, time, arrived, 0.0, &mut last_time, period);
        });
        match next {
            Ok(Next::Frame) => good = Instant::now(),
            Ok(Next::Wait) => {
                std::thread::sleep(Duration::from_millis(1));
            }
            // a passing fault of the line: the next frame may be whole
            Err(EIO) if good.elapsed() < PATIENCE => std::thread::sleep(Duration::from_millis(5)),
            Err(e) => {
                error = Some(trouble(e, "reading a frame", false));
                break;
            }
        }
    }
    drop(camera);
    ended(&s, error);
}

/// The test pattern's frames, frame n at n / fps seconds of the steady clock.
fn run_pattern(s: &Shared, matrix: u8, full_range: bool) {
    let (w, h) = (s.format.width & !1, s.format.height & !1);
    let yuy2 = s.output == "YUY2";
    let (num, den) = (s.format.fps_num.max(1) as f64, s.format.fps_den.max(1) as f64);
    let period = den / num;
    let mut n = (qpc_seconds() * num / den).ceil() as u64 + 1;
    let mut drawn = vec![0u8; if yuy2 { 2 * w as usize * h as usize } else { w as usize * h as usize * 3 / 2 }];
    let mut last_time = None;
    while !s.stop.load(Ordering::Acquire) {
        let t = n as f64 * den / num;
        let now = qpc_seconds();
        if t - now > 0.0005 {
            std::thread::sleep(Duration::from_secs_f64((t - now).min(0.01)));
            continue;
        }
        if now - t > 3.0 * period {
            // fell behind (the computer was busy): on from now, the frames missed are a gap
            n = (now * num / den).floor() as u64;
            continue;
        }
        let src = draw_pattern(&mut drawn, w as usize, h as usize, yuy2, n, t);
        let arrived = qpc_seconds();
        keep(s, &src, t, w, h, matrix, full_range);
        count(s, t, arrived, 0.0, &mut last_time, period);
        n += 1;
    }
}

/// `Camera::open` on a stand-in system.
#[cfg(test)]
pub(super) fn open_on(system: Arc<dyn System>, id: &str, want: &Want, hwnd: isize, flags: u32) -> Result<super::Camera, Error> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (id, want) = (id.to_string(), want.clone());
    let thread = std::thread::spawn(move || run(system.as_ref(), &id, &want, hwnd, flags, qpc_seconds(), tx));
    match rx.recv().expect("the thread answers") {
        Ok(shared) => {
            super::LIVE.fetch_add(1, Ordering::AcqRel);
            Ok(super::Camera { shared, thread: Some(thread) })
        }
        Err(e) => {
            let _ = thread.join();
            Err(e)
        }
    }
}

#[cfg(test)]
#[path = "v4l2_tests.rs"]
mod tests;
