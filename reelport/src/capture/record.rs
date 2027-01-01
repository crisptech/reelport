//! Recording (M15 15g): a camera's frames and a microphone's sound into an MP4 file through Media Foundation's sink
//! writer: H.264 on the graphics card's encoder when it has one (Windows' own software encoder otherwise) and AAC, in
//! a fragmented MP4 (a header, then a movie fragment about every second), so a recording cut off by a crash or a
//! power cut still plays up to its last whole fragment; on stop the sink writer finishes the file. Frames and sound
//! are put on one time line by their performance-counter times (both start at the moment recording starts), so the
//! picture and the sound stay in step. The camera thread and the microphone thread hand their frames over here; a
//! writer thread of the recorder's own does the encoding calls, so a slow encoder never holds the camera up (frames
//! it can't take in time are counted as dropped).
//!
//! Where there is no Media Foundation (Linux, macOS) FFmpeg writes the file (the path the host gave, rp_set_ffmpeg): it is
//! sent the frames and the sound as they are, in one Matroska stream with their exact times (`Stream`), and makes the same
//! kind of file. The test switch REELPORT_TEST_RECORD=ffmpeg does that on Windows.

use super::camera::{attrs, get_string, mf, set_guid, set_u32, set_u64, subtype_of, to_nv12, Src};
use super::{Error, Kind};
use crate::ffmpeg::{self, Feed};
use crate::sys::*;
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};

const MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS: GUID = GUID(0xa634a91c, 0x822b, 0x41b9, [0xa4, 0x94, 0x4d, 0xe4, 0x64, 0x36, 0x12, 0xb0]);
const MF_TRANSCODE_CONTAINERTYPE: GUID = GUID(0x150ff23f, 0x4abc, 0x478b, [0xac, 0x4f, 0xe1, 0x91, 0x6f, 0xba, 0x1c, 0xca]);
const CONTAINER_FMPEG4: GUID = GUID(0x9ba876f1, 0x419f, 0x4b77, [0xa1, 0xe0, 0x35, 0x95, 0x9d, 0x9d, 0x40, 0x04]);
const CONTAINER_MPEG4: GUID = GUID(0xdc6cd05d, 0xb9d0, 0x40ef, [0xbd, 0x35, 0xfa, 0x62, 0x2c, 0x1a, 0xb2, 0x8a]);
const MF_MT_MAJOR_TYPE: GUID = GUID(0x48eba18e, 0xf8c9, 0x4687, [0xbf, 0x11, 0x0a, 0x74, 0xc9, 0xf9, 0x6a, 0x8f]);
const MF_MT_SUBTYPE: GUID = GUID(0xf7e34c9a, 0x42e8, 0x4714, [0xb7, 0x4b, 0xcb, 0x29, 0xd7, 0x2c, 0x35, 0xe5]);
const MF_MT_FRAME_SIZE: GUID = GUID(0x1652c33d, 0xd6b2, 0x4012, [0xb8, 0x34, 0x72, 0x03, 0x08, 0x49, 0xa3, 0x7d]);
const MF_MT_FRAME_RATE: GUID = GUID(0xc459a2e8, 0x3d2c, 0x4e44, [0xb1, 0x32, 0xfe, 0xe5, 0x15, 0x6c, 0x7b, 0xb0]);
const MF_MT_AVG_BITRATE: GUID = GUID(0x20332624, 0xfb0d, 0x4d9e, [0xbd, 0x0d, 0xcb, 0xf6, 0x78, 0x6c, 0x10, 0x2e]);
const MF_MT_INTERLACE_MODE: GUID = GUID(0xe2724bb8, 0xe676, 0x4806, [0xb4, 0xb2, 0xa8, 0xd6, 0xef, 0xb4, 0x4c, 0xcd]);
const MF_MT_PIXEL_ASPECT_RATIO: GUID = GUID(0xc6376a1e, 0x8d0a, 0x4027, [0xbe, 0x45, 0x6d, 0x9a, 0x0a, 0xd3, 0x9b, 0xb6]);
const MF_MT_MPEG2_PROFILE: GUID = GUID(0xad76a80b, 0x2d5c, 0x4e0b, [0xb3, 0x75, 0x64, 0xe5, 0x20, 0x13, 0x70, 0x36]);
const MF_MT_MAX_KEYFRAME_SPACING: GUID = GUID(0xc16eb52b, 0x73a1, 0x476f, [0x8d, 0x62, 0x83, 0x9d, 0x6a, 0x02, 0x06, 0x52]);
const MF_MT_DEFAULT_STRIDE: GUID = GUID(0x644b4e48, 0x1e02, 0x4516, [0xb0, 0xeb, 0xc0, 0x1c, 0xa9, 0xd4, 0x9a, 0xc6]);
const MF_MT_YUV_MATRIX: GUID = GUID(0x3e23d450, 0x2c75, 0x4d25, [0xa0, 0x0e, 0xb9, 0x16, 0x70, 0xd1, 0x23, 0x27]);
const MF_MT_VIDEO_NOMINAL_RANGE: GUID = GUID(0xc21b8ee5, 0xb956, 0x4071, [0x8d, 0xaf, 0x32, 0x5e, 0xdf, 0x5c, 0xab, 0x11]);
const MF_MEDIATYPE_VIDEO: GUID = GUID(0x73646976, 0, 0x10, [0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]);
const MF_MEDIATYPE_AUDIO: GUID = GUID(0x73647561, 0, 0x10, [0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]);
const MF_AUDIO_AAC: GUID = GUID(0x1610, 0, 0x10, [0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]);
const MF_AUDIO_PCM: GUID = GUID(0x0001, 0, 0x10, [0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]);
const MF_MT_AUDIO_NUM_CHANNELS: GUID = GUID(0x37e48bf5, 0x645e, 0x4c5b, [0x89, 0xde, 0xad, 0xa9, 0xe2, 0x9b, 0x69, 0x6a]);
const MF_MT_AUDIO_SAMPLES_PER_SECOND: GUID = GUID(0x5faeeae7, 0x0290, 0x4c31, [0x9e, 0x8a, 0xc5, 0x34, 0xf6, 0x8d, 0x9d, 0xba]);
const MF_MT_AUDIO_BITS_PER_SAMPLE: GUID = GUID(0xf2deb57f, 0x40fa, 0x4764, [0xaa, 0x33, 0xed, 0x4f, 0x2d, 0x1f, 0xf6, 0x69]);
const MF_MT_AUDIO_AVG_BYTES_PER_SECOND: GUID = GUID(0x1aab75c8, 0xcfef, 0x451c, [0xab, 0x95, 0xac, 0x03, 0x4b, 0x8e, 0x17, 0x31]);
const MF_MT_AUDIO_BLOCK_ALIGNMENT: GUID = GUID(0x322de230, 0x9eeb, 0x43bd, [0xab, 0x7a, 0xff, 0x41, 0x22, 0x51, 0x54, 0x1d]);
const MFT_CATEGORY_VIDEO_ENCODER: GUID = GUID(0xf79eac7d, 0xe545, 0x4387, [0xbd, 0xee, 0xd6, 0x47, 0xd7, 0xbd, 0xe4, 0x2a]);
const MFT_FRIENDLY_NAME: GUID = GUID(0x314ffbae, 0x5b41, 0x4c95, [0x9c, 0x19, 0x4e, 0x7d, 0x58, 0x6f, 0xac, 0xe3]);
const MFT_ENUM_HARDWARE_URL: GUID = GUID(0x2fb866ac, 0xb078, 0x4942, [0xab, 0x6c, 0x00, 0x3d, 0x05, 0xcd, 0xa6, 0x74]);
const IID_IMFSINKWRITEREX: GUID = GUID(0x588d72ab, 0x5bc1, 0x496a, [0x87, 0x14, 0xb7, 0x06, 0x17, 0x14, 0x1b, 0x25]);
const IID_ICODECAPI: GUID = GUID(0x901db4c7, 0x31ce, 0x41a2, [0x85, 0xdc, 0x8f, 0xa0, 0xbf, 0x41, 0xb8, 0xda]);
const CODECAPI_AVENCMPVGOPSIZE: GUID = GUID(0x95f31b26, 0x95a4, 0x41aa, [0x93, 0x03, 0x24, 0x6a, 0x7f, 0xc6, 0xee, 0xf1]);

/// rp_record_options.flags: Windows' software encoder even when the graphics card has one.
pub const SOFTWARE: u32 = 1;
/// Test switch: a plain MP4 (its index written only when recording stops), the control for the cut-off test.
pub const TEST_PLAIN_MP4: u32 = 1 << 30;

/// Frames waiting for the encoder at most (about a second at 30 fps); more are dropped and counted.
const QUEUE: usize = 32;
/// Audio is written as 16-bit PCM at 44.1 or 48 kHz, one or two channels (what Windows' AAC encoder takes).
const AAC_BYTES_PER_SECOND: u32 = 24_000;

/// What to record.
#[derive(Clone, Debug)]
pub struct Spec {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    /// Bits a second of picture; 0: chosen from the size and the rate (`default_bitrate`).
    pub video_bps: u32,
    /// The sound's rate and channels as they come (None: no sound track).
    pub audio: Option<(u32, u32)>,
    pub flags: u32,
}

/// The picture's bit rate when none is asked for: 0.12 bits a pixel (1280x720 at 30 fps 3.3 Mb/s, 1920x1080 at 30
/// fps 7.5 Mb/s, at 60 fps 14.9 Mb/s), at least 1 Mb/s.
pub fn default_bitrate(w: u32, h: u32, fps: f64) -> u32 {
    ((w as f64 * h as f64 * fps.max(1.0) * 0.12) as u32).max(1_000_000)
}

/// The rate and channels the sound is written at: the device's rate when it is 44.1 or 48 kHz (else 48 kHz), and
/// one channel for a mono device, two for the rest (the first two).
pub fn audio_out(rate: u32, channels: u32) -> (u32, u32) {
    (if rate == 44_100 || rate == 48_000 { rate } else { 48_000 }, if channels == 1 { 1 } else { 2 })
}

/// How the recording is going (rp_record_stats).
#[derive(Clone, Debug, Default)]
pub struct Counts {
    /// Frames handed to the encoder, and frames dropped (the encoder's queue full, or a frame not newer than the last).
    pub frames: u64,
    pub dropped: u64,
    /// Sound frames written; silence put in for gaps in the sound, and frames left out where it ran ahead (seconds).
    pub audio_frames: u64,
    pub silence_added: f64,
    pub audio_trimmed: f64,
    /// The newest frame's time in the file (seconds).
    pub seconds: f64,
    /// The video encoder: its name and whether it is the graphics card's.
    pub encoder: String,
    pub hardware: bool,
    pub error: Option<Error>,
    /// The file was finished (the sink writer's Finalize returned).
    pub finished: bool,
}

enum Item {
    Video(Sample),
    Audio(Sample),
    Stop,
}

/// A frame, or a stretch of sound, on its way to the writer.
enum Sample {
    /// Media Foundation's.
    Media(Com),
    /// For FFmpeg: the octets, and their file time (100 ns units).
    Plain(Vec<u8>, i64),
}

impl Sample {
    /// `bytes` octets filled by `fill`, at file time `time` (100 ns units) lasting `duration`.
    fn new(plain: bool, bytes: usize, time: i64, duration: i64, fill: impl FnOnce(&mut [u8])) -> Option<Sample> {
        if plain {
            let mut d = vec![0u8; bytes];
            fill(&mut d);
            return Some(Sample::Plain(d, time));
        }
        // SAFETY: a buffer of that many octets, filled by `fill`
        unsafe { sample(bytes, time, duration, fill) }.map(Sample::Media)
    }

    /// It lasts `duration` (FFmpeg goes by the times alone).
    fn lasts(&self, duration: i64) {
        if let Sample::Media(s) = self {
            // SAFETY: a live sample of ours
            unsafe {
                let set_duration: unsafe extern "system" fn(*mut c_void, i64) -> i32 = s.method(38);
                set_duration(s.0, duration);
            }
        }
    }
}

/// The picture side's state: the newest frame's file time, and that frame, held until the next one comes. Media
/// Foundation's fragmented MP4 keeps each frame's length, not its time, so a frame is written only once its length
/// (the time to the next frame) is known: a camera that skips frames, or sends fewer than its rate (a dark room),
/// keeps its own time line in the file instead of being squeezed together.
struct VideoIn {
    last: i64,
    held: Option<Sample>,
}

/// The sound side's state: where the next sample goes in the file, and the converter.
struct AudioIn {
    rate_in: u32,
    ch_in: u32,
    rate: u32,
    ch: u32,
    /// Samples (per channel, at the output rate) written so far, and the file time of the first.
    written: u64,
    start: Option<f64>,
    /// The linear resampler's position between input frames and the last input frame (for rates other than 44.1/48 kHz).
    pos: f64,
    last: Vec<f32>,
}

pub struct Recorder {
    pub path: String,
    pub spec: Spec,
    /// The performance-counter time recording started at: file time 0.
    pub t0: f64,
    pub counts: Arc<Mutex<Counts>>,
    tx: Mutex<Option<SyncSender<Item>>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    video: Mutex<VideoIn>,
    audio: Mutex<Option<AudioIn>>,
    /// FFmpeg writes the file.
    plain: bool,
}

/// Recorders writing now (a leak check: 0 once every one has stopped).
pub static LIVE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

unsafe fn media_type() -> Result<Com, Error> {
    let mut t = Com::null();
    let hr = (mf()?.create_media_type)(&mut t.0);
    if hr < 0 || t.is_null() {
        return Err(Error::new(Kind::Device, format!("MFCreateMediaType failed ({:#010x})", hr as u32)));
    }
    Ok(t)
}

fn writer_error(hr: i32, doing: &str) -> Error {
    match hr as u32 {
        // ERROR_PATH_NOT_FOUND, ERROR_ACCESS_DENIED, ERROR_DISK_FULL, ERROR_HANDLE_DISK_FULL, ERROR_SHARING_VIOLATION
        0x8007_0003 => Error::new(Kind::NotFound, format!("The folder to record into doesn't exist ({doing}).")),
        0x8007_0005 => Error::new(Kind::Denied, format!("Windows refused to let the recording be written there ({doing}).")),
        0x8007_0070 | 0x8007_0027 => Error::new(Kind::Device, format!("The disk is full: the recording stopped ({doing}).")),
        0x8007_0020 => Error::new(Kind::Busy, format!("Another app has the recording's file open ({doing}).")),
        _ => Error::new(Kind::Device, format!("Recording failed ({doing}: {:#010x}).", hr as u32)),
    }
}

/// Makes the sink writer and its streams, says which encoder it took, and starts writing.
unsafe fn make_writer(path: &str, spec: &Spec) -> Result<(Com, u32, Option<u32>, String, bool), Error> {
    let a = attrs(3)?;
    set_u32(&a, &MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, u32::from(spec.flags & SOFTWARE == 0));
    set_guid(&a, &MF_TRANSCODE_CONTAINERTYPE, if spec.flags & TEST_PLAIN_MP4 != 0 { &CONTAINER_MPEG4 } else { &CONTAINER_FMPEG4 });
    let mut w = Com::null();
    let hr = (mf()?.sink_writer_from_url)(wide(path).as_ptr(), null_mut(), a.0, &mut w.0);
    if hr < 0 || w.is_null() {
        return Err(writer_error(hr, "making the file"));
    }
    let add_stream: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut u32) -> i32 = w.method(3);
    let set_input: unsafe extern "system" fn(*mut c_void, u32, *mut c_void, *mut c_void) -> i32 = w.method(4);
    let fps = spec.fps_num as f64 / spec.fps_den.max(1) as f64;
    let size = ((spec.width as u64) << 32) | spec.height as u64;
    let rate = ((spec.fps_num as u64) << 32) | spec.fps_den.max(1) as u64;
    // the picture: H.264 High out, NV12 in
    let out = media_type()?;
    set_guid(&out, &MF_MT_MAJOR_TYPE, &MF_MEDIATYPE_VIDEO);
    set_guid(&out, &MF_MT_SUBTYPE, &subtype_of(b"H264"));
    let bps = if spec.video_bps > 0 { spec.video_bps } else { default_bitrate(spec.width, spec.height, fps) };
    set_u32(&out, &MF_MT_AVG_BITRATE, bps);
    set_u32(&out, &MF_MT_INTERLACE_MODE, 2);
    set_u64(&out, &MF_MT_FRAME_SIZE, size);
    set_u64(&out, &MF_MT_FRAME_RATE, rate);
    set_u64(&out, &MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1);
    set_u32(&out, &MF_MT_MPEG2_PROFILE, 100);
    set_u32(&out, &MF_MT_MAX_KEYFRAME_SPACING, fps.round().max(1.0) as u32);
    set_u32(&out, &MF_MT_YUV_MATRIX, 1);
    set_u32(&out, &MF_MT_VIDEO_NOMINAL_RANGE, 2);
    let mut vs = 0u32;
    let hr = add_stream(w.0, out.0, &mut vs);
    if hr < 0 {
        return Err(writer_error(hr, "adding the picture"));
    }
    let inp = media_type()?;
    set_guid(&inp, &MF_MT_MAJOR_TYPE, &MF_MEDIATYPE_VIDEO);
    set_guid(&inp, &MF_MT_SUBTYPE, &subtype_of(b"NV12"));
    set_u32(&inp, &MF_MT_INTERLACE_MODE, 2);
    set_u64(&inp, &MF_MT_FRAME_SIZE, size);
    set_u64(&inp, &MF_MT_FRAME_RATE, rate);
    set_u64(&inp, &MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1);
    set_u32(&inp, &MF_MT_DEFAULT_STRIDE, spec.width);
    set_u32(&inp, &MF_MT_YUV_MATRIX, 1);
    set_u32(&inp, &MF_MT_VIDEO_NOMINAL_RANGE, 2);
    let hr = set_input(w.0, vs, inp.0, null_mut());
    if hr < 0 {
        return Err(writer_error(hr, "setting up the H.264 encoder"));
    }
    // the sound: AAC out, 16-bit PCM in
    let mut aus = None;
    if let Some((r, c)) = spec.audio {
        let (rate, ch) = audio_out(r, c);
        let out = media_type()?;
        set_guid(&out, &MF_MT_MAJOR_TYPE, &MF_MEDIATYPE_AUDIO);
        set_guid(&out, &MF_MT_SUBTYPE, &MF_AUDIO_AAC);
        set_u32(&out, &MF_MT_AUDIO_BITS_PER_SAMPLE, 16);
        set_u32(&out, &MF_MT_AUDIO_SAMPLES_PER_SECOND, rate);
        set_u32(&out, &MF_MT_AUDIO_NUM_CHANNELS, ch);
        set_u32(&out, &MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AAC_BYTES_PER_SECOND);
        let mut s = 0u32;
        let hr = add_stream(w.0, out.0, &mut s);
        if hr < 0 {
            return Err(writer_error(hr, "adding the sound"));
        }
        let inp = media_type()?;
        set_guid(&inp, &MF_MT_MAJOR_TYPE, &MF_MEDIATYPE_AUDIO);
        set_guid(&inp, &MF_MT_SUBTYPE, &MF_AUDIO_PCM);
        set_u32(&inp, &MF_MT_AUDIO_BITS_PER_SAMPLE, 16);
        set_u32(&inp, &MF_MT_AUDIO_SAMPLES_PER_SECOND, rate);
        set_u32(&inp, &MF_MT_AUDIO_NUM_CHANNELS, ch);
        set_u32(&inp, &MF_MT_AUDIO_BLOCK_ALIGNMENT, 2 * ch);
        set_u32(&inp, &MF_MT_AUDIO_AVG_BYTES_PER_SECOND, 2 * ch * rate);
        let hr = set_input(w.0, s, inp.0, null_mut());
        if hr < 0 {
            return Err(writer_error(hr, "setting up the AAC encoder"));
        }
        aus = Some(s);
    }
    // a keyframe every second (so a fragment every second), where the encoder takes the setting
    let get_service: unsafe extern "system" fn(*mut c_void, u32, *const GUID, *const GUID, *mut *mut c_void) -> i32 = w.method(12);
    let mut codec = Com::null();
    if get_service(w.0, vs, &GUID::default(), &IID_ICODECAPI, &mut codec.0) >= 0 && !codec.is_null() {
        #[repr(C)]
        struct Variant {
            vt: u16,
            reserved: [u16; 3],
            value: u64,
            pad: u64,
        }
        let v = Variant { vt: 19, reserved: [0; 3], value: fps.round().max(1.0) as u64, pad: 0 };
        let set_value: unsafe extern "system" fn(*mut c_void, *const GUID, *const Variant) -> i32 = codec.method(9);
        set_value(codec.0, &CODECAPI_AVENCMPVGOPSIZE, &v);
    }
    let (name, hardware) = encoder_of(&w, vs);
    let begin: unsafe extern "system" fn(*mut c_void) -> i32 = w.method(5);
    let hr = begin(w.0);
    if hr < 0 {
        return Err(writer_error(hr, "starting to write"));
    }
    Ok((w, vs, aus, name, hardware))
}

/// The video encoder the sink writer chose: its name, and whether it is a hardware encoder.
unsafe fn encoder_of(w: &Com, stream: u32) -> (String, bool) {
    let Ok(ex) = w.query(&IID_IMFSINKWRITEREX) else { return ("unknown".into(), false) };
    let get: unsafe extern "system" fn(*mut c_void, u32, u32, *mut GUID, *mut *mut c_void) -> i32 = ex.method(14);
    for i in 0..8 {
        let (mut cat, mut t) = (GUID::default(), Com::null());
        if get(ex.0, stream, i, &mut cat, &mut t.0) < 0 || t.is_null() {
            break;
        }
        if cat != MFT_CATEGORY_VIDEO_ENCODER {
            continue;
        }
        let attributes: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 = t.method(8);
        let mut a = Com::null();
        if attributes(t.0, &mut a.0) < 0 || a.is_null() {
            return ("an encoder without a name".into(), false);
        }
        let name = get_string(&a, &MFT_FRIENDLY_NAME).unwrap_or_else(|| "an encoder without a name".into());
        let hardware = get_string(&a, &MFT_ENUM_HARDWARE_URL).is_some();
        return (name, hardware);
    }
    ("unknown".into(), false)
}

/// A media sample of `bytes` octets filled by `fill`, at file time `time` (100 ns units) lasting `duration`.
unsafe fn sample(bytes: usize, time: i64, duration: i64, fill: impl FnOnce(&mut [u8])) -> Option<Com> {
    let m = mf().ok()?;
    let mut buf = Com::null();
    if (m.create_memory_buffer)(bytes as u32, &mut buf.0) < 0 || buf.is_null() {
        return None;
    }
    let lock: unsafe extern "system" fn(*mut c_void, *mut *mut u8, *mut u32, *mut u32) -> i32 = buf.method(3);
    let mut p = null_mut();
    if lock(buf.0, &mut p, null_mut(), null_mut()) < 0 || p.is_null() {
        return None;
    }
    fill(std::slice::from_raw_parts_mut(p, bytes));
    let unlock: unsafe extern "system" fn(*mut c_void) -> i32 = buf.method(4);
    unlock(buf.0);
    let set_len: unsafe extern "system" fn(*mut c_void, u32) -> i32 = buf.method(6);
    set_len(buf.0, bytes as u32);
    let mut s = Com::null();
    if (m.create_sample)(&mut s.0) < 0 || s.is_null() {
        return None;
    }
    let add: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32 = s.method(42);
    add(s.0, buf.0);
    let set_time: unsafe extern "system" fn(*mut c_void, i64) -> i32 = s.method(36);
    set_time(s.0, time);
    let set_duration: unsafe extern "system" fn(*mut c_void, i64) -> i32 = s.method(38);
    set_duration(s.0, duration);
    Some(s)
}

/// The writer thread: writes what comes until Stop, then finishes the file.
unsafe fn write_loop(w: Com, vs: u32, aus: Option<u32>, rx: Receiver<Item>, counts: &Mutex<Counts>) {
    let write: unsafe extern "system" fn(*mut c_void, u32, *mut c_void) -> i32 = w.method(6);
    let mut failed = false;
    while let Ok(item) = rx.recv() {
        let (stream, s) = match item {
            Item::Stop => break,
            Item::Video(Sample::Media(s)) => (vs, s),
            Item::Audio(Sample::Media(s)) => match aus {
                Some(a) => (a, s),
                None => continue,
            },
            _ => continue,
        };
        if failed {
            continue;
        }
        let hr = write(w.0, stream, s.0);
        if hr < 0 {
            failed = true;
            counts.lock().unwrap_or_else(|e| e.into_inner()).error = Some(writer_error(hr, "writing"));
        }
    }
    let finalize: unsafe extern "system" fn(*mut c_void) -> i32 = w.method(11);
    let hr = finalize(w.0);
    let mut c = counts.lock().unwrap_or_else(|e| e.into_inner());
    if hr < 0 && c.error.is_none() && c.frames > 0 {
        c.error = Some(writer_error(hr, "finishing the file"));
    }
    c.finished = hr >= 0;
}

// ---- through FFmpeg ----------------------------------------------------------------------------------------------------
/// The frames (NV12) and the sound (16-bit PCM) as a Matroska stream without an end, each at its exact time (100 ns).
struct Stream;

impl Stream {
    /// An element: its ID, its size, what it holds.
    fn put(out: &mut Vec<u8>, id: &[u8], body: &[u8]) {
        out.extend_from_slice(id);
        out.extend_from_slice(&(body.len() as u64 | 1 << 56).to_be_bytes());
        out.extend_from_slice(body);
    }

    /// Elements that hold a number (as few octets as serve aren't asked for: eight).
    fn number(out: &mut Vec<u8>, id: &[u8], n: u64) {
        Self::put(out, id, &n.to_be_bytes());
    }

    /// What comes before the first frame.
    fn head(spec: &Spec) -> Vec<u8> {
        let (mut ebml, mut info, mut video, mut colour, mut tracks, mut v) = (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        Self::put(&mut ebml, &[0x42, 0x82], b"matroska");
        Self::number(&mut ebml, &[0x42, 0x87], 4);
        Self::number(&mut ebml, &[0x42, 0x85], 2);
        Self::number(&mut info, &[0x2a, 0xd7, 0xb1], 100); // times count 100 ns
        for id in [0xb1u8, 0xba, 0xbb] {
            Self::number(&mut colour, &[0x55, id], 1); // BT.709: matrix, transfer, primaries
        }
        Self::number(&mut colour, &[0x55, 0xb9], 1); // limited levels
        Self::number(&mut video, &[0xb0], spec.width as u64);
        Self::number(&mut video, &[0xba], spec.height as u64);
        Self::put(&mut video, &[0x2e, 0xb5, 0x24], b"NV12");
        Self::put(&mut video, &[0x55, 0xb0], &colour);
        for (id, n) in [(&[0xd7u8][..], 1), (&[0x73, 0xc5], 1), (&[0x83], 1), (&[0x9c], 0)] {
            Self::number(&mut v, id, n);
        }
        Self::number(&mut v, &[0x23, 0xe3, 0x83], 1_000_000_000 * spec.fps_den.max(1) as u64 / spec.fps_num.max(1) as u64);
        Self::put(&mut v, &[0x86], b"V_UNCOMPRESSED");
        Self::put(&mut v, &[0xe0], &video);
        Self::put(&mut tracks, &[0xae], &v);
        if let Some((r, c)) = spec.audio {
            let (rate, ch) = audio_out(r, c);
            let (mut a, mut sound) = (Vec::new(), Vec::new());
            Self::put(&mut sound, &[0xb5], &(rate as f64).to_be_bytes());
            Self::number(&mut sound, &[0x9f], ch as u64);
            Self::number(&mut sound, &[0x62, 0x64], 16);
            for (id, n) in [(&[0xd7u8][..], 2), (&[0x73, 0xc5], 2), (&[0x83], 2), (&[0x9c], 0)] {
                Self::number(&mut a, id, n);
            }
            Self::put(&mut a, &[0x86], b"A_PCM/INT/LIT");
            Self::put(&mut a, &[0xe1], &sound);
            Self::put(&mut tracks, &[0xae], &a);
        }
        let mut out = Vec::new();
        Self::put(&mut out, &[0x1a, 0x45, 0xdf, 0xa3], &ebml);
        out.extend_from_slice(&[0x18, 0x53, 0x80, 0x67, 0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]); // a segment without an end
        Self::put(&mut out, &[0x15, 0x49, 0xa9, 0x66], &info);
        Self::put(&mut out, &[0x16, 0x54, 0xae, 0x6b], &tracks);
        out
    }

    /// What comes before a frame (track 1) or a stretch of sound (track 2) of `bytes` octets: a cluster of its own.
    fn before(track: u8, time: i64, bytes: usize) -> Vec<u8> {
        let mut out = vec![0x1f, 0x43, 0xb6, 0x75];
        out.extend_from_slice(&((9 + 8 + 9 + 4 + bytes) as u64 | 1 << 56).to_be_bytes());
        Self::number(&mut out, &[0xe7], time.max(0) as u64);
        out.push(0xa3);
        out.extend_from_slice(&((4 + bytes) as u64 | 1 << 56).to_be_bytes());
        out.extend_from_slice(&[0x80 | track, 0, 0, 0x80]);
        out
    }
}

/// Whether FFmpeg writes the recordings.
fn through_ffmpeg() -> bool {
    cfg!(not(windows)) || std::env::var("REELPORT_TEST_RECORD").is_ok_and(|v| v == "ffmpeg")
}

/// FFmpeg's command for a recording into `path`: H.264 and AAC in an MP4 written in pieces of 0.3 s at most.
fn command(path: &str, spec: &Spec, encoder: &str) -> Vec<String> {
    let fps = spec.fps_num as f64 / spec.fps_den.max(1) as f64;
    let bps = if spec.video_bps > 0 { spec.video_bps } else { default_bitrate(spec.width, spec.height, fps) } as u64;
    let mut c: Vec<String> = "-hide_banner -loglevel error -probesize 32 -analyzeduration 0 -copyts -f matroska -i pipe:0 -map 0 -fps_mode passthrough -enc_time_base:v 1:90000"
        .split(' ')
        .map(String::from)
        .collect();
    let mut add = |k: &str, v: String| c.extend([k.to_string(), v]);
    add("-c:v", encoder.into());
    if encoder == "libx264" {
        add("-preset", "veryfast".into());
        // little held back, so a cut-off recording loses little: each thread holds a frame
        add("-x264-params", "rc-lookahead=5:sync-lookahead=0".into());
        add("-threads", (if spec.width as u64 * spec.height as u64 > 1920 * 1088 { 8 } else { 4 }).to_string());
    }
    add("-profile:v", "high".into());
    add("-pix_fmt", "yuv420p".into());
    add("-b:v", bps.to_string());
    add("-maxrate", (bps * 3 / 2).to_string());
    add("-bufsize", (bps * 2).to_string());
    add("-g", (fps.round().max(1.0) as u32).to_string());
    add("-bf", "0".into());
    add("-c:a", "aac".into());
    add("-b:a", (AAC_BYTES_PER_SECOND * 8).to_string());
    add("-avoid_negative_ts", "disabled".into());
    add("-video_track_timescale", "90000".into());
    if spec.flags & TEST_PLAIN_MP4 == 0 {
        add("-movflags", "frag_keyframe+delay_moov+default_base_moof".into());
        add("-frag_duration", "300000".into());
    }
    add("-flush_packets", "1".into());
    add("-f", "mp4".into());
    c.extend(["-n".to_string(), format!("file:{path}")]);
    c
}

/// Starts FFmpeg on a recording, and says which encoder it takes.
fn make_feed(path: &str, spec: &Spec) -> Result<(Feed, String), Error> {
    let device = |e: String| Error::new(Kind::Device, format!("Recording failed ({e})."));
    let exe = ffmpeg::path().ok_or_else(|| Error::new(Kind::Device, "Recording needs FFmpeg here, and it isn't installed (or its path isn't set)."))?;
    // whether a file can be made there is asked first: FFmpeg would say so only after the first frames
    match std::fs::OpenOptions::new().write(true).create_new(true).open(path) {
        Ok(f) => {
            drop(f);
            let _ = std::fs::remove_file(path);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(Error::new(Kind::NotFound, "The folder to record into doesn't exist (making the file).")),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => return Err(Error::new(Kind::Denied, "The recording may not be written there (making the file).")),
        Err(e) => return Err(device(e.to_string())),
    }
    let encoder = ffmpeg::h264_encoder(&exe).map_err(device)?;
    let mut feed = Feed::start(&exe, &command(path, spec, encoder)).map_err(device)?;
    if feed.write(&Stream::head(spec)).is_err() {
        return Err(device(feed.finish().err().unwrap_or_else(|| "FFmpeg ended at once".into())));
    }
    Ok((feed, format!("{encoder} (FFmpeg)")))
}

/// The writer thread, through FFmpeg: sends it what comes until Stop, then has it finish the file.
fn feed_loop(feed: Feed, rx: Receiver<Item>, counts: &Mutex<Counts>) {
    let mut feed = Some(feed);
    let end = |f: Feed, early: bool| {
        let r = f.finish();
        let mut c = counts.lock().unwrap_or_else(|e| e.into_inner());
        c.finished = r.is_ok() && !early;
        if c.finished || c.frames == 0 && !early {
            return;
        }
        let said = r.err().unwrap_or_else(|| "FFmpeg ended before the recording did".into());
        let full = said.contains("No space left");
        c.error = Some(Error::new(Kind::Device, if full { "The disk is full: the recording stopped.".to_string() } else { format!("Recording failed ({said}).") }));
    };
    while let Ok(item) = rx.recv() {
        let (track, data, time) = match item {
            Item::Stop => break,
            Item::Video(Sample::Plain(d, t)) => (1, d, t),
            Item::Audio(Sample::Plain(d, t)) => (2, d, t),
            _ => continue,
        };
        let Some(f) = &mut feed else { continue };
        if f.write(&Stream::before(track, time, data.len())).and_then(|()| f.write(&data)).is_err() {
            if let Some(f) = feed.take() {
                end(f, true);
            }
        }
    }
    if let Some(f) = feed {
        end(f, false);
    }
}

impl Recorder {
    /// Starts recording into `path` (a file that isn't there yet). Returns once the encoders are set up: errors here
    /// are the folder's, the disk's or the encoders'.
    pub fn start(path: &str, spec: Spec) -> Result<Recorder, Error> {
        if std::path::Path::new(path).exists() {
            return Err(Error::new(Kind::Format, "A file of that name is there already; a recording never writes over a file."));
        }
        if spec.width < 2 || spec.height < 2 || spec.fps_num == 0 {
            return Err(Error::new(Kind::Format, "The picture's size or rate is missing."));
        }
        let counts = Arc::new(Mutex::new(Counts::default()));
        let (tx, rx) = sync_channel::<Item>(QUEUE);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<(String, bool), Error>>();
        let (p, sp, c) = (path.to_string(), spec.clone(), counts.clone());
        let plain = through_ffmpeg();
        LIVE.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        let thread = std::thread::Builder::new()
            .name("reelport recorder".into())
            .spawn(move || {
                if plain {
                    ffmpeg::without_broken_pipes();
                    match make_feed(&p, &sp) {
                        Ok((feed, name)) => {
                            let _ = ready_tx.send(Ok((name, false)));
                            feed_loop(feed, rx, &c);
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                        }
                    }
                    LIVE.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                    return;
                }
                // SAFETY: Media Foundation calls on the sink writer this thread makes and owns
                unsafe {
                    CoInitializeEx(null_mut(), COINIT_MULTITHREADED);
                    match make_writer(&p, &sp) {
                        Ok((w, vs, aus, name, hw)) => {
                            let _ = ready_tx.send(Ok((name, hw)));
                            write_loop(w, vs, aus, rx, &c);
                        }
                        Err(e) => {
                            let _ = ready_tx.send(Err(e));
                        }
                    }
                }
                LIVE.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            })
            .map_err(|e| {
                LIVE.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
                Error::new(Kind::Device, format!("no thread for the recorder ({e})"))
            })?;
        let started = ready_rx.recv().unwrap_or_else(|_| Err(Error::new(Kind::Device, "the recorder's thread ended before it started")));
        let (name, hw) = match started {
            Ok(v) => v,
            Err(e) => {
                let _ = thread.join();
                // a file the sink writer made before failing is taken away again (it holds nothing)
                let _ = std::fs::remove_file(path);
                return Err(e);
            }
        };
        {
            let mut k = counts.lock().unwrap_or_else(|e| e.into_inner());
            k.encoder = name;
            k.hardware = hw;
        }
        let audio = spec.audio.map(|(r, c)| {
            let (rate, ch) = audio_out(r, c);
            AudioIn { rate_in: r, ch_in: c.max(1), rate, ch, written: 0, start: None, pos: 0.0, last: vec![0.0; c.max(1) as usize] }
        });
        Ok(Recorder {
            path: path.to_string(),
            spec,
            t0: qpc_seconds(),
            counts,
            tx: Mutex::new(Some(tx)),
            thread: Mutex::new(Some(thread)),
            video: Mutex::new(VideoIn { last: -1, held: None }),
            audio: Mutex::new(audio),
            plain,
        })
    }

    fn send(&self, item: Item) -> bool {
        let tx = self.tx.lock().unwrap_or_else(|e| e.into_inner());
        match tx.as_ref().map(|t| t.try_send(item)) {
            Some(Ok(())) => true,
            Some(Err(TrySendError::Full(_))) | Some(Err(TrySendError::Disconnected(_))) | None => false,
        }
    }

    /// A camera frame (`src`, `w` x `h`, its performance-counter time): copied into NV12 for the encoder. Frames from
    /// before recording started are left out.
    pub fn push_video(&self, src: &Src, w: usize, h: usize, time: f64) {
        if time < self.t0 || w != self.spec.width as usize || h != self.spec.height as usize {
            return;
        }
        let t = ((time - self.t0) * 1e7).round() as i64;
        let period = (1e7 * self.spec.fps_den.max(1) as f64 / self.spec.fps_num.max(1) as f64).round() as i64;
        let mut v = self.video.lock().unwrap_or_else(|e| e.into_inner());
        if t <= v.last {
            self.counts.lock().unwrap_or_else(|e| e.into_inner()).dropped += 1;
            return;
        }
        let s = Sample::new(self.plain, w * h * 3 / 2, t, period, |out| {
            let (luma, chroma) = out.split_at_mut(w * h);
            to_nv12(src, w, h, luma, chroma, w);
        });
        let before = v.last;
        v.last = t;
        let Some(s) = s else {
            drop(v);
            self.counts.lock().unwrap_or_else(|e| e.into_inner()).dropped += 1;
            return;
        };
        let held = v.held.replace(s);
        drop(v);
        if let Some(prev) = held {
            // the frame before lasts until this one
            prev.lasts(t - before);
            let ok = self.send(Item::Video(prev));
            self.count_video(ok, before);
        }
    }

    fn count_video(&self, written: bool, t: i64) {
        let mut c = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        if written {
            c.frames += 1;
            c.seconds = t as f64 / 1e7;
        } else {
            c.dropped += 1;
        }
    }

    /// Sound from the microphone: interleaved floats at its own rate and channels, the first frame's
    /// performance-counter time. Laid on the file's time line by a running count of the samples written, put back in
    /// step (silence in, or samples out) when the sound's own times move more than 20 ms away from it.
    pub fn push_audio(&self, samples: &[f32], time: f64) {
        let mut g = self.audio.lock().unwrap_or_else(|e| e.into_inner());
        let Some(a) = g.as_mut() else { return };
        let ch_in = a.ch_in as usize;
        let mut frames = samples.len() / ch_in;
        let mut first = 0usize;
        let mut t = time - self.t0;
        if t + frames as f64 / a.rate_in as f64 <= 0.0 {
            return;
        }
        if t < 0.0 {
            // the part from before recording started is left out
            let skip = ((-t) * a.rate_in as f64).ceil() as usize;
            first = skip.min(frames);
            frames -= first;
            t += first as f64 / a.rate_in as f64;
        }
        let input = &samples[first * ch_in..(first + frames) * ch_in];
        // to the output rate and channels, as 16-bit
        let mut out: Vec<i16> = Vec::with_capacity(frames * 2 + 8);
        let take = |f: &[f32], c: usize| -> f32 {
            let v = if c < f.len() { f[c] } else { f[0] };
            v.clamp(-1.0, 1.0)
        };
        let ch = a.ch as usize;
        if a.rate_in == a.rate {
            for f in input.chunks_exact(ch_in) {
                for c in 0..ch {
                    out.push((take(f, c) * 32767.0).round() as i16);
                }
            }
        } else {
            let step = a.rate_in as f64 / a.rate as f64;
            let n = frames as f64;
            while a.pos < n {
                let i = a.pos.floor() as isize;
                let frac = (a.pos - i as f64) as f32;
                let prev: &[f32] = if i <= 0 { &a.last } else { &input[(i as usize - 1) * ch_in..i as usize * ch_in] };
                let next = &input[(i.max(0) as usize).min(frames - 1) * ch_in..][..ch_in];
                for c in 0..ch {
                    let v = take(prev, c) + (take(next, c) - take(prev, c)) * frac;
                    out.push((v * 32767.0).round() as i16);
                }
                a.pos += step;
            }
            a.pos -= n;
            if frames > 0 {
                a.last = input[(frames - 1) * ch_in..frames * ch_in].to_vec();
            }
        }
        let out_frames = out.len() / ch;
        if out_frames == 0 {
            return;
        }
        let start = *a.start.get_or_insert(t);
        let expected = start + a.written as f64 / a.rate as f64;
        let mut c = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        let mut from = 0usize;
        if t - expected > 0.02 {
            // a gap in the sound: silence up to where this packet belongs
            let gap = ((t - expected) * a.rate as f64).round() as usize;
            let tt = (expected * 1e7).round() as i64;
            let d = (gap as f64 / a.rate as f64 * 1e7).round() as i64;
            if let Some(s) = Sample::new(self.plain, gap * ch * 2, tt, d, |o| o.fill(0)) {
                if self.send(Item::Audio(s)) {
                    a.written += gap as u64;
                    c.silence_added += gap as f64 / a.rate as f64;
                }
            }
        } else if expected - t > 0.02 {
            // the sound ran ahead of its count: the overlap is left out
            let over = (((expected - t) * a.rate as f64).round() as usize).min(out_frames);
            from = over;
            c.audio_trimmed += over as f64 / a.rate as f64;
        }
        if from >= out_frames {
            return;
        }
        let n = out_frames - from;
        let tt = ((start + a.written as f64 / a.rate as f64) * 1e7).round() as i64;
        let d = (n as f64 / a.rate as f64 * 1e7).round() as i64;
        let pcm = &out[from * ch..];
        let s = Sample::new(self.plain, pcm.len() * 2, tt, d, |o| {
            for (o, v) in o.as_chunks_mut::<2>().0.iter_mut().zip(pcm) {
                *o = v.to_le_bytes();
            }
        });
        if s.is_some_and(|s| self.send(Item::Audio(s))) {
            a.written += n as u64;
            c.audio_frames += n as u64;
        }
    }

    /// Stops recording and finishes the file (waits for the encoder to write what it has). The counts at the end.
    pub fn stop(&self) -> Counts {
        let tx = self.tx.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(tx) = tx {
            // the frame held last (one frame period long), then Stop: both wait for room, so everything queued is
            // written before the file is finished
            let held = {
                let mut v = self.video.lock().unwrap_or_else(|e| e.into_inner());
                v.held.take().map(|s| (s, v.last))
            };
            if let Some((s, t)) = held {
                let ok = tx.send(Item::Video(s)).is_ok();
                self.count_video(ok, t);
            }
            let _ = tx.send(Item::Stop);
        }
        if let Some(t) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = t.join();
            let mut c = self.counts.lock().unwrap_or_else(|e| e.into_inner());
            if c.frames == 0 {
                // stopped before the first frame: there is nothing to keep
                let _ = std::fs::remove_file(&self.path);
                c.finished = false;
                if c.error.is_none() {
                    c.error = Some(Error::new(Kind::Device, "Nothing was recorded: no frame came from the camera."));
                }
            }
        }
        self.counts.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bit_rate_and_the_sound_format_follow_the_picture_and_the_device() {
        assert_eq!(default_bitrate(1280, 720, 30.0), 3_317_760);
        assert_eq!(default_bitrate(1920, 1080, 60.0), 14_929_920);
        assert_eq!(default_bitrate(160, 120, 5.0), 1_000_000);
        assert_eq!(audio_out(48_000, 2), (48_000, 2));
        assert_eq!(audio_out(44_100, 1), (44_100, 1));
        assert_eq!(audio_out(96_000, 6), (48_000, 2));
        assert_eq!(audio_out(16_000, 4), (48_000, 2));
    }

    #[test]
    fn the_stream_for_ffmpeg_reads_back_with_its_exact_times() {
        let spec = Spec { width: 64, height: 48, fps_num: 30_000, fps_den: 1001, video_bps: 0, audio: Some((44_100, 1)), flags: 0 };
        let mut s = Stream::head(&spec);
        // (times past 32 bits of 100 ns: a recording of more than 7 minutes)
        let sent = [(1u8, 0i64, 4608usize), (2, 17, 882), (1, 333_667, 4608), (2, 5_000_000_000, 10), (1, 5_000_000_001, 4608)];
        for (k, &(track, time, n)) in sent.iter().enumerate() {
            s.extend(Stream::before(track, time, n));
            s.extend(vec![k as u8 + 1; n]);
        }
        let mut r = std::io::Cursor::new(s);
        let m = crate::mkv::read_live(&mut r, 0).expect("our own reader takes it");
        for track in [1u8, 2] {
            let mut w = crate::mkv::Walker::new(&m, track as u64);
            let (mut got, mut data) = (Vec::new(), Vec::new());
            while let Some(f) = w.read(&mut r, &m, &mut data).unwrap() {
                got.push((f.time, f.size as usize, *data.last().unwrap()));
            }
            let want: Vec<_> = sent.iter().enumerate().filter(|(_, s)| s.0 == track).map(|(k, s)| (s.1 * 100, s.2, k as u8 + 1)).collect();
            assert_eq!(got, want);
        }
    }

    #[test]
    fn ffmpegs_command_carries_the_rate_the_pieces_and_the_file() {
        let spec = Spec { width: 1280, height: 720, fps_num: 30, fps_den: 1, video_bps: 0, audio: None, flags: 0 };
        let c = command("/tmp/-a:b.mp4", &spec, "libx264").join(" ");
        for part in ["-b:v 3317760 ", "-g 30 ", "+delay_moov", "-frag_duration 300000 ", "-preset veryfast ", " -n file:/tmp/-a:b.mp4"] {
            assert!(c.contains(part), "{part} in {c}");
        }
        let c = command("x", &Spec { video_bps: 5_000_000, flags: TEST_PLAIN_MP4, ..spec }, "h264_videotoolbox").join(" ");
        assert!(c.contains("-b:v 5000000 ") && !c.contains("frag") && !c.contains("preset"), "{c}");
    }
}
