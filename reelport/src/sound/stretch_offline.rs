//! The time stretcher (stretch.rs) for a whole piece of sound handed over in any number of pushes: the
//! rp_stretch_* interface (an editor's time stretch). The engine is the one that plays at 0.25x to 4x; nothing
//! here changes how it sounds, this only drives it from a start to an end. rp_stretch_new_fine puts the better
//! stretcher (stretch_fine.rs) behind the same calls.
//!
//! One handle holds one stream: `push` interleaved floats, `finish` when there are no more, `pull` the stretched
//! sound. The engine is started at input frame 0 with the whole speed, so the output begins with the input's first
//! frame (no latency, nothing put in front) and, at the end, its last hop is cut where its time line reaches the
//! input's last frame: n input frames at speed s come out as round(n / s) frames, give or take one (measured over
//! 0.25x to 4x, mono to 8 channels, in the tests below). At exactly 1x the output is the input, bit for bit.
//! Where the output is made does not depend on how the input was cut into pushes or the output into pulls: a
//! hop is made only when the engine has the input its analysis reaches (`wanted` is 0), and the end of the input
//! is the same silence however it was pushed.
//!
//! A pull makes hops only as far as it needs to fill what it was given, so the input pushed and not yet taken
//! up stays in the engine (the caller may push a whole piece first, or push what `rp_stretch_wanted` says).

use crate::session::{fail, next_id, RP_E_ARG, RP_E_HANDLE, RP_E_STATE, RP_OK};
use super::stretch::{Stretch, MAX_SPEED, MIN_SPEED};
use super::stretch_fine::Fine;
use std::collections::HashMap;
use std::ffi::c_void;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex, OnceLock};

/// Channels the interface takes (the stretcher itself has no limit; this is what was measured).
pub const MAX_CHANNELS: u32 = 8;
pub const MIN_RATE: u32 = 8000;
pub const MAX_RATE: u32 = 384_000;

/// What a pull says about the stream past what it returned.
pub const MORE_INPUT: i32 = 0;
/// More output is ready: the buffer given was full.
pub const MORE_OUTPUT: i32 = 1;
/// Finished and every frame pulled: nothing more will come.
pub const ENDED: i32 = 2;

/// The player's stretcher, or the slower and better one.
enum Engine {
    Live(Box<Stretch>),
    Fine(Box<Fine>),
}

pub struct Offline {
    st: Engine,
    ch: usize,
    /// Output made and not yet pulled, interleaved, from `at` on.
    ready: Vec<f32>,
    at: usize,
    finished: bool,
    broken: bool,
}

impl Offline {
    pub fn new(rate: u32, channels: u32, speed: f64) -> Result<Offline, String> {
        Self::with_engine(rate, channels, speed, None)
    }

    /// `fine`: the better stretcher, for music (false) or one voice (true). None, or at 1x: the player's.
    pub fn with_engine(rate: u32, channels: u32, speed: f64, fine: Option<bool>) -> Result<Offline, String> {
        if !(MIN_RATE..=MAX_RATE).contains(&rate) {
            return Err(format!("rate: {MIN_RATE} to {MAX_RATE} Hz"));
        }
        if !(1..=MAX_CHANNELS).contains(&channels) {
            return Err(format!("channels: 1 to {MAX_CHANNELS}"));
        }
        if !(MIN_SPEED..=MAX_SPEED).contains(&speed) {
            return Err(format!("speed: {MIN_SPEED} to {MAX_SPEED}"));
        }
        let st = match fine {
            Some(voice) if speed != 1.0 => Engine::Fine(Box::new(Fine::new(rate, channels as usize, speed, voice))),
            _ => {
                let mut st = Stretch::new(rate, channels as usize);
                st.start(0, speed);
                Engine::Live(Box::new(st))
            }
        };
        Ok(Offline { st, ch: channels as usize, ready: Vec::new(), at: 0, finished: false, broken: false })
    }

    /// Appends interleaved input (a whole number of frames, finite).
    pub fn push(&mut self, data: &[f32]) -> Result<(), (i32, &'static str)> {
        if self.finished {
            return Err((RP_E_STATE, "the stretcher is finished: no more input"));
        }
        if !data.len().is_multiple_of(self.ch) || data.iter().any(|v| !v.is_finite()) {
            return Err((RP_E_ARG, "samples must be whole frames and finite"));
        }
        match &mut self.st {
            Engine::Live(s) => s.push(data),
            Engine::Fine(s) => s.push(data),
        }
        Ok(())
    }

    pub fn finish(&mut self) {
        if !self.finished {
            self.finished = true;
            match &mut self.st {
                Engine::Live(s) => s.finish(),
                Engine::Fine(s) => s.finish(),
            }
        }
    }

    /// Input frames the next hop still needs (0 when it can be made, or once finished).
    pub fn wanted(&self) -> usize {
        match &self.st {
            Engine::Live(s) => s.wanted(),
            Engine::Fine(s) => s.wanted(),
        }
    }

    /// Fills `out` (interleaved) with as much as there is; returns the frames written and what follows.
    pub fn pull(&mut self, out: &mut [f32]) -> (usize, i32) {
        let ch = self.ch;
        let mut done = 0;
        loop {
            if self.at < self.ready.len() {
                let n = (self.ready.len() - self.at).min(out.len() - done);
                out[done..done + n].copy_from_slice(&self.ready[self.at..self.at + n]);
                self.at += n;
                done += n;
            }
            if self.at == self.ready.len() {
                // the next hop is made now, so the status below is exact (a hop is made from the same input
                // whenever it is made)
                self.ready.clear();
                self.at = 0;
                let made = match &mut self.st {
                    Engine::Live(s) => s.hop(&mut self.ready).is_some(),
                    Engine::Fine(s) => s.more(&mut self.ready),
                };
                if !made {
                    break;
                }
                continue;
            }
            break; // out is full and some output waits
        }
        let status = if self.at < self.ready.len() {
            MORE_OUTPUT
        } else if self.finished {
            ENDED
        } else {
            MORE_INPUT
        };
        (done / ch, status)
    }
}

fn streams() -> &'static Mutex<HashMap<u64, Arc<Mutex<Offline>>>> {
    static S: OnceLock<Mutex<HashMap<u64, Arc<Mutex<Offline>>>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(HashMap::new()))
}

fn stream_of(h: *mut c_void) -> Option<Arc<Mutex<Offline>>> {
    let s = streams().lock().unwrap_or_else(|e| e.into_inner()).get(&(h as usize as u64)).cloned();
    if s.is_none() {
        fail(RP_E_HANDLE, "no such stretcher");
    }
    s
}

/// Runs `f` on the stream with a panic caught (a release build aborts on a panic instead, as the whole library
/// does: the arguments are checked first so none is expected); a stream that panicked is refused from then on.
fn with<T: From<i32>>(h: *mut c_void, f: impl FnOnce(&mut Offline) -> T) -> T {
    let Some(s) = stream_of(h) else { return T::from(RP_E_HANDLE) };
    let mut g = s.lock().unwrap_or_else(|e| e.into_inner());
    if g.broken {
        fail(RP_E_STATE, "the stretcher failed earlier");
        return T::from(RP_E_STATE);
    }
    match catch_unwind(AssertUnwindSafe(|| f(&mut g))) {
        Ok(v) => v,
        Err(_) => {
            g.broken = true;
            fail(RP_E_STATE, "internal error in the stretcher");
            T::from(RP_E_STATE)
        }
    }
}

/// `n` floats at `p`, checked: the count (None when it overflows or is too long for a slice), a non-null and
/// aligned pointer unless there are none. The error is set when it fails.
fn floats(p: *const f32, n: Option<usize>, what: &str) -> Option<usize> {
    match n.filter(|n| *n <= isize::MAX as usize / 4) {
        Some(0) => Some(0),
        Some(n) if !p.is_null() && (p as usize).is_multiple_of(std::mem::align_of::<f32>()) => Some(n),
        _ => {
            fail(RP_E_ARG, &format!("{what}: missing, misaligned or too long"));
            None
        }
    }
}

/// Opens a stretcher for `channels` (1 to 8) interleaved channels at `rate` (8000 to 384000) Hz, `speed` 0.25 to 4
/// (1 gives the input back as it is). Null on failure (rp_last_error).
#[no_mangle]
pub extern "C" fn rp_stretch_new(rate: u32, channels: u32, speed: f64) -> *mut c_void {
    open(rate, channels, speed, None)
}

/// As rp_stretch_new, with the better stretcher for work that needn't keep up with playing: `voice` 0 for music and
/// everything else, 1 for one voice (speech, a solo). (interface version 19)
#[no_mangle]
pub extern "C" fn rp_stretch_new_fine(rate: u32, channels: u32, speed: f64, voice: i32) -> *mut c_void {
    if !(0..=1).contains(&voice) {
        fail(RP_E_ARG, "voice: 0 or 1");
        return std::ptr::null_mut();
    }
    open(rate, channels, speed, Some(voice == 1))
}

fn open(rate: u32, channels: u32, speed: f64, fine: Option<bool>) -> *mut c_void {
    match catch_unwind(|| Offline::with_engine(rate, channels, speed, fine)) {
        Ok(Ok(s)) => {
            let h = next_id();
            streams().lock().unwrap_or_else(|e| e.into_inner()).insert(h, Arc::new(Mutex::new(s)));
            h as usize as *mut c_void
        }
        Ok(Err(e)) => {
            fail(RP_E_ARG, &e);
            std::ptr::null_mut()
        }
        Err(_) => {
            fail(RP_E_STATE, "internal error in the stretcher");
            std::ptr::null_mut()
        }
    }
}

/// Appends `frames` x channels interleaved finite floats.
///
/// # Safety
/// `samples` holds `frames` x channels floats.
#[no_mangle]
pub unsafe extern "C" fn rp_stretch_push(h: *mut c_void, samples: *const f32, frames: u64) -> i32 {
    let Some(s) = stream_of(h) else { return RP_E_HANDLE };
    let ch = s.lock().unwrap_or_else(|e| e.into_inner()).ch;
    let n = usize::try_from(frames).ok().and_then(|f| f.checked_mul(ch));
    let Some(n) = floats(samples, n, "samples") else { return RP_E_ARG };
    let data: &[f32] = if n == 0 { &[] } else { std::slice::from_raw_parts(samples, n) };
    with(h, |o| match o.push(data) {
        Ok(()) => RP_OK,
        Err((code, why)) => fail(code, why),
    })
}

/// Says there is no more input.
#[no_mangle]
pub extern "C" fn rp_stretch_finish(h: *mut c_void) -> i32 {
    with(h, |o| {
        o.finish();
        RP_OK
    })
}

/// Input frames the next output still needs (0: it can be made, or the stream is finished). A negative error.
#[no_mangle]
pub extern "C" fn rp_stretch_wanted(h: *mut c_void) -> i64 {
    with(h, |o| o.wanted() as i64)
}

/// Writes up to `cap_frames` frames of stretched sound to `out` and returns how many (0 included), or a negative
/// error. `status` (always set on success) says what follows: 0 needs more input (push, or finish), 1 more output
/// is ready (`out` was full), 2 finished and everything pulled.
///
/// # Safety
/// `out` has room for `cap_frames` x channels floats, `status` for one int32.
#[no_mangle]
pub unsafe extern "C" fn rp_stretch_pull(h: *mut c_void, out: *mut f32, cap_frames: u64, status: *mut i32) -> i64 {
    let Some(s) = stream_of(h) else { return RP_E_HANDLE as i64 };
    let ch = s.lock().unwrap_or_else(|e| e.into_inner()).ch;
    if status.is_null() || !(status as usize).is_multiple_of(std::mem::align_of::<i32>()) {
        return fail(RP_E_ARG, "status: missing or misaligned") as i64;
    }
    let n = usize::try_from(cap_frames).ok().and_then(|f| f.checked_mul(ch));
    let Some(n) = floats(out, n, "out") else { return RP_E_ARG as i64 };
    let buf: &mut [f32] = if n == 0 { &mut [] } else { std::slice::from_raw_parts_mut(out, n) };
    with(h, |o| {
        let (frames, st) = o.pull(buf);
        *status = st;
        frames as i64
    })
}

/// Frees the stretcher.
#[no_mangle]
pub extern "C" fn rp_stretch_close(h: *mut c_void) -> i32 {
    if streams().lock().unwrap_or_else(|e| e.into_inner()).remove(&(h as usize as u64)).is_some() {
        RP_OK
    } else {
        fail(RP_E_HANDLE, "no such stretcher")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TAU: f64 = std::f64::consts::TAU;

    /// A whole piece through a stretcher, pushed in `push` frames and pulled in `pull` frames at a time.
    fn run(x: &[f32], rate: u32, ch: usize, speed: f64, push: usize, pull: usize) -> Vec<f32> {
        let mut o = Offline::new(rate, ch as u32, speed).unwrap();
        let mut out = Vec::new();
        let mut buf = vec![0f32; pull * ch];
        let mut drain = |o: &mut Offline, out: &mut Vec<f32>| loop {
            let (n, st) = o.pull(&mut buf);
            out.extend_from_slice(&buf[..n * ch]);
            if st != MORE_OUTPUT {
                return st;
            }
        };
        for c in x.chunks(push * ch) {
            o.push(c).unwrap();
            assert_ne!(drain(&mut o, &mut out), ENDED);
        }
        o.finish();
        assert_eq!(drain(&mut o, &mut out), ENDED);
        assert_eq!(o.pull(&mut buf), (0, ENDED));
        out
    }

    fn tone(frames: usize, ch: usize, hz: f64, amp: f64) -> Vec<f32> {
        (0..frames).flat_map(|i| std::iter::repeat_n((amp * (TAU * hz * i as f64 / 48000.0).sin()) as f32, ch)).collect()
    }

    fn noise(frames: usize, ch: usize) -> Vec<f32> {
        let mut r = 0x9E37_79B9_7F4A_7C15u64;
        (0..frames * ch)
            .map(|i| {
                r ^= r << 13;
                r ^= r >> 7;
                r ^= r << 17;
                ((r >> 40) as f32 / (1u64 << 24) as f32 - 0.5) * 0.4 + (i as f32 * 0.003).sin() * 0.2
            })
            .collect()
    }

    #[test]
    fn the_length_is_the_inputs_over_the_speed_to_a_frame() {
        let mut worst = 0.0f64;
        for ch in [1usize, 2] {
            let x = noise(48000 * 3 + 123, ch);
            for speed in [0.25, 0.5, 0.8, 1.0, 1.25, 2.0, 4.0] {
                let out = run(&x, 48000, ch, speed, 4096, 5000);
                let want = (x.len() / ch) as f64 / speed;
                let got = (out.len() / ch) as f64;
                worst = worst.max((got - want).abs());
                assert!((got - want.round()).abs() <= 1.0, "{ch} ch, {speed}x: {got} frames, {want:.2} expected");
            }
        }
        println!("worst length miss: {worst:.2} frames");
    }

    #[test]
    fn the_length_bound_holds_over_every_speed_and_many_lengths() {
        let mut worst = 0.0f64;
        let mut speeds: Vec<f64> = (0..=75).map(|i| 0.25 + 0.05 * i as f64).collect();
        speeds.extend([0.333, 0.97, 1.01, 3.77, 3.999]);
        for ch in [1usize, 3] {
            for n in [1usize, 7, 100, 2000, 30011, 96777] {
                let x = noise(n, ch);
                for &speed in &speeds {
                    let out = run(&x, 48000, ch, speed, 9000, 20000);
                    let miss = (out.len() / ch) as f64 - n as f64 / speed;
                    worst = worst.max(miss.abs());
                    assert!(miss.abs() <= 1.0, "{ch} ch, {n} frames at {speed}x: {miss:+.2} frames");
                }
            }
        }
        println!("worst length miss over {} speeds x 6 lengths x 2 channel counts: {worst:.3} frames", speeds.len());
    }

    #[test]
    fn the_output_starts_with_the_input_and_one_x_is_the_input() {
        let x = noise(48000 * 2 + 77, 2);
        let out = run(&x, 48000, 2, 1.0, 1000, 777);
        assert!(out == x, "1x must give the input back bit for bit");
        // a click on the very first frame stays on the first frame at other speeds
        for speed in [0.5, 2.0] {
            let mut c = vec![0f32; 48000 * 2];
            c[0] = 1.0;
            c[1] = 1.0;
            let out = run(&c, 48000, 2, speed, 4096, 4096);
            let first = out.iter().position(|v| v.abs() > 0.1).unwrap() / 2;
            assert!(first <= 1, "{speed}x: first sound at frame {first}");
        }
    }

    #[test]
    fn a_tone_keeps_its_pitch_and_level() {
        for speed in [0.5, 0.8, 1.25, 2.0] {
            let x = tone(48000 * 4, 1, 440.0, 0.25);
            let out = run(&x, 48000, 1, speed, 4096, 4096);
            let mid = &out[out.len() / 4..out.len() * 3 / 4];
            // the frequency from the first and last upward zero crossings (placed between samples)
            let ups: Vec<f64> = mid.windows(2).enumerate().filter(|(_, w)| w[0] < 0.0 && w[1] >= 0.0).map(|(i, w)| i as f64 + (-w[0] / (w[1] - w[0])) as f64).collect();
            let hz = (ups.len() - 1) as f64 * 48000.0 / (ups[ups.len() - 1] - ups[0]);
            let rms = (mid.iter().map(|v| (*v as f64).powi(2)).sum::<f64>() / mid.len() as f64).sqrt();
            let db = 20.0 * (rms / (0.25 / 2f64.sqrt())).log10();
            println!("{speed}x: {hz:.3} Hz, {db:+.3} dB");
            assert!((hz - 440.0).abs() < 0.5, "{speed}: {hz}");
            assert!(db.abs() < 0.5, "{speed}: {db} dB");
        }
    }

    #[test]
    fn clicks_a_second_apart_end_up_a_speed_th_apart() {
        let mut worst = 0.0f64;
        for speed in [0.5, 0.8, 1.25, 2.0, 4.0] {
            let mut x = vec![0f32; 48000 * 8];
            for k in 0..6 {
                x[48000 / 2 + k * 48000] = 0.9;
            }
            let out = run(&x, 48000, 1, speed, 4096, 4096);
            let at: Vec<usize> = (0..out.len()).filter(|i| out[*i].abs() > 0.4 && (*i == 0 || out[i - 1].abs() <= 0.4)).collect();
            assert_eq!(at.len(), 6, "{speed}: {at:?}");
            for w in at.windows(2) {
                let gap = (w[1] - w[0]) as f64 / 48000.0;
                worst = worst.max((gap - 1.0 / speed).abs());
                assert!((gap - 1.0 / speed).abs() < 0.010, "{speed}: gap {gap}");
            }
        }
        println!("worst click spacing error: {:.2} ms", worst * 1000.0);
    }

    #[test]
    fn silence_stays_silent() {
        for speed in [0.25, 1.0, 3.0] {
            let out = run(&vec![0f32; 2 * 48000 * 2], 48000, 2, speed, 4096, 4096);
            assert!(out.iter().all(|v| *v == 0.0), "{speed}");
        }
    }

    #[test]
    fn empty_and_tiny_inputs() {
        for speed in [0.25, 1.0, 4.0] {
            assert!(run(&[], 48000, 2, speed, 10, 10).is_empty());
            for n in [1usize, 2, 3, 100, 1023, 1024, 1025] {
                let x = noise(n, 2);
                let out = run(&x, 48000, 2, speed, 7, 3);
                let want = n as f64 / speed;
                assert!(((out.len() / 2) as f64 - want.round()).abs() <= 1.0, "{n} frames at {speed}x: {}", out.len() / 2);
                if speed == 1.0 {
                    assert!(out == x);
                }
            }
        }
    }

    #[test]
    fn rates_and_channels_at_the_limits() {
        for (rate, ch) in [(8000u32, 1usize), (44100, 2), (96000, 6), (192_000, 8), (384_000, 1)] {
            let x = noise(rate as usize * 2, ch);
            let out = run(&x, rate, ch, 0.8, 5000, 3000);
            let want = x.len() as f64 / ch as f64 / 0.8;
            assert!(((out.len() / ch) as f64 - want.round()).abs() <= 1.0, "{rate} Hz {ch} ch");
            assert!(out.iter().all(|v| v.is_finite()));
        }
    }

    #[test]
    fn the_cutting_of_the_input_and_the_output_changes_nothing() {
        for (ch, speed) in [(1usize, 0.8), (2, 1.25), (2, 0.25), (2, 4.0), (2, 1.0)] {
            // tones and clicks, so the vocoder and the onset rules both work
            let mut x = tone(48000 * 3, ch, 220.0, 0.2);
            for k in 0..5 {
                for c in 0..ch {
                    x[(30000 + k * 25000) * ch + c] += 0.7;
                }
            }
            let one = run(&x, 48000, ch, speed, 1 << 30, 1 << 20);
            for (push, pull) in [(1, 1), (7, 4096), (1000, 13), (4096, 100_000), (48000, 1000), (333, 333)] {
                let two = run(&x, 48000, ch, speed, push, pull);
                assert!(one == two, "{ch} ch {speed}x: push {push} pull {pull} differ");
            }
        }
    }

    #[test]
    fn arguments_are_checked() {
        assert!(Offline::new(7999, 2, 1.0).is_err() && Offline::new(384_001, 2, 1.0).is_err());
        assert!(Offline::new(48000, 0, 1.0).is_err() && Offline::new(48000, 9, 1.0).is_err());
        for s in [0.2499, 4.0001, f64::NAN, f64::INFINITY, -1.0] {
            assert!(Offline::new(48000, 2, s).is_err(), "{s}");
        }
        let e = RP_E_ARG;
        assert!(rp_stretch_new(48000, 0, 1.0).is_null());
        assert!(rp_stretch_new(48000, 2, f64::NAN).is_null());
        let h = rp_stretch_new(48000, 2, 1.25);
        assert!(!h.is_null());
        let x = vec![0.1f32; 400];
        let mut out = vec![0f32; 400];
        let mut st = -1i32;
        unsafe {
            let (xp, op, sp) = (x.as_ptr(), out.as_mut_ptr(), &mut st as *mut i32);
            assert_eq!(rp_stretch_push(h, xp, 200), RP_OK);
            assert_eq!(rp_stretch_push(h, std::ptr::null(), 200), e);
            assert_eq!(rp_stretch_push(h, std::ptr::null(), 0), RP_OK);
            assert_eq!(rp_stretch_push(h, (xp as usize + 1) as *const f32, 100), e); // misaligned
            assert_eq!(rp_stretch_push(h, xp, u64::MAX), e);
            assert_eq!(rp_stretch_push(h, xp, u64::MAX / 2), e);
            assert_eq!(rp_stretch_push(h, xp, 1 << 62), e);
            let mut bad = x.clone();
            bad[7] = f32::NAN;
            assert_eq!(rp_stretch_push(h, bad.as_ptr(), 200), e);
            bad[7] = f32::INFINITY;
            assert_eq!(rp_stretch_push(h, bad.as_ptr(), 200), e);
            assert_eq!(rp_stretch_pull(h, op, 200, std::ptr::null_mut()), e as i64);
            assert_eq!(rp_stretch_pull(h, std::ptr::null_mut(), 200, sp), e as i64);
            assert_eq!(rp_stretch_pull(h, (op as usize + 2) as *mut f32, 100, sp), e as i64);
            assert_eq!(rp_stretch_pull(h, op, u64::MAX, sp), e as i64);
            assert_eq!(rp_stretch_pull(h, op, 1 << 62, sp), e as i64);
            assert_eq!(rp_stretch_pull(h, op, 200, (sp as usize + 1) as *mut i32), e as i64);
            assert_eq!(rp_stretch_pull(h, std::ptr::null_mut(), 0, sp), 0);
            assert_eq!(st, MORE_INPUT);
            assert!(rp_stretch_wanted(h) > 0);
            assert_eq!(rp_stretch_finish(h), RP_OK);
            assert_eq!(rp_stretch_wanted(h), 0);
            assert_eq!(rp_stretch_push(h, xp, 100), RP_E_STATE); // after finish
            let mut total = 0;
            for _ in 0..100 {
                let n = rp_stretch_pull(h, op, 50, sp);
                assert!(n >= 0);
                total += n;
                if st == ENDED {
                    break;
                }
            }
            assert_eq!(st, ENDED);
            assert_eq!(total, (200.0f64 / 1.25).round() as i64);
            assert_eq!(rp_stretch_close(h), RP_OK);
            assert_eq!(rp_stretch_close(h), RP_E_HANDLE); // twice
            assert_eq!(rp_stretch_push(h, xp, 1), RP_E_HANDLE);
            assert_eq!(rp_stretch_pull(h, op, 1, sp), RP_E_HANDLE as i64);
            assert_eq!(rp_stretch_finish(h), RP_E_HANDLE);
            assert_eq!(rp_stretch_wanted(h), RP_E_HANDLE as i64);
            assert_eq!(rp_stretch_close(std::ptr::null_mut()), RP_E_HANDLE);
        }
    }

    /// cargo test --release -- --ignored --nocapture stretch_offline_speed
    #[test]
    #[ignore]
    fn stretch_offline_speed() {
        for minutes in [10usize, 60] {
            for speed in [0.8, 1.25] {
                let frames = 48000 * 60 * minutes;
                let mut o = Offline::new(48000, 2, speed).unwrap();
                let mut out = vec![0f32; 2 * 65536];
                let chunk = 48000 * 2;
                let mut block = vec![0f32; chunk * 2];
                let (mut pushed, mut pulled) = (0usize, 0usize);
                let t = std::time::Instant::now();
                while pushed < frames {
                    let n = chunk.min(frames - pushed);
                    for (i, v) in block[..n * 2].iter_mut().enumerate() {
                        let k = (pushed + i / 2) as f64 / 48000.0;
                        *v = (0.05 * ((TAU * 220.0 * k).sin() + (TAU * 277.0 * k).sin() + (TAU * 330.0 * k).sin()) + 0.01 * (((pushed * 2 + i) * 7919 % 2001) as f64 / 1000.0 - 1.0)) as f32;
                    }
                    o.push(&block[..n * 2]).unwrap();
                    pushed += n;
                    loop {
                        let (f, st) = o.pull(&mut out);
                        pulled += f;
                        if st != MORE_OUTPUT {
                            break;
                        }
                    }
                }
                o.finish();
                while o.pull(&mut out).1 != ENDED {}
                let e = t.elapsed().as_secs_f64();
                println!("{minutes} min at {speed}x: {e:.1} s ({:.0} x real time)", minutes as f64 * 60.0 / e);
                let _ = pulled;
            }
        }
    }

    #[test]
    fn a_panic_is_caught_and_marks_the_stream() {
        let h = rp_stretch_new(48000, 1, 1.0);
        assert_eq!(with(h, |_| -> i32 { panic!("planted") }), RP_E_STATE);
        assert_eq!(rp_stretch_finish(h), RP_E_STATE);
        assert_eq!(rp_stretch_close(h), RP_OK);
    }
}
