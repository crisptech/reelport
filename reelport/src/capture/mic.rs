//! Microphones through WASAPI capture, in shared mode and the device's own mix format (never changed): the list of
//! capture endpoints, and an open microphone: a thread that drains the capture buffer every few milliseconds into a
//! queue of packets, each with the performance-counter time of its first frame (as WASAPI gives it), for the host
//! to read; the level (peak and RMS) over the last 50 ms. RP_MIC_LOOPBACK captures what the default output plays
//! instead (a test aid: a known sound with no microphone involved). On Linux the microphones are the sound server's
//! sources (capture/mic/pulse.rs), with the same queue, times and levels.

#[cfg(not(windows))]
mod pulse;

use super::{Error, Kind};
#[cfg(windows)]
use super::{plain, switches, What};
use crate::clock::Format;
#[cfg(windows)]
use crate::clock::{device_id, device_name, enumerator, format_of};
#[cfg(not(windows))]
use crate::sys::qpc_seconds;
#[cfg(windows)]
use crate::sys::*;
use std::collections::VecDeque;
#[cfg(windows)]
use std::ffi::c_void;
#[cfg(windows)]
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

/// rp_mic_open flags: what the default sound output plays, not a microphone.
pub const LOOPBACK: u32 = 1;
/// The test tone's id (M15 15g): a microphone inside reelport, 48 kHz stereo, a 440 Hz tone at -20 dBFS and at every
/// whole second of the performance counter a click (5 ms of a 1 kHz square at 0.8), so a recording's sound can be
/// lined up with the test pattern's frames (`camera::PATTERN` has a frame at every whole second). Never listed.
pub const TONE: &str = "reelport:tone";
const TONE_RATE: u64 = 48_000;
const TONE_PACKET: u64 = 480;
#[cfg(windows)]
const AUDCLNT_STREAMFLAGS_LOOPBACK: u32 = 0x0002_0000;
/// AUDCLNT_BUFFERFLAGS_*
#[cfg(windows)]
const DISCONTINUITY: u32 = 1;
#[cfg(windows)]
const SILENT: u32 = 2;
/// 200 ms of buffer in the device, in 100 ns units; 10 s kept for the host.
#[cfg(windows)]
const BUFFER_100NS: i64 = 2_000_000;
const KEEP_S: f64 = 10.0;
/// The level's window.
const LEVEL_S: f64 = 0.05;

/// A capture endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Info {
    pub id: String,
    pub name: String,
    pub default: bool,
}

/// The sound server's sources, in its order (what an output plays, its monitor, left out).
#[cfg(not(windows))]
pub fn list() -> Result<Vec<Info>, Error> {
    pulse::list()
}

/// The active microphones (and line inputs), in Windows' order.
#[cfg(windows)]
pub fn list() -> Result<Vec<Info>, Error> {
    let dev = |e: String| Error::new(Kind::Device, e);
    // SAFETY: COM calls with valid out-parameters; every interface is released when its Com drops
    unsafe {
        let e = enumerator().map_err(dev)?;
        let default: unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> i32 = e.method(slot::MMENUM_GET_DEFAULT_AUDIO_ENDPOINT);
        let mut d = Com::null();
        // eCapture, eConsole
        let default_id = if default(e.0, 1, 0, &mut d.0) >= 0 && !d.is_null() { device_id(&d) } else { None };
        let list: unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> i32 = e.method(slot::MMENUM_ENUM_AUDIO_ENDPOINTS);
        let mut col = Com::null();
        let hr = list(e.0, 1, 1, &mut col.0);
        if hr < 0 {
            return Err(plain(What::Microphone, hr, "listing the microphones", true, || switches(What::Microphone)));
        }
        let count: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32 = col.method(slot::MMCOL_GET_COUNT);
        let item: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32 = col.method(slot::MMCOL_ITEM);
        let mut n = 0;
        count(col.0, &mut n);
        let mut out = Vec::new();
        for i in 0..n.min(64) {
            let mut dev = Com::null();
            if item(col.0, i, &mut dev.0) < 0 || dev.is_null() {
                continue;
            }
            let Some(id) = device_id(&dev) else { continue };
            let name = device_name(&dev).unwrap_or_else(|| id.clone());
            out.push(Info { default: default_id.as_deref() == Some(id.as_str()), id, name });
        }
        Ok(out)
    }
}

/// Converts `frames` frames of the mix format at `p` to interleaved floats.
///
/// # Safety
/// `p` holds `frames * channels` samples of `fmt`.
#[cfg_attr(not(windows), allow(dead_code))]
unsafe fn to_float(p: *const u8, frames: usize, fmt: &Format, out: &mut Vec<f32>) {
    let n = frames * fmt.channels as usize;
    out.clear();
    out.reserve(n);
    match (fmt.float, fmt.bits) {
        (true, 32) => out.extend_from_slice(std::slice::from_raw_parts(p as *const f32, n)),
        (false, 16) => out.extend(std::slice::from_raw_parts(p as *const i16, n).iter().map(|&v| v as f32 / 32768.0)),
        (false, 32) => out.extend(std::slice::from_raw_parts(p as *const i32, n).iter().map(|&v| v as f32 / 2_147_483_648.0)),
        (false, 24) => {
            let b = std::slice::from_raw_parts(p, n * 3);
            out.extend((0..n).map(|i| (i32::from_le_bytes([0, b[3 * i], b[3 * i + 1], b[3 * i + 2]]) as f32) / 2_147_483_648.0));
        }
        _ => out.resize(n, 0.0),
    }
}

/// Peak and RMS of interleaved samples.
pub fn level(samples: &[f32]) -> (f64, f64) {
    if samples.is_empty() {
        return (0.0, 0.0);
    }
    let (mut peak, mut sum) = (0.0f64, 0.0f64);
    for &v in samples {
        let a = (v as f64).abs();
        peak = peak.max(a);
        sum += a * a;
    }
    (peak, (sum / samples.len() as f64).sqrt())
}

/// What the capture thread keeps for the host.
#[derive(Default)]
pub struct Queue {
    /// (performance-counter seconds of the first frame, interleaved samples)
    pub packets: VecDeque<(f64, Vec<f32>)>,
    /// Frames in `packets`.
    pub queued: usize,
    pub frames: u64,
    /// Packets the device marked as following a gap (WASAPI's data discontinuity).
    pub glitches: u64,
    /// Frames thrown away because the host left more than 10 s unread.
    pub overrun: u64,
    pub first_time: f64,
    pub last_time: f64,
    /// The time from a packet's first frame (its performance-counter time) to the moment it was taken from the device,
    /// summed over the packets, and their count: how far behind the sound arrives.
    pub delay_sum: f64,
    pub delay_n: u64,
    pub error: Option<Error>,
    pub ended: bool,
}

pub struct Shared {
    pub queue: Mutex<Queue>,
    stop: AtomicBool,
    pub format: Format,
    pub loopback: bool,
    /// The recording the sound also goes to (rp_record_start), if any.
    pub tap: Mutex<Option<Arc<super::record::Recorder>>>,
}

/// The test tone's sample `i` (counted from 0 at performance-counter time 0, 48 kHz).
pub fn tone_sample(i: u64) -> f32 {
    let k = i % TONE_RATE;
    if k < 240 {
        if (k / 24).is_multiple_of(2) {
            0.8
        } else {
            -0.8
        }
    } else {
        (0.1 * (std::f64::consts::TAU * 440.0 * k as f64 / TONE_RATE as f64).sin()) as f32
    }
}

/// The test tone's thread: a packet of 10 ms each time one is due, timed on the performance counter.
fn tone_run(s: &Shared) {
    let mut i = (qpc_seconds() * TONE_RATE as f64).ceil() as u64;
    while !s.stop.load(Ordering::Acquire) {
        let end = (i + TONE_PACKET) as f64 / TONE_RATE as f64;
        let now = qpc_seconds();
        if end - now > 0.0005 {
            std::thread::sleep(std::time::Duration::from_secs_f64((end - now).min(0.005)));
            continue;
        }
        let mut glitch = false;
        if now - end > 0.5 {
            // fell behind (the PC was busy): on from now, marked as a gap as a device marks one
            i = (now * TONE_RATE as f64) as u64 - TONE_PACKET;
            glitch = true;
        }
        let mut f = Vec::with_capacity(2 * TONE_PACKET as usize);
        for k in i..i + TONE_PACKET {
            let v = tone_sample(k);
            f.push(v);
            f.push(v);
        }
        take_packet(s, i as f64 / TONE_RATE as f64, f, glitch, qpc_seconds());
        i += TONE_PACKET;
    }
}

/// A packet captured (its first frame's performance-counter time): to the recording when there is one, then into
/// the queue for the host.
fn take_packet(s: &Shared, t: f64, f: Vec<f32>, glitch: bool, taken: f64) {
    let ch = s.format.channels.max(1) as usize;
    let rec = s.tap.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(r) = rec {
        r.push_audio(&f, t);
    }
    let keep = (s.format.rate as f64 * KEEP_S) as usize;
    let frames = f.len() / ch;
    let mut q = s.queue.lock().unwrap_or_else(|e| e.into_inner());
    if glitch && q.frames > 0 {
        q.glitches += 1;
    }
    if q.frames == 0 {
        q.first_time = t;
    }
    q.frames += frames as u64;
    q.last_time = t;
    if t > 0.0 {
        q.delay_sum += taken - t;
        q.delay_n += 1;
    }
    q.queued += frames;
    q.packets.push_back((t, f));
    while q.queued > keep {
        let Some((_, old)) = q.packets.pop_front() else { break };
        q.queued -= old.len() / ch;
        q.overrun += (old.len() / ch) as u64;
    }
}

pub struct Mic {
    pub shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// Microphones open now and their threads (a leak check).
pub static LIVE: AtomicU32 = AtomicU32::new(0);
pub static THREADS: AtomicU32 = AtomicU32::new(0);

#[cfg(windows)]
struct Client {
    client: Com,
    capture: Com,
    format: Format,
}

#[cfg(windows)]
unsafe fn open_client(id: Option<&str>, loopback: bool) -> Result<Client, Error> {
    let fail = |hr: i32, what: &str| plain(What::Microphone, hr, what, true, || switches(What::Microphone));
    let e = enumerator().map_err(|e| Error::new(Kind::Device, e))?;
    let mut device = Com::null();
    let hr = match id {
        None => {
            let default: unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> i32 = e.method(slot::MMENUM_GET_DEFAULT_AUDIO_ENDPOINT);
            // loopback: the default output (eRender, eMultimedia); else the default microphone (eCapture, eConsole)
            if loopback { default(e.0, 0, 1, &mut device.0) } else { default(e.0, 1, 0, &mut device.0) }
        }
        Some(id) => {
            let get: unsafe extern "system" fn(*mut c_void, *const u16, *mut *mut c_void) -> i32 = e.method(slot::MMENUM_GET_DEVICE);
            get(e.0, wide(id).as_ptr(), &mut device.0)
        }
    };
    if hr < 0 || device.is_null() {
        return Err(if id.is_none() && !loopback {
            Error::new(Kind::NotFound, "There is no microphone (Windows lists no sound input).")
        } else {
            fail(hr, "finding the microphone")
        });
    }
    let activate: unsafe extern "system" fn(*mut c_void, *const GUID, u32, *const c_void, *mut *mut c_void) -> i32 = device.method(slot::MMDEV_ACTIVATE);
    let mut client = Com::null();
    let hr = activate(device.0, &IID_IAUDIOCLIENT, CLSCTX_ALL, std::ptr::null(), &mut client.0);
    if hr < 0 {
        return Err(fail(hr, "opening the microphone"));
    }
    let mix: unsafe extern "system" fn(*mut c_void, *mut *mut WAVEFORMATEX) -> i32 = client.method(slot::AC_GET_MIX_FORMAT);
    let mut wf = null_mut();
    let hr = mix(client.0, &mut wf);
    if hr < 0 || wf.is_null() {
        return Err(fail(hr, "reading the microphone's format"));
    }
    let format = format_of(wf);
    let init: unsafe extern "system" fn(*mut c_void, u32, u32, i64, i64, *const WAVEFORMATEX, *const GUID) -> i32 = client.method(slot::AC_INITIALIZE);
    let hr = init(client.0, 0, if loopback { AUDCLNT_STREAMFLAGS_LOOPBACK } else { 0 }, BUFFER_100NS, 0, wf, std::ptr::null());
    CoTaskMemFree(wf.cast());
    if hr < 0 {
        return Err(fail(hr, "starting the microphone"));
    }
    let service: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32 = client.method(slot::AC_GET_SERVICE);
    let mut capture = Com::null();
    let hr = service(client.0, &IID_IAUDIOCAPTURECLIENT, &mut capture.0);
    if hr < 0 {
        return Err(fail(hr, "starting the microphone"));
    }
    let start: unsafe extern "system" fn(*mut c_void) -> i32 = client.method(slot::AC_START);
    let hr = start(client.0);
    if hr < 0 {
        return Err(fail(hr, "starting the microphone"));
    }
    Ok(Client { client, capture, format })
}

impl Mic {
    /// Opens microphone `id` (None: the default one) in its own format and starts capturing.
    pub fn open(id: Option<&str>, flags: u32) -> Result<Mic, Error> {
        let loopback = flags & LOOPBACK != 0;
        let id = id.map(str::to_string);
        let (tx, rx) = std::sync::mpsc::channel::<Result<Arc<Shared>, Error>>();
        THREADS.fetch_add(1, Ordering::AcqRel);
        let thread = std::thread::Builder::new()
            .name("reelport microphone".into())
            .spawn(move || {
                if id.as_deref() == Some(TONE) {
                    let format = Format { rate: TONE_RATE as u32, channels: 2, mask: 3, float: true, bits: 32 };
                    let shared = Arc::new(Shared { queue: Mutex::new(Queue::default()), stop: AtomicBool::new(false), format, loopback: false, tap: Mutex::new(None) });
                    let _ = tx.send(Ok(shared.clone()));
                    tone_run(&shared);
                    THREADS.fetch_sub(1, Ordering::AcqRel);
                    return;
                }
                #[cfg(not(windows))]
                pulse::capture(&crate::clock::pulse::addresses(), id.as_deref(), loopback, tx);
                // SAFETY: COM calls on objects this thread makes and owns
                #[cfg(windows)]
                unsafe {
                    CoInitializeEx(null_mut(), COINIT_MULTITHREADED);
                    match open_client(id.as_deref(), loopback) {
                        Ok(c) => {
                            let shared = Arc::new(Shared { queue: Mutex::new(Queue::default()), stop: AtomicBool::new(false), format: c.format, loopback, tap: Mutex::new(None) });
                            let _ = tx.send(Ok(shared.clone()));
                            run(&c, &shared);
                            let stop: unsafe extern "system" fn(*mut c_void) -> i32 = c.client.method(slot::AC_STOP);
                            stop(c.client.0);
                        }
                        Err(e) => {
                            let _ = tx.send(Err(e));
                        }
                    }
                }
                THREADS.fetch_sub(1, Ordering::AcqRel);
            })
            .map_err(|e| {
                THREADS.fetch_sub(1, Ordering::AcqRel);
                Error::new(Kind::Device, format!("no thread for the microphone ({e})"))
            })?;
        match rx.recv() {
            Ok(Ok(shared)) => {
                LIVE.fetch_add(1, Ordering::AcqRel);
                Ok(Mic { shared, thread: Some(thread) })
            }
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => {
                let _ = thread.join();
                Err(Error::new(Kind::Device, "the microphone thread ended before it opened"))
            }
        }
    }

    /// Peak and RMS (0 to 1, full scale 1) over the last 50 ms captured.
    pub fn level(&self) -> (f64, f64) {
        let q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        let ch = self.shared.format.channels.max(1) as usize;
        let want = (self.shared.format.rate as f64 * LEVEL_S) as usize * ch;
        let mut tail: Vec<f32> = Vec::with_capacity(want);
        for (_, p) in q.packets.iter().rev() {
            let take = (want - tail.len()).min(p.len());
            tail.extend_from_slice(&p[p.len() - take..]);
            if tail.len() >= want {
                break;
            }
        }
        level(&tail)
    }

    /// Up to `frames` frames of what was captured and not yet read, oldest first, and the time of the first of them.
    pub fn read(&self, frames: usize) -> (Vec<f32>, f64) {
        let ch = self.shared.format.channels.max(1) as usize;
        let rate = self.shared.format.rate.max(1) as f64;
        let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::with_capacity(frames.min(q.queued) * ch);
        let mut first = 0.0;
        while out.len() < frames * ch {
            let Some((t, p)) = q.packets.front_mut() else { break };
            if out.is_empty() {
                first = *t;
            }
            let take = (frames * ch - out.len()).min(p.len());
            out.extend_from_slice(&p[..take]);
            if take == p.len() {
                q.packets.pop_front();
            } else {
                p.drain(..take);
                *t += (take / ch) as f64 / rate;
            }
            q.queued -= take / ch;
        }
        (out, first)
    }
}

impl Drop for Mic {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        LIVE.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(windows)]
unsafe fn run(c: &Client, s: &Shared) {
    let next: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32 = c.capture.method(slot::ACC_GET_NEXT_PACKET_SIZE);
    let get: unsafe extern "system" fn(*mut c_void, *mut *mut u8, *mut u32, *mut u32, *mut u64, *mut u64) -> i32 = c.capture.method(slot::ACC_GET_BUFFER);
    let release: unsafe extern "system" fn(*mut c_void, u32) -> i32 = c.capture.method(slot::ACC_RELEASE_BUFFER);
    let ch = c.format.channels.max(1) as usize;
    let mut f = Vec::new();
    while !s.stop.load(Ordering::Acquire) {
        let mut size = 0u32;
        let hr = next(c.capture.0, &mut size);
        if hr < 0 {
            let mut q = s.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.error = Some(plain(What::Microphone, hr, "reading sound", false, || switches(What::Microphone)));
            q.ended = true;
            return;
        }
        if size == 0 {
            std::thread::sleep(std::time::Duration::from_millis(4));
            continue;
        }
        let (mut p, mut frames, mut flags, mut dev, mut qpc) = (null_mut(), 0u32, 0u32, 0u64, 0u64);
        let hr = get(c.capture.0, &mut p, &mut frames, &mut flags, &mut dev, &mut qpc);
        if hr < 0 {
            let mut q = s.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.error = Some(plain(What::Microphone, hr, "reading sound", false, || switches(What::Microphone)));
            q.ended = true;
            return;
        }
        if flags & SILENT != 0 || p.is_null() {
            f.clear();
            f.resize(frames as usize * ch, 0.0);
        } else {
            to_float(p, frames as usize, &c.format, &mut f);
        }
        release(c.capture.0, frames);
        let t = qpc as f64 / 1e7;
        take_packet(s, t, std::mem::take(&mut f), flags & DISCONTINUITY != 0, qpc_seconds());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_test_tone_clicks_at_every_whole_second_and_is_a_quiet_tone_between() {
        for s in [0u64, 1, 771_453] {
            let at = s * TONE_RATE;
            // the click: 5 ms of a 1 kHz square at 0.8 from the whole second on
            assert!((at..at + 240).all(|i| tone_sample(i).abs() == 0.8), "second {s}");
            assert_eq!((tone_sample(at), tone_sample(at + 24)), (0.8, -0.8));
            // the tone between: 440 Hz at 0.1, never near the click's level
            let peak = (at + 240..at + TONE_RATE).map(|i| tone_sample(i).abs()).fold(0f32, f32::max);
            assert!((0.099..=0.1).contains(&peak), "{peak}");
        }
        // the control: the sample before the whole second is the tone, not the click
        assert!(tone_sample(5 * TONE_RATE - 1).abs() <= 0.1);
    }

    #[test]
    fn the_test_tone_microphone_clicks_on_the_performance_counters_seconds() {
        let mic = Mic::open(Some(TONE), 0).unwrap();
        assert_eq!((mic.shared.format.rate, mic.shared.format.channels, mic.shared.loopback), (48_000, 2, false));
        std::thread::sleep(std::time::Duration::from_millis(1300));
        // (the level is of what is not yet read)
        let (peak, _) = mic.level();
        let (data, first) = mic.read(48_000 * 2);
        let click = data.chunks(2).position(|f| f[0].abs() > 0.5).expect("a click within 1.3 s");
        let at = first + click as f64 / 48_000.0;
        assert!((at - at.round()).abs() < 1e-4, "{at}");
        assert!(peak > 0.05, "{peak}");
        assert!(mic.shared.queue.lock().unwrap_or_else(|e| e.into_inner()).error.is_none());
    }

    #[test]
    fn the_level_is_the_peak_and_the_rms() {
        // a full-scale square wave: peak 1, RMS 1; a sine of 0.5: peak 0.5, RMS 0.5 / sqrt 2
        let sq: Vec<f32> = (0..480).map(|i| if i % 2 == 0 { 1.0 } else { -1.0 }).collect();
        assert_eq!(level(&sq), (1.0, 1.0));
        let sine: Vec<f32> = (0..4800).map(|i| 0.5 * (i as f32 * std::f32::consts::TAU / 48.0).sin()).collect();
        let (p, r) = level(&sine);
        assert!((p - 0.5).abs() < 1e-3 && (r - 0.5 / 2f64.sqrt()).abs() < 1e-3, "{p} {r}");
        assert_eq!(level(&[]), (0.0, 0.0));
    }

    #[test]
    fn samples_of_every_mix_format_come_out_as_floats() {
        let mut out = Vec::new();
        let fmt = |float, bits| Format { rate: 48000, channels: 1, mask: 4, float, bits };
        let i16s: [i16; 3] = [i16::MIN, 0, 16384];
        // SAFETY: each buffer holds the frames passed
        unsafe {
            to_float(i16s.as_ptr().cast(), 3, &fmt(false, 16), &mut out);
            assert_eq!(out, [-1.0, 0.0, 0.5]);
            let i24: [u8; 6] = [0, 0, 0x80, 0, 0, 0x40];
            to_float(i24.as_ptr(), 2, &fmt(false, 24), &mut out);
            assert_eq!(out, [-1.0, 0.5]);
            let fl: [f32; 2] = [0.25, -0.75];
            to_float(fl.as_ptr().cast(), 2, &fmt(true, 32), &mut out);
            assert_eq!(out, [0.25, -0.75]);
        }
    }
}
