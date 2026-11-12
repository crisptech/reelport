//! The playback clock. Its master is a WASAPI shared-mode stream on the default sound device: the device's
//! own position (IAudioClock) says how much has been played, so pictures follow the sound card's crystal,
//! not the CPU's. M2 does not decode sound yet: the stream plays silence, which keeps the device clock real.
//! Without a sound device the clock falls back to the performance counter.

use crate::sys::*;
use std::ffi::c_void;
use std::ptr::null_mut;

/// AUDCLNT_BUFFERFLAGS_SILENT
const SILENT: u32 = 2;
/// Buffer asked for: 200 ms, in 100 ns units.
const BUFFER_100NS: i64 = 2_000_000;

/// A running shared-mode stream of silence and its clock.
pub struct Sound {
    client: Com,
    render: Com,
    clock: Com,
    freq: u64,
    frames: u32,
    pub rate: u32,
}

// SAFETY: WASAPI's IAudioClient, IAudioRenderClient and IAudioClock are free-threaded in the multithreaded
// apartment, which every thread that touches them joins (CoInitializeEx with COINIT_MULTITHREADED).
unsafe impl Send for Sound {}
unsafe impl Sync for Sound {}

fn hr(v: i32, what: &str) -> Result<(), String> {
    if v < 0 {
        Err(format!("{what} failed ({:#010x})", v as u32))
    } else {
        Ok(())
    }
}

impl Sound {
    /// Opens the default output device in shared mode with its mix format and fills the buffer with silence.
    /// The stream is not started.
    pub fn open() -> Result<Sound, String> {
        // SAFETY: COM calls with valid out-parameters; the mix format is freed with CoTaskMemFree
        unsafe {
            CoInitializeEx(null_mut(), COINIT_MULTITHREADED);
            let mut enumerator = Com::null();
            hr(
                CoCreateInstance(&CLSID_MMDEVICEENUMERATOR, null_mut(), CLSCTX_ALL, &IID_IMMDEVICEENUMERATOR, &mut enumerator.0),
                "MMDeviceEnumerator",
            )?;
            let default: unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> i32 =
                enumerator.method(slot::MMENUM_GET_DEFAULT_AUDIO_ENDPOINT);
            let mut device = Com::null();
            hr(default(enumerator.0, 0, 1, &mut device.0), "no default sound output (GetDefaultAudioEndpoint)")?;
            let activate: unsafe extern "system" fn(*mut c_void, *const GUID, u32, *const c_void, *mut *mut c_void) -> i32 =
                device.method(slot::MMDEV_ACTIVATE);
            let mut client = Com::null();
            hr(activate(device.0, &IID_IAUDIOCLIENT, CLSCTX_ALL, std::ptr::null(), &mut client.0), "IAudioClient")?;
            let mix: unsafe extern "system" fn(*mut c_void, *mut *mut WAVEFORMATEX) -> i32 = client.method(slot::AC_GET_MIX_FORMAT);
            let mut format = null_mut();
            hr(mix(client.0, &mut format), "GetMixFormat")?;
            let init: unsafe extern "system" fn(*mut c_void, u32, u32, i64, i64, *const WAVEFORMATEX, *const GUID) -> i32 =
                client.method(slot::AC_INITIALIZE);
            let rate = (*format).nSamplesPerSec;
            let r = init(client.0, 0, 0, BUFFER_100NS, 0, format, std::ptr::null());
            CoTaskMemFree(format.cast());
            hr(r, "IAudioClient::Initialize")?;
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
            let s = Sound { client, render, clock, freq, frames, rate };
            s.feed()?;
            Ok(s)
        }
    }

    /// Tops the device buffer up with silence; call every few tens of ms while it runs.
    pub fn feed(&self) -> Result<(), String> {
        // SAFETY: GetBuffer/ReleaseBuffer pairs for at most the free part of the buffer
        unsafe {
            let padding: unsafe extern "system" fn(*mut c_void, *mut u32) -> i32 = self.client.method(slot::AC_GET_CURRENT_PADDING);
            let mut used = 0;
            hr(padding(self.client.0, &mut used), "GetCurrentPadding")?;
            let free = self.frames.saturating_sub(used);
            if free == 0 {
                return Ok(());
            }
            let get: unsafe extern "system" fn(*mut c_void, u32, *mut *mut u8) -> i32 = self.render.method(slot::ARC_GET_BUFFER);
            let release: unsafe extern "system" fn(*mut c_void, u32, u32) -> i32 = self.render.method(slot::ARC_RELEASE_BUFFER);
            let mut data = null_mut();
            hr(get(self.render.0, free, &mut data), "IAudioRenderClient::GetBuffer")?;
            hr(release(self.render.0, free, SILENT), "IAudioRenderClient::ReleaseBuffer")
        }
    }

    pub fn start(&self) {
        // SAFETY: IAudioClient::Start on an initialised client (starting a started stream is a harmless error)
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void) -> i32 = self.client.method(slot::AC_START);
            f(self.client.0);
        }
    }

    pub fn stop(&self) {
        // SAFETY: IAudioClient::Stop keeps the position (Reset would clear it)
        unsafe {
            let f: unsafe extern "system" fn(*mut c_void) -> i32 = self.client.method(slot::AC_STOP);
            f(self.client.0);
        }
    }

    /// Seconds of sound the device has played since the stream was made.
    pub fn position(&self) -> Option<f64> {
        let (mut pos, mut qpc) = (0u64, 0u64);
        // SAFETY: two out-parameters
        let r = unsafe {
            let f: unsafe extern "system" fn(*mut c_void, *mut u64, *mut u64) -> i32 = self.clock.method(slot::ACLK_GET_POSITION);
            f(self.clock.0, &mut pos, &mut qpc)
        };
        (r >= 0).then(|| pos as f64 / self.freq as f64)
    }
}

/// Media time from a reference that only moves while playing (the sound device's position, or the
/// performance counter when there is no sound device).
pub struct Clock {
    sound: Option<std::sync::Arc<Sound>>,
    base_media: f64,
    base_ref: f64,
    running: bool,
}

impl Default for Clock {
    fn default() -> Self {
        Clock::new()
    }
}

impl Clock {
    pub fn new() -> Self {
        Clock { sound: None, base_media: 0.0, base_ref: 0.0, running: false }
    }

    pub fn source(&self) -> &'static str {
        if self.sound.is_some() {
            "sound device (WASAPI, silence)"
        } else {
            "performance counter (no sound device)"
        }
    }

    pub fn has_sound(&self) -> bool {
        self.sound.is_some()
    }

    fn reference(&self) -> f64 {
        match &self.sound {
            Some(s) => s.position().unwrap_or(self.base_ref),
            None => qpc_seconds(),
        }
    }

    /// Hands the clock to the sound device, keeping the media time it shows now.
    pub fn use_sound(&mut self, sound: std::sync::Arc<Sound>) {
        let now = self.now();
        if self.running {
            sound.start();
        }
        self.sound = Some(sound);
        self.base_media = now;
        self.base_ref = self.reference();
    }

    pub fn now(&self) -> f64 {
        if self.running {
            self.base_media + (self.reference() - self.base_ref).max(0.0)
        } else {
            self.base_media
        }
    }

    pub fn running(&self) -> bool {
        self.running
    }

    /// Runs from media time `t` on.
    pub fn play_from(&mut self, t: f64) {
        self.base_media = t;
        if let Some(s) = &self.sound {
            s.start();
        }
        self.base_ref = self.reference();
        self.running = true;
    }

    pub fn pause(&mut self) {
        if self.running {
            self.base_media = self.now();
            self.running = false;
            if let Some(s) = &self.sound {
                s.stop();
            }
        }
    }

    pub fn resume(&mut self) {
        if !self.running {
            let t = self.base_media;
            self.play_from(t);
        }
    }

    /// Jumps to media time `t`, playing or paused as before.
    pub fn set(&mut self, t: f64) {
        self.base_media = t;
        self.base_ref = self.reference();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
