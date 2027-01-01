//! The playback clock and the sound output. The master is a WASAPI shared-mode stream on the default sound
//! device, in the device's own mix format (never changed): the device's position (IAudioClock) says how much
//! has been played, so pictures follow the sound card's crystal. The sound thread writes the decoded sound
//! (or silence when a file has none) into the stream; the stream's frame 0 is media time `base` (set by a
//! play or a seek, which empties the device buffer), so media time = base + position / rate. Without a
//! sound device the clock falls back to the performance counter. Also: a loopback capture of what the
//! device plays (for measuring when sound starts). Off Windows the device is PulseAudio's or PipeWire's (clock/pulse.rs).

#[cfg(not(windows))]
pub(crate) mod pulse;
#[cfg_attr(not(windows), allow(dead_code))]
mod wasapi;

use crate::sys::*;
#[cfg(not(windows))]
pub use pulse::{devices, Loopback, Output};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard};
#[cfg(windows)]
pub use wasapi::{devices, Loopback, Output};
#[cfg_attr(not(windows), allow(unused_imports))]
pub(crate) use wasapi::{device_id, device_name, enumerator, format_of};

/// Sound kept ahead in the device's buffer.
const BUFFER_MS: u32 = 200;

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

impl Format {
    /// Writes samples at `p` as the device takes them (room for all of them).
    fn store(&self, src: &[f32], p: *mut u8) {
        // SAFETY: the caller's room
        unsafe {
            match (self.float, self.bits) {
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
    }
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
    out: Output,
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

impl Sound {
    /// Opens the default output device in shared mode with its mix format. Nothing is written and the stream is
    /// not started.
    pub fn open() -> Result<Sound, String> {
        Self::open_on(None)
    }

    /// As `open`, on the output with endpoint ID `id` (None: the default output).
    pub fn open_on(id: Option<&str>) -> Result<Sound, String> {
        let (out, format, frames) = Output::open(id)?;
        Ok(Sound { out, frames, rate: format.rate, format, line: Mutex::new(Line::default()), wake: Event::new(), tapping: AtomicBool::new(false), tap: Mutex::new(Tap::default()) })
    }

    fn lock(&self) -> MutexGuard<'_, Line> {
        self.line.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Seconds of sound the device has played since the last reset.
    pub fn position(&self) -> Option<f64> {
        self.out.position()
    }

    /// Frames written but not yet played.
    fn padding(&self) -> u32 {
        self.out.padding().unwrap_or(self.frames)
    }

    /// The stream latency the device reports (seconds).
    pub fn latency(&self) -> f64 {
        self.out.latency()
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
        self.out.stop();
        self.out.reset();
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
            self.out.stop();
        }
    }

    pub fn resume(&self) {
        let mut l = self.lock();
        if !l.running {
            l.running = true;
            if self.padding() > 0 {
                self.out.start();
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
        let src = &data[..n * ch];
        let silent = src.iter().all(|&v| v == 0.0);
        if !self.out.write(n as u32, silent, |p| self.format.store(src, p)) {
            return 0;
        }
        if self.tapping.load(Ordering::Acquire) {
            let kept = if tap.len() >= n * ch { &tap[..n * ch] } else { &data[..n * ch] };
            self.keep(l.epoch, first, ch, kept);
        }
        l.written += n as u64;
        if l.start_pending && l.running {
            l.start_pending = false;
            self.out.start();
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
            if cfg!(windows) { "sound device (WASAPI)" } else { "sound server (PulseAudio)" }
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
