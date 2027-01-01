//! The sound device on Windows: WASAPI in shared mode.

use super::{Device, Format, BUFFER_MS};
use crate::sys::*;
use std::ffi::c_void;
use std::ptr::null_mut;

/// Buffer asked for, in 100 ns units.
const BUFFER_100NS: i64 = BUFFER_MS as i64 * 10_000;
const AUDCLNT_STREAMFLAGS_LOOPBACK: u32 = 0x0002_0000;
/// AUDCLNT_BUFFERFLAGS_SILENT
const SILENT: u32 = 2;

pub(crate) fn hr(v: i32, what: &str) -> Result<(), String> {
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
pub(crate) unsafe fn format_of(f: *const WAVEFORMATEX) -> Format {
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

pub(crate) unsafe fn enumerator() -> Result<Com, String> {
    CoInitializeEx(null_mut(), COINIT_MULTITHREADED);
    let mut e = Com::null();
    hr(CoCreateInstance(&CLSID_MMDEVICEENUMERATOR, null_mut(), CLSCTX_ALL, &IID_IMMDEVICEENUMERATOR, &mut e.0), "MMDeviceEnumerator")?;
    Ok(e)
}

/// An IMMDevice's ID string.
pub(crate) unsafe fn device_id(device: &Com) -> Option<String> {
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

pub(crate) unsafe fn device_name(device: &Com) -> Option<String> {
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

/// A stream to a render endpoint, stopped and empty when opened.
pub struct Output {
    client: Com,
    render: Com,
    clock: Com,
    freq: u64,
}

// SAFETY: WASAPI's IAudioClient, IAudioRenderClient and IAudioClock are free-threaded in the multithreaded
// apartment, which every thread that touches them joins (CoInitializeEx with COINIT_MULTITHREADED)
unsafe impl Send for Output {}
unsafe impl Sync for Output {}

impl Output {
    /// The stream on the output with endpoint ID `id` (None: the default one) in its mix format, which it gives with
    /// the frames its buffer holds.
    pub fn open(id: Option<&str>) -> Result<(Output, Format, u32), String> {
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
            Ok((Output { client, render, clock, freq }, fmt, frames))
        }
    }

    fn call(&self, slot: usize) {
        // SAFETY: Start, Stop and Reset take no arguments; their errors (already started, not stopped) are harmless
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void) -> i32 = self.client.method(slot);
            f(self.client.0);
        }
    }

    pub fn start(&self) {
        self.call(slot::AC_START);
    }

    pub fn stop(&self) {
        self.call(slot::AC_STOP);
    }

    /// Forgets what is written and not played (a stopped stream).
    pub fn reset(&self) {
        self.call(slot::AC_RESET);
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
    pub fn padding(&self) -> Option<u32> {
        // SAFETY: one out-parameter
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32 = self.client.method(slot::AC_GET_CURRENT_PADDING);
            let mut used = 0;
            if f(self.client.0, &mut used) < 0 {
                return None;
            }
            Some(used)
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

    /// Hands `n` frames to the device: `fill` writes them where it is told, unless they are all silent.
    pub fn write(&self, n: u32, silent: bool, fill: impl FnOnce(*mut u8)) -> bool {
        // SAFETY: GetBuffer gives room for n frames of the mix format; exactly that many octets are written
        unsafe {
            let get: unsafe extern "system" fn(*mut c_void, u32, *mut *mut u8) -> i32 = self.render.method(slot::ARC_GET_BUFFER);
            let release: unsafe extern "system" fn(*mut c_void, u32, u32) -> i32 = self.render.method(slot::ARC_RELEASE_BUFFER);
            let mut p = null_mut();
            if get(self.render.0, n, &mut p) < 0 || p.is_null() {
                return false;
            }
            if !silent {
                fill(p);
            }
            release(self.render.0, n, if silent { SILENT } else { 0 });
        }
        true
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
