//! Sound an application hands over as it goes, played on the default output: the rp_feed_* interface (an
//! editor's playback, where what plays is the edit, not a file).
//!
//! The caller pushes interleaved 32-bit floats at its own rate and channel count; a writer thread resamples and
//! mixes them to the device's mix format and writes them into the shared-mode stream (clock::Sound), whose
//! position keeps the time. A play empties everything queued, so what is pushed after it is what plays from
//! that time; a push takes only what fits in the queue (a quarter second), so the caller is held to real time.

use super::mix::Mix;
use super::resample::Resampler;
use crate::clock::Sound;
use crate::session::{copy_out, fail, next_id, RP_E_ARG, RP_E_HANDLE, RP_E_IO, RP_OK};
use crate::sys::{Event, Timer};
use std::collections::{HashMap, VecDeque};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

/// Frames the queue holds, in seconds of the caller's rate.
const QUEUE_SECONDS: f64 = 0.25;
/// Frames converted at a time.
const STEP: usize = 1024;

struct State {
    /// Pushed frames not converted yet (interleaved, the caller's layout).
    queue: VecDeque<f32>,
    rs: Resampler,
    mix: Mix,
    /// Converted frames (the device's layout) not written yet, from `ready_at`.
    ready: Vec<f32>,
    ready_at: usize,
    take: Vec<f32>,
    resampled: Vec<f32>,
}

struct Shared {
    sound: Sound,
    state: Mutex<State>,
    stop: AtomicBool,
    /// Set by a push: wakes the writer (play, seek and resume set the sound's own).
    pushed: Event,
}

pub struct Feed {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
    pub rate: u32,
    pub channels: usize,
    cap: usize,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One round of the writer: converts what the device has room for and writes it. Holds the state across
    /// the write so a play between them can't let old frames through under the new epoch.
    fn write_some(&self, ch: usize) {
        let mut guard = self.lock();
        let s = &mut *guard;
        let dch = self.sound.format.channels.max(1) as usize;
        let (epoch, free, _) = self.sound.room();
        let free = free as usize;
        while (s.ready.len() - s.ready_at) / dch < free && !s.queue.is_empty() {
            let n = (s.queue.len() / ch).min(STEP) * ch;
            s.take.clear();
            s.take.extend(s.queue.drain(..n));
            s.resampled.clear();
            s.rs.run(&s.take, &mut s.resampled);
            s.mix.run(&s.resampled, &mut s.ready);
        }
        let have = (s.ready.len() - s.ready_at) / dch;
        let n = have.min(free);
        if n > 0 {
            let w = self.sound.write(epoch, &s.ready[s.ready_at..s.ready_at + n * dch]) as usize;
            s.ready_at += w * dch;
        }
        if s.ready_at == s.ready.len() {
            s.ready.clear();
            s.ready_at = 0;
        } else if s.ready_at > 1 << 16 {
            s.ready.drain(..s.ready_at);
            s.ready_at = 0;
        }
    }
}

impl Feed {
    /// Opens the default output for `channels` channels of sound at `rate` frames a second. Nothing plays until
    /// `play`.
    pub fn open(rate: u32, channels: u32) -> Result<Feed, String> {
        if rate == 0 || !(1..=32).contains(&channels) {
            return Err(format!("{rate} frames a second, {channels} channels: not a sound reelport can play"));
        }
        let ch = channels as usize;
        let (tx, rx) = std::sync::mpsc::channel::<Result<Arc<Shared>, String>>();
        // the device is opened on the writer thread, in the multithreaded apartment (the caller may be a GUI
        // thread in a single-threaded one)
        let thread = std::thread::Builder::new()
            .name("reelport feed".into())
            .spawn(move || {
                // SAFETY: COM initialisation for this thread
                unsafe { crate::sys::CoInitializeEx(std::ptr::null_mut(), crate::sys::COINIT_MULTITHREADED) };
                let shared = match Sound::open() {
                    Ok(sound) => {
                        let f = sound.format;
                        let state = State {
                            queue: VecDeque::new(),
                            rs: Resampler::new(rate, f.rate, ch),
                            mix: Mix::new(super::flac::default_mask(channels), ch, f.mask, f.channels as usize),
                            ready: Vec::new(),
                            ready_at: 0,
                            take: Vec::new(),
                            resampled: Vec::new(),
                        };
                        Arc::new(Shared { sound, state: Mutex::new(state), stop: AtomicBool::new(false), pushed: Event::new() })
                    }
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        return;
                    }
                };
                let _ = tx.send(Ok(shared.clone()));
                let timer = Timer::new();
                while !shared.stop.load(Ordering::Acquire) {
                    shared.write_some(ch);
                    // the device buffer holds 200 ms: a round every 10 ms keeps it full
                    timer.wait_or(0.01, &shared.pushed);
                }
            })
            .map_err(|e| format!("can't start the sound thread: {e}"))?;
        let shared = match rx.recv() {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                let _ = thread.join();
                return Err(e);
            }
            Err(_) => {
                let _ = thread.join();
                return Err("the sound thread ended before opening the device".into());
            }
        };
        let cap = ((rate as f64 * QUEUE_SECONDS) as usize).max(STEP) * ch;
        Ok(Feed { shared, thread: Some(thread), rate, channels: ch, cap })
    }

    /// The device's mix format and latency, as JSON.
    pub fn info(&self) -> String {
        let f = self.shared.sound.format;
        format!(
            r#"{{"rate":{},"channels":{},"device_rate":{},"device_channels":{},"device_bits":{},"device_float":{},"buffer":{},"latency":{:.6},"queue":{}}}"#,
            self.rate,
            self.channels,
            f.rate,
            f.channels,
            f.bits,
            f.float,
            self.shared.sound.buffer_frames(),
            self.shared.sound.latency(),
            self.cap / self.channels
        )
    }

    /// Takes as many of `data`'s frames (interleaved) as the queue has room for; returns how many.
    pub fn push(&self, data: &[f32]) -> usize {
        let n = {
            let mut s = self.shared.lock();
            let room = self.cap.saturating_sub(s.queue.len()) / self.channels;
            let n = (data.len() / self.channels).min(room);
            s.queue.extend(&data[..n * self.channels]);
            n
        };
        if n > 0 {
            self.shared.pushed.set();
        }
        n
    }

    /// Frames pushed but not yet handed to the device.
    pub fn queued(&self) -> usize {
        let s = self.shared.lock();
        let dch = self.shared.sound.format.channels.max(1) as usize;
        let ready = (s.ready.len() - s.ready_at) / dch;
        s.queue.len() / self.channels + (ready as f64 * self.rate as f64 / self.shared.sound.rate as f64) as usize
    }

    /// Empties everything queued and plays what is pushed next as starting at `seconds`.
    pub fn play(&self, seconds: f64) {
        let mut s = self.shared.lock();
        self.reset(&mut s);
        self.shared.sound.play_from(seconds);
    }

    /// Empties everything queued and stops at `seconds` (paused there; `resume` or `play` goes on).
    pub fn stop_at(&self, seconds: f64) {
        let mut s = self.shared.lock();
        self.reset(&mut s);
        self.shared.sound.pause();
        self.shared.sound.seek(seconds);
    }

    fn reset(&self, s: &mut State) {
        s.queue.clear();
        s.ready.clear();
        s.ready_at = 0;
        s.rs.reset();
    }

    pub fn pause(&self) {
        self.shared.sound.pause();
    }

    pub fn resume(&self) {
        self.shared.sound.resume();
    }

    /// The time (seconds, as given to `play`) of the sound the device is playing now.
    pub fn now(&self) -> f64 {
        self.shared.sound.now()
    }

    pub fn running(&self) -> bool {
        self.shared.sound.running()
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.pushed.set();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        self.shared.sound.pause();
    }
}

fn feeds() -> &'static Mutex<HashMap<u64, Arc<Feed>>> {
    static F: OnceLock<Mutex<HashMap<u64, Arc<Feed>>>> = OnceLock::new();
    F.get_or_init(|| Mutex::new(HashMap::new()))
}

fn feed_of(h: *mut c_void) -> Option<Arc<Feed>> {
    let f = feeds().lock().unwrap_or_else(|e| e.into_inner()).get(&(h as usize as u64)).cloned();
    if f.is_none() {
        fail(RP_E_HANDLE, "no such sound feed");
    }
    f
}

/// Opens the default sound output for `channels` channels at `rate` frames a second, fed by rp_feed_push.
/// Null on failure (no sound device: rp_last_error).
#[no_mangle]
pub extern "C" fn rp_feed_open(rate: u32, channels: u32) -> *mut c_void {
    match Feed::open(rate, channels) {
        Ok(f) => {
            let h = next_id();
            feeds().lock().unwrap_or_else(|e| e.into_inner()).insert(h, Arc::new(f));
            h as usize as *mut c_void
        }
        Err(e) => {
            fail(if rate == 0 || channels == 0 { RP_E_ARG } else { RP_E_IO }, &e);
            std::ptr::null_mut()
        }
    }
}

/// The feed's format and the device's, as JSON: {"rate","channels","device_rate","device_channels",
/// "device_bits","device_float","buffer","latency","queue"}.
///
/// # Safety
/// `buf` has room for `cap` bytes (or is null to ask the size).
#[no_mangle]
pub unsafe extern "C" fn rp_feed_info(h: *mut c_void, buf: *mut u8, cap: usize) -> usize {
    match feed_of(h) {
        Some(f) => copy_out(&f.info(), buf, cap),
        None => 0,
    }
}

/// Queues up to `frames` frames (interleaved floats at the feed's rate and channels); returns how many were taken
/// (fewer when the queue is full: push the rest a little later), or a negative error.
///
/// # Safety
/// `data` holds `frames` x channels floats.
#[no_mangle]
pub unsafe extern "C" fn rp_feed_push(h: *mut c_void, data: *const f32, frames: u64) -> i64 {
    let Some(f) = feed_of(h) else { return RP_E_HANDLE as i64 };
    if data.is_null() {
        return if frames == 0 { 0 } else { fail(RP_E_ARG, "no samples") as i64 };
    }
    let all = std::slice::from_raw_parts(data, frames as usize * f.channels);
    f.push(all) as i64
}

/// Frames pushed but not yet handed to the device (-1 for a bad handle).
#[no_mangle]
pub extern "C" fn rp_feed_queued(h: *mut c_void) -> i64 {
    feed_of(h).map_or(-1, |f| f.queued() as i64)
}

/// Empties the queue and plays what is pushed next as starting at `seconds`.
#[no_mangle]
pub extern "C" fn rp_feed_play(h: *mut c_void, seconds: f64) -> i32 {
    match feed_of(h) {
        Some(f) => {
            f.play(seconds);
            RP_OK
        }
        None => RP_E_HANDLE,
    }
}

/// Empties the queue and stops, paused at `seconds`.
#[no_mangle]
pub extern "C" fn rp_feed_stop(h: *mut c_void, seconds: f64) -> i32 {
    match feed_of(h) {
        Some(f) => {
            f.stop_at(seconds);
            RP_OK
        }
        None => RP_E_HANDLE,
    }
}

/// Pauses (`pause` != 0) or goes on, keeping what is queued.
#[no_mangle]
pub extern "C" fn rp_feed_pause(h: *mut c_void, pause: i32) -> i32 {
    match feed_of(h) {
        Some(f) => {
            if pause != 0 {
                f.pause()
            } else {
                f.resume()
            }
            RP_OK
        }
        None => RP_E_HANDLE,
    }
}

/// The time, in the seconds given to rp_feed_play, of the sound the device is playing now (NaN for a bad handle).
#[no_mangle]
pub extern "C" fn rp_feed_now(h: *mut c_void) -> f64 {
    feed_of(h).map_or(f64::NAN, |f| f.now())
}

/// Stops and closes the feed.
#[no_mangle]
pub extern "C" fn rp_feed_close(h: *mut c_void) -> i32 {
    let f = feeds().lock().unwrap_or_else(|e| e.into_inner()).remove(&(h as usize as u64));
    match f {
        Some(f) => {
            drop(f);
            RP_OK
        }
        None => fail(RP_E_HANDLE, "no such sound feed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(rate: u32, ch: u32) -> Option<Feed> {
        match Feed::open(rate, ch) {
            Ok(f) => Some(f),
            Err(e) => {
                eprintln!("no sound device, not tested: {e}");
                None
            }
        }
    }

    /// Pushes zeros (nothing heard) for `seconds` of wall time, as a caller would.
    fn keep_fed(f: &Feed, seconds: f64) {
        let zeros = vec![0f32; 512 * f.channels];
        let end = std::time::Instant::now() + std::time::Duration::from_secs_f64(seconds);
        while std::time::Instant::now() < end {
            if f.push(&zeros) == 0 {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
    }

    #[test]
    fn the_time_runs_from_where_play_says_and_stops_on_pause() {
        let Some(f) = feed(44100, 1) else { return };
        f.play(5.0);
        keep_fed(&f, 0.6);
        let t = f.now();
        assert!(f.running());
        // started at 5.0 and runs with the wall clock, less the start-up and buffering
        assert!((5.3..=5.65).contains(&t), "now {t}");
        f.pause();
        let a = f.now();
        std::thread::sleep(std::time::Duration::from_millis(150));
        assert_eq!(a, f.now(), "a paused feed's time must stand still");
        f.stop_at(1.5);
        assert_eq!(f.now(), 1.5);
        assert_eq!(f.queued(), 0, "a stop empties the queue");
    }

    #[test]
    fn a_push_takes_only_a_quarter_second_ahead() {
        let Some(f) = feed(48000, 2) else { return };
        // not playing: nothing drains the queue but the device buffer's 200 ms
        let big = vec![0f32; 48000 * 2];
        let a = f.push(&big);
        assert_eq!(a, 12000, "the queue takes a quarter second");
        // the writer may have put some into the device's buffer by now, which is the room there is then
        let b = f.push(&big);
        assert!(b <= 48000 / 4, "a full queue takes what went to the device and no more: {b}");
        f.play(0.0);
        assert_eq!(f.queued(), 0, "play empties the queue");
    }

    /// Plays a quiet 1 kHz tone through the feed and listens on the loopback: the tone is there, at the level
    /// pushed (after resampling and mixing to the device), and stops with the push. Heard on the speakers at
    /// -40 dBFS, so it runs only when asked.
    #[test]
    #[ignore]
    fn what_is_pushed_is_what_the_device_plays() {
        let Some(f) = feed(44100, 1) else { return };
        let lb = crate::clock::Loopback::open().expect("loopback");
        let tone = crate::sound::resample::tests::sine(44100.0, 1000.0, 44100, 0.01);
        let (dr, dch) = (lb.format.rate as f64, lb.format.channels as usize);
        let mut played_at = 0.0;
        let (heard, first) = std::thread::scope(|s| {
            let listen = s.spawn(move || {
                // SAFETY: COM initialisation for this thread
                unsafe { crate::sys::CoInitializeEx(std::ptr::null_mut(), crate::sys::COINIT_MULTITHREADED) };
                let (mut left, mut first) = (Vec::new(), None);
                lb.run(1.4, |t, x| {
                    if first.is_none() && x.iter().any(|v| v.abs() > 0.003) {
                        first = Some(t);
                    }
                    left.extend(x.chunks(dch).map(|c| c[0]));
                    true
                });
                (left, first)
            });
            std::thread::sleep(std::time::Duration::from_millis(100));
            played_at = crate::sys::qpc_seconds();
            f.play(0.0);
            let mut at = 0;
            while at < tone.len() {
                let n = f.push(&tone[at..]);
                at += n;
                if n == 0 {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
            listen.join().unwrap()
        });
        let level = crate::sound::resample::tests::level(&heard, dr, 1000.0);
        let off = crate::sound::resample::tests::level(&heard, dr, 1500.0);
        let first = first.expect("the tone starts");
        eprintln!(
            "1 kHz level {level:.5} (pushed 0.01), 1.5 kHz {off:.6}, {} frames heard; first sound {:.1} ms after play",
            heard.len(),
            (first - played_at) * 1000.0
        );
        assert!(level > 0.002, "the tone is heard");
        assert!(off < level / 20.0);
    }
}
