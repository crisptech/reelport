//! The playback clock and the sound output. The master is a WASAPI shared-mode stream on the default sound
//! device, in the device's own mix format (never changed): the device's position (IAudioClock) says how much
//! has been played, so pictures follow the sound card's crystal. The sound thread writes the decoded sound
//! (or silence when a file has none) into the stream; the stream's frame 0 is media time `base` (set by a
//! play or a seek, which empties the device buffer), so media time = base + position / rate. Without a
//! sound device the clock falls back to the performance counter. Also: a loopback capture of what the
//! device plays (for measuring when sound starts).

use crate::sys::*;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};

/// Buffer asked for: 200 ms, in 100 ns units.
const BUFFER_100NS: i64 = 2_000_000;
const AUDCLNT_STREAMFLAGS_LOOPBACK: u32 = 0x0002_0000;
/// AUDCLNT_BUFFERFLAGS_SILENT
const SILENT: u32 = 2;

/// The device's mix format.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Format {
    pub rate: u32,
    pub channels: u32,
    /// WAVE channel mask (from WAVE_FORMAT_EXTENSIBLE; the usual one for the channel count otherwise).
    pub mask: u32,
    pub float: bool,
    /// Bits per sample in the buffer (32 for floats).
    pub bits: u16,
}

fn hr(v: i32, what: &str) -> Result<(), String> {
    if v < 0 {
        Err(format!("{what} failed ({:#010x})", v as u32))
    } else {
        Ok(())
    }
}

/// Reads a WAVEFORMATEX (or WAVEFORMATEXTENSIBLE) the system gave.
///
/// # Safety
/// `f` points at a valid format block of at least `18 + cbSize` octets.
unsafe fn format_of(f: *const WAVEFORMATEX) -> Format {
    let w = &*f;
    let mut float = w.wFormatTag == 3;
    let mut mask = crate::sound::flac::default_mask(w.nChannels as u32);
    if w.wFormatTag == 0xFFFE && w.cbSize >= 22 {
        let p = (f as *const u8).add(18);
        mask = u32::from_le_bytes(std::ptr::read_unaligned(p.add(2) as *const [u8; 4]));
        let sub = u16::from_le_bytes(std::ptr::read_unaligned(p.add(6) as *const [u8; 2]));
        float = sub == 3;
    }
    Format { rate: w.nSamplesPerSec, channels: w.nChannels as u32, mask, float, bits: w.wBitsPerSample }
}

/// A sound output the system has (an active render endpoint).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    /// The endpoint ID string (stable across runs; what `Sound::open_on` takes).
    pub id: String,
    /// The name Windows shows for it (PKEY_Device_FriendlyName).
    pub name: String,
    /// The default output for multimedia (the one `Sound::open` uses).
    pub default: bool,
}

unsafe fn enumerator() -> Result<Com, String> {
    CoInitializeEx(null_mut(), COINIT_MULTITHREADED);
    let mut e = Com::null();
    hr(CoCreateInstance(&CLSID_MMDEVICEENUMERATOR, null_mut(), CLSCTX_ALL, &IID_IMMDEVICEENUMERATOR, &mut e.0), "MMDeviceEnumerator")?;
    Ok(e)
}

/// An IMMDevice's ID string.
unsafe fn device_id(device: &Com) -> Option<String> {
    let get: unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> i32 = device.method(slot::MMDEV_GET_ID);
    let mut p = null_mut();
    if get(device.0, &mut p) < 0 || p.is_null() {
        return None;
    }
    let mut n = 0;
    while *p.add(n) != 0 {
        n += 1;
    }
    let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
    CoTaskMemFree(p.cast());
    Some(s)
}

/// PKEY_Device_FriendlyName {a45c254e-df1c-4efd-8020-67d146a850e0}, 14
#[repr(C)]
struct PropertyKey(GUID, u32);
const PKEY_DEVICE_FRIENDLY_NAME: PropertyKey = PropertyKey(GUID(0xa45c254e, 0xdf1c, 0x4efd, [0x80, 0x20, 0x67, 0xd1, 0x46, 0xa8, 0x50, 0xe0]), 14);
const VT_LPWSTR: u16 = 31;

unsafe fn device_name(device: &Com) -> Option<String> {
    let open: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32 = device.method(slot::MMDEV_OPEN_PROPERTY_STORE);
    let mut store = Com::null();
    if open(device.0, 0, &mut store.0) < 0 || store.is_null() {
        return None;
    }
    let get: unsafe extern "system" fn(*mut c_void, *const PropertyKey, *mut c_void) -> i32 = store.method(slot::PROPS_GET_VALUE);
    // PROPVARIANT: the type in the first two octets, the string pointer at octet 8 (24 octets in all)
    let mut pv = [0u64; 3];
    if get(store.0, &PKEY_DEVICE_FRIENDLY_NAME, pv.as_mut_ptr().cast()) < 0 {
        return None;
    }
    let vt = (pv[0] & 0xffff) as u16;
    let p = pv[1] as *const u16;
    let name = if vt == VT_LPWSTR && !p.is_null() {
        let mut n = 0;
        while *p.add(n) != 0 {
            n += 1;
        }
        Some(String::from_utf16_lossy(std::slice::from_raw_parts(p, n)))
    } else {
        None
    };
    PropVariantClear(pv.as_mut_ptr().cast());
    name
}

/// The active sound outputs, in the system's order.
pub fn devices() -> Result<Vec<Device>, String> {
    // SAFETY: COM calls with valid out-parameters; every interface is released when its Com drops
    unsafe {
        let e = enumerator()?;
        let default: unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> i32 = e.method(slot::MMENUM_GET_DEFAULT_AUDIO_ENDPOINT);
        let mut d = Com::null();
        let default_id = if default(e.0, 0, 1, &mut d.0) >= 0 && !d.is_null() { device_id(&d) } else { None };
        let list: unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> i32 = e.method(slot::MMENUM_ENUM_AUDIO_ENDPOINTS);
        let mut col = Com::null();
        // eRender, DEVICE_STATE_ACTIVE
        hr(list(e.0, 0, 1, &mut col.0), "EnumAudioEndpoints")?;
        let count: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32 = col.method(slot::MMCOL_GET_COUNT);
        let item: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32 = col.method(slot::MMCOL_ITEM);
        let mut n = 0;
        hr(count(col.0, &mut n), "IMMDeviceCollection::GetCount")?;
        let mut out = Vec::new();
        for i in 0..n.min(64) {
            let mut dev = Com::null();
            if item(col.0, i, &mut dev.0) < 0 || dev.is_null() {
                continue;
            }
            let Some(id) = device_id(&dev) else { continue };
            let name = device_name(&dev).unwrap_or_else(|| id.clone());
            out.push(Device { default: default_id.as_deref() == Some(id.as_str()), id, name });
        }
        Ok(out)
    }
}

/// Opens a render endpoint's IAudioClient (the default one, or the one with endpoint ID `id`) and gives its
/// mix format (to free with CoTaskMemFree).
unsafe fn client_on(id: Option<&str>) -> Result<(Com, *mut WAVEFORMATEX), String> {
    let enumerator = enumerator()?;
    let mut device = Com::null();
    match id {
        None => {
            let default: unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> i32 = enumerator.method(slot::MMENUM_GET_DEFAULT_AUDIO_ENDPOINT);
            hr(default(enumerator.0, 0, 1, &mut device.0), "no default sound output (GetDefaultAudioEndpoint)")?;
        }
        Some(id) => {
            let get: unsafe extern "system" fn(*mut c_void, *const u16, *mut *mut c_void) -> i32 = enumerator.method(slot::MMENUM_GET_DEVICE);
            hr(get(enumerator.0, wide(id).as_ptr(), &mut device.0), "no such sound output (IMMDeviceEnumerator::GetDevice)")?;
        }
    }
    let activate: unsafe extern "system" fn(*mut c_void, *const GUID, u32, *const c_void, *mut *mut c_void) -> i32 = device.method(slot::MMDEV_ACTIVATE);
    let mut client = Com::null();
    hr(activate(device.0, &IID_IAUDIOCLIENT, CLSCTX_ALL, std::ptr::null(), &mut client.0), "IAudioClient")?;
    let mix: unsafe extern "system" fn(*mut c_void, *mut *mut WAVEFORMATEX) -> i32 = client.method(slot::AC_GET_MIX_FORMAT);
    let mut format = null_mut();
    hr(mix(client.0, &mut format), "GetMixFormat")?;
    Ok((client, format))
}

/// Where the stream's frame 0 is in media time, and what the player asked for.
#[derive(Debug, Default)]
pub struct Line {
    /// Media time of the stream's frame 0 (the first frame after the last reset).
    pub base: f64,
    pub running: bool,
    /// Media time shown while paused.
    pub paused_at: f64,
    /// Bumped by every play and seek: the writer must start the sound again from `base`.
    pub epoch: u64,
    /// The stream waits for the writer's first frames after a reset; the writer starts it.
    pub start_pending: bool,
    /// Frames written since the last reset.
    pub written: u64,
    /// Where written frames stand on the media time line (frame since the reset, media seconds, speed), oldest
    /// first: the writer's segments (a speed other than 1 plays media faster or slower than the device).
    marks: VecDeque<Mark>,
}

#[derive(Clone, Copy, Debug)]
struct Mark {
    frame: u64,
    media: f64,
    speed: f64,
}

/// The last frames written to the device, before the volume (what the visualizer is drawn from), kept by their
/// frame index since the stream's last reset.
#[derive(Default)]
struct Tap {
    epoch: u64,
    /// Frame index just after the last frame kept, and of the first kept since the last reset or jump.
    end: u64,
    begin: u64,
    channels: usize,
    /// Frames kept (a power of two): over 0.6 s, more than the device buffer (0.2 s) and the visualizer's window.
    cap: usize,
    /// `cap` frames, interleaved; frame i is at (i % cap) * channels.
    data: Vec<f32>,
}

impl Tap {
    /// Keeps `frames` (interleaved, `ch` channels) as frames `first`.. of `epoch`; a new epoch or a frame
    /// index that doesn't follow the last empties what was kept (it no longer lines up).
    fn keep(&mut self, rate: u32, epoch: u64, first: u64, ch: usize, frames: &[f32]) {
        let ch = ch.max(1);
        if self.channels != ch || self.data.is_empty() {
            self.cap = (rate as usize * 6 / 10).max(1024).next_power_of_two();
            self.channels = ch;
            self.data = vec![0.0; self.cap * ch];
            self.end = first;
            self.begin = first;
        }
        if self.epoch != epoch || self.end != first {
            self.data.iter_mut().for_each(|v| *v = 0.0);
            self.epoch = epoch;
            self.begin = first;
        }
        let cap = self.cap;
        let n = frames.len() / ch;
        for i in n.saturating_sub(cap)..n {
            let at = ((first as usize + i) % cap) * ch;
            self.data[at..at + ch].copy_from_slice(&frames[i * ch..(i + 1) * ch]);
        }
        self.end = first + n as u64;
    }

    /// Frames up to (not including) frame `end` of `epoch` into `out` (`ch` channels; silence where nothing
    /// was kept). Returns how many were found.
    fn read(&self, epoch: u64, end: i64, ch: usize, out: &mut [f32]) -> usize {
        out.iter_mut().for_each(|v| *v = 0.0);
        let ch = ch.max(1);
        if self.epoch != epoch || self.data.is_empty() || ch != self.channels {
            return 0;
        }
        let n = out.len() / ch;
        let start = end - n as i64;
        let oldest = (self.end as i64 - self.cap as i64).max(self.begin as i64);
        let mut found = 0;
        for i in 0..n {
            let f = start + i as i64;
            if f < 0 || f < oldest || f >= self.end as i64 {
                continue;
            }
            let at = (f as usize % self.cap) * ch;
            out[i * ch..(i + 1) * ch].copy_from_slice(&self.data[at..at + ch]);
            found += 1;
        }
        found
    }
}

/// What the tap read: the media time the device is playing, and the frame that stands for (since the reset).
#[derive(Clone, Copy, Debug, Default)]
pub struct TapRead {
    pub media: f64,
    pub played: f64,
    pub running: bool,
    /// Frames of the window that were in the tap (the rest is silence: before the start, or not yet written).
    pub found: usize,
}

/// A shared-mode output stream in the device's mix format.
pub struct Sound {
    client: Com,
    render: Com,
    clock: Com,
    freq: u64,
    frames: u32,
    pub rate: u32,
    pub format: Format,
    line: Mutex<Line>,
    /// Set on every play, seek and resume: wakes the writer.
    pub wake: Event,
    /// The visualizer reads the tap: the writer keeps what it writes there (nothing is kept while this is off).
    pub tapping: AtomicBool,
    tap: Mutex<Tap>,
}

// SAFETY: WASAPI's IAudioClient, IAudioRenderClient and IAudioClock are free-threaded in the multithreaded
// apartment, which every thread that touches them joins (CoInitializeEx with COINIT_MULTITHREADED); the stream
// is started, stopped, reset and written only under `line`.
unsafe impl Send for Sound {}
unsafe impl Sync for Sound {}

impl Sound {
    /// Opens the default output device in shared mode with its mix format. Nothing is written and the stream is
    /// not started.
    pub fn open() -> Result<Sound, String> {
        Self::open_on(None)
    }

    /// As `open`, on the output with endpoint ID `id` (None: the default output).
    pub fn open_on(id: Option<&str>) -> Result<Sound, String> {
        // SAFETY: COM calls with valid out-parameters; the mix format is freed with CoTaskMemFree
        unsafe {
            let (client, format) = client_on(id)?;
            let init: unsafe extern "system" fn(*mut c_void, u32, u32, i64, i64, *const WAVEFORMATEX, *const GUID) -> i32 = client.method(slot::AC_INITIALIZE);
            let fmt = format_of(format);
            let r = init(client.0, 0, 0, BUFFER_100NS, 0, format, std::ptr::null());
            CoTaskMemFree(format.cast());
            hr(r, "IAudioClient::Initialize")?;
            if !(fmt.float && fmt.bits == 32) && !(!fmt.float && matches!(fmt.bits, 16 | 24 | 32)) {
                return Err(format!("the sound device's mix format ({} bits, float {}) is not one reelport writes", fmt.bits, fmt.float));
            }
            let size: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32 = client.method(slot::AC_GET_BUFFER_SIZE);
            let mut frames = 0;
            hr(size(client.0, &mut frames), "GetBufferSize")?;
            let service: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32 = client.method(slot::AC_GET_SERVICE);
            let (mut render, mut clock) = (Com::null(), Com::null());
            hr(service(client.0, &IID_IAUDIORENDERCLIENT, &mut render.0), "IAudioRenderClient")?;
            hr(service(client.0, &IID_IAUDIOCLOCK, &mut clock.0), "IAudioClock")?;
            let freq_of: unsafe extern "system" fn(*mut c_void, *mut u64) -> i32 = clock.method(slot::ACLK_GET_FREQUENCY);
            let mut freq = 0;
            hr(freq_of(clock.0, &mut freq), "IAudioClock::GetFrequency")?;
            if freq == 0 {
                return Err("the sound device reports a clock frequency of 0".into());
            }
            Ok(Sound {
                client,
                render,
                clock,
                freq,
                frames,
                rate: fmt.rate,
                format: fmt,
                line: Mutex::new(Line::default()),
                wake: Event::new(),
                tapping: AtomicBool::new(false),
                tap: Mutex::new(Tap::default()),
            })
        }
    }

    fn lock(&self) -> MutexGuard<'_, Line> {
        self.line.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn call(&self, slot: usize) {
        // SAFETY: Start, Stop and Reset take no arguments; their errors (already started, not stopped) are harmless
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void) -> i32 = self.client.method(slot);
            f(self.client.0);
        }
    }

    /// Seconds of sound the device has played since the last reset.
    pub fn position(&self) -> Option<f64> {
        let (mut pos, mut qpc) = (0u64, 0u64);
        // SAFETY: two out-parameters
        let r = unsafe {
            let f: unsafe extern "system" fn(*mut c_void, *mut u64, *mut u64) -> i32 = self.clock.method(slot::ACLK_GET_POSITION);
            f(self.clock.0, &mut pos, &mut qpc)
        };
        (r >= 0).then(|| pos as f64 / self.freq as f64)
    }

    /// Frames written but not yet played.
    fn padding(&self) -> u32 {
        // SAFETY: one out-parameter
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32 = self.client.method(slot::AC_GET_CURRENT_PADDING);
            let mut used = 0;
            if f(self.client.0, &mut used) < 0 {
                return self.frames;
            }
            used
        }
    }

    /// The stream latency the device reports (seconds).
    pub fn latency(&self) -> f64 {
        // SAFETY: one out-parameter
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void, *mut i64) -> i32 = self.client.method(slot::AC_GET_STREAM_LATENCY);
            let mut l = 0i64;
            f(self.client.0, &mut l);
            l as f64 / 1e7
        }
    }

    fn now_locked(&self, l: &mut Line) -> f64 {
        if !l.running {
            return l.paused_at;
        }
        let played = self.position().unwrap_or(0.0) * self.rate as f64;
        Self::media_at(l, played, self.rate as f64)
    }

    /// Media time of device frame `played` (since the reset) by the writer's marks.
    fn media_at(l: &mut Line, played: f64, rate: f64) -> f64 {
        while l.marks.len() > 1 && l.marks[1].frame as f64 <= played {
            l.marks.pop_front();
        }
        match l.marks.front() {
            Some(m) => m.media + (played - m.frame as f64).max(0.0) / rate * m.speed,
            None => l.base + played / rate,
        }
    }

    /// Media time of the sample the device is playing now.
    pub fn now(&self) -> f64 {
        let mut l = self.lock();
        self.now_locked(&mut l)
    }

    pub fn running(&self) -> bool {
        self.lock().running
    }

    fn reset_to(&self, l: &mut Line, t: f64) {
        self.call(slot::AC_STOP);
        self.call(slot::AC_RESET);
        l.base = t;
        l.paused_at = t;
        l.written = 0;
        l.marks.clear();
        l.epoch += 1;
        l.start_pending = l.running;
        self.wake.set();
    }

    /// The device buffer's size in frames.
    pub fn buffer_frames(&self) -> u32 {
        self.frames
    }

    /// Plays from media time `t` (the writer fills the stream, then starts it).
    pub fn play_from(&self, t: f64) {
        let mut l = self.lock();
        l.running = true;
        self.reset_to(&mut l, t);
    }

    /// Jumps to media time `t`, playing or paused as before.
    pub fn seek(&self, t: f64) {
        let mut l = self.lock();
        self.reset_to(&mut l, t);
    }

    pub fn pause(&self) {
        let mut l = self.lock();
        if l.running {
            l.paused_at = self.now_locked(&mut l);
            l.running = false;
            l.start_pending = false;
            self.call(slot::AC_STOP);
        }
    }

    pub fn resume(&self) {
        let mut l = self.lock();
        if !l.running {
            l.running = true;
            if self.padding() > 0 {
                self.call(slot::AC_START);
            } else {
                l.start_pending = true;
            }
            self.wake.set();
        }
    }

    /// For the writer: (epoch, frames the buffer has room for, media time of the next frame to write).
    pub fn room(&self) -> (u64, u32, f64) {
        let l = self.lock();
        let free = self.frames.saturating_sub(self.padding());
        (l.epoch, free, l.base + l.written as f64 / self.rate as f64)
    }

    /// Writes frames (interleaved f32 in the device's channel layout) if `epoch` is still current, converting to
    /// the device's sample format; starts the stream when a play or seek waits for it. Returns the frames
    /// written (0 when the epoch moved on).
    pub fn write(&self, epoch: u64, data: &[f32]) -> u32 {
        self.write_timed(epoch, data, &[])
    }

    /// As `write`, with the media time line of the frames (`segs`, in order; none: media time runs with the
    /// device from the reset's time).
    pub fn write_timed(&self, epoch: u64, data: &[f32], segs: &[crate::sound::Seg]) -> u32 {
        self.write_tapped(epoch, data, segs, &[])
    }

    /// As `write_timed`, keeping `tap` (the same frames before the volume; empty: `data` itself) for the
    /// visualizer while `tapping` is on.
    pub fn write_tapped(&self, epoch: u64, data: &[f32], segs: &[crate::sound::Seg], tap: &[f32]) -> u32 {
        let mut l = self.lock();
        if l.epoch != epoch {
            return 0;
        }
        let ch = self.format.channels.max(1) as usize;
        let free = self.frames.saturating_sub(self.padding()) as usize;
        let n = (data.len() / ch).min(free);
        let first = l.written;
        let mut at = 0u64;
        for s in segs {
            if at >= n as u64 {
                break;
            }
            let continues = l.marks.back().is_some_and(|m| {
                m.speed == s.speed && (m.media + (first + at - m.frame) as f64 / self.rate as f64 * m.speed - s.media).abs() < 1e-7
            });
            if !continues {
                l.marks.push_back(Mark { frame: first + at, media: s.media, speed: s.speed });
            }
            at += s.frames as u64;
        }
        if n == 0 {
            return 0;
        }
        // SAFETY: GetBuffer gives room for n frames of the mix format; exactly that many octets are written
        unsafe {
            let get: unsafe extern "system" fn(*mut c_void, u32, *mut *mut u8) -> i32 = self.render.method(slot::ARC_GET_BUFFER);
            let release: unsafe extern "system" fn(*mut c_void, u32, u32) -> i32 = self.render.method(slot::ARC_RELEASE_BUFFER);
            let mut p = null_mut();
            if get(self.render.0, n as u32, &mut p) < 0 || p.is_null() {
                return 0;
            }
            let src = &data[..n * ch];
            let silent = src.iter().all(|&v| v == 0.0);
            if !silent {
                match (self.format.float, self.format.bits) {
                    (true, _) => std::ptr::copy_nonoverlapping(src.as_ptr() as *const u8, p, src.len() * 4),
                    (false, 16) => {
                        for (i, &v) in src.iter().enumerate() {
                            let s = (v.clamp(-1.0, 1.0) * 32767.0).round() as i16;
                            std::ptr::write_unaligned((p as *mut i16).add(i), s);
                        }
                    }
                    (false, 24) => {
                        for (i, &v) in src.iter().enumerate() {
                            let s = ((v.clamp(-1.0, 1.0) as f64 * 8_388_607.0).round() as i32).to_le_bytes();
                            std::ptr::copy_nonoverlapping(s.as_ptr(), p.add(3 * i), 3);
                        }
                    }
                    _ => {
                        for (i, &v) in src.iter().enumerate() {
                            let s = (v.clamp(-1.0, 1.0) as f64 * 2_147_483_647.0).round() as i32;
                            std::ptr::write_unaligned((p as *mut i32).add(i), s);
                        }
                    }
                }
            }
            release(self.render.0, n as u32, if silent { SILENT } else { 0 });
        }
        if self.tapping.load(Ordering::Acquire) {
            let kept = if tap.len() >= n * ch { &tap[..n * ch] } else { &data[..n * ch] };
            self.keep(l.epoch, first, ch, kept);
        }
        l.written += n as u64;
        if l.start_pending && l.running {
            l.start_pending = false;
            self.call(slot::AC_START);
        }
        n as u32
    }

    /// Keeps `frames` (interleaved, `ch` channels) as frames `first`.. of `epoch` in the tap.
    fn keep(&self, epoch: u64, first: u64, ch: usize, frames: &[f32]) {
        self.tap.lock().unwrap_or_else(|e| e.into_inner()).keep(self.rate, epoch, first, ch, frames);
    }

    /// The `out.len() / channels` frames the device plays up to `ahead` seconds from now (interleaved in the
    /// device's channels; silence where the tap has nothing: before the start, not yet written, another epoch).
    pub fn tap_read(&self, ahead: f64, out: &mut [f32]) -> TapRead {
        let (epoch, played, media, running) = {
            let mut l = self.lock();
            let running = l.running;
            let played = if running { self.position().unwrap_or(0.0) * self.rate as f64 } else { (l.paused_at - l.base).max(0.0) * self.rate as f64 };
            let media = self.now_locked(&mut l);
            (l.epoch, played, media, running)
        };
        let end = (played + ahead.max(0.0) * self.rate as f64).floor() as i64;
        let t = self.tap.lock().unwrap_or_else(|e| e.into_inner());
        let found = t.read(epoch, end, self.format.channels as usize, out);
        TapRead { media, played, running, found }
    }

    /// Whether the device has played `frame` (a frame index since the last reset) in epoch `epoch`.
    pub fn played(&self, epoch: u64, frame: u64) -> bool {
        let l = self.lock();
        l.epoch == epoch && self.position().is_some_and(|p| p * self.rate as f64 > frame as f64)
    }

    /// The stream's state, for the stats.
    pub fn line(&self) -> (u64, bool, f64) {
        let l = self.lock();
        (l.written, l.running, l.base)
    }
}

/// Media time from the sound device (when there is one) or the performance counter.
pub struct Clock {
    sound: Option<std::sync::Arc<Sound>>,
    base_media: f64,
    base_ref: f64,
    running: bool,
    /// Media seconds per second (the performance counter's; the sound device's clock follows the writer's
    /// segments instead).
    speed: f64,
}

impl Default for Clock {
    fn default() -> Self {
        Clock::new()
    }
}

impl Clock {
    pub fn new() -> Self {
        Clock { sound: None, base_media: 0.0, base_ref: 0.0, running: false, speed: 1.0 }
    }

    /// The speed of the performance counter's media time (no effect while the sound device is the clock: the
    /// sound written at that speed carries it).
    pub fn set_speed(&mut self, s: f64) {
        if s == self.speed {
            return;
        }
        if self.sound.is_none() && self.running {
            self.base_media = self.now();
            self.base_ref = qpc_seconds();
        }
        self.speed = s;
    }

    pub fn source(&self) -> &'static str {
        if self.sound.is_some() {
            "sound device (WASAPI)"
        } else {
            "performance counter (no sound device)"
        }
    }

    pub fn has_sound(&self) -> bool {
        self.sound.is_some()
    }

    /// Hands the clock to the sound device, keeping the media time it shows now.
    pub fn use_sound(&mut self, sound: std::sync::Arc<Sound>) {
        let now = self.now();
        if self.running {
            sound.play_from(now);
        } else {
            sound.seek(now);
        }
        self.sound = Some(sound);
    }

    pub fn now(&self) -> f64 {
        match &self.sound {
            Some(s) => s.now(),
            None if self.running => self.base_media + (qpc_seconds() - self.base_ref).max(0.0) * self.speed,
            None => self.base_media,
        }
    }

    pub fn running(&self) -> bool {
        self.running
    }

    /// Runs from media time `t` on.
    pub fn play_from(&mut self, t: f64) {
        self.base_media = t;
        self.base_ref = qpc_seconds();
        self.running = true;
        if let Some(s) = &self.sound {
            s.play_from(t);
        }
    }

    pub fn pause(&mut self) {
        if self.running {
            self.base_media = self.now();
            self.running = false;
            if let Some(s) = &self.sound {
                s.pause();
            }
        }
    }

    pub fn resume(&mut self) {
        if !self.running {
            self.base_ref = qpc_seconds();
            self.running = true;
            if let Some(s) = &self.sound {
                s.resume();
            }
        }
    }

    /// Jumps to media time `t`, playing or paused as before.
    pub fn set(&mut self, t: f64) {
        self.base_media = t;
        self.base_ref = qpc_seconds();
        if let Some(s) = &self.sound {
            s.seek(t);
        }
    }
}

/// A loopback capture of what the default output device plays (a measuring aid: when sound starts and when
/// clicks come). Times are performance-counter seconds, the clock Python's time.perf_counter reads.
pub struct Loopback {
    client: Com,
    capture: Com,
    pub format: Format,
}

// SAFETY: as Sound (multithreaded apartment)
unsafe impl Send for Loopback {}

impl Loopback {
    pub fn open() -> Result<Loopback, String> {
        // SAFETY: COM calls with valid out-parameters
        unsafe {
            let (client, format) = client_on(None)?;
            let fmt = format_of(format);
            let init: unsafe extern "system" fn(*mut c_void, u32, u32, i64, i64, *const WAVEFORMATEX, *const GUID) -> i32 = client.method(slot::AC_INITIALIZE);
            let r = init(client.0, 0, AUDCLNT_STREAMFLAGS_LOOPBACK, BUFFER_100NS * 5, 0, format, std::ptr::null());
            CoTaskMemFree(format.cast());
            hr(r, "IAudioClient::Initialize (loopback)")?;
            if !(fmt.float && fmt.bits == 32) {
                return Err("the loopback capture needs a 32-bit float mix format".into());
            }
            let service: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32 = client.method(slot::AC_GET_SERVICE);
            let mut capture = Com::null();
            hr(service(client.0, &IID_IAUDIOCAPTURECLIENT, &mut capture.0), "IAudioCaptureClient")?;
            let start: unsafe extern "system" fn(*mut c_void) -> i32 = client.method(slot::AC_START);
            hr(start(client.0), "IAudioClient::Start (loopback)")?;
            Ok(Loopback { client, capture, format: fmt })
        }
    }

    /// Hands every captured packet to `each(qpc seconds of its first frame, interleaved samples)` until `each`
    /// returns false or `seconds` pass. Silent packets come as zeros.
    pub fn run(&self, seconds: f64, mut each: impl FnMut(f64, &[f32]) -> bool) {
        let end = qpc_seconds() + seconds;
        let ch = self.format.channels as usize;
        let mut zeros = Vec::new();
        // SAFETY: GetBuffer/ReleaseBuffer pairs; the data is read before ReleaseBuffer
        unsafe {
            let next: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32 = self.capture.method(slot::ACC_GET_NEXT_PACKET_SIZE);
            let get: unsafe extern "system" fn(*mut c_void, *mut *mut u8, *mut u32, *mut u32, *mut u64, *mut u64) -> i32 = self.capture.method(slot::ACC_GET_BUFFER);
            let release: unsafe extern "system" fn(*mut c_void, u32) -> i32 = self.capture.method(slot::ACC_RELEASE_BUFFER);
            while qpc_seconds() < end {
                let mut size = 0u32;
                if next(self.capture.0, &mut size) < 0 {
                    return;
                }
                if size == 0 {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                    continue;
                }
                let (mut p, mut frames, mut flags, mut dev, mut qpc) = (null_mut(), 0u32, 0u32, 0u64, 0u64);
                if get(self.capture.0, &mut p, &mut frames, &mut flags, &mut dev, &mut qpc) < 0 {
                    return;
                }
                let n = frames as usize * ch;
                let go = if flags & SILENT != 0 || p.is_null() {
                    zeros.clear();
                    zeros.resize(n, 0.0);
                    each(qpc as f64 / 1e7, &zeros)
                } else {
                    each(qpc as f64 / 1e7, std::slice::from_raw_parts(p as *const f32, n))
                };
                release(self.capture.0, frames);
                if !go {
                    return;
                }
            }
        }
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        // SAFETY: stopping a started stream
        unsafe {
            let stop: unsafe extern "system" fn(*mut c_void) -> i32 = self.client.method(slot::AC_STOP);
            stop(self.client.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_tap_gives_back_frames_by_their_device_index() {
        // frames 0.. of epoch 3 written in blocks of 480, each sample holding its frame index (and -index)
        let mut t = Tap::default();
        for b in 0..20u64 {
            let block: Vec<f32> = (0..480).flat_map(|i| {
                let f = (b * 480 + i) as f32;
                [f, -f]
            }).collect();
            t.keep(48000, 3, b * 480, 2, &block);
        }
        let mut out = vec![0.0f32; 2 * 100];
        assert_eq!(t.read(3, 5000, 2, &mut out), 100);
        assert_eq!((out[0], out[1], out[198]), (4900.0, -4900.0, 4999.0));
        // not written yet: silence after the last frame
        assert_eq!(t.read(3, 9650, 2, &mut out), 50);
        assert_eq!((out[98], out[100]), (9599.0, 0.0));
        // another epoch (a seek since): nothing
        assert_eq!(t.read(4, 5000, 2, &mut out), 0);
        assert!(out.iter().all(|&v| v == 0.0));
        // the control: read as if by frames written instead of played (one device buffer, 0.2 s, off), the click at
        // frame 4950 is not where the window ends
        t.read(3, 5000 + 9600, 2, &mut out);
        assert!(!out.contains(&4950.0));
        // a block that doesn't follow the last empties the tap
        t.keep(48000, 3, 20_000, 2, &[1.0, 1.0]);
        assert_eq!(t.read(3, 5000, 2, &mut out), 0);
        assert!(out.iter().all(|&v| v == 0.0), "old frames survived a jump");
    }

    #[test]
    fn counter_clock_runs_pauses_and_jumps() {
        let mut c = Clock::new();
        assert_eq!(c.now(), 0.0);
        c.play_from(10.0);
        std::thread::sleep(std::time::Duration::from_millis(30));
        let a = c.now();
        assert!((10.02..10.5).contains(&a), "{a}");
        c.pause();
        let p = c.now();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(c.now(), p);
        c.set(3.0);
        assert_eq!(c.now(), 3.0);
        c.resume();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(c.now() > 3.0);
    }
}
