//! FFmpeg as reelport's fallback decoder. When reelport can't read a file's container, or can't decode its video
//! or sound track itself (no decoder on the graphics card and none of its own), and the host has said where
//! FFmpeg is (`rp_set_ffmpeg`), FFmpeg decodes that track into a pipe: pictures uncompressed as YUV4MPEG (planar
//! 4:2:0, 8 or 10 bits; each picture's time and colour from FFmpeg's showinfo filter on its error output), sound as
//! 32-bit float PCM in Matroska (read with `mkv::read_live`, forward only), both with the file's own times
//! (-copyts), which reelport counts from the file's start as everywhere else. The pictures go through the software
//! decoder's upload path (chroma interleaved on the way into the NV12 or P010 texture), on the sound device's clock
//! as its own; the sound goes through the same pipeline as reelport's own. A seek starts FFmpeg again at the new
//! time, and FFmpeg's seek is exact: its first picture is the one asked for.
//!
//! Interlaced video is deinterlaced (one picture per frame; frames marked progressive pass untouched), progressive
//! video is never filtered, alpha is dropped. ffprobe, beside ffmpeg, says what the file holds: the track list,
//! length and chapters when reelport can't read the container, and each track's picture format and field order.
//! FFmpeg is a black box here: it is run, never read.
//!
//! Every FFmpeg process is put in a job object that ends it when this process ends, is ended through its own
//! handle when its pipe is dropped (a seek, a closed session), and never shows a console window. Its exit code is
//! read at the end of its pipe: a crash or an error is reported with its code and FFmpeg's last words.

use crate::demux::Packet;
use crate::media::{self, Kind, Media, TrackInfo};
use crate::{mkv, sound, sys};
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};

pub type Result<T> = std::result::Result<T, String>;

/// What every message about a file that needs FFmpeg ends with (the session reports those with
/// RP_E_NEEDS_FFMPEG).
pub const NEEDED: &str = "FFmpeg may play it: give reelport its path (rp_set_ffmpeg)";

/// The length a pipe reports for itself (it has none): larger than any file.
pub const LIVE_LEN: u64 = 1 << 60;
/// Octets kept behind a pipe's read position (the Matroska reader steps back over an element header or a lace).
const BACK: usize = 16 << 10;
/// The pipe from FFmpeg holds this much (FFmpeg runs this far ahead of the picture shown): ffprobe and the sound.
const PIPE_BUFFER: u32 = 1 << 20;
/// A picture pipe's size: room for a whole picture (the power of two at or above its size), from 1 MB to 16 MB.
/// Measured (12b-3, the player's whole CPU, taking turns): ProRes 1080p P010 (6.2 MB a picture) 29.49 % of a core
/// with 1 MB, 28.34 % with 4 MB, 27.47 % with 8 MB, 27.85 % with 16 MB; MPEG-4 2160p (12.4 MB) 28.54, 27.13, 25.47,
/// 24.12 %; private memory the same (the pipe's buffer is the system's, not the process's).
pub fn picture_pipe(picture: usize) -> u32 {
    (picture.next_power_of_two() as u64).clamp(1 << 20, 16 << 20) as u32
}
/// FFmpeg's last words kept for an error message.
const LOG_TAIL: usize = 2048;
/// At most this many decoding threads for one FFmpeg.
const MAX_THREADS: u32 = 8;

static FFMPEG: Mutex<Option<PathBuf>> = Mutex::new(None);
type ProbeCache = Mutex<HashMap<PathBuf, (u64, std::time::SystemTime, Arc<Probe>)>>;
static PROBES: OnceLock<ProbeCache> = OnceLock::new();

/// Sets the ffmpeg executable the fallback runs (None: no fallback). ffprobe is looked for beside it.
pub fn set_path(path: Option<PathBuf>) {
    *FFMPEG.lock().unwrap_or_else(|e| e.into_inner()) = path;
    if let Some(c) = PROBES.get() {
        c.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

/// The ffmpeg executable set, if any.
pub fn path() -> Option<PathBuf> {
    FFMPEG.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// ffprobe beside ffmpeg.
fn ffprobe() -> Option<PathBuf> {
    let ff = path()?;
    let name = match ff.extension() {
        Some(e) => format!("ffprobe.{}", e.to_string_lossy()),
        None => "ffprobe".into(),
    };
    let p = ff.with_file_name(name);
    p.is_file().then_some(p)
}

/// `e`, saying that FFmpeg would play the file (no FFmpeg path is set).
pub fn needs(e: &str) -> String {
    format!("{e}; {NEEDED}")
}

// ---- processes -----------------------------------------------------------------------------------------------------
/// The job object every FFmpeg process goes in: closed with this process, it ends them (0 when none could be made;
/// then each still ends with its pipe).
fn job() -> isize {
    static JOB: OnceLock<isize> = OnceLock::new();
    *JOB.get_or_init(|| {
        // SAFETY: an unnamed job object; the limits structure is the size the call expects
        unsafe {
            let job = sys::CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job == 0 {
                return 0;
            }
            let limits = sys::JobLimits { limit_flags: sys::JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, ..Default::default() };
            let size = std::mem::size_of::<sys::JobLimits>() as u32;
            if sys::SetInformationJobObject(job, sys::JOB_OBJECT_EXTENDED_LIMIT_INFORMATION, &limits as *const _ as *const _, size) == 0 {
                sys::CloseHandle(job);
                return 0;
            }
            job
        }
    })
}

/// What FFmpeg's showinfo filter says about each picture it passes on (its time and colour), read from FFmpeg's
/// error output as it comes, in the order of the pictures. FFmpeg writes a picture's lines before the picture.
#[derive(Default)]
pub struct Shown {
    state: Mutex<ShownState>,
    more: std::sync::Condvar,
}

#[derive(Default)]
struct ShownState {
    /// The filter's time base (showinfo's "config in time_base").
    tb: Option<(i64, i64)>,
    /// Pictures told of and not taken yet.
    pictures: std::collections::VecDeque<ShownPicture>,
    /// The picture whose lines are being read (its colour line is its last).
    open: Option<ShownPicture>,
    /// FFmpeg's error output has ended.
    ended: bool,
}

/// One picture as showinfo tells it: its time in the time base (None: FFmpeg gave it none) and colour.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ShownPicture {
    pub pts: Option<i64>,
    pub range: String,
    pub space: String,
    pub transfer: String,
}

impl Shown {
    /// One line of FFmpeg's error output; true when it was showinfo's (not kept for an error message).
    fn line(&self, l: &str) -> bool {
        let Some(rest) = l.strip_prefix("[Parsed_showinfo_") else { return false };
        // after the filter's name: "@ 0x...] [info] " then the text
        let Some(text) = rest.split_once("] [info] ").map(|x| x.1) else { return true };
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tb) = text.strip_prefix("config in time_base: ") {
            let tb = tb.split(',').next().unwrap_or("");
            if let Some((n, d)) = tb.trim().split_once('/') {
                if let (Ok(n), Ok(d)) = (n.trim().parse::<i64>(), d.trim().parse::<i64>()) {
                    if n > 0 && d > 0 {
                        s.tb = Some((n, d));
                    }
                }
            }
        } else if text.starts_with("n:") {
            let pts = field(text, "pts:").and_then(|v| v.parse::<i64>().ok());
            if let Some(p) = s.open.replace(ShownPicture { pts, ..Default::default() }) {
                s.pictures.push_back(p);
                self.more.notify_all();
            }
        } else if text.starts_with("color_range:") {
            if let Some(mut p) = s.open.take() {
                p.range = field(text, "color_range:").unwrap_or("").to_string();
                p.space = field(text, "color_space:").unwrap_or("").to_string();
                p.transfer = field(text, "color_trc:").unwrap_or("").to_string();
                s.pictures.push_back(p);
                self.more.notify_all();
            }
        }
        true
    }

    /// FFmpeg's error output ended: the picture being read is complete.
    fn end(&self) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = s.open.take() {
            s.pictures.push_back(p);
        }
        s.ended = true;
        self.more.notify_all();
    }

    /// The next picture's lines and the time base (waits for them; None when FFmpeg's output ended without them or
    /// they did not come in `wait`).
    pub fn next(&self, wait: std::time::Duration) -> Option<(ShownPicture, (i64, i64))> {
        let until = std::time::Instant::now() + wait;
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let (Some(tb), false) = (s.tb, s.pictures.is_empty()) {
                return s.pictures.pop_front().map(|p| (p, tb));
            }
            let now = std::time::Instant::now();
            if s.ended || now >= until {
                return None;
            }
            s = self.more.wait_timeout(s, until - now).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

/// An error line of FFmpeg's output when it says its level (-loglevel level+...), without the level: "[mpeg4 @ 0x1]
/// [error] ac-tex damaged" is "[mpeg4 @ 0x1] ac-tex damaged"; None for the other levels.
fn error_line(text: &str) -> Option<String> {
    ["[error] ", "[fatal] ", "[panic] "].iter().find_map(|tag| text.find(tag).map(|at| format!("{}{}", &text[..at], &text[at + tag.len()..])))
}

/// The value after `key` in a line of "key:value" fields (values may be padded: "pts:   7200").
fn field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let at = text.find(key)? + key.len();
    text[at..].split_whitespace().next()
}

/// A running FFmpeg (or ffprobe): ended through its own handle when dropped before it finished.
pub struct Process {
    child: Child,
    log: Arc<Mutex<Vec<u8>>>,
    finished: Option<std::result::Result<(), String>>,
}

impl Process {
    /// Starts it: the process, and its output's reading end.
    #[cfg(windows)]
    fn start(exe: &Path, args: &[String], buffer: u32) -> Result<(Child, File)> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
        use std::os::windows::process::CommandExt;
        let (mut r, mut w) = (0isize, 0isize);
        // SAFETY: two handles out; no inheritance (Command makes the child's copy)
        if unsafe { sys::CreatePipe(&mut r, &mut w, std::ptr::null(), buffer) } == 0 {
            return Err(format!("can't make a pipe for FFmpeg: {}", io::Error::last_os_error()));
        }
        // SAFETY: both handles were just made and are owned here only
        let (read, write) = unsafe { (File::from_raw_handle(r as RawHandle), File::from_raw_handle(w as RawHandle)) };
        let child = {
            let mut c = Command::new(exe);
            c.args(args).stdin(Stdio::null()).stdout(Stdio::from(write)).stderr(Stdio::piped()).creation_flags(sys::DETACHED_PROCESS);
            // the parent's write end goes with `c`: the pipe ends when FFmpeg does
            c.spawn().map_err(|e| format!("can't start FFmpeg ({}): {e}", exe.display()))?
        };
        let j = job();
        if j != 0 {
            // SAFETY: a live job and the child's own process handle
            unsafe { sys::AssignProcessToJobObject(j, child.as_raw_handle() as isize) };
        }
        Ok((child, read))
    }

    /// (`buffer`: the system's own pipe size serves.)
    #[cfg(not(windows))]
    fn start(exe: &Path, args: &[String], _buffer: u32) -> Result<(Child, File)> {
        let mut child = Command::new(exe)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("can't start FFmpeg ({}): {e}", exe.display()))?;
        let out = child.stdout.take().ok_or("FFmpeg has no output")?;
        Ok((child, File::from(std::os::fd::OwnedFd::from(out))))
    }

    /// Starts `exe` with `args`, its output into a pipe of `buffer` octets (returned), no console (so no window
    /// and no console host process), no input, and its error output kept (the last LOG_TAIL octets). With `shown`,
    /// the error output is read line by line (FFmpeg run with -loglevel level+info): showinfo's lines go to
    /// `shown`, the error lines are kept.
    fn spawn(exe: &Path, args: &[String], shown: Option<Arc<Shown>>, buffer: u32) -> Result<(Process, File)> {
        let (child, read) = Self::start(exe, args, buffer)?;
        Ok((Self::logged(child, shown), read))
    }

    /// The process with its error output kept, as `spawn` says.
    fn logged(mut child: Child, shown: Option<Arc<Shown>>) -> Process {
        let log = Arc::new(Mutex::new(Vec::new()));
        if let Some(mut err) = child.stderr.take() {
            let keep = log.clone();
            let _ = std::thread::Builder::new().name("reelport-ffmpeg-log".into()).spawn(move || {
                let mut b = [0u8; 4096];
                let mut line = Vec::new();
                let tail = |text: &[u8]| {
                    let mut l = keep.lock().unwrap_or_else(|e| e.into_inner());
                    l.extend_from_slice(text);
                    if l.len() > 2 * LOG_TAIL {
                        let cut = l.len() - LOG_TAIL;
                        l.drain(..cut);
                    }
                };
                while let Ok(n) = err.read(&mut b) {
                    if n == 0 {
                        break;
                    }
                    let Some(shown) = &shown else {
                        tail(&b[..n]);
                        continue;
                    };
                    for &c in &b[..n] {
                        if c != b'\n' {
                            // a line is never this long; past it, it is dropped
                            if line.len() < 1 << 16 {
                                line.push(c);
                            }
                            continue;
                        }
                        let text = String::from_utf8_lossy(&line);
                        let text = text.trim_end_matches('\r');
                        if !shown.line(text) {
                            if let Some(e) = error_line(text) {
                                tail(format!("{e}\n").as_bytes());
                            }
                        }
                        line.clear();
                    }
                }
                if let Some(shown) = &shown {
                    shown.end();
                }
            });
        }
        Process { child, log, finished: None }
    }

    /// The process's process ID (for measuring).
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Waits for the end (its output has ended): an error with the exit code and FFmpeg's last words unless it
    /// exited with 0.
    fn finish(&mut self) -> std::result::Result<(), String> {
        if let Some(f) = &self.finished {
            return f.clone();
        }
        let r = match self.child.wait() {
            Ok(s) if s.success() => Ok(()),
            Ok(s) => {
                let code = s.code().unwrap_or(-1);
                // the log thread reads until FFmpeg's error output closes: give it a moment
                std::thread::sleep(std::time::Duration::from_millis(20));
                let log = self.log.lock().map(|l| String::from_utf8_lossy(&l).trim().to_string()).unwrap_or_default();
                let last = log.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim().to_string();
                let code = if code as u32 >= 0x8000_0000 { format!("{:#010x}", code as u32) } else { code.to_string() };
                Err(if last.is_empty() { format!("FFmpeg stopped with exit code {code}") } else { format!("FFmpeg stopped with exit code {code}: {last}") })
            }
            Err(e) => Err(format!("FFmpeg's end could not be read: {e}")),
        };
        self.finished = Some(r.clone());
        r
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if self.finished.is_none() {
            // by its own handle: exactly this process
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// An FFmpeg that is written to (a recording): what it makes goes into a file of its own.
pub struct Feed {
    process: Process,
    input: Option<std::process::ChildStdin>,
}

impl Feed {
    pub fn start(exe: &Path, args: &[String]) -> Result<Feed> {
        let mut c = Command::new(exe);
        c.args(args).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped());
        #[cfg(windows)]
        std::os::windows::process::CommandExt::creation_flags(&mut c, sys::DETACHED_PROCESS);
        let mut child = c.spawn().map_err(|e| format!("can't start FFmpeg ({}): {e}", exe.display()))?;
        #[cfg(windows)]
        if job() != 0 {
            // SAFETY: a live job and the child's own process handle
            unsafe { sys::AssignProcessToJobObject(job(), std::os::windows::io::AsRawHandle::as_raw_handle(&child) as isize) };
        }
        let input = child.stdin.take();
        Ok(Feed { process: Process::logged(child, None), input })
    }

    /// Writes all of `data`; an error once FFmpeg has ended (`finish` says why). The calling thread is not to be ended
    /// by the signal such a write gives elsewhere than on Windows: `without_broken_pipes` first.
    pub fn write(&mut self, data: &[u8]) -> io::Result<()> {
        use std::io::Write;
        self.input.as_mut().ok_or(io::ErrorKind::BrokenPipe)?.write_all(data)
    }

    /// Ends the input and waits until FFmpeg has written the rest: an error with its last words unless all went well.
    pub fn finish(mut self) -> std::result::Result<(), String> {
        self.input = None;
        self.process.finish()
    }
}

/// Keeps a write into a pipe nobody reads any more from ending the whole program (SIGPIPE), on this thread: the write
/// gives an error instead. Windows has no such signal.
pub fn without_broken_pipes() {
    #[cfg(unix)]
    {
        extern "C" {
            fn pthread_sigmask(how: i32, set: *const u64, old: *mut u64) -> i32;
        }
        const SIGPIPE: u32 = 13;
        const SIG_BLOCK: i32 = if cfg!(target_os = "linux") { 0 } else { 1 };
        let set = [1u64 << (SIGPIPE - 1), 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]; // (as large as any system's set)
        // SAFETY: a set at least as large as the system's, only read
        unsafe { pthread_sigmask(SIG_BLOCK, set.as_ptr(), std::ptr::null_mut()) };
    }
}

/// The H.264 encoder to record with: the first of these that `exe` has (asked once for each program).
pub fn h264_encoder(exe: &Path) -> Result<&'static str> {
    static KNOWN: Mutex<Vec<(PathBuf, &'static str)>> = Mutex::new(Vec::new());
    if let Some((_, e)) = KNOWN.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(p, _)| p == exe) {
        return Ok(e);
    }
    let args = ["-hide_banner", "-loglevel", "error", "-encoders"].map(String::from);
    let (mut p, mut out) = Process::spawn(exe, &args, None, PIPE_BUFFER)?;
    let mut text = Vec::new();
    out.read_to_end(&mut text).map_err(|e| format!("can't read FFmpeg's output: {e}"))?;
    p.finish()?;
    let e = encoder_in(&String::from_utf8_lossy(&text)).ok_or("this FFmpeg has no H.264 encoder (libx264, libopenh264 or VideoToolbox)")?;
    KNOWN.lock().unwrap_or_else(|e| e.into_inner()).push((exe.to_path_buf(), e));
    Ok(e)
}

#[test]
fn the_encoder_is_the_first_of_ours_the_list_names() {
    let list = " V..... = Video\n ------\n V....D libopenh264          OpenH264 H.264\n V....D h264_nvenc           NVIDIA (codec h264)\n";
    assert_eq!(encoder_in(list), Some("libopenh264"));
    assert_eq!(encoder_in(&format!("{list} V....D libx264              libx264 H.264\n")), Some("libx264"));
    assert_eq!(encoder_in(" V....D libx264rgb           libx264 RGB\n A....D aac   libx264\n"), None);
}

/// The first encoder of ours that FFmpeg's list ("-encoders") names.
fn encoder_in(list: &str) -> Option<&'static str> {
    ["libx264", "h264_videotoolbox", "libopenh264"].into_iter().find(|e| list.lines().any(|l| l.split_whitespace().nth(1) == Some(*e)))
}

/// Runs a short command to its end: its output, or an error with its exit code and last words. Closing the playback it
/// runs for ends it (an address's server may take its time).
fn run(exe: &Path, args: &[String]) -> Result<String> {
    crate::net::still_open()?;
    let (mut p, mut out) = Process::spawn(exe, args, None, PIPE_BUFFER)?;
    let text = crate::net::unless_closed("reelport-ffprobe", move || {
        let mut text = Vec::new();
        out.read_to_end(&mut text).or_else(|e| if e.kind() == io::ErrorKind::BrokenPipe { Ok(0) } else { Err(e) }).map(|_| text)
    })?
    .map_err(|e| format!("can't read ffprobe's output: {e}"))?;
    p.finish().map_err(|e| e.replacen("FFmpeg", "ffprobe", 1))?;
    Ok(String::from_utf8_lossy(&text).into_owned())
}

// ---- the pipe ------------------------------------------------------------------------------------------------------
/// FFmpeg's output as a file the Matroska reader can read: forward only, but for the last BACK octets; a seek
/// forward reads on to there; its length is LIVE_LEN. At its end, FFmpeg's exit code is read and anything but 0 is
/// an error.
pub struct Pipe<R> {
    inner: R,
    back: Vec<u8>,
    /// Octets read from the pipe so far (`back` ends there) and the read position.
    got: u64,
    pos: u64,
    end: bool,
    failed: Option<String>,
    process: Option<Process>,
}

impl<R: Read> Pipe<R> {
    pub fn new(inner: R, process: Option<Process>) -> Pipe<R> {
        Pipe { inner, back: Vec::with_capacity(3 * BACK), got: 0, pos: 0, end: false, failed: None, process }
    }

    /// The FFmpeg process writing it.
    pub fn process(&self) -> Option<&Process> {
        self.process.as_ref()
    }

    fn remember(&mut self, d: &[u8]) {
        if d.len() >= BACK {
            self.back.clear();
            self.back.extend_from_slice(&d[d.len() - BACK..]);
        } else {
            self.back.extend_from_slice(d);
            if self.back.len() > 2 * BACK {
                let cut = self.back.len() - BACK;
                self.back.drain(..cut);
            }
        }
    }

    /// Reads on from the pipe into `buf` (0 at its end).
    fn pull(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(e) = &self.failed {
            return Err(io::Error::other(e.clone()));
        }
        if self.end {
            return Ok(0);
        }
        loop {
            match self.inner.read(buf) {
                Ok(0) => break,
                Ok(n) => {
                    self.remember(&buf[..n]);
                    self.got += n as u64;
                    return Ok(n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                // the write end closed: FFmpeg ended
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => break,
                Err(e) => return Err(e),
            }
        }
        self.end = true;
        if let Some(p) = &mut self.process {
            if let Err(e) = p.finish() {
                self.failed = Some(e.clone());
                return Err(io::Error::other(e));
            }
        }
        Ok(0)
    }
}

impl<R: Read> Read for Pipe<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.pos < self.got {
            let start = self.got - self.back.len() as u64;
            if self.pos < start {
                return Err(io::Error::other(format!("can't go back {} octets in FFmpeg's output", self.got - self.pos)));
            }
            let off = (self.pos - start) as usize;
            let n = buf.len().min(self.back.len() - off);
            buf[..n].copy_from_slice(&self.back[off..off + n]);
            self.pos += n as u64;
            return Ok(n);
        }
        if self.pos > self.got {
            // past the end already
            return Ok(0);
        }
        let n = self.pull(buf)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl<R: Read> Seek for Pipe<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let p = match to {
            SeekFrom::Start(p) => p,
            SeekFrom::End(_) => return Ok(LIVE_LEN),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d).ok_or_else(|| io::Error::other("a seek before the start of FFmpeg's output"))?,
        };
        if p < self.got - self.back.len() as u64 {
            return Err(io::Error::other(format!("can't go back {} octets in FFmpeg's output", self.got - p)));
        }
        let mut tmp = Vec::new();
        while self.got < p {
            let want = ((p - self.got) as usize).min(64 << 10);
            tmp.resize(want, 0);
            if self.pull(&mut tmp)? == 0 {
                break;
            }
        }
        self.pos = p;
        Ok(p)
    }
}

// ---- what ffprobe says -----------------------------------------------------------------------------------------------
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Stream {
    /// FFmpeg's stream index (`-map 0:N`).
    pub index: u64,
    /// "video", "audio", "subtitle", ...
    pub kind: String,
    pub codec: String,
    pub codec_long: String,
    pub width: u32,
    pub height: u32,
    pub pix_fmt: String,
    pub color_space: String,
    /// Where the colour samples lie (left, center, topleft, ...; "unspecified" or empty when not said).
    pub chroma_location: String,
    /// The shape of a stored pixel FFmpeg shows the pictures with (sample_aspect_ratio; None when it says none).
    pub sar: Option<crate::shape::Sar>,
    pub field_order: String,
    pub fps: f64,
    pub rate: u32,
    pub channels: u32,
    pub language: String,
    pub title: String,
    pub default: bool,
    /// A cover picture (attached_pic), not a video.
    pub attached: bool,
    /// The stream's time base, seconds (0 when not said): its times are whole numbers of it.
    pub time_base: f64,
}

impl Stream {
    /// Stored interlaced, by its field order (tt, bb, tb, bt).
    pub fn interlaced(&self) -> bool {
        matches!(self.field_order.as_str(), "tt" | "bb" | "tb" | "bt")
    }

    /// More than 8 bits per sample, by its pixel format's name (yuv420p10le, p010le, yuv422p12le, gray16le...).
    pub fn deep(&self) -> bool {
        let p = self.pix_fmt.as_str();
        ["9", "10", "12", "14", "16"].iter().any(|b| p.contains(&format!("p{b}")) || p.ends_with(&format!("{b}le")) || p.ends_with(&format!("{b}be")))
            || p.starts_with("p01")
            || p.starts_with("p21")
            || p.starts_with("p41")
            || p.starts_with("y210")
            || p.starts_with("x2")
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Probe {
    pub format: String,
    pub format_long: String,
    /// Seconds on the file's clock where it starts (ffprobe's start_time), and its length from there.
    pub start: f64,
    pub duration: f64,
    pub title: String,
    pub tags: Vec<(String, String)>,
    /// (start, end, title), seconds on the file's clock.
    pub chapters: Vec<(f64, f64, String)>,
    pub streams: Vec<Stream>,
}

impl Probe {
    /// Video streams (not cover pictures), in file order.
    pub fn videos(&self) -> impl Iterator<Item = &Stream> {
        self.streams.iter().filter(|s| s.kind == "video" && !s.attached)
    }

    pub fn sounds(&self) -> impl Iterator<Item = &Stream> {
        self.streams.iter().filter(|s| s.kind == "audio")
    }

    /// The start in nanoseconds (what pipe times are counted from).
    pub fn start_ns(&self) -> i64 {
        (self.start * 1e9).round() as i64
    }

    pub fn stream(&self, index: u64) -> Option<&Stream> {
        self.streams.iter().find(|s| s.index == index)
    }
}

/// A flat value: a quoted string (with backslash escapes) or a bare one.
fn flat_value(v: &str) -> String {
    let v = v.trim_end_matches('\r');
    let Some(inner) = v.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else { return v.to_string() };
    let mut out = String::with_capacity(inner.len());
    let mut it = inner.chars();
    while let Some(c) = it.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match it.next() {
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('t') => out.push('\t'),
            Some(o) => out.push(o),
            None => {}
        }
    }
    out
}

/// Frames a second from ffprobe's "num/den".
fn rate(v: &str) -> f64 {
    let mut it = v.split('/');
    let n: f64 = it.next().and_then(|x| x.trim().parse().ok()).unwrap_or(0.0);
    let d: f64 = it.next().and_then(|x| x.trim().parse().ok()).unwrap_or(1.0);
    if d > 0.0 && n.is_finite() { n / d } else { 0.0 }
}

/// A ratio as ffprobe writes one ("64:45"); None for "N/A", "0:1" or anything else.
fn ratio(v: &str) -> Option<crate::shape::Sar> {
    let (n, d) = v.split_once(':')?;
    crate::shape::reduce(n.trim().parse().ok()?, d.trim().parse().ok()?)
}

/// What ffprobe's `-of flat` output says (format, streams, chapters).
pub fn parse_flat(text: &str) -> Probe {
    let mut p = Probe::default();
    let mut streams: Vec<Stream> = Vec::new();
    let mut fps: HashMap<usize, (f64, f64)> = HashMap::new();
    let mut chapters: Vec<(f64, f64, String)> = Vec::new();
    for line in text.lines() {
        let Some((key, value)) = line.split_once('=') else { continue };
        let v = flat_value(value);
        let parts: Vec<&str> = key.split('.').collect();
        match parts.as_slice() {
            ["format", "format_name"] => p.format = v,
            ["format", "format_long_name"] => p.format_long = v,
            ["format", "start_time"] => p.start = v.parse().unwrap_or(0.0),
            ["format", "duration"] => p.duration = v.parse().unwrap_or(0.0),
            ["format", "tags", name] => {
                let name = name.to_ascii_uppercase();
                if name == "TITLE" {
                    p.title = v.clone();
                }
                p.tags.push((name, v));
            }
            ["streams", "stream", i, rest @ ..] => {
                let Ok(i) = i.parse::<usize>() else { continue };
                if streams.len() <= i {
                    streams.resize(i + 1, Stream::default());
                }
                let s = &mut streams[i];
                match rest {
                    ["index"] => s.index = v.parse().unwrap_or(i as u64),
                    ["codec_type"] => s.kind = v,
                    ["codec_name"] => s.codec = v,
                    ["codec_long_name"] => s.codec_long = v,
                    ["width"] => s.width = v.parse().unwrap_or(0),
                    ["height"] => s.height = v.parse().unwrap_or(0),
                    ["pix_fmt"] => s.pix_fmt = v,
                    ["color_space"] => s.color_space = v,
                    ["chroma_location"] => s.chroma_location = v,
                    ["sample_aspect_ratio"] => s.sar = ratio(&v),
                    ["field_order"] => s.field_order = v,
                    ["r_frame_rate"] => fps.entry(i).or_default().0 = rate(&v),
                    ["avg_frame_rate"] => fps.entry(i).or_default().1 = rate(&v),
                    ["time_base"] => s.time_base = rate(&v),
                    ["sample_rate"] => s.rate = v.parse().unwrap_or(0),
                    ["channels"] => s.channels = v.parse().unwrap_or(0),
                    ["tags", "language"] => s.language = v,
                    ["tags", "title"] => s.title = v,
                    ["disposition", "default"] => s.default = v == "1",
                    ["disposition", "attached_pic"] => s.attached = v == "1",
                    _ => {}
                }
            }
            ["chapters", "chapter", i, rest @ ..] => {
                let Ok(i) = i.parse::<usize>() else { continue };
                if chapters.len() <= i {
                    chapters.resize(i + 1, (0.0, 0.0, String::new()));
                }
                match rest {
                    ["start_time"] => chapters[i].0 = v.parse().unwrap_or(0.0),
                    ["end_time"] => chapters[i].1 = v.parse().unwrap_or(0.0),
                    ["tags", "title"] => chapters[i].2 = v,
                    _ => {}
                }
            }
            _ => {}
        }
    }
    for (i, (r, avg)) in fps {
        if let Some(s) = streams.get_mut(i) {
            // the average, unless it is not a rate of this stream (DV's says 60000/1 at 25 frames a second)
            s.fps = if avg > 0.0 && (r <= 0.0 || avg <= r * 1.01) { avg } else { r };
        }
    }
    p.streams = streams;
    p.chapters = chapters;
    p
}

/// What ffprobe says the file at `path` holds (kept per file while it is unchanged).
pub fn probe(path: &Path) -> Result<Arc<Probe>> {
    let exe = ffprobe().ok_or("ffprobe is not beside ffmpeg (it says what the file holds)")?;
    // an address is kept by its text for the process's life (no length or time to check it by)
    let stamp = if crate::net::is_url(path) {
        (0, std::time::UNIX_EPOCH)
    } else {
        let meta = std::fs::metadata(path).map_err(|e| format!("can't open the file: {e}"))?;
        (meta.len(), meta.modified().unwrap_or(std::time::UNIX_EPOCH))
    };
    let cache = PROBES.get_or_init(Default::default);
    if let Some((len, time, p)) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(path) {
        if (*len, *time) == stamp {
            return Ok(p.clone());
        }
    }
    let args: Vec<String> = ["-hide_banner", "-v", "error", "-show_format", "-show_streams", "-show_chapters", "-of", "flat"].iter().map(|s| s.to_string()).chain(input(path)).collect();
    let p = Arc::new(parse_flat(&run(&exe, &args)?));
    if p.streams.is_empty() {
        return Err("FFmpeg finds no video or sound in it".into());
    }
    cache.lock().unwrap_or_else(|e| e.into_inner()).insert(path.to_path_buf(), (stamp.0, stamp.1, p.clone()));
    Ok(p)
}

/// The container by the name reelport gives it, from FFmpeg's.
fn container(p: &Probe) -> String {
    match p.format.as_str() {
        "mpeg" => "MPEG-PS".into(),
        "mpegts" => "MPEG-TS".into(),
        "asf" => "ASF".into(),
        "dv" => "DV".into(),
        "avi" => "AVI".into(),
        "ogg" => "Ogg".into(),
        "flv" => "FLV".into(),
        "matroska,webm" => "Matroska".into(),
        "mov,mp4,m4a,3gp,3g2,mj2" => "MP4".into(),
        _ if !p.format_long.is_empty() => p.format_long.clone(),
        f => f.to_string(),
    }
}

/// The media info of a file reelport can't read, from ffprobe: every track FFmpeg decodes is playable (through
/// FFmpeg); track IDs are FFmpeg's stream indexes.
pub fn media_of(p: &Probe) -> Media {
    let mut m = Media { container: container(p), duration: p.duration, title: p.title.clone(), tags: p.tags.clone(), note: "read and decoded by FFmpeg".into(), ..Default::default() };
    let ch = p.chapters.iter().map(|(s, e, t)| (*s, Some(*e), t.clone())).collect();
    m.chapters = media::Chapter::count_from(media::Chapter::close_ends(ch, p.start + p.duration), p.start);
    for s in &p.streams {
        let kind = match s.kind.as_str() {
            "video" if !s.attached => Kind::Video,
            "audio" => Kind::Sound,
            "subtitle" => Kind::Subtitle,
            _ => continue,
        };
        let mut t = TrackInfo::new(kind, s.index);
        t.codec = if s.codec_long.is_empty() { s.codec.clone() } else { s.codec_long.clone() };
        (t.language, t.name, t.default) = (s.language.clone(), s.title.clone(), s.default);
        (t.width, t.height, t.fps, t.rate, t.channels) = (s.width, s.height, s.fps, s.rate, s.channels);
        (t.pix_fmt, t.color_space) = (s.pix_fmt.clone(), s.color_space.clone());
        t.sar = s.sar.unwrap_or(crate::shape::SQUARE);
        if kind == Kind::Subtitle {
            t.why = media::SUBTITLES_NOT_DRAWN.into();
        } else {
            (t.playable, t.ffmpeg) = (true, true);
        }
        m.tracks.push(t);
    }
    m
}

/// Whether a track is one FFmpeg would play in reelport's place (a video or sound track reelport doesn't decode).
fn wants_ffmpeg(t: &TrackInfo) -> bool {
    matches!(t.kind, Kind::Video | Kind::Sound) && !t.playable && !t.why.contains("disabled")
}

/// What a file holds, as the session and rp_probe_json give it: reelport's own probe, with FFmpeg (when its path is
/// set) taking the tracks reelport doesn't decode and the files it can't read; without FFmpeg, those say so.
pub fn probe_media(path: &Path) -> Result<Media> {
    // HLS, DASH, DVD titles and Blu-ray playlists are reelport's own: FFmpeg is never asked about them
    if crate::hls::is_stream(path) || crate::disc::is_disc(path) {
        return media::probe(path);
    }
    let own = media::probe(path);
    if self::path().is_none() {
        return match own {
            Ok(mut m) => {
                for t in m.tracks.iter_mut().filter(|t| wants_ffmpeg(t)) {
                    t.why = needs(&t.why);
                }
                Ok(m)
            }
            Err(e) if (path.is_file() || crate::net::is_url(path)) && crate::net::code_of(&e).is_none() => Err(needs(&e)),
            Err(e) => Err(e),
        };
    }
    match own {
        Ok(mut m) => {
            if m.tracks.iter().any(wants_ffmpeg) {
                if let Ok(p) = probe(path) {
                    for kind in [Kind::Video, Kind::Sound] {
                        let theirs: Vec<&Stream> = if kind == Kind::Video { p.videos().collect() } else { p.sounds().collect() };
                        for (k, t) in m.tracks.iter_mut().filter(|t| t.kind == kind).enumerate() {
                            let Some(s) = theirs.get(k) else { continue };
                            if wants_ffmpeg(t) {
                                (t.playable, t.ffmpeg, t.why) = (true, true, String::new());
                                if t.pix_fmt.is_empty() {
                                    (t.pix_fmt, t.color_space) = (s.pix_fmt.clone(), s.color_space.clone());
                                }
                                if kind == Kind::Video {
                                    // FFmpeg's pictures show at the shape FFmpeg gives them
                                    t.sar = s.sar.unwrap_or(crate::shape::SQUARE);
                                }
                                if kind == Kind::Sound && t.rate == 0 {
                                    (t.rate, t.channels) = (s.rate, s.channels);
                                }
                            }
                        }
                    }
                }
            }
            Ok(m)
        }
        // an address that can't be read: FFmpeg would not do better
        Err(e) if crate::net::code_of(&e).is_some() => Err(e),
        Err(e) => match probe(path) {
            Ok(p) => Ok(media_of(&p)),
            Err(fe) => Err(format!("{e}; FFmpeg: {fe}")),
        },
    }
}

/// FFmpeg's stream for a track: `choice` is the track's ID as the probe gives it (reelport's, or FFmpeg's stream
/// index for a file only FFmpeg reads); None: the first of its kind.
fn stream_for(path: &Path, p: &Probe, kind: Kind, choice: Option<u64>) -> Option<Stream> {
    let theirs: Vec<&Stream> = if kind == Kind::Video { p.videos().collect() } else { p.sounds().collect() };
    let Some(c) = choice else { return theirs.first().map(|s| (*s).clone()) };
    match media::probe(path) {
        // reelport's track IDs: the same place among the tracks of its kind
        Ok(m) => {
            let k = m.tracks.iter().filter(|t| t.kind == kind).position(|t| t.id == c)?;
            theirs.get(k).map(|s| (*s).clone())
        }
        Err(_) => theirs.into_iter().find(|s| s.index == c).cloned(),
    }
}

/// Whether a file reelport can't read holds sound and no video, by FFmpeg (false without FFmpeg).
pub fn sound_only(path: &Path) -> bool {
    self::path().is_some()
        && media::probe(path).is_err_and(|e| crate::net::code_of(&e).is_none())
        && probe(path).is_ok_and(|p| p.videos().next().is_none() && p.sounds().next().is_some())
}

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

/// The input of every FFmpeg and ffprobe command: the file, read as a local file only (a playlist or a concat
/// list inside it can name other local files, never a web address), as Latheport's own FFmpeg steps do. A web
/// address is given as it is (FFmpeg reads it itself, over HTTP or HTTPS only) with reelport's user agent and,
/// for https, the certificate checked against the system's trusted ones (FFmpeg checks none by default).
fn input(path: &Path) -> Vec<String> {
    let Some(url) = crate::net::url_of(path) else {
        return vec!["-protocol_whitelist".into(), "file".into(), "-i".into(), path.to_string_lossy().into_owned()];
    };
    let mut v: Vec<String> = vec!["-protocol_whitelist".into(), "http,https,tcp,tls".into(), "-user_agent".into(), crate::net::user_agent()];
    if url.get(..6).is_some_and(|s| s.eq_ignore_ascii_case("https:")) {
        v.extend(["-tls_verify".into(), "1".into()]);
    }
    v.extend(["-i".into(), url.to_string()]);
    v
}

/// `-ss` for a start at `t` seconds from the file's start (none at 0).
fn start_args(t: f64) -> Vec<String> {
    if t > 0.0 {
        vec!["-ss".into(), format!("{t:.6}")]
    } else {
        Vec::new()
    }
}

// ---- pictures --------------------------------------------------------------------------------------------------------
/// FFmpeg decoding a video track into a pipe; read like a demuxer (demux::Demuxer::Ffmpeg).
///
/// The pictures come as YUV4MPEG (Y4M): FFmpeg hands its decoded planes straight to the pipe (no encoder copies
/// them into packets, as Matroska's rawvideo did), always planar 4:2:0, 8-bit (yuv420p) or 10-bit in 16-bit words
/// (yuv420p10le); other formats are turned into these by FFmpeg. Y4M has no times: FFmpeg's showinfo filter, the last
/// in the chain, writes each picture's time and colour to FFmpeg's error output before the picture goes out
/// (`Shown`). The renderer's NV12 or P010 texture is filled from the planes (render::Upload::write_planar).
pub struct VideoPipe {
    path: PathBuf,
    exe: PathBuf,
    probe: Arc<Probe>,
    pub stream: Stream,
    pub width: u32,
    pub height: u32,
    /// More than 8 bits: 10-bit samples (yuv420p10le; drawn through a P010 texture), else 8-bit (yuv420p; NV12).
    pub p010: bool,
    pub deinterlace: bool,
    pub threads: u32,
    /// Seconds per frame.
    pub frame: f64,
    /// Colour of FFmpeg's first picture (showinfo's color_space and color_range): matrix coefficients and range.
    pub matrix: Option<u8>,
    pub full_range: Option<bool>,
    /// Its transfer characteristics (ITU-T H.273), of the two kinds of HDR only.
    pub transfer: Option<u8>,
    /// The shape of a stored pixel as FFmpeg's output says it (Y4M's A).
    pub sar: Option<crate::shape::Sar>,
    pipe: Option<Pipe<File>>,
    shown: Option<Arc<Shown>>,
    /// The time of the picture read last (ns from the file's start): a picture FFmpeg gives no time comes a frame
    /// after it.
    last: Option<i64>,
    /// The first picture after a start, read to know its time.
    pending: Option<(Vec<u8>, i64)>,
    /// Where FFmpeg was started (seconds), whether nothing was taken since, and its first picture's time.
    at: f64,
    fresh: bool,
    first: f64,
    /// FFmpeg processes started (the open and each seek).
    pub starts: u32,
    /// How much earlier than BASE_EARLY before a seek's time FFmpeg is started (its own seek lands after the time
    /// asked in some files, MPEG program and transport streams among them: then it starts earlier still).
    pub early: f64,
    /// Pictures passed over on the way to a seek's picture, in all.
    pub passed: u64,
}

/// How much earlier than the base FFmpeg is started after it landed late (seconds); past the last, from the file's
/// start.
const EARLIER: [f64; 4] = [0.0, 1.0, 3.0, 10.0];
/// FFmpeg starts at least this long before a seek's time (and 2.5 frames): reelport passes over the pictures before
/// it, so FFmpeg's own seek must land before the time (a seek that lands after it shows, as nothing was passed over),
/// and the deinterlacer has the frames before the one asked for, as when the file plays from its start.
const BASE_EARLY: f64 = 0.1;
/// How long a picture's time may take to come after the picture (FFmpeg writes it first; this is the reading
/// thread's delay, never FFmpeg's).
const TIME_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// The next start earlier than `early` seconds before.
fn earlier(early: f64) -> f64 {
    EARLIER.iter().copied().find(|&e| e > early + 1e-9).unwrap_or(f64::INFINITY)
}

/// Decoding threads: as few as keep each under about 40 % of a core at the stream's picture rate (each thread holds
/// pictures: 10 MB a thread for ProRes 1080p, 23 MB for MPEG-4 2160p). The cost a pixel is FFmpeg's, measured
/// (12b-3, FFmpeg's whole process while playing): 0.09 to 0.15 % of a core a million pixels a second for MPEG-4
/// Part 2 and VP8 (MPEG-4 2160p30: 16.6 % on 1 thread), 0.36 for ProRes (1080p30: 22.5 % on 1 thread, 2160p30:
/// 89.6 % on 2); the heavier codecs are counted at 0.4, the rest at 0.15, deinterlacing adds 0.1. None of these
/// dropped a picture (ProRes 1080p30 on 1, 2 and 4 threads; MPEG-4 2160p30 on 1, 2, 4; ProRes 2160p30 on 2, 4, 8).
fn threads_for(s: &Stream) -> u32 {
    let mpx = s.width as f64 * s.height as f64 * s.fps.max(1.0) / 1e6;
    let heavy = matches!(s.codec.as_str(), "h264" | "hevc" | "vp9" | "av1" | "vvc" | "prores" | "dnxhd" | "cfhd" | "ffv1");
    let per = if heavy { 0.4 } else { 0.15 } + if s.interlaced() { 0.1 } else { 0.0 };
    ((mpx * per / 40.0).ceil() as u32).clamp(1, MAX_THREADS)
}

/// The octets of one 4:2:0 picture: luma, then chroma of half the width and height (rounded up) twice (planar, as
/// Y4M has it, or interleaved, as NV12 and P010 have it), one octet a sample for 8 bits, two above.
pub fn picture_size(w: u32, h: u32, p010: bool) -> usize {
    let (w, h) = (w as usize, h as usize);
    let cw = w.div_ceil(2);
    let chh = h.div_ceil(2);
    (w * h + 2 * cw * chh) * if p010 { 2 } else { 1 }
}

/// What a Y4M stream header says (the line "YUV4MPEG2 W.. H.. F.. I.. A.. C.. X..").
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Y4mHeader {
    pub width: u32,
    pub height: u32,
    /// The pixel shape (A; None for "0:0", unknown).
    pub sar: Option<crate::shape::Sar>,
    /// The sample layout (C): "420jpeg", "420mpeg2", "420paldv", "420p10", ... ("420jpeg" when absent).
    pub layout: String,
}

impl Y4mHeader {
    pub fn parse(line: &str) -> Result<Y4mHeader> {
        let mut t = line.split(' ');
        if t.next() != Some("YUV4MPEG2") {
            return Err("FFmpeg's output is not YUV4MPEG".into());
        }
        let mut h = Y4mHeader { layout: "420jpeg".into(), ..Default::default() };
        for p in t {
            let (k, v) = (p.chars().next().unwrap_or(' '), p.get(1..).unwrap_or(""));
            match k {
                'W' => h.width = v.parse().map_err(|_| format!("FFmpeg's YUV4MPEG width {v:?}"))?,
                'H' => h.height = v.parse().map_err(|_| format!("FFmpeg's YUV4MPEG height {v:?}"))?,
                'A' => h.sar = ratio(v),
                'C' => h.layout = v.to_string(),
                _ => {}
            }
        }
        if h.width == 0 || h.height == 0 || h.width > 16384 || h.height > 16384 {
            return Err(format!("FFmpeg's pictures are {}x{}", h.width, h.height));
        }
        Ok(h)
    }

    /// 4:2:0 with more than 8 bits (10, in 16-bit words), Some(false) for 8-bit 4:2:0, None for anything else.
    pub fn deep(&self) -> Option<bool> {
        match self.layout.as_str() {
            "420p10" => Some(true),
            "420" | "420jpeg" | "420mpeg2" | "420paldv" => Some(false),
            _ => None,
        }
    }
}

/// Reads until `buf` is full or the pipe ends; the octets read.
fn read_full(r: &mut impl Read, buf: &mut [u8]) -> Result<usize> {
    let mut got = 0;
    while got < buf.len() {
        match r.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("FFmpeg's output: {e}")),
        }
    }
    Ok(got)
}

/// One line (without its '\n') of at most `max` octets; None when the pipe ends before it starts.
fn read_line(r: &mut impl Read, max: usize) -> Result<Option<String>> {
    let mut line = Vec::new();
    let mut c = [0u8; 1];
    loop {
        if read_full(r, &mut c)? == 0 {
            if line.is_empty() {
                return Ok(None);
            }
            return Err("FFmpeg's output ended inside a YUV4MPEG header".into());
        }
        if c[0] == b'\n' {
            return Ok(Some(String::from_utf8_lossy(&line).into_owned()));
        }
        if line.len() >= max {
            return Err("FFmpeg's output has a YUV4MPEG header line too long".into());
        }
        line.push(c[0]);
    }
}

/// Nanoseconds of `pts` in the time base `tb` (n / d seconds), rounded.
fn ns_of(pts: i64, tb: (i64, i64)) -> i64 {
    let x = pts as i128 * 1_000_000_000 * tb.0 as i128;
    let d = tb.1 as i128;
    (x + d / 2).div_euclid(d) as i64
}

impl VideoPipe {
    /// FFmpeg decoding the video track `choice` (the probe's track ID; None: the first) of `path`, started at
    /// `start` seconds. None when no FFmpeg path is set.
    pub fn open(path: &Path, choice: Option<u64>, start: f64) -> Option<Result<VideoPipe>> {
        let exe = self::path()?;
        Some((|| {
            let probe = probe(path)?;
            let stream = stream_for(path, &probe, Kind::Video, choice).ok_or("FFmpeg finds no video track in it")?;
            let mut v = VideoPipe {
                path: path.to_path_buf(),
                exe,
                p010: stream.deep(),
                deinterlace: stream.interlaced(),
                threads: threads_for(&stream),
                frame: if stream.fps > 0.0 { 1.0 / stream.fps } else { 0.0 },
                width: 0,
                height: 0,
                matrix: None,
                full_range: None,
                transfer: None,
                sar: None,
                probe,
                stream,
                pipe: None,
                shown: None,
                last: None,
                pending: None,
                at: -1.0,
                fresh: false,
                first: 0.0,
                starts: 0,
                early: 0.0,
                passed: 0,
            };
            v.start(Self::from(start, v.frame))?;
            Ok(v)
        })())
    }

    /// Where FFmpeg starts for the picture at `t`: half a frame before, so its first picture is the one nearest `t`
    /// (the player's rule).
    fn from(t: f64, frame: f64) -> f64 {
        (t - frame / 2.0).max(0.0)
    }

    /// The length of the video, seconds from the file's start.
    pub fn duration(&self) -> f64 {
        self.probe.duration
    }

    pub fn codec(&self) -> &str {
        &self.stream.codec
    }

    /// Where the colour samples of FFmpeg's output lie, numbered as in H.264 (0 in line with the left pixel, 1 between two):
    /// where the file says; else between two in MPEG-1, JPEG and Theora, and where FFmpeg halved the colours across itself.
    pub fn siting(&self) -> u8 {
        let p = self.stream.pix_fmt.as_str();
        let said = ["left", "center", "topleft", "top", "bottomleft", "bottom"].iter().position(|n| *n == self.stream.chroma_location);
        if let (Some(at), true) = (said, ["yuv420", "yuva420", "nv12", "p01"].iter().any(|n| p.starts_with(n))) {
            return at as u8;
        }
        let halved = ["yuv420", "yuv422", "yuva420", "yuva422", "nv12", "nv16", "p010", "p210"].iter().any(|n| p.starts_with(n));
        (!halved || matches!(self.codec(), "mjpeg" | "mpeg1video" | "theora")) as u8
    }

    /// FFmpeg's command line for a start at `s` seconds.
    pub fn command(&self, s: f64) -> Vec<String> {
        // level+info: showinfo's lines (info) and the errors, each line saying its level
        let mut a = args(&["-hide_banner", "-nostdin", "-nostats", "-loglevel", "level+info", "-threads"]);
        a.push(self.threads.to_string());
        a.push("-filter_complex_threads".into());
        a.push(self.threads.to_string());
        a.extend(start_args(s));
        a.push("-copyts".into());
        a.extend(input(&self.path));
        // one picture per frame (a frame marked progressive passes the deinterlacer untouched), turned into planar
        // 4:2:0 when it is not, then told of (its time and colour) as it goes out
        let mut chain = String::new();
        if self.deinterlace {
            chain.push_str("bwdif=mode=send_frame:parity=auto:deint=interlaced,");
        }
        chain.push_str(if self.p010 { "format=yuv420p10le," } else { "format=yuv420p," });
        // showinfo writes a line for each piece of a picture's side data (MPEG's pan-scan and GOP timecode on
        // every frame); none of it is read, and leaving it out took 3 % off the player on VCD and DVD files
        chain.push_str("sidedata=mode=delete,");
        chain.push_str("showinfo=checksum=0");
        a.push("-filter_complex".into());
        a.push(format!("[0:{}]{chain}[v]", self.stream.index));
        // each picture once, at its own time; the decoded planes themselves (wrapped_avframe), as YUV4MPEG (10 bits:
        // an extension of FFmpeg's, hence -strict -1)
        a.extend(args(&["-map", "[v]", "-fps_mode", "passthrough", "-enc_time_base:v", "demux", "-c:v", "wrapped_avframe", "-strict", "-1"]));
        a.extend(args(&["-f", "yuv4mpegpipe", "-"]));
        a
    }

    /// FFmpeg started again for the pictures from `s` seconds on: the old one ended, the new one's headers and first
    /// picture read. When FFmpeg's seek lands after `s` (its first picture is more than a frame after it), it is
    /// started earlier, and earlier again, the pictures before `s` passed over; the start that worked is kept for the
    /// next seeks.
    fn start(&mut self, s: f64) -> Result<()> {
        let base = BASE_EARLY.max(2.5 * self.frame);
        let mut early = self.early;
        loop {
            let from = (s - base - early).max(0.0);
            let seen = self.start_from(from, s)?;
            // landed late: FFmpeg's first picture is already at or after the time (nothing to pass over), or there is
            // none at all, when it did not start at 0
            let late = from > 0.0 && seen.is_none_or(|t| t >= s - 0.0005);
            if !late {
                self.early = early;
                return Ok(());
            }
            early = earlier(early);
        }
    }

    /// FFmpeg started at `from` seconds, its pictures before `s` passed over; the time of the first it gave (None
    /// when it gave none).
    fn start_from(&mut self, from: f64, s: f64) -> Result<Option<f64>> {
        self.pipe = None;
        self.shown = None;
        self.pending = None;
        self.last = None;
        let shown = Arc::new(Shown::default());
        let (process, out) = Process::spawn(&self.exe, &self.command(from), Some(shown.clone()), picture_pipe(self.picture_size()))?;
        self.starts += 1;
        let mut pipe = Pipe::new(out, Some(process));
        // FFmpeg writes the header with its first picture: none when it has no picture to give from `from` on
        let Some(head) = read_line(&mut pipe, 1024)? else {
            self.at = s;
            self.fresh = true;
            self.first = s;
            return Ok(None);
        };
        let head = Y4mHeader::parse(&head)?;
        if head.deep() != Some(self.p010) {
            return Err(format!("FFmpeg's pictures are {}, not the 4:2:0 asked for", head.layout));
        }
        (self.width, self.height) = (head.width, head.height);
        self.sar = head.sar;
        self.pipe = Some(pipe);
        self.shown = Some(shown);
        let mut data = Vec::new();
        let s_ns = (s * 1e9).round() as i64;
        self.first = s;
        let mut seen = None;
        let mut colour = true;
        while let Some((time, look)) = self.read_picture(&mut data)? {
            if colour {
                // the colour of the first picture (FFmpeg's, after it turned the picture into 4:2:0)
                self.matrix = crate::look::matrix_number(&look.space).filter(|&x| x != 2);
                self.transfer = match look.transfer.as_str() {
                    "smpte2084" => Some(16),
                    "arib-std-b67" => Some(18),
                    _ => None,
                };
                self.full_range = match look.range.as_str() {
                    "tv" => Some(false),
                    "pc" => Some(true),
                    _ => None,
                };
                colour = false;
            }
            seen.get_or_insert(time as f64 / 1e9);
            // the times are exact (FFmpeg's own, in the stream's time base): a microsecond is room for rounding
            if time >= s_ns - 1_000 {
                // never before `s` as the player compares it (in seconds): a nanosecond's rounding below it would
                // pass this picture over again
                let t = time.max((s * 1e9).ceil() as i64 + 1);
                self.first = t as f64 / 1e9;
                self.pending = Some((std::mem::take(&mut data), t));
                break;
            }
            self.passed += 1;
        }
        self.at = s;
        self.fresh = true;
        Ok(seen)
    }

    /// The octets of a picture of the stream's size (as ffprobe says it, before FFmpeg's header says it).
    fn picture_size(&self) -> usize {
        let (w, h) = if self.width > 0 { (self.width, self.height) } else { (self.stream.width, self.stream.height) };
        picture_size(w, h, self.p010)
    }

    /// The next picture from the pipe into `buf` (its length kept when it is already a picture's: nothing is zeroed
    /// first), its time (ns from the file's start) and colour; None at the end.
    fn read_picture(&mut self, buf: &mut Vec<u8>) -> Result<Option<(i64, ShownPicture)>> {
        let (Some(pipe), Some(shown)) = (self.pipe.as_mut(), self.shown.as_ref()) else { return Ok(None) };
        let mut head = [0u8; 6];
        match read_full(pipe, &mut head)? {
            0 => return Ok(None),
            6 if &head[..5] == b"FRAME" => {}
            _ => return Err("FFmpeg's output: a YUV4MPEG picture has no FRAME header".into()),
        }
        match head[5] {
            b'\n' => {}
            b' ' => {
                read_line(pipe, 1024)?.ok_or("FFmpeg's output ends inside a picture")?;
            }
            _ => return Err("FFmpeg's output: a YUV4MPEG picture has no FRAME header".into()),
        }
        let size = picture_size(self.width, self.height, self.p010);
        if buf.len() != size {
            buf.clear();
            buf.resize(size, 0);
        }
        if read_full(pipe, buf)? != size {
            return Err("FFmpeg's output ends inside a picture".into());
        }
        let (look, tb) = shown.next(TIME_WAIT).ok_or("FFmpeg gave a picture without its time")?;
        let time = match look.pts {
            Some(p) => self.snap(ns_of(p, tb) - self.probe.start_ns()),
            None => self.last.map_or(0, |l| l + (self.frame * 1e9).round() as i64),
        };
        self.last = Some(time);
        Ok(Some((time, look)))
    }

    /// The stream's time base is a millisecond or coarser (AVI's frame steps, Matroska's milliseconds).
    fn coarse(&self) -> bool {
        self.stream.time_base >= 0.000_999_999
    }

    /// A time (nanoseconds from the file's start) put on the stream's time base, when that is coarse (the filter's
    /// time base can be finer: the deinterlacer halves it).
    fn snap(&self, ns: i64) -> i64 {
        if !self.coarse() {
            return ns;
        }
        let start = self.probe.start_ns();
        let tb = self.stream.time_base * 1e9;
        (((ns + start) as f64 / tb).round() * tb).round() as i64 - start
    }

    /// The next picture into `buf`, replacing what it held (None at the end). `buf` keeps its length when it is
    /// already a picture's, so a buffer handed back by the player is filled without being zeroed first.
    pub fn next(&mut self, buf: &mut Vec<u8>) -> Result<Option<Packet>> {
        self.fresh = false;
        if let Some((mut data, t)) = self.pending.take() {
            std::mem::swap(buf, &mut data);
            return Ok(Some(Packet { pts: t, key: true, exact: true }));
        }
        Ok(self.read_picture(buf)?.map(|(t, _)| Packet { pts: t, key: true, exact: true }))
    }

    /// Starts FFmpeg again for the picture at `seconds` (not when it was just started there); returns the time of
    /// the first picture it gives (`seconds`' own, the nearest).
    pub fn seek(&mut self, seconds: f64) -> Result<f64> {
        let s = Self::from(seconds, self.frame);
        if !(self.fresh && (s - self.at).abs() < 1e-9) {
            self.start(s)?;
        }
        Ok(self.first)
    }

    /// The FFmpeg process running now (for measuring).
    pub fn process_id(&self) -> Option<u32> {
        self.pipe.as_ref().and_then(|p| p.process()).map(|p| p.id())
    }

    pub fn describe(&self) -> String {
        format!(
            "{} read by FFmpeg ({} to {}-bit 4:2:0{}), seeking starts FFmpeg again{}",
            container(&self.probe),
            self.stream.codec,
            if self.p010 { 10 } else { 8 },
            if self.deinterlace { ", deinterlaced" } else { "" },
            match self.early {
                e if e.is_infinite() => " from the start (its seek lands late in this file)".to_string(),
                e if e > 0.0 => format!(" {e} s earlier (its seek lands late in this file)"),
                _ => String::new(),
            }
        )
    }
}

// ---- sound -----------------------------------------------------------------------------------------------------------
/// FFmpeg decoding a sound track into a pipe, started again at each seek (sound::Live).
pub struct SoundPipe {
    path: PathBuf,
    exe: PathBuf,
    stream: Stream,
    start_ns: i64,
    duration: f64,
    /// As VideoPipe::early: how long before a seek's time FFmpeg is started (the sound before it is dropped by the
    /// sound pipeline).
    pub early: f64,
}

impl SoundPipe {
    pub fn command(&self, s: f64) -> Vec<String> {
        let mut a = args(&["-hide_banner", "-nostdin", "-nostats", "-loglevel", "error", "-threads", "1"]);
        a.extend(start_args(s));
        a.push("-copyts".into());
        a.extend(input(&self.path));
        a.push("-map".into());
        a.push(format!("0:{}", self.stream.index));
        a.extend(args(&["-vn", "-sn", "-dn"]));
        if self.stream.channels > 8 {
            // reelport mixes up to 8 channels
            a.extend(args(&["-ac", "8"]));
        }
        a.extend(args(&["-c:a", "pcm_f32le", "-f", "matroska", "-"]));
        a
    }
}

impl sound::Live for SoundPipe {
    fn start_at(&mut self, seconds: f64) -> sound::Result<(Box<dyn sound::Source>, i64)> {
        let s = seconds.max(0.0);
        let mut early = self.early;
        loop {
            let from = (s - BASE_EARLY - early).max(0.0);
            let (process, out) = Process::spawn(&self.exe, &self.command(from), None, PIPE_BUFFER)?;
            let mut pipe = Pipe::new(out, Some(process));
            // the first block's time (the headers and its header are a few hundred octets: the pipe goes back to 0)
            let first = (|| -> Result<Option<i64>> {
                let m = mkv::read_live(&mut pipe, self.start_ns)?;
                let t = m.sound_tracks().next().ok_or("FFmpeg's output has no sound track")?.number;
                Ok(mkv::Walker::new(&m, t).next(&mut pipe, &m)?.map(|f| f.time))
            })()
            .map_err(|e| format!("FFmpeg's output: {e}"))?;
            pipe.seek(SeekFrom::Start(0)).map_err(|e| format!("FFmpeg's output: {e}"))?;
            // landed late: the first sound is at or after the time (nothing before it), when not started at 0
            let late = from > 0.0 && first.is_none_or(|t| t as f64 / 1e9 >= s - 0.001);
            if !late {
                self.early = early;
                return Ok((Box::new(pipe), self.start_ns));
            }
            early = earlier(early);
        }
    }

    fn describe(&self) -> String {
        format!("{} decoded by FFmpeg", if self.stream.codec_long.is_empty() { &self.stream.codec } else { &self.stream.codec_long })
    }

    fn duration(&self) -> f64 {
        self.duration
    }
}

/// The sound track `choice` (the probe's track ID; None: the first) of `path` decoded by FFmpeg from `start`
/// seconds on. None when no FFmpeg path is set.
pub fn sound_track(path: &Path, choice: Option<u64>, start: f64) -> Option<Result<sound::Track>> {
    let exe = self::path()?;
    Some((|| {
        let probe = probe(path)?;
        let stream = stream_for(path, &probe, Kind::Sound, choice).ok_or("FFmpeg finds no sound track in it")?;
        let live = SoundPipe { path: path.to_path_buf(), exe, stream, start_ns: probe.start_ns(), duration: probe.duration, early: 0.0 };
        sound::Track::open_live(Box::new(live), start)
    })())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// A reader that hands out at most `step` octets a read, as a pipe does.
    struct Trickle(Cursor<Vec<u8>>, usize);

    impl Read for Trickle {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = buf.len().min(self.1);
            self.0.read(&mut buf[..n])
        }
    }

    fn data(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i * 7 % 251) as u8).collect()
    }

    #[test]
    fn every_command_reads_its_file_as_a_local_file_only() {
        let a = input(Path::new(r"C:\v\a.mp4"));
        assert_eq!(a, ["-protocol_whitelist", "file", "-i", r"C:\v\a.mp4"]);
        // the control: the network protocols are not among those allowed
        assert!(!a.iter().any(|x| x.contains("http") || x.contains("tcp")));
    }

    #[test]
    fn a_pipe_reads_forward_steps_back_a_little_and_refuses_going_further_back() {
        let d = data(200_000);
        let mut p = Pipe::new(Trickle(Cursor::new(d.clone()), 3000), None);
        let mut b = vec![0u8; 100];
        p.read_exact(&mut b).unwrap();
        assert_eq!(b, d[..100]);
        // forward: read through
        p.seek(SeekFrom::Start(150_000)).unwrap();
        p.read_exact(&mut b).unwrap();
        assert_eq!(b, d[150_000..150_100]);
        // a little back: from what is kept
        p.seek(SeekFrom::Start(149_000)).unwrap();
        let mut c = vec![0u8; 5000];
        p.read_exact(&mut c).unwrap();
        assert_eq!(c, d[149_000..154_000]);
        // the length of a pipe is none: any large number
        assert_eq!(p.seek(SeekFrom::End(0)).unwrap(), LIVE_LEN);
        // the control: further back than is kept is refused, not read wrong
        assert!(p.seek(SeekFrom::Start(1000)).is_err());
        // the end: reads give nothing
        p.seek(SeekFrom::Start(199_990)).unwrap();
        let mut e = [0u8; 100];
        let mut got = 0;
        loop {
            let n = p.read(&mut e[got..]).unwrap();
            if n == 0 {
                break;
            }
            got += n;
        }
        assert_eq!(&e[..got], &d[199_990..]);
    }

    #[test]
    fn matroska_reads_from_a_pipe_frame_by_frame_to_its_end() {
        use crate::mkv::tests as mt;
        // a Segment of unknown size (as FFmpeg writes into a pipe), read through a pipe
        let info = mt::el(mkv::id::INFO, &mt::u(mkv::id::TIMESTAMP_SCALE, 1_000_000));
        let mut f = mt::ebml_header("matroska");
        f.extend(mt::el_unknown(mkv::id::SEGMENT, &[info, mt::tracks(), mt::clusters(5, false).concat()].concat()));
        let mut whole = Cursor::new(f.clone());
        let m0 = mkv::read(&mut whole).unwrap();
        let t = m0.video_track().unwrap().number;
        let mut w0 = mkv::Walker::new(&m0, t);
        let mut want = Vec::new();
        let mut b = Vec::new();
        while let Some(fr) = w0.read(&mut whole, &m0, &mut b).unwrap() {
            want.push((fr.time, std::mem::take(&mut b)));
        }
        assert!(want.len() >= 5, "{}", want.len());
        let mut p = Pipe::new(Trickle(Cursor::new(f.clone()), 7), None);
        let m = mkv::read_live(&mut p, m0.start).unwrap();
        let mut w = mkv::Walker::new(&m, t);
        let mut got = Vec::new();
        while let Some(fr) = w.read(&mut p, &m, &mut b).unwrap() {
            got.push((fr.time, std::mem::take(&mut b)));
        }
        assert_eq!(got, want);
        // the control: the same reader over the pipe without the live rule runs past the end and fails
        let mut p = Pipe::new(Trickle(Cursor::new(f.clone()), 7), None);
        let mut m = mkv::read_live(&mut p, m0.start).unwrap();
        m.live = false;
        let mut w = mkv::Walker::new(&m, t);
        let mut err = None;
        while err.is_none() {
            match w.read(&mut p, &m, &mut b) {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(e) => err = Some(e),
            }
        }
        assert!(err.is_some(), "a non-live read of a pipe ended cleanly");
    }

    #[test]
    fn ffprobe_flat_output_is_read() {
        let text = "streams.stream.0.index=0\nstreams.stream.0.codec_name=\"mpeg2video\"\nstreams.stream.0.codec_type=\"video\"\n\
streams.stream.0.width=720\nstreams.stream.0.height=576\nstreams.stream.0.pix_fmt=\"yuv420p\"\nstreams.stream.0.field_order=\"tt\"\n\
streams.stream.0.r_frame_rate=\"25/1\"\nstreams.stream.0.avg_frame_rate=\"60000/1\"\nstreams.stream.0.disposition.attached_pic=0\n\
streams.stream.1.index=1\nstreams.stream.1.codec_type=\"audio\"\nstreams.stream.1.codec_name=\"mp2\"\nstreams.stream.1.sample_rate=\"48000\"\n\
streams.stream.1.channels=2\nstreams.stream.1.tags.language=\"fra\"\nstreams.stream.2.index=2\nstreams.stream.2.codec_type=\"video\"\n\
streams.stream.2.codec_name=\"mjpeg\"\nstreams.stream.2.disposition.attached_pic=1\nchapters.chapter.0.start_time=\"1.000000\"\n\
chapters.chapter.0.end_time=\"5.000000\"\nchapters.chapter.0.tags.title=\"One \\\"quoted\\\"\"\nformat.format_name=\"mpeg\"\n\
format.start_time=\"0.534667\"\nformat.duration=\"20.005333\"\nformat.tags.title=\"A title\"\n\
streams.stream.0.sample_aspect_ratio=\"64:45\"\nstreams.stream.2.sample_aspect_ratio=\"0:1\"\n";
        let p = parse_flat(text);
        assert_eq!((p.format.as_str(), p.start, p.duration, p.title.as_str()), ("mpeg", 0.534667, 20.005333, "A title"));
        assert_eq!(p.streams.len(), 3);
        let v = &p.streams[0];
        assert!(v.interlaced() && !v.deep());
        // DV's average rate is not a frame rate: the stream's own is taken
        assert_eq!(v.fps, 25.0);
        assert_eq!((p.streams[1].rate, p.streams[1].channels, p.streams[1].language.as_str()), (48000, 2, "fra"));
        // a cover picture is not a video
        assert_eq!(p.videos().count(), 1);
        assert_eq!(p.chapters, vec![(1.0, 5.0, "One \"quoted\"".to_string())]);
        let m = media_of(&p);
        assert_eq!(m.container, "MPEG-PS");
        assert_eq!(m.tracks.iter().filter(|t| t.playable && t.ffmpeg).count(), 2);
        // the shape FFmpeg shows the pictures at: a PAL DVD's 64:45 is 1024 x 576; "0:1" says none
        assert_eq!((v.sar, p.streams[2].sar), (Some((64, 45)), None));
        assert_eq!((m.tracks[0].sar, m.tracks[0].display()), ((64, 45), (1024, 576)));
        assert_eq!((ratio("N/A"), ratio("4:3"), ratio("1:0")), (None, Some((4, 3)), None));
        // chapters count from the file's start
        assert!((m.chapters[0].start - (1.0 - 0.534667)).abs() < 1e-9);
    }

    #[test]
    fn deep_pixel_formats_are_told_from_8_bit_ones() {
        let deep = |p: &str| Stream { pix_fmt: p.into(), ..Default::default() }.deep();
        for p in ["yuv420p10le", "yuv422p10le", "yuv444p12le", "p010le", "gray16le", "yuv420p16be", "x2rgb10le"] {
            assert!(deep(p), "{p}");
        }
        for p in ["yuv420p", "yuvj420p", "yuv422p", "nv12", "rgb24", "gray", "yuva420p", "pal8"] {
            assert!(!deep(p), "{p}");
        }
    }

    #[test]
    fn showinfo_lines_give_each_picture_its_time_and_colour() {
        let s = Shown::default();
        let lines = [
            "[info] Stream mapping:",
            "[Parsed_showinfo_2 @ 000001dd9881e680] [info] config in time_base: 1/180000, frame_rate: 25/1",
            "[Parsed_showinfo_2 @ 000001dd9881e680] [info] config out time_base: 0/0, frame_rate: 0/0",
            "[Parsed_showinfo_2 @ 000001dd9881e680] [info] n:   0 pts: 637200 pts_time:3.54    duration:   7200 fmt:yuv420p",
            "[Parsed_showinfo_2 @ 000001dd9881e680] [info]   side data - AVPanScan: (24 bytes)",
            "[Parsed_showinfo_2 @ 000001dd9881e680] [info] color_range:tv color_space:bt470bg color_primaries:unknown",
            "[mpeg2video @ 000001dd9881e000] [error] ac-tex damaged at 12 3",
            "[Parsed_showinfo_2 @ 000001dd9881e680] [info] n:   1 pts:NOPTS pts_time:NOPTS",
        ];
        let kept: Vec<bool> = lines.iter().map(|l| s.line(l)).collect();
        // showinfo's lines are taken, the others (an error among them) are not
        assert_eq!(kept, [false, true, true, true, true, true, false, true]);
        assert_eq!(error_line(lines[6]).as_deref(), Some("[mpeg2video @ 000001dd9881e000] ac-tex damaged at 12 3"));
        assert_eq!((error_line(lines[0]), error_line(lines[3])), (None, None));
        let w = std::time::Duration::from_millis(10);
        let (p, tb) = s.next(w).unwrap();
        assert_eq!((p.pts, p.range.as_str(), p.space.as_str(), tb), (Some(637200), "tv", "bt470bg", (1, 180000)));
        assert_eq!(ns_of(637200, tb), 3_540_000_000);
        // the second picture's lines are not complete (no colour line yet): it waits, then comes at the end
        assert!(s.next(w).is_none());
        s.end();
        assert_eq!(s.next(w).map(|x| x.0.pts), Some(None));
        // the control: after the end, nothing more
        assert!(s.next(w).is_none());
        // a picture told before its time base is not given out without it
        let t = Shown::default();
        t.line("[Parsed_showinfo_0 @ 0] [info] n:   0 pts: 5 pts_time:0");
        t.end();
        assert!(t.next(w).is_none());
    }

    #[test]
    fn y4m_headers_are_read() {
        let h = Y4mHeader::parse("YUV4MPEG2 W1920 H1080 F30:1 Ip A1:1 C420mpeg2 XYSCSS=420MPEG2 XCOLORRANGE=LIMITED").unwrap();
        assert_eq!((h.width, h.height, h.sar, h.deep()), (1920, 1080, Some((1, 1)), Some(false)));
        let h = Y4mHeader::parse("YUV4MPEG2 W720 H576 F25:1 Ip A64:45 C420p10 XYSCSS=420P10").unwrap();
        assert_eq!((h.sar, h.deep()), (Some((64, 45)), Some(true)));
        // no C: 4:2:0 (YUV4MPEG's own default); A0:0 is an unknown shape
        let h = Y4mHeader::parse("YUV4MPEG2 W2 H2 A0:0").unwrap();
        assert_eq!((h.sar, h.deep()), (None, Some(false)));
        // the controls: other layouts are not 4:2:0, a bad size or another stream is refused
        assert_eq!(Y4mHeader::parse("YUV4MPEG2 W2 H2 C422").unwrap().deep(), None);
        assert!(Y4mHeader::parse("YUV4MPEG2 W0 H2").is_err());
        assert!(Y4mHeader::parse("YUV4MPEG2 W99999 H2").is_err());
        assert!(Y4mHeader::parse("\x1aE\u{df}\u{a3} W2 H2").is_err());
        let mut r = Cursor::new(b"FRAME\nab".to_vec());
        assert_eq!(read_line(&mut r, 64).unwrap().as_deref(), Some("FRAME"));
        assert!(read_line(&mut r, 64).is_err(), "a line cut off by the end");
        assert_eq!(read_line(&mut Cursor::new(Vec::new()), 64).unwrap(), None);
        assert!(read_line(&mut Cursor::new(vec![b'x'; 100]), 64).is_err(), "a line too long");
    }

    #[test]
    fn video_commands_ask_for_planar_420_and_its_times() {
        let probe = Arc::new(Probe::default());
        let stream = Stream { index: 3, ..Default::default() };
        let mut v = VideoPipe {
            path: PathBuf::from(r"C:\v\a.mkv"),
            exe: PathBuf::new(),
            probe,
            stream,
            width: 0,
            height: 0,
            p010: false,
            deinterlace: true,
            threads: 2,
            frame: 0.04,
            matrix: None,
            full_range: None,
            transfer: None,
            sar: None,
            pipe: None,
            shown: None,
            last: None,
            pending: None,
            at: 0.0,
            fresh: false,
            first: 0.0,
            starts: 0,
            early: 0.0,
            passed: 0,
        };
        let c = v.command(1.5).join(" ");
        assert!(c.contains("-filter_complex [0:3]bwdif=mode=send_frame:parity=auto:deint=interlaced,format=yuv420p,sidedata=mode=delete,showinfo=checksum=0[v]"), "{c}");
        assert!(c.contains("-map [v] -fps_mode passthrough -enc_time_base:v demux -c:v wrapped_avframe -strict -1 -f yuv4mpegpipe -"), "{c}");
        assert!(c.contains("-loglevel level+info") && c.contains("-ss 1.500000 -copyts -protocol_whitelist file -i"), "{c}");
        v.p010 = true;
        v.deinterlace = false;
        let c = v.command(0.0).join(" ");
        assert!(c.contains("[0:3]format=yuv420p10le,sidedata=mode=delete,showinfo=checksum=0[v]") && !c.contains("-ss"), "{c}");
    }

    #[test]
    fn threads_keep_each_under_a_share_of_a_core() {
        let st = |codec: &str, w: u32, h: u32, fps: f64, field: &str| threads_for(&Stream { codec: codec.into(), width: w, height: h, fps, field_order: field.into(), ..Default::default() });
        assert_eq!((st("mpeg4", 1920, 1080, 30.0, ""), st("mpeg4", 3840, 2160, 30.0, ""), st("mpeg4", 3840, 2160, 60.0, "")), (1, 1, 2));
        assert_eq!((st("prores", 1920, 1080, 30.0, ""), st("prores", 1920, 1080, 60.0, ""), st("prores", 3840, 2160, 30.0, "")), (1, 2, 3));
        assert_eq!((st("mpeg2video", 1920, 1080, 29.97, "tt"), st("prores", 7680, 4320, 60.0, ""), st("mpeg4", 0, 0, 0.0, "")), (1, 8, 1));
    }

    #[test]
    fn picture_pipes_hold_a_picture() {
        assert_eq!(picture_pipe(0), 1 << 20);
        assert_eq!(picture_pipe(picture_size(1920, 1080, false)), 4 << 20);
        assert_eq!(picture_pipe(picture_size(1920, 1080, true)), 8 << 20);
        assert_eq!(picture_pipe(picture_size(3840, 2160, false)), 16 << 20);
        assert_eq!(picture_pipe(picture_size(7680, 4320, true)), 16 << 20);
    }

    #[test]
    fn picture_sizes_round_chroma_up() {
        assert_eq!(picture_size(1920, 1080, false), 1920 * 1080 * 3 / 2);
        assert_eq!(picture_size(1920, 1080, true), 1920 * 1080 * 3);
        assert_eq!(picture_size(5, 3, false), 15 + 2 * 3 * 2);
    }
}
