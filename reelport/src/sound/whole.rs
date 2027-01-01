//! A file's sound read from start to end as 32-bit floats, for an editor: the rp_sound_* interface.
//!
//! Each block goes where its position says: samples before the start (or before the end of what was already
//! given) are dropped, a gap is filled with silence, so frame n of the output is always the track's frame n.

use super::{Info, Out, Track};
use crate::session::{copy_out, fail, next_id, wstr, RP_E_ARG, RP_E_HANDLE, RP_E_IO, RP_OK};
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Arc, Mutex, OnceLock};

pub struct Whole {
    track: Track,
    out: Out,
    /// Decoded floats not handed over yet (interleaved), from `held_at`.
    held: Vec<f32>,
    held_at: usize,
    /// Frames handed over so far.
    given: u64,
    /// Silence still owed before the next block (a gap in the positions).
    gap: u64,
    done: bool,
}

impl Whole {
    pub fn open(path: &std::path::Path, choice: Option<u64>) -> Result<Whole, String> {
        let f = std::fs::File::open(path).map_err(|e| format!("can't open the file: {e}"))?;
        let track = match Track::open_choice(Box::new(crate::near::Near::with_capacity(1 << 16, f)), choice) {
            Ok(t) => t,
            Err(e) if e == "no sound track" => return Err(e),
            Err(e) => match crate::ffmpeg::sound_track(path, choice, 0.0) {
                None => return Err(crate::ffmpeg::needs(&e)),
                Some(Ok(t)) => t,
                Some(Err(fe)) => return Err(format!("{e}; FFmpeg can't either: {fe}")),
            },
        };
        Ok(Whole { track, out: Out::default(), held: Vec::new(), held_at: 0, given: 0, gap: 0, done: false })
    }

    pub fn info(&self) -> &Info {
        &self.track.info
    }

    /// Goes to frame `frame`: the decoder starts half a second before it and what comes before is dropped, so the
    /// next read starts exactly there (frame n of the track is the same samples however it was reached).
    pub fn seek(&mut self, frame: u64) -> Result<(), String> {
        let rate = self.track.info.rate.max(1) as f64;
        self.track.seek((frame as f64 / rate - 0.5).max(0.0))?;
        self.held.clear();
        self.held_at = 0;
        self.gap = 0;
        self.given = frame;
        self.done = false;
        Ok(())
    }

    /// Fills `buf` (whole frames) and returns the frames written; 0 at the end.
    pub fn read(&mut self, buf: &mut [f32]) -> Result<usize, String> {
        let ch = self.track.info.channels.max(1) as usize;
        let want = buf.len() / ch * ch;
        let mut n = 0;
        while n < want {
            if self.gap > 0 {
                let k = ((want - n) as u64).min(self.gap * ch as u64) as usize;
                buf[n..n + k].fill(0.0);
                n += k;
                self.gap -= (k / ch) as u64;
                self.given += (k / ch) as u64;
                continue;
            }
            if self.held_at < self.held.len() {
                let k = (self.held.len() - self.held_at).min(want - n);
                buf[n..n + k].copy_from_slice(&self.held[self.held_at..self.held_at + k]);
                self.held_at += k;
                n += k;
                self.given += (k / ch) as u64;
                continue;
            }
            if self.done || !self.fill(ch)? {
                break;
            }
        }
        Ok(n / ch)
    }

    /// Decodes the next block into `held`, after any silence its position asks for; false at the end.
    fn fill(&mut self, ch: usize) -> Result<bool, String> {
        loop {
            self.out.clear();
            let Some(b) = self.track.next(&mut self.out)? else {
                self.done = true;
                return Ok(false);
            };
            self.held.clear();
            self.held_at = 0;
            if self.track.info.float {
                self.held.extend_from_slice(&self.out.float[..b.frames * ch]);
            } else {
                const SCALE: f32 = 1.0 / 2_147_483_648.0;
                self.held.extend(self.out.int[..b.frames * ch].iter().map(|&s| s as f32 * SCALE));
            }
            // what of the block is already given (or before the start) is dropped
            let skip = (self.given as i64 - b.pos).clamp(0, b.frames as i64) as usize;
            self.held_at = skip * ch;
            if b.pos > self.given as i64 {
                self.gap = (b.pos - self.given as i64) as u64;
            }
            if self.held_at < self.held.len() || self.gap > 0 {
                return Ok(true);
            }
        }
    }
}

fn readers() -> &'static Mutex<HashMap<u64, Arc<Mutex<Whole>>>> {
    static R: OnceLock<Mutex<HashMap<u64, Arc<Mutex<Whole>>>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

fn reader_of(h: *mut c_void) -> Option<Arc<Mutex<Whole>>> {
    readers().lock().unwrap_or_else(|e| e.into_inner()).get(&(h as usize as u64)).cloned()
}

/// Opens a file's sound for reading from start to end as floats (`track`: a track id from rp_tracks_json, or
/// negative for the first sound track). Null on failure (rp_last_error).
///
/// # Safety
/// `path` is a NUL-terminated UTF-16 string.
#[no_mangle]
pub unsafe extern "C" fn rp_sound_open(path: *const u16, track: i64) -> *mut c_void {
    let Some(p) = wstr(path) else {
        fail(RP_E_ARG, "no path");
        return std::ptr::null_mut();
    };
    match Whole::open(std::path::Path::new(&p), (track >= 0).then_some(track as u64)) {
        Ok(w) => {
            let h = next_id();
            readers().lock().unwrap_or_else(|e| e.into_inner()).insert(h, Arc::new(Mutex::new(w)));
            h as usize as *mut c_void
        }
        Err(e) => {
            fail(crate::net::code_of(&e).unwrap_or(RP_E_IO), &e);
            std::ptr::null_mut()
        }
    }
}

/// The sound's format as JSON: {"rate","channels","mask","bits","float","duration","codec","container"}.
///
/// # Safety
/// `buf` has room for `cap` bytes (or is null to ask the size).
#[no_mangle]
pub unsafe extern "C" fn rp_sound_info(h: *mut c_void, buf: *mut u8, cap: usize) -> usize {
    let Some(r) = reader_of(h) else { return 0 };
    let w = r.lock().unwrap_or_else(|e| e.into_inner());
    let i = w.info();
    let text = format!(
        "{{\"rate\":{},\"channels\":{},\"mask\":{},\"bits\":{},\"float\":{},\"duration\":{},\"codec\":\"{}\",\"container\":\"{}\"}}",
        i.rate, i.channels, i.mask, i.bits, i.float, i.duration, i.codec, i.container
    );
    copy_out(&text, buf, cap)
}

/// Reads up to `frames` frames (32-bit floats, channels interleaved) into `buf`; returns the frames read, 0 at
/// the end, negative on failure (rp_last_error).
///
/// # Safety
/// `buf` has room for `frames` x channels floats.
#[no_mangle]
pub unsafe extern "C" fn rp_sound_read(h: *mut c_void, buf: *mut f32, frames: usize) -> i64 {
    let Some(r) = reader_of(h) else { return fail(RP_E_HANDLE, "not a live sound reader handle") as i64 };
    if buf.is_null() {
        return fail(RP_E_ARG, "no buffer") as i64;
    }
    let mut w = r.lock().unwrap_or_else(|e| e.into_inner());
    let ch = w.info().channels.max(1) as usize;
    let out = std::slice::from_raw_parts_mut(buf, frames * ch);
    match w.read(out) {
        Ok(n) => n as i64,
        Err(e) => fail(RP_E_IO, &e) as i64,
    }
}

/// Moves the reader to frame `frame` (counted from the track's start at its own rate); the next rp_sound_read starts
/// exactly there.
#[no_mangle]
pub extern "C" fn rp_sound_seek(h: *mut c_void, frame: u64) -> i32 {
    let Some(r) = reader_of(h) else { return fail(RP_E_HANDLE, "not a live sound reader handle") };
    let mut w = r.lock().unwrap_or_else(|e| e.into_inner());
    match w.seek(frame) {
        Ok(()) => RP_OK,
        Err(e) => fail(RP_E_IO, &e),
    }
}

#[no_mangle]
pub extern "C" fn rp_sound_close(h: *mut c_void) -> i32 {
    match readers().lock().unwrap_or_else(|e| e.into_inner()).remove(&(h as usize as u64)) {
        Some(_) => RP_OK,
        None => fail(RP_E_HANDLE, "not a live sound reader handle (closed, or never made)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 16-bit stereo WAV of `frames` frames whose left sample is the frame number and right its negative.
    fn wav(path: &std::path::Path, frames: u32) {
        let mut d = Vec::new();
        let data = frames * 4;
        d.extend_from_slice(b"RIFF");
        d.extend_from_slice(&(36 + data).to_le_bytes());
        d.extend_from_slice(b"WAVEfmt ");
        d.extend_from_slice(&16u32.to_le_bytes());
        d.extend_from_slice(&1u16.to_le_bytes());
        d.extend_from_slice(&2u16.to_le_bytes());
        d.extend_from_slice(&48000u32.to_le_bytes());
        d.extend_from_slice(&(48000u32 * 4).to_le_bytes());
        d.extend_from_slice(&4u16.to_le_bytes());
        d.extend_from_slice(&16u16.to_le_bytes());
        d.extend_from_slice(b"data");
        d.extend_from_slice(&data.to_le_bytes());
        for i in 0..frames {
            let v = (i % 30000) as i16;
            d.extend_from_slice(&v.to_le_bytes());
            d.extend_from_slice(&(-v).to_le_bytes());
        }
        std::fs::write(path, d).unwrap();
    }

    #[test]
    fn a_wav_reads_back_sample_for_sample_in_any_read_size() {
        let p = std::env::temp_dir().join(format!("rp-whole-{}.wav", std::process::id()));
        let frames = 100_003;
        wav(&p, frames);
        for chunk in [1usize, 7, 4096, 1 << 20] {
            let mut w = Whole::open(&p, None).unwrap();
            assert_eq!((w.info().rate, w.info().channels), (48000, 2));
            let mut all = Vec::new();
            let mut buf = vec![0f32; chunk * 2];
            loop {
                let n = w.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                all.extend_from_slice(&buf[..n * 2]);
            }
            assert_eq!(all.len(), frames as usize * 2, "read {chunk} frames at a time");
            for (i, f) in all.chunks(2).enumerate() {
                let v = (i % 30000) as f32 / 32768.0;
                assert!(f[0] == v && f[1] == -v, "frame {i} read {chunk} at a time: {f:?}, wanted {v}");
            }
        }
        std::fs::remove_file(&p).ok();
    }

    /// Codecs whose first blocks start before the track (Opus' pre-skip, MP3's and AAC's decoder delay) give
    /// exactly the frames from 0 to the end of the last block, as the track's own block positions say.
    #[test]
    fn samples_before_the_start_are_dropped_and_the_length_is_the_tracks() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures");
        let mut early = 0;
        for name in ["s64-6ch.opus", "s64-hybrid.opus", "s64-8k.mp3", "s64-aac.m4a"] {
            let path = dir.join(name);
            let f = std::fs::File::open(&path).unwrap();
            let mut t = Track::open(Box::new(crate::near::Near::new(f))).unwrap();
            let (mut out, mut end, mut first) = (Out::default(), 0i64, None);
            while let Some(b) = t.next(&mut out).unwrap() {
                out.clear();
                first.get_or_insert(b.pos);
                end = end.max(b.pos + b.frames as i64);
            }
            early += (first.unwrap() < 0) as u32;
            let mut w = Whole::open(&path, None).unwrap();
            let ch = w.info().channels as usize;
            let mut buf = vec![0f32; 1000 * ch];
            let mut total = 0;
            loop {
                let n = w.read(&mut buf).unwrap();
                if n == 0 {
                    break;
                }
                total += n as i64;
            }
            assert_eq!(total, end, "{name}: frames read against the end of the last block");
        }
        assert!(early >= 2, "the fixtures must include blocks that start before the track ({early})");
    }

    /// A read started anywhere by seek gives the same samples as reading from the start, in every codec here.
    #[test]
    fn a_seek_lands_on_the_exact_frame() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures");
        for name in ["s64-6ch.opus", "s64-8k.mp3", "s64-aac.m4a", "s64-alac.m4a"] {
            let path = dir.join(name);
            let all = |w: &mut Whole| {
                let ch = w.info().channels as usize;
                let (mut v, mut buf) = (Vec::new(), vec![0f32; 999 * ch]);
                loop {
                    let n = w.read(&mut buf).unwrap();
                    if n == 0 {
                        return v;
                    }
                    v.extend_from_slice(&buf[..n * ch]);
                }
            };
            let mut w = Whole::open(&path, None).unwrap();
            let ch = w.info().channels as usize;
            let whole = all(&mut w);
            let frames = (whole.len() / ch) as u64;
            for at in [frames / 3, frames / 2 + 17, frames - 1000] {
                w.seek(at).unwrap();
                let rest = all(&mut w);
                assert_eq!(rest.len(), whole.len() - at as usize * ch, "{name} from {at}: length");
                let off = rest.iter().zip(&whole[at as usize * ch..]).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max);
                assert!(off < 1e-4, "{name} from {at}: differs by {off}");
            }
        }
    }
}
