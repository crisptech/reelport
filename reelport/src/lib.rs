//! reelport: plays sound and video without FFmpeg. Today: H.264, HEVC, AV1 and VP9 in MP4, Matroska and WebM, decoded
//! on the graphics card (Direct3D 11 video), the pictures staying on the card from the decoder to the screen, shown on the
//! vertical blank against the sound device's clock, which plays the file's sound (WAV, FLAC, Vorbis, Opus; see `sound`)
//! or silence. Sound files (WAV, FLAC, Ogg, and Matroska, WebM or MP4 without video) play without a graphics device.
//!
//! The C interface is in `reelport.h` (sessions, playback, speed, equalizer, volume, sound outputs, tracks,
//! chapters, media info, snapshots, events, the window); `session` implements it, and the Python package in
//! `python/` wraps it. Every call is safe from any thread.
//!
//! `rp_open` (and `rp_quickstart`) return at once. A render thread loads Direct3D 11 and creates the device while a window
//! thread creates and shows the window, a loader thread opens the file and reads its first sample and a sound
//! thread opens the sound device. The render thread then makes the decoder, decodes the first keyframe,
//! makes a flip-model swap chain and presents it, and plays on. The window answers moves, resizes, Space
//! (pause) and Esc (leave full screen, or close) whatever the calling thread is doing; with HOST_INPUT the rest of
//! its input goes to the host as events.
//!
//! With the environment variable REELPORT_TRACE set to a file path, the trace is written there once the first
//! frame is up and again on every later moment.

// what only the Windows half uses (see elsewhere.rs)
#![cfg_attr(not(windows), allow(dead_code))]

#[macro_use]
mod elsewhere;
pub mod av1;
pub mod avi;
pub mod mpeg;
pub mod mpeg2;
pub mod clock;
pub mod compose;
mod cpu3d;
pub mod dash;
pub mod disc;
pub mod deint;
pub mod demux;
mod droptarget;
pub mod dxva;
pub mod ffmpeg;
pub mod flv;
pub mod h264;
pub mod hevc;
#[cfg(any(not(windows), test))]
mod hash;
pub mod hls;
mod light;
pub mod lists;
pub mod look;
pub mod media;
pub mod mkv;
pub mod mp4;
#[cfg(test)]
mod mutate;
#[cfg(test)]
mod conceal_tests;
pub mod near;
pub mod net;
pub mod player;
pub mod radio;
pub mod rtsp;
pub mod capture;
mod render;
pub mod session;
pub mod shape;
pub mod soft;
pub mod subs;
pub mod tslive;
pub mod sound;
mod sys;
mod trace;
#[cfg(any(not(windows), test))]
#[allow(non_snake_case)]
mod waits;
pub mod visual;
pub mod vp9;
pub mod xml;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use sys::*;

/// Options for rp_quickstart's `flags`: 0 for the default path. Most are start-up experiments kept from M1.
pub mod flags {
    /// Control: present black frames instead of the pictures (decoding and timing go on as usual).
    pub const BLACK: u32 = 1;
    /// Create the device only after the window is shown (no overlap).
    pub const SEQUENTIAL: u32 = 2;
    /// Show the window only after the first present (no black window first).
    pub const SHOW_AFTER_PRESENT: u32 = 4;
    /// Device without D3D11_CREATE_DEVICE_VIDEO_SUPPORT (then hardware decoding fails: a control).
    pub const NO_VIDEO_SUPPORT: u32 = 8;
    /// Let the driver use its own worker threads (no SINGLETHREADED | PREVENT_INTERNAL_THREADING_OPTIMIZATIONS,
    /// which are the default since M2: with them off, presents spin-wait for the driver's thread).
    pub const DRIVER_THREADS: u32 = 16;
    /// Ask for feature level 11_0 only (default: 11_1, 11_0).
    pub const LEVEL_11_0: u32 = 32;
    /// Pick the adapter through a DXGI factory first instead of passing none.
    pub const EXPLICIT_ADAPTER: u32 = 64;
    /// rp_stage_open: the stage holds an HDR picture (HLG's numbers in BT.2020's colours). The bit is HIDDEN's, which
    /// means nothing to a stage.
    pub const STAGE_HDR: u32 = 4096;
    /// Draw on the processor instead of the graphics card (cpu3d.rs), as on Mac and Linux always. No window and no
    /// hardware decoding: for HOST_FRAMES and stages that are read back.
    pub const ON_PROCESSOR: u32 = 128;
    /// WS_EX_NOREDIRECTIONBITMAP: no GDI surface for the window, only the swap chain.
    pub const NO_REDIRECTION: u32 = 256;
    /// Create the window only once the device is ready (device first, no overlap).
    pub const WINDOW_AFTER_DEVICE: u32 = 512;
    /// Decode and draw on the Intel graphics adapter (the first adapter with vendor id 0x8086).
    pub const INTEGRATED_GPU: u32 = 1024;
    /// Decode on the processor with reelport's own H.264, VP9, AV1 or HEVC decoder even when the graphics card could
    /// (it is used without this flag when the graphics card cannot decode the stream; for VP9, AV1 and HEVC as the
    /// wiring in player::stream_for orders it).
    pub const SOFTWARE: u32 = 2048;
    /// No window on screen (tests): the window is made but never shown.
    pub const HIDDEN: u32 = 4096;
    /// Start paused (the first picture shown, the sound not started).
    pub const START_PAUSED: u32 = 8192;
    /// Start muted.
    pub const START_MUTED: u32 = 16384;
    /// Take files other processes hand over (rp_handover): a HANDOVER event brings each path.
    pub const ACCEPT_HANDOVER: u32 = 32768;
    /// The host takes the window's input: keys, double-clicks, mouse moves, the wheel, the context menu and
    /// dropped files come as INPUT events; the window still answers Space (pause) and Esc in full screen (leave
    /// it) by itself, and Esc no longer closes it.
    pub const HOST_INPUT: u32 = 65536;
    /// No window: the pictures go to the host as BGRA frames scaled to fit a box it sets (rp_frame_take), each
    /// with its time and a sequence number; an event says when a new one waits (interface version 5).
    pub const HOST_FRAMES: u32 = 131072;
    /// Test switch for the storm test's control: commands queued without holding the lock throughout.
    pub const TEST_SPLIT_COMMANDS: u32 = 1 << 30;
    /// Test switch for the fuzz's control: the render thread panics (a release build ends the process).
    pub const TEST_PANIC: u32 = 1 << 29;
    /// Test switch for the session memory check's control: each session leaves one texture (and so its device)
    /// behind.
    pub const TEST_LEAK_TEXTURE: u32 = 1 << 28;
    /// Test switch for the session memory check: every session makes and frees its own graphics device (the
    /// stage 8 way) instead of taking one kept from a closed session.
    pub const TEST_NO_DEVICE_POOL: u32 = 1 << 27;
    /// Test switch for the 2x dropped-picture check: the stretcher takes the first block of sound after a start
    /// for an onset (the stage 8b way: the first hop plays at 1x and the next one at 3x when playing at 2x).
    pub const TEST_START_ONSET: u32 = 1 << 26;
    /// Test switch for the 4x dropped-picture check: the render loop waits by media time as if at 1x (the stage
    /// 8b way: at 4x it slept four times too long and dropped a third of the pictures).
    pub const TEST_MEDIA_PACING: u32 = 1 << 25;
    /// Test switch for the dropped-picture check: of the pictures due when the render loop wakes, only the newest
    /// is shown (the stage 8b way: a wait for the vertical blank that overran by a refresh dropped a picture).
    pub const TEST_SHOW_NEWEST: u32 = 1 << 24;
    /// Test switch for the dropped-picture check: every 40th wait for the vertical blank waits for one more
    /// (the overrun that, with the stage 8b rule, dropped a picture now and then), so the check does not hang on
    /// how busy the machine is.
    pub const TEST_LATE_WAKE: u32 = 1 << 23;
    /// Test switch for the AVI picture-period check: pictures are a chunk apart (the first stage 9a way: in a
    /// file with a 1/600 s time scale the pictures of a group crowded together and half of them were dropped).
    pub const TEST_AVI_CHUNK_PERIOD: u32 = 1 << 22;
    /// Test switch for the MPEG playback check's control: pictures timed by their decoding times, not their
    /// presentation times (out of order where there are B-pictures: pictures are dropped).
    pub const TEST_MPEG_DTS: u32 = 1 << 21;
    /// Test switch for the superseded-seek check: each picture a seek decodes on its way to its frame (after the
    /// keyframe), and each one the render loop decodes ahead while paused, takes 20 ms longer, so a newer seek
    /// reliably comes while one is on its way (and decoding ahead to a seek given up shows in the time).
    pub const TEST_SLOW_SEEK: u32 = 1 << 20;
    /// Test switch for the display shape check's control: every picture drawn at its stored shape (square pixels),
    /// whatever sample aspect ratio the file gives.
    pub const TEST_SQUARE_PIXELS: u32 = 1 << 19;
    /// Test switch for the MPEG-2 fallback check: the graphics card's MPEG-2 decoder is taken as missing, so FFmpeg
    /// decodes MPEG-2 (as on a card without one).
    pub const TEST_NO_MPEG2_DECODER: u32 = 1 << 18;
    /// Test switch for rp_decode_frames: interlaced MPEG-2 comes as shown (one deinterlaced picture a field, from the
    /// video processor) instead of as decoded (one woven frame).
    pub const TEST_DEINTERLACED_FRAMES: u32 = 1 << 31;
    /// Test switch for the pause-at check: while playing, each picture takes 20 ms longer to decode, so playback falls
    /// behind the clock on any machine. The bit is TEST_DEINTERLACED_FRAMES's, which means nothing to a session.
    pub const TEST_SLOW_PLAY: u32 = 1 << 31;
}

pub enum Command {
    Pause,
    Play,
    Toggle,
    /// To the exact frame (the keyframe before it shown first).
    Seek(f64, Instant),
    /// To the keyframe at or before the time only.
    SeekFast(f64, Instant),
    /// One frame on (1) or back (-1), paused.
    Step(i32),
    /// Paused at the start.
    Stop,
    /// The picture on screen, as BGRA.
    Snapshot(std::sync::mpsc::Sender<Result<Snapshot, String>>),
    /// The picture on show drawn again (its subtitles moved).
    Redraw,
    /// Pause on the first frame at or after this time while playing (None: no such pause). A seek, a step, a
    /// stop or a pause clears it; so does reaching it.
    PauseAt(Option<f64>),
}

impl Command {
    /// A seek, fast seek or stop: the position is set anew, whatever it was.
    pub fn seeks(&self) -> bool {
        matches!(self, Command::Seek(..) | Command::SeekFast(..) | Command::Stop)
    }
}

/// A copy of the picture on screen: `width` x `height` pixels, four octets each (blue, green, red, 255), rows
/// top down with no padding.
pub struct Snapshot {
    pub width: u32,
    pub height: u32,
    pub pts: f64,
    pub bgra: Vec<u8>,
}

/// Requests for the sound thread.
pub enum SoundCmd {
    /// Play this sound track (MP4 track ID, Matroska TrackNumber).
    Track(u64),
    /// Play on this output (an endpoint ID; None: the default output).
    Device(Option<String>),
}

/// Playback numbers for rp_stats.
#[derive(Default)]
pub struct Stats {
    pub shown: u64,
    pub late: u64,
    pub dropped: u64,
    /// Pictures shown on past the time of the one after them (the decoder had not caught up).
    pub held: u64,
    pub decoded: u64,
    pub skipped: u64,
    /// Pictures of a lossy live stream decoded with parts lost on the way, concealed (filled from the nearest picture).
    pub concealed: u64,
    pub order_errors: u64,
    pub position: f64,
    pub shown_pts: f64,
    pub duration: f64,
    pub paused: bool,
    pub ended: bool,
    /// Stopped (paused at the start by a stop) until the next play or seek.
    pub stopped: bool,
    pub seeks: u64,
    /// Seeks a newer one replaced before they landed: left out of a batch of commands, or given up on the way to
    /// their frame.
    pub superseded: u64,
    pub seek_first_ms: f64,
    pub seek_exact_ms: f64,
    pub seek_landed: f64,
    pub decoder: String,
    pub clock: &'static str,
    pub size: (u32, u32),
    /// The size the picture shows at: `size` with the sample aspect ratio applied (width scaled, height kept).
    pub display: (u32, u32),
    /// The sound track and how it is played ("none (why)" when there is none reelport decodes).
    pub sound: String,
    /// The sound output's endpoint ID ("" for the default) and the sound track played (0: the first).
    pub device: String,
    pub sound_track: u64,
    pub speed: f64,
    /// Subtitle overlays drawn, and how often (and how long in all, ms) a picture waited for its overlay.
    pub subs: (u64, u64, f64),
    /// A live stream: how often its sound ran out (the network stalled) and the seconds of silence played for it.
    pub underruns: u64,
    pub starved_seconds: f64,
    /// When the first sound (not silence) was played, ms after the file was asked for (0: not yet).
    pub first_sound_ms: f64,
}

pub(crate) fn json_str(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push(' '),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

impl Stats {
    pub fn json(&self) -> String {
        format!(
            "{{\"shown\":{},\"late\":{},\"dropped\":{},\"held\":{},\"decoded\":{},\"skipped\":{},\"concealed\":{},\"order_errors\":{},\"position\":{:.4},\"shown_pts\":{:.4},\
             \"duration\":{:.4},\"paused\":{},\"ended\":{},\"stopped\":{},\"seeks\":{},\"superseded\":{},\"seek_first_ms\":{:.2},\"seek_exact_ms\":{:.2},\
             \"seek_landed\":{:.4},\"subs_drawn\":{},\"subs_waits\":{},\"subs_wait_ms\":{:.1},\"underruns\":{},\"starved_seconds\":{:.3},\"first_sound_ms\":{:.1},\"width\":{},\"height\":{},\"display_width\":{},\"display_height\":{},\"speed\":{},\"sound_track\":{},\"device\":{},\"decoder\":{},\"clock\":{},\"sound\":{}}}",
            self.shown,
            self.late,
            self.dropped,
            self.held,
            self.decoded,
            self.skipped,
            self.concealed,
            self.order_errors,
            self.position,
            self.shown_pts,
            self.duration,
            self.paused,
            self.ended,
            self.stopped,
            self.seeks,
            self.superseded,
            self.seek_first_ms,
            self.seek_exact_ms,
            self.seek_landed,
            self.subs.0,
            self.subs.1,
            self.subs.2,
            self.underruns,
            self.starved_seconds,
            self.first_sound_ms,
            self.size.0,
            self.size.1,
            self.display.0,
            self.display.1,
            if self.speed > 0.0 { self.speed } else { 1.0 },
            self.sound_track,
            json_str(&self.device),
            json_str(&self.decoder),
            json_str(self.clock),
            json_str(&self.sound),
        )
    }
}

/// One file's playback: what its threads (render, loader, sound) share. A session (`session`) makes a new one
/// for every file it loads; the window outlives it.
pub struct Shared {
    pub trace: trace::Trace,
    pub flags: u32,
    /// A sound file (WAV, FLAC, Ogg): no render thread, the sound thread plays it and answers the commands.
    sound_only: OnceLock<bool>,
    /// Held while the file is probed for rp_media_json and the like: once is enough.
    pub probing: Mutex<()>,
    pub path: PathBuf,
    /// Where playback starts (seconds), and the video and sound tracks asked for (None: the first).
    pub start: f64,
    pub video_choice: Option<u64>,
    pub sound_choice: Option<u64>,
    trace_file: Option<PathBuf>,
    presented: AtomicBool,
    pub win: Arc<session::Win>,
    state: Mutex<State>,
    wake: Condvar,
    /// Set on every state change (a command, a resize, closing): wakes the render thread's waits.
    kick: Event,
    pub stats: Mutex<Stats>,
    /// Speed, equalizer, volume and mute, and a count bumped on every change (the sound thread applies them).
    pub controls: Mutex<sound::Controls>,
    pub controls_gen: AtomicU64,
    /// Why playback stopped for good (the file can't be opened or decoded, the graphics device failed).
    pub error: Mutex<Option<String>>,
    pub events: Arc<session::Events>,
    /// The sound output asked for (an endpoint ID; None: the default).
    pub device: Mutex<Option<String>>,
    pub live: session::Live,
    /// The state last sent as an event (-1: none yet), and whether the tracks and an error were sent.
    pub last_state: AtomicI32,
    pub tracks_sent: AtomicBool,
    pub error_sent: AtomicBool,
    /// Test switch (a control for the storm test): commands are queued with a read-modify-write split over
    /// two lock holds, so commands from several threads can be lost.
    pub split_commands: bool,
    /// Commands queued and taken, for the storm test's count.
    pub queued: AtomicU64,
    pub taken: AtomicU64,
    /// Seeks asked (Seek, SeekFast, Stop: the n-th is seek n), and one more on closing; changed only under the
    /// state lock, so the render thread reads it with the commands it takes. A seek still on its way to its frame
    /// gives up once this moves on (the newer seek decodes from its own keyframe anyway).
    pub asked: AtomicU64,
    /// The sound output being played to (its tap is what the visualizer draws from).
    tap: Mutex<Option<Arc<clock::Sound>>>,
    /// The subtitles shown (none until the host picks some); their thread draws them ahead of the pictures.
    pub subs: Arc<subs::live::Live>,
    /// Set on closing: readers of a web address opened by this playback's threads stop waiting on the network.
    pub net_cancel: Arc<AtomicBool>,
    /// An RTSP camera's credentials for this playback's threads (never kept past it).
    pub credentials: Option<Arc<rtsp::Credentials>>,
    /// When the file was asked for (before its first octets were read).
    pub created: Instant,
    /// A part of a DVD its navigation plays (its end is the navigation's to report, not the file's).
    pub nav: bool,
}

#[derive(Default)]
struct State {
    hwnd: HWND,
    window_done: bool,
    shown: bool,
    device_ready: bool,
    source: Option<Result<player::Source, String>>,
    /// Some(None): there is no sound device (the clock uses the performance counter).
    sound: Option<Option<Arc<clock::Sound>>>,
    /// Bumped when the sound thread hands over another sound device.
    sound_gen: u64,
    commands: Vec<Command>,
    sound_cmds: Vec<SoundCmd>,
    resize: Option<(u32, u32)>,
    closing: bool,
}

/// What a file's playback starts with.
#[derive(Clone, Debug)]
pub struct Start {
    pub path: PathBuf,
    pub flags: u32,
    pub at: f64,
    pub video: Option<u64>,
    pub sound: Option<u64>,
    pub controls: sound::Controls,
    /// The sound output (an endpoint ID; None: the default).
    pub device: Option<String>,
    /// An RTSP camera's user name and password for this playback (rp_set_credentials).
    pub credentials: Option<Arc<rtsp::Credentials>>,
    /// A part of a DVD its navigation plays.
    pub nav: bool,
}

impl Shared {
    pub fn new(win: Arc<session::Win>, events: Arc<session::Events>, start: Start) -> Shared {
        let created = Instant::now();
        // a file only FFmpeg reads is a sound file when it holds sound and no video (a camera's password, if any, for
        // what this thread opens)
        // what this thread opens). An address or a stream is asked on a thread of its playback (`spawn_playback`): the window doesn't
        // wait for a server's answer
        let sound = OnceLock::new();
        if !net::is_url(&start.path) && !hls::is_stream(&start.path) {
            rtsp::set_credentials(start.credentials.clone());
            let _ = sound.set(sound_only(&start.path));
            rtsp::set_credentials(None);
        }
        let c = start.controls;
        if let Some(out) = &win.frames {
            // a file of its own: its seeks count from 1 (the last file's threads are gone)
            out.want(0);
        }
        Shared {
            trace: trace::Trace::new(trace::process_created()),
            flags: start.flags,
            sound_only: sound,
            probing: Mutex::new(()),
            path: start.path,
            start: start.at,
            video_choice: start.video,
            sound_choice: start.sound,
            trace_file: std::env::var_os("REELPORT_TRACE").map(PathBuf::from),
            presented: AtomicBool::new(false),
            win,
            state: Mutex::new(State::default()),
            wake: Condvar::new(),
            kick: Event::new(),
            stats: Mutex::new(Stats { clock: "not started", speed: c.speed, sound_track: start.sound.unwrap_or(0), device: start.device.clone().unwrap_or_default(), ..Default::default() }),
            controls: Mutex::new(c),
            controls_gen: AtomicU64::new(1),
            error: Mutex::new(None),
            events,
            device: Mutex::new(start.device),
            live: session::Live::new(&session::LIVE_PLAYBACKS),
            last_state: AtomicI32::new(-1),
            tracks_sent: AtomicBool::new(false),
            error_sent: AtomicBool::new(false),
            split_commands: start.flags & flags::TEST_SPLIT_COMMANDS != 0,
            queued: AtomicU64::new(0),
            taken: AtomicU64::new(0),
            asked: AtomicU64::new(0),
            tap: Mutex::new(None),
            subs: Arc::new(subs::live::Live::default()),
            net_cancel: Arc::new(AtomicBool::new(false)),
            credentials: start.credentials,
            created,
            nav: start.nav,
        }
    }

    /// The sound output the sound thread now writes to (None: none).
    pub fn set_tap(&self, snd: Option<Arc<clock::Sound>>) {
        if let Ok(mut t) = self.tap.lock() {
            *t = snd;
        }
    }

    /// The sound output being played to, for the visualizer.
    pub fn tap(&self) -> Option<Arc<clock::Sound>> {
        self.tap.lock().ok().and_then(|t| t.clone())
    }

    pub fn mark(&self, name: &str) {
        self.trace.mark(name);
        if self.presented.load(Ordering::Acquire) {
            self.write_trace();
        }
    }

    fn write_trace(&self) {
        if let Some(path) = &self.trace_file {
            let tmp = path.with_extension("part");
            if std::fs::write(&tmp, self.trace.text()).is_ok() {
                let _ = std::fs::rename(&tmp, path);
            }
        }
    }

    /// The first picture (or, for a sound file, the first sound) is out.
    pub fn presented(&self) -> bool {
        self.presented.load(Ordering::Acquire)
    }

    fn update(&self, f: impl FnOnce(&mut State)) {
        if let Ok(mut s) = self.state.lock() {
            f(&mut s);
        }
        self.wake.notify_all();
        self.kick.set();
    }

    /// Waits until `ready` holds or playback is closing; returns the state lock.
    fn wait_for(&self, ready: impl Fn(&State) -> bool) -> std::sync::MutexGuard<'_, State> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !ready(&s) && !s.closing {
            s = self.wake.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        s
    }

    /// Waits up to `d` for playback to close; true once it is closing.
    fn wait_closing(&self, d: Duration) -> bool {
        let s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (s, _) = self.wake.wait_timeout_while(s, d, |s| !s.closing).unwrap_or_else(|e| e.into_inner());
        s.closing
    }

    /// Waits for the graphics device (flags::WINDOW_AFTER_DEVICE); true when playback closed first.
    pub fn wait_device(&self) -> bool {
        self.wait_for(|s| s.device_ready).closing
    }

    /// Commands queued, taken by the playback threads, and waiting.
    pub fn command_counts(&self) -> (u64, u64, u64) {
        let waiting = self.state.lock().map(|s| s.commands.len() as u64).unwrap_or(0);
        (self.queued.load(Ordering::Acquire), self.taken.load(Ordering::Acquire), waiting)
    }

    pub fn closing(&self) -> bool {
        self.state.lock().map(|s| s.closing).unwrap_or(true)
    }

    /// Ends this file's playback threads (the window stays).
    pub fn close(&self) {
        self.net_cancel.store(true, Ordering::Release);
        self.update(|s| {
            s.closing = true;
            // a seek on its way gives up
            self.asked.fetch_add(1, Ordering::AcqRel);
        });
        self.subs.close();
        self.wake_sound();
    }

    /// The window is there (0: it could not be made): the render thread may go on.
    pub fn set_window(&self, hwnd: HWND) {
        let hosted = self.flags & flags::HOST_FRAMES != 0;
        self.update(|s| {
            s.hwnd = hwnd;
            s.window_done = true;
            if hwnd == 0 && !hosted {
                s.closing = true;
            }
        });
    }

    pub fn set_shown(&self) {
        self.update(|s| s.shown = true);
    }

    pub fn resize(&self, w: u32, h: u32) {
        self.update(|s| s.resize = Some((w, h)));
    }

    pub fn command(&self, c: Command) {
        self.queued.fetch_add(1, Ordering::Relaxed);
        let seeks = c.seeks();
        if self.split_commands {
            // the control: read, then write back with the new command, as two lock holds (what came in
            // between is overwritten)
            let mut list = self.state.lock().map(|mut s| std::mem::take(&mut s.commands)).unwrap_or_default();
            std::thread::yield_now();
            list.push(c);
            self.update(|s| {
                s.commands = list;
                self.asked_seek(seeks);
            });
        } else {
            self.update(|s| {
                s.commands.push(c);
                self.asked_seek(seeks);
            });
        }
        self.wake_sound();
    }

    /// Counts a seek just queued (under the state lock): frames for the host drawn for an earlier one are not
    /// handed over from now on.
    fn asked_seek(&self, seeks: bool) {
        if seeks {
            let n = self.asked.fetch_add(1, Ordering::AcqRel) + 1;
            if let Some(out) = &self.win.frames {
                out.want(n);
            }
        }
    }

    pub fn sound_command(&self, c: SoundCmd) {
        self.update(|s| s.sound_cmds.push(c));
        self.wake_sound();
    }

    /// Wakes the sound thread's wait (it waits on the sound device's event while a render thread plays).
    pub fn wake_sound(&self) {
        let snd = self.state.lock().ok().and_then(|s| s.sound.clone().flatten());
        if let Some(snd) = snd {
            snd.wake.set();
        }
    }

    pub fn set_controls(&self, f: impl FnOnce(&mut sound::Controls)) {
        if let Ok(mut c) = self.controls.lock() {
            f(&mut c);
            if let Ok(mut s) = self.stats.lock() {
                s.speed = c.speed;
            }
        }
        self.controls_gen.fetch_add(1, Ordering::AcqRel);
        self.kick.set();
        self.wake_sound();
    }

    pub fn get_controls(&self) -> sound::Controls {
        self.controls.lock().map(|c| *c).unwrap_or_default()
    }

    /// Makes the calling thread one of this playback's: the addresses it opens stop waiting once the playback closes, and
    /// a camera gets its password.
    fn enter(&self) {
        net::set_cancel(Some(self.net_cancel.clone()));
        hls::set_cancel(Some(self.net_cancel.clone()));
        rtsp::set_credentials(self.credentials.clone());
    }

    /// Runs `f` on the host's thread as if on one of this playback's.
    pub fn on_its_behalf<T>(&self, f: impl FnOnce() -> T) -> T {
        struct Leave;
        impl Drop for Leave {
            fn drop(&mut self) {
                net::set_cancel(None);
                hls::set_cancel(None);
                rtsp::set_credentials(None);
            }
        }
        let _leave = Leave;
        self.enter();
        f()
    }

    /// Whether the file plays as sound alone; false until an address's server has said so.
    pub fn sound_only(&self) -> bool {
        self.sound_only.get().copied().unwrap_or(false)
    }

    /// The commands waiting (the render thread takes them, or the sound thread for a sound file).
    fn take_commands(&self) -> Vec<Command> {
        let v = self.state.lock().map(|mut s| std::mem::take(&mut s.commands)).unwrap_or_default();
        self.taken.fetch_add(v.len() as u64, Ordering::Relaxed);
        v
    }

    fn take_sound_commands(&self) -> Vec<SoundCmd> {
        self.state.lock().map(|mut s| std::mem::take(&mut s.sound_cmds)).unwrap_or_default()
    }

    /// Playback failed for good: kept for rp_state and the error event.
    pub fn fail(&self, e: &str) {
        if let Ok(mut x) = self.error.lock() {
            if x.is_none() {
                *x = Some(e.to_string());
            }
        }
        session::publish(self);
    }
}

impl Drop for Shared {
    /// Commands queued and neither taken nor waiting were lost (the storm test's count; nothing can queue one
    /// once the last reference is gone).
    fn drop(&mut self) {
        let waiting = self.state.get_mut().map(|s| s.commands.len() as u64).unwrap_or(0);
        let lost = self.queued.load(Ordering::Acquire).saturating_sub(self.taken.load(Ordering::Acquire) + waiting);
        session::LOST_COMMANDS.fetch_add(lost, Ordering::AcqRel);
    }
}

// ---- render and loader threads -----------------------------------------------------------------------------------
fn render_thread(shared: Arc<Shared>) {
    if let Err(e) = player::run(&shared) {
        shared.mark(&format!("render failed: {e}"));
        shared.fail(&e);
        shared.write_trace();
    }
}

fn loader_thread(shared: Arc<Shared>) {
    // a file reelport can't read goes to FFmpeg here, while the render thread makes the graphics device
    let got = player::open_or_ffmpeg(&shared.path, shared.video_choice, shared.start, &|m| shared.mark(m));
    if let Err(e) = &got {
        shared.mark(&format!("open failed: {e}"));
    }
    shared.update(|s| s.source = Some(got));
}

/// Whether a file plays as sound alone (no graphics device, no window's picture): an HLS stream by its playlists,
/// else by reelport's own reading, then FFmpeg's probe for a file only FFmpeg reads.
fn sound_only(path: &Path) -> bool {
    sound_only_with(path, ffmpeg::sound_only)
}

/// sound_only with FFmpeg's probe given (the tests count its calls). A disc's title or playlist is never asked
/// about: FFmpeg doesn't play one (player::open_or_ffmpeg), and the probe is a whole media probe of the title on the
/// way to its first picture (14g: 9 ms on dvd-ntsc, 26.5 ms on bd-h264).
fn sound_only_with(path: &Path, ffmpeg_probe: impl Fn(&Path) -> bool) -> bool {
    if hls::is_stream(path) {
        return hls::sound_only(path);
    }
    sound::is_sound_file(path) || !disc::is_title_or_playlist(path) && ffmpeg_probe(path)
}

/// Starts a file's playback threads: the sound thread alone for a sound file (no graphics device), else the
/// render thread first (the device is the long pole: the driver loads on its first device in a process), the
/// loader and the sound thread. For an address or a stream a thread asks the server which it is, then starts them.
pub fn spawn_playback(shared: &Arc<Shared>) -> Vec<JoinHandle<()>> {
    if shared.sound_only.get().is_some() {
        return spawn_threads(shared);
    }
    let s = shared.clone();
    session::spawn("reelport-ask", Box::new(move || {
        s.enter();
        // a panic here must not leave the playback without threads: they read the answer again and say what is wrong
        let sound = std::panic::catch_unwind(|| sound_only(&s.path)).unwrap_or(false);
        let _ = s.sound_only.set(sound);
        if s.closing() {
            return;
        }
        if sound {
            s.win.repaint(); // its window is grey, not black
        }
        // whoever waits for this thread waits for those
        for t in spawn_threads(&s) {
            let _ = t.join();
        }
    })).into_iter().collect()
}

fn spawn_threads(shared: &Arc<Shared>) -> Vec<JoinHandle<()>> {
    let mut threads = Vec::new();
    let spawn = session::spawn;
    let enter = || {
        let s = shared.clone();
        move || s.enter()
    };
    if !shared.sound_only() {
        let (s, c) = (shared.clone(), enter());
        threads.extend(spawn("reelport-render", Box::new(move || {
            c();
            render_thread(s)
        })));
        let (s, c) = (shared.clone(), enter());
        threads.extend(spawn("reelport-load", Box::new(move || {
            c();
            loader_thread(s)
        })));
        let (subs, s) = (shared.subs.clone(), shared.clone());
        threads.extend(spawn("reelport-subs", Box::new(move || subs.run(|| s.command(crate::Command::Redraw)))));
    }
    let (s, c) = (shared.clone(), enter());
    threads.extend(spawn("reelport-sound", Box::new(move || {
        c();
        player::sound_thread(s)
    })));
    threads
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ffmpeg_is_never_asked_whether_a_discs_title_or_playlist_is_sound() {
        let asked = std::cell::Cell::new(0);
        let probe = |_: &Path| {
            asked.set(asked.get() + 1);
            false
        };
        let dir = std::env::temp_dir().join(format!("rp-14g-sound-{}", std::process::id()));
        for disc in [
            dir.join("dvd").join("VIDEO_TS").to_string_lossy().into_owned() + "|title=1",
            dir.join("dvd.iso").to_string_lossy().into_owned() + "|title=2",
            disc::dvd::part_path(&dir.join("dvd"), &disc::dvd::PartSpec { dom: disc::nav::Domain::Vmgm, pgcn: 1, first: 1, last: 1 }).to_string_lossy().into_owned(),
            dir.join("bd").join("BDMV").to_string_lossy().into_owned() + "|playlist=0",
        ] {
            assert!(disc::is_title_or_playlist(Path::new(&disc)), "{disc}");
            assert!(!sound_only_with(Path::new(&disc), probe), "{disc}");
            assert_eq!(asked.get(), 0, "FFmpeg asked about {disc}");
        }
        // the control: a file reelport can't read is still asked about, once
        let file = dir.join("film.wmv");
        assert!(!disc::is_title_or_playlist(&file));
        assert!(!sound_only_with(&file, probe));
        assert_eq!(asked.get(), 1);
    }

    #[test]
    fn stats_are_json() {
        let s = Stats { shown: 3, decoder: "a \"b\" \\ c".into(), clock: "x", ..Default::default() };
        let j = s.json();
        assert!(j.starts_with("{\"shown\":3,"));
        assert!(j.contains("\"decoder\":\"a \\\"b\\\" \\\\ c\""));
        assert!(j.ends_with("\"clock\":\"x\",\"sound\":\"\"}"));
        assert!(j.contains("\"held\":0,") && j.contains("\"speed\":1,"), "{j}");
    }
}
