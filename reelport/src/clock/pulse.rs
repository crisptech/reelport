//! The sound device on Linux: PulseAudio's own protocol over its socket, which PipeWire answers too. Only what a player
//! needs of it: one stream of floats in the output's own rate, held back until it is started. The protocol itself (the
//! connection, the values) serves the microphones too (capture/mic/pulse.rs).
//!
//! A message is five big-endian numbers (length, stream or !0 for a command, place in the stream twice, flags) and then
//! the sound or the command; a command's values each have a letter before them that says their type.

use super::{Device, Format, BUFFER_MS};
use std::collections::{HashMap, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// The version of the protocol spoken (PulseAudio 0.9.15 of 2009; servers go on taking it).
const VERSION: u32 = 15;
pub(crate) const NONE: u32 = !0;
pub(crate) const ANSWER: Duration = Duration::from_secs(3);

pub(crate) mod command {
    pub const DELETE_RECORD_STREAM: u32 = 6;
    pub const GET_SOURCE_INFO: u32 = 23;
    pub const GET_SOURCE_INFO_LIST: u32 = 24;
    pub const GET_RECORD_LATENCY: u32 = 57;
    pub const RECORD_STREAM_KILLED: u32 = 65;
    pub const ERROR: u32 = 0;
    pub const REPLY: u32 = 2;
    pub const CREATE_PLAYBACK_STREAM: u32 = 3;
    pub const DELETE_PLAYBACK_STREAM: u32 = 4;
    pub const CREATE_RECORD_STREAM: u32 = 5;
    pub const AUTH: u32 = 8;
    pub const SET_CLIENT_NAME: u32 = 9;
    pub const GET_PLAYBACK_LATENCY: u32 = 14;
    pub const GET_SERVER_INFO: u32 = 20;
    pub const GET_SINK_INFO: u32 = 21;
    pub const GET_SINK_INFO_LIST: u32 = 22;
    pub const CORK_PLAYBACK_STREAM: u32 = 41;
    pub const FLUSH_PLAYBACK_STREAM: u32 = 42;
    pub const PLAYBACK_STREAM_KILLED: u32 = 64;
}

// ---- values -----------------------------------------------------------------------------------------------------------

/// A command being written.
pub(crate) struct Say(pub(crate) Vec<u8>);

impl Say {
    pub(crate) fn new(command: u32, tag: u32) -> Say {
        Say(Vec::new()).number(command).number(tag)
    }

    pub(crate) fn raw(mut self, letter: u8, v: &[u8]) -> Say {
        self.0.push(letter);
        self.0.extend_from_slice(v);
        self
    }

    pub(crate) fn number(self, v: u32) -> Say {
        self.raw(b'L', &v.to_be_bytes())
    }

    pub(crate) fn yes(self, v: bool) -> Say {
        self.raw(if v { b'1' } else { b'0' }, &[])
    }

    pub(crate) fn no(mut self, times: usize) -> Say {
        self.0.resize(self.0.len() + times, b'0');
        self
    }

    pub(crate) fn text(self, v: Option<&str>) -> Say {
        match v {
            Some(v) => self.raw(b't', v.as_bytes()).raw_end(),
            None => self.raw(b'N', &[]),
        }
    }

    fn raw_end(mut self) -> Say {
        self.0.push(0);
        self
    }

    pub(crate) fn octets(self, v: &[u8]) -> Say {
        let mut s = self.raw(b'x', &(v.len() as u32).to_be_bytes());
        s.0.extend_from_slice(v);
        s
    }

    /// Floats at this rate, and which speaker each channel is.
    pub(crate) fn sound(self, f: &Format) -> Say {
        let mut s = self.raw(b'a', &[5, f.channels as u8]);
        s.0.extend(f.rate.to_be_bytes());
        let places = places(f.mask, f.channels);
        s.raw(b'm', &[places.len() as u8]).then(&places)
    }

    fn then(mut self, v: &[u8]) -> Say {
        self.0.extend_from_slice(v);
        self
    }

    pub(crate) fn properties(self, all: &[(&str, &str)]) -> Say {
        let mut s = self.raw(b'P', &[]);
        for (k, v) in all {
            let v = [v.as_bytes(), &[0]].concat();
            s = s.text(Some(k)).number(v.len() as u32).octets(&v);
        }
        s.text(None)
    }
}

/// An answer being read. None anywhere: it isn't what was asked for.
pub(crate) struct Heard<'a>(pub(crate) &'a [u8]);

impl<'a> Heard<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (a, b) = self.0.split_at_checked(n)?;
        self.0 = b;
        Some(a)
    }

    fn letter(&mut self, l: u8) -> Option<()> {
        (self.take(1)? == [l]).then_some(())
    }

    fn u32_raw(&mut self) -> Option<u32> {
        Some(u32::from_be_bytes(self.take(4)?.try_into().ok()?))
    }

    pub(crate) fn number(&mut self) -> Option<u32> {
        self.letter(b'L')?;
        self.u32_raw()
    }

    /// A long number, a signed one or a time in microseconds.
    pub(crate) fn long(&mut self, letter: u8) -> Option<i64> {
        self.letter(letter)?;
        Some(i64::from_be_bytes(self.take(8)?.try_into().ok()?))
    }

    pub(crate) fn yes(&mut self) -> Option<bool> {
        match self.take(1)?[0] {
            b'1' => Some(true),
            b'0' => Some(false),
            _ => None,
        }
    }

    pub(crate) fn text(&mut self) -> Option<String> {
        match self.take(1)?[0] {
            b't' => {
                let n = self.0.iter().position(|&b| b == 0)?;
                let s = String::from_utf8_lossy(&self.0[..n]).into_owned();
                self.take(n + 1)?;
                Some(s)
            }
            b'N' => Some(String::new()),
            _ => None,
        }
    }

    /// Channels and rate.
    pub(crate) fn sample_spec(&mut self) -> Option<(u32, u32)> {
        self.letter(b'a')?;
        let channels = self.take(2)?[1] as u32;
        Some((channels, self.u32_raw()?))
    }

    pub(crate) fn places(&mut self) -> Option<&'a [u8]> {
        self.letter(b'm')?;
        let n = self.take(1)?[0] as usize;
        self.take(n)
    }

    /// Something that isn't needed.
    pub(crate) fn skip(&mut self) -> Option<()> {
        let n = match self.take(1)?[0] {
            b'L' | b'V' => 4,
            b'R' | b'r' | b'U' | b'T' => 8,
            b'B' => 1,
            b'1' | b'0' | b'N' => 0,
            b't' => self.0.iter().position(|&b| b == 0)? + 1,
            b'a' => 6,
            b'm' => self.0.first().copied()? as usize + 1,
            b'v' => self.0.first().copied()? as usize * 4 + 1,
            b'x' => self.u32_raw()? as usize,
            b'P' => {
                while !self.text()?.is_empty() {
                    self.number()?;
                    // a value is octets: nothing that nests again (a damaged reply must not run the stack out)
                    (self.0.first() == Some(&b'x')).then_some(())?;
                    self.skip()?;
                }
                0
            }
            _ => return None,
        };
        self.take(n).map(|_| ())
    }
}

/// PulseAudio's number for each of the bits of a WAVE channel mask, in their order.
const PLACES: [u8; 18] = [1, 2, 3, 7, 5, 6, 8, 9, 4, 10, 11, 44, 45, 47, 46, 48, 50, 49];

fn places(mask: u32, channels: u32) -> Vec<u8> {
    if channels == 1 {
        return vec![0];
    }
    let mut out: Vec<u8> = (0..18).filter(|b| mask >> b & 1 == 1).map(|b| PLACES[b]).collect();
    // channels with no place of their own
    (0..).take((channels as usize).saturating_sub(out.len())).for_each(|i| out.push(12 + i));
    out.truncate(channels as usize);
    out
}

pub(crate) fn mask(places: &[u8]) -> u32 {
    let m: u32 = places.iter().filter_map(|p| PLACES.iter().position(|x| x == p)).fold(0, |m, b| m | 1 << b);
    if m.count_ones() == places.len() as u32 { m } else { crate::sound::flac::default_mask(places.len() as u32) }
}

// ---- the connection ---------------------------------------------------------------------------------------------------

/// Where the server may listen: PULSE_SERVER, else the usual places.
pub(crate) fn addresses() -> Vec<PathBuf> {
    let env = |n: &str| std::env::var_os(n).filter(|v| !v.is_empty());
    if let Some(s) = env("PULSE_SERVER") {
        // several may be named, each for one machine ({machine id}) or a network address (not spoken here)
        return s.to_string_lossy().split_whitespace().map(|a| a.rsplit('}').next().unwrap_or(a)).filter_map(|a| a.strip_prefix("unix:").or(a.starts_with('/').then_some(a))).map(PathBuf::from).collect();
    }
    let mut out = Vec::new();
    out.extend(env("PULSE_RUNTIME_PATH").map(|d| PathBuf::from(d).join("native")));
    out.extend(env("XDG_RUNTIME_DIR").map(|d| PathBuf::from(d).join("pulse/native")));
    if let Ok(own) = std::fs::metadata("/proc/self") {
        out.push(format!("/run/user/{}/pulse/native", std::os::unix::fs::MetadataExt::uid(&own)).into());
    }
    out.push("/var/run/pulse/native".into());
    out
}

/// The 256 octets that say who asks (all 0 where there are none: the server knows its own user by the socket).
fn cookie() -> Vec<u8> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let named = std::env::var_os("PULSE_COOKIE").map(PathBuf::from);
    let read = |p: PathBuf| std::fs::read(p).ok().filter(|c| c.len() == 256);
    named.into_iter().chain([home.join(".config/pulse/cookie"), home.join(".pulse-cookie")]).find_map(read).unwrap_or(vec![0; 256])
}

type Answer = Result<Vec<u8>, String>;

#[derive(Default)]
struct Waiting {
    /// Answers by the number their question had; None: still to come.
    answers: HashMap<u32, Option<Answer>>,
    next: u32,
    dead: bool,
}

pub(crate) struct Server {
    out: Mutex<UnixStream>,
    waiting: Mutex<Waiting>,
    came: Condvar,
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the reader hands on: a command that isn't an answer, or sound recorded.
pub(crate) enum Event<'a> {
    Command(u32, Heard<'a>),
    Sound(&'a [u8]),
}

impl Server {
    /// Connects and says who is there; `each` gets what comes unasked, on the reader's thread, and (every `beat` at
    /// least) a call to do its own work.
    pub(crate) fn connect(each: impl FnMut(&Server, Option<Event>) + Send + 'static, beat: Duration) -> Result<Arc<Server>, String> {
        Server::connect_at(&addresses(), each, beat)
    }

    /// `connect` to the first of these sockets that answers.
    pub(crate) fn connect_at(list: &[PathBuf], mut each: impl FnMut(&Server, Option<Event>) + Send + 'static, beat: Duration) -> Result<Arc<Server>, String> {
        let socket = list.iter().find_map(|a| UnixStream::connect(a).ok()).ok_or("no sound server (PulseAudio or PipeWire) answers")?;
        let bad = |e: std::io::Error| format!("the sound server's socket: {e}");
        socket.set_write_timeout(Some(ANSWER)).map_err(bad)?;
        let mut read = socket.try_clone().map_err(bad)?;
        read.set_read_timeout(Some(beat)).map_err(bad)?;
        let server = Arc::new(Server { out: Mutex::new(socket), waiting: Mutex::default(), came: Condvar::new() });
        let weak = Arc::downgrade(&server);
        let reader = move || {
            let (mut have, mut piece) = (Vec::new(), vec![0u8; 65536]);
            loop {
                let n = match read.read(&mut piece) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => 0,
                    Err(_) => break,
                };
                let Some(server) = weak.upgrade() else { return };
                have.extend_from_slice(&piece[..n]);
                let mut at = 0;
                while let Some(head) = have.get(at..at + 20) {
                    let word = |i: usize| u32::from_be_bytes([head[i], head[i + 1], head[i + 2], head[i + 3]]);
                    let (len, stream) = (word(0) as usize, word(4));
                    if len > 1 << 24 {
                        return server.die();
                    }
                    let Some(body) = have.get(at + 20..at + 20 + len) else { break };
                    at += 20 + len;
                    if stream != NONE {
                        each(&server, Some(Event::Sound(body)));
                        continue;
                    }
                    let mut h = Heard(body);
                    let (Some(command), Some(tag)) = (h.number(), h.number()) else { return server.die() };
                    match command {
                        command::REPLY => server.answer(tag, Ok(h.0.to_vec())),
                        command::ERROR => server.answer(tag, Err(match h.number() {
                            Some(1) => "access denied".into(),
                            n => format!("error {}", n.unwrap_or(0)),
                        })),
                        _ => each(&server, Some(Event::Command(command, h))),
                    }
                }
                have.drain(..at);
                each(&server, None);
            }
            if let Some(server) = weak.upgrade() {
                server.die();
            }
        };
        std::thread::Builder::new().name("reelport-pulse".into()).spawn(reader).map_err(bad)?;
        server.ask(|t| Say::new(command::AUTH, t).number(VERSION).octets(&cookie()))?;
        server.ask(|t| Say::new(command::SET_CLIENT_NAME, t).properties(&[("application.name", "reelport"), ("media.role", "video")]))?;
        Ok(server)
    }

    fn die(&self) {
        lock(&self.waiting).dead = true;
        self.came.notify_all();
    }

    pub(crate) fn dead(&self) -> bool {
        lock(&self.waiting).dead
    }

    fn answer(&self, tag: u32, a: Answer) {
        if let Some(slot) = lock(&self.waiting).answers.get_mut(&tag) {
            *slot = Some(a);
            self.came.notify_all();
        }
    }

    pub(crate) fn send(&self, stream: u32, body: &[u8]) -> bool {
        let head = [body.len() as u32, stream, 0, 0, 0].map(u32::to_be_bytes);
        let sent = lock(&self.out).write_all(&[head.as_flattened(), body].concat()).is_ok();
        if !sent {
            self.die();
        }
        sent
    }

    /// Sends a command; its number.
    pub(crate) fn tell(&self, wanted: bool, make: impl FnOnce(u32) -> Say) -> u32 {
        let tag = {
            let mut w = lock(&self.waiting);
            w.next += 1;
            let tag = w.next;
            if wanted {
                w.answers.insert(tag, None);
            }
            tag
        };
        self.send(NONE, &make(tag).0);
        tag
    }

    pub(crate) fn ask(&self, make: impl FnOnce(u32) -> Say) -> Answer {
        let tag = self.tell(true, make);
        let end = Instant::now() + ANSWER;
        let mut w = lock(&self.waiting);
        loop {
            if w.answers.get(&tag).is_some_and(|a| a.is_some()) {
                return w.answers.remove(&tag).flatten().unwrap().map_err(|e| format!("the sound server: {e}"));
            }
            let left = end.saturating_duration_since(Instant::now());
            if w.dead || left.is_zero() {
                w.answers.remove(&tag);
                return Err("the sound server doesn't answer".into());
            }
            w = self.came.wait_timeout(w, left).unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// The answer to a question asked with `tell`, if it is here.
    pub(crate) fn answered(&self, tag: u32) -> Option<Answer> {
        let mut w = lock(&self.waiting);
        let here = w.answers.get(&tag).is_none_or(|a| a.is_some());
        here.then(|| w.answers.remove(&tag).flatten()).flatten()
    }
}

/// An output as the server describes it.
struct Sink {
    name: String,
    title: String,
    format: Format,
    monitor: String,
}

fn sink(h: &mut Heard) -> Option<Sink> {
    h.number()?;
    let (name, title) = (h.text()?, h.text()?);
    let (channels, rate) = h.sample_spec()?;
    let mask = mask(h.places()?);
    h.number()?;
    h.skip()?; // volume
    h.yes()?;
    h.number()?;
    let monitor = h.text()?;
    // latency, driver, flags, properties, latency asked for, base volume, state, volume steps, card
    (0..9).try_for_each(|_| h.skip())?;
    Some(Sink { name, title, format: Format { rate, channels, mask, float: true, bits: 32 }, monitor })
}

pub(crate) const STRANGE: &str = "the sound server's answer isn't understood";

fn default_sink(s: &Server) -> Result<String, String> {
    let a = s.ask(|t| Say::new(command::GET_SERVER_INFO, t))?;
    let mut h = Heard(&a);
    (0..5).try_for_each(|_| h.skip()).and_then(|_| h.text()).filter(|n| !n.is_empty()).ok_or("no default sound output".into())
}

fn sink_named(s: &Server, name: Option<&str>) -> Result<Sink, String> {
    let name = match name {
        Some(n) => n.to_string(),
        None => default_sink(s)?,
    };
    let a = s.ask(|t| Say::new(command::GET_SINK_INFO, t).number(NONE).text(Some(&name))).map_err(|e| format!("no such sound output: {name} ({e})"))?;
    let sink = sink(&mut Heard(&a)).ok_or(STRANGE)?;
    let f = sink.format;
    ((1..=32).contains(&f.channels) && (8000..=768_000).contains(&f.rate)).then_some(sink).ok_or(STRANGE.into())
}

/// The sound outputs, in the server's order.
pub fn devices() -> Result<Vec<Device>, String> {
    let s = Server::connect(|_, _| {}, ANSWER)?;
    let default = default_sink(&s).unwrap_or_default();
    let a = s.ask(|t| Say::new(command::GET_SINK_INFO_LIST, t))?;
    s.close();
    let (mut h, mut out) = (Heard(&a), Vec::new());
    while !h.0.is_empty() && out.len() < 64 {
        let k = sink(&mut h).ok_or(STRANGE)?;
        out.push(Device { default: k.name == default, name: if k.title.is_empty() { k.name.clone() } else { k.title }, id: k.name });
    }
    Ok(out)
}

impl Server {
    /// Hangs up, which ends the reader.
    pub(crate) fn close(&self) {
        let _ = lock(&self.out).shutdown(std::net::Shutdown::Both);
    }
}

// ---- playing ----------------------------------------------------------------------------------------------------------

/// How far (seconds) the sound may be from where it was expected and still be taken as a delay said wrongly.
const SLIP: f64 = 0.3;
/// How long after a start (seconds) the clock has settled.
const SETTLED: f64 = 0.5;

/// Where the stream is, as last heard. Frames are counted from the last reset.
struct Place {
    running: bool,
    written: u64,
    /// The server's count of octets at the last reset.
    zero: i64,
    /// Frames taken out of the buffer and frames heard, at `at`; None: nothing heard since the last start or reset.
    known: Option<(f64, f64, Instant)>,
    /// The question on its way, when it was asked, and when to ask next.
    asked: Option<(u32, Instant)>,
    ask_at: Instant,
    quick: u32,
    latency: f64,
    /// The latest place given out: the clock never goes back.
    told: f64,
    /// The last start, and how far the sound heard was from the time since then in the last answers.
    since: Instant,
    offs: VecDeque<f64>,
}

/// A stream that hasn't played.
fn place() -> Place {
    let now = Instant::now();
    Place { running: false, written: 0, zero: 0, known: None, asked: None, ask_at: now, quick: 0, latency: 0.0, told: 0.0, since: now, offs: VecDeque::new() }
}

struct Shared {
    place: Mutex<Place>,
    rate: f64,
    frame: usize,
    stream: u32,
    /// The output's latency by its description (seconds): some say 0 of the real one until it has sound for a while.
    promised: f64,
}

/// The stream, held back and empty when opened.
pub struct Output {
    server: Arc<Server>,
    shared: Arc<Shared>,
}

impl Shared {
    /// Asks where the stream is when it is time to, and takes in the answer.
    fn beat(&self, s: &Server) {
        let mut p = lock(&self.place);
        if let Some((tag, asked)) = p.asked {
            match s.answered(tag) {
                Some(Ok(a)) => {
                    p.asked = None;
                    self.heard(&mut p, &a, asked);
                }
                Some(Err(_)) => p.asked = None,
                None if asked.elapsed() < ANSWER => return,
                None => p.asked = None,
            }
        }
        let now = Instant::now();
        if p.running && now >= p.ask_at && !s.dead() {
            // often at first: when the sound begins is what the clock hangs on
            p.ask_at = now + Duration::from_millis(if p.quick > 0 { 10 } else { 100 });
            p.quick = p.quick.saturating_sub(1);
            let tag = s.tell(true, |t| self.question(t));
            p.asked = Some((tag, now));
        }
    }

    fn question(&self, tag: u32) -> Say {
        Say::new(command::GET_PLAYBACK_LATENCY, tag).number(self.stream).raw(b'T', &[0; 8])
    }

    fn read(&self, a: &[u8]) -> Option<(f64, i64)> {
        let mut h = Heard(a);
        let sink = h.long(b'U')?;
        (0..5).try_for_each(|_| h.skip())?; // the source's latency, playing, both clocks, what is written
        Some((sink.max(0) as f64 / 1e6, h.long(b'r')?))
    }

    fn heard(&self, p: &mut Place, a: &[u8], asked: Instant) {
        // the answer holds for about the middle of the time it took
        if let Some((sink, read)) = self.read(a) {
            self.take(p, sink, read, asked + asked.elapsed() / 2);
        }
    }

    /// Takes in what the server said at `at`: its output's delay in seconds and its count of octets.
    fn take(&self, p: &mut Place, sink: f64, read: i64, at: Instant) {
        let sink = if sink == 0.0 { self.promised } else { sink };
        p.latency = sink;
        if !p.running {
            return;
        }
        let taken = ((read - p.zero) as f64 / self.frame as f64).clamp(0.0, p.written as f64);
        // how far the sound heard is from the computer's clock, by the middle one of the last answers: a sink that hands
        // sound on in large pieces is wrong about its own delay half the time
        let clock = |t: Instant| t.saturating_duration_since(p.since).as_secs_f64() * self.rate;
        let ran = clock(at);
        if p.offs.len() == 11 {
            p.offs.pop_front();
        }
        p.offs.push_back(taken - sink * self.rate - ran);
        let mut sorted: Vec<f64> = p.offs.iter().copied().collect();
        sorted.sort_by(f64::total_cmp);
        let mut played = sorted[sorted.len() / 2] + ran;
        if let Some((_, was, then)) = p.known.filter(|k| k.1 > 0.0) {
            // and differences are taken in little by little, at most 2 % faster or slower: the pictures follow this, and it
            // is the delay that is said wrongly, not the sound that slipped. At once only at the start, and where the sound
            // stopped or went to another output
            let gone = ran - clock(then);
            let expected = was + gone;
            let off = played - expected;
            if off.abs() < SLIP * self.rate && (off.abs() < 0.03 * self.rate || ran > SETTLED * self.rate) {
                played = expected + (off / 8.0).clamp(-0.02 * gone.abs(), 0.02 * gone.abs());
            }
        }
        p.known = Some((taken, played, at));
    }
}

impl Output {
    /// The stream on the output named `id` (None: the default one) in its own rate and channels, with the frames its
    /// buffer holds.
    pub fn open(id: Option<&str>) -> Result<(Output, Format, u32), String> {
        let place = place();
        // (the format is known once the server is asked)
        let shared: Arc<std::sync::OnceLock<Arc<Shared>>> = Arc::default();
        let held = shared.clone();
        let server = Server::connect(
            move |s, e| {
                let Some(shared) = held.get() else { return };
                match e {
                    None => shared.beat(s),
                    Some(Event::Command(command::PLAYBACK_STREAM_KILLED, _)) => s.die(),
                    _ => {}
                }
            },
            Duration::from_millis(5),
        )?;
        let sink = sink_named(&server, id)?;
        let f = sink.format;
        let frame = f.channels as usize * 4;
        let frames = f.rate * BUFFER_MS / 1000;
        let a = server.ask(|t| {
            // nothing plays before a first frame, and
            // where the sound runs out the count stands still
            let s = Say::new(command::CREATE_PLAYBACK_STREAM, t).sound(&f).number(NONE).text(id).number(NONE).yes(true);
            let s = s.number(frames * frame as u32).number(frame as u32).number(NONE).number(0);
            let s = s.raw(b'v', &[f.channels as u8]).then(&[0, 1, 0, 0].repeat(f.channels as usize));
            // may be remixed, moved to another output, ...; not muted; the output's own delay kept as short as the buffer
            // needs (it would take whole seconds at a time otherwise); its name; the volume the system
            // remembers for it
            s.no(7).no(1).yes(true).properties(&[("media.name", "Sound"), ("media.role", "video")]).no(5)
        });
        let read = |a: &[u8]| {
            let mut h = Heard(a);
            let stream = h.number()?;
            // the stream's other number, what is wanted, four sizes, format, places, the output's number and name, asleep
            (0..11).try_for_each(|_| h.skip())?;
            Some((stream, h.long(b'U')?.clamp(0, 500_000) as f64 / 1e6))
        };
        let (stream, promised) = a.and_then(|a| read(&a).ok_or(STRANGE.into())).inspect_err(|_| server.close())?;
        let of = Arc::new(Shared { place: Mutex::new(place), rate: f.rate as f64, frame, stream, promised });
        let _ = shared.set(of.clone());
        Ok((Output { server, shared: of }, f, frames))
    }

    fn cork(&self, held: bool) {
        self.server.tell(false, |t| Say::new(command::CORK_PLAYBACK_STREAM, t).number(self.shared.stream).yes(held));
    }

    pub fn start(&self) {
        let mut p = lock(&self.shared.place);
        if !p.running {
            self.cork(false);
            let now = Instant::now();
            (p.running, p.known, p.asked, p.quick, p.ask_at, p.since) = (true, None, None, 30, now, now);
            p.offs.clear();
        }
    }

    pub fn stop(&self) {
        let mut p = lock(&self.shared.place);
        if p.running {
            self.cork(true);
            (p.running, p.asked) = (false, None);
        }
    }

    /// Forgets what is written and not played (a stopped stream).
    pub fn reset(&self) {
        let tag = self.server.tell(true, |t| Say::new(command::FLUSH_PLAYBACK_STREAM, t).number(self.shared.stream));
        let now = self.server.ask(|t| self.shared.question(t)).ok().and_then(|a| self.shared.read(&a));
        self.server.answered(tag);
        let mut p = lock(&self.shared.place);
        if let Some((_, read)) = now {
            p.zero = read;
        }
        (p.written, p.known, p.asked, p.told) = (0, None, None, 0.0);
    }

    fn since(&self, p: &Place, then: Instant) -> f64 {
        if p.running { then.elapsed().as_secs_f64() * self.shared.rate } else { 0.0 }
    }

    /// Seconds of sound heard since the last reset.
    pub fn position(&self) -> Option<f64> {
        let mut p = lock(&self.shared.place);
        let heard = p.known.map_or(0.0, |(_, played, at)| played + self.since(&p, at));
        p.told = heard.min(p.written as f64).max(p.told);
        Some(p.told / self.shared.rate)
    }

    /// Frames written that the server hasn't taken out of the buffer.
    pub fn padding(&self) -> Option<u32> {
        if self.server.dead() {
            return None;
        }
        let p = lock(&self.shared.place);
        let taken = p.known.map_or(0.0, |(taken, _, at)| taken + self.since(&p, at));
        Some((p.written as f64 - taken).max(0.0) as u32)
    }

    /// How long sound takes from the buffer to the speaker (seconds).
    pub fn latency(&self) -> f64 {
        lock(&self.shared.place).latency
    }

    /// Hands `n` frames to the server: `fill` writes them where it is told, unless they are all silent.
    pub fn write(&self, n: u32, silent: bool, fill: impl FnOnce(*mut u8)) -> bool {
        let mut data = vec![0u8; n as usize * self.shared.frame];
        if !silent {
            fill(data.as_mut_ptr());
        }
        let sent = data.chunks(32768 / self.shared.frame * self.shared.frame).all(|c| self.server.send(self.shared.stream, c));
        lock(&self.shared.place).written += if sent { n as u64 } else { 0 };
        sent
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        self.server.tell(false, |t| Say::new(command::DELETE_PLAYBACK_STREAM, t).number(self.shared.stream));
        self.server.close();
    }
}

// ---- what the output plays --------------------------------------------------------------------------------------------

/// A capture of what the default output plays (a measuring aid: when sound starts and when clicks come).
pub struct Loopback {
    server: Arc<Server>,
    heard: std::sync::mpsc::Receiver<(f64, Vec<f32>)>,
    pub format: Format,
}

impl Loopback {
    pub fn open() -> Result<Loopback, String> {
        Self::open_on(None)
    }

    /// What the output named `id` plays.
    pub fn open_on(id: Option<&str>) -> Result<Loopback, String> {
        let (tx, heard) = std::sync::mpsc::channel();
        let server = Server::connect(
            move |_, e| {
                if let Some(Event::Sound(b)) = e {
                    let v: Vec<f32> = b.as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
                    let _ = tx.send((crate::sys::qpc_seconds(), v));
                }
            },
            ANSWER,
        )?;
        let sink = sink_named(&server, id)?;
        let f = sink.format;
        server.ask(|t| {
            let s = Say::new(command::CREATE_RECORD_STREAM, t).sound(&f).number(NONE).text(Some(&sink.monitor)).number(NONE).yes(false);
            // pieces of 5 ms
            s.number(f.rate / 200 * f.channels * 4).no(7).no(1).yes(true).properties(&[("media.name", "Loopback")]).number(NONE).no(3)
        })?;
        Ok(Loopback { server, heard, format: f })
    }

    /// Hands every captured packet to `each(seconds of its first frame, interleaved samples)` until `each` returns
    /// false or `seconds` pass.
    pub fn run(&self, seconds: f64, mut each: impl FnMut(f64, &[f32]) -> bool) {
        let end = Instant::now() + Duration::from_secs_f64(seconds);
        while let Ok((at, v)) = self.heard.recv_timeout(end.saturating_duration_since(Instant::now())) {
            let long = v.len() as f64 / self.format.channels as f64 / self.format.rate as f64;
            if !each(at - long, &v) || Instant::now() >= end {
                return;
            }
        }
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        self.server.close();
    }
}

#[cfg(test)]
mod tests {
    use super::super::{AtomicBool, Ordering, Sound};
    use super::*;

    #[test]
    fn channels_have_their_places() {
        assert_eq!(places(3, 2), [1, 2]);
        assert_eq!(places(0x3F, 6), [1, 2, 3, 7, 5, 6]);
        assert_eq!(places(4, 1), [0]);
        assert_eq!(places(3, 4), [1, 2, 12, 13]);
        for (m, n) in [(3, 2), (0x3F, 6), (0x63F, 8)] {
            assert_eq!(mask(&places(m, n)), m);
        }
    }

    /// Runs only where a sound server answers.
    fn server() -> bool {
        let there = addresses().iter().any(|a| UnixStream::connect(a).is_ok());
        if !there {
            eprintln!("no sound server: not tested");
        }
        there
    }

    #[test]
    fn the_outputs_are_listed_and_one_is_the_default() {
        if !server() {
            return;
        }
        let all = devices().unwrap();
        println!("{all:?}");
        assert_eq!(all.iter().filter(|d| d.default).count(), 1);
        let one = all.iter().find(|d| d.default).unwrap();
        assert!(Output::open(Some(&one.id)).is_ok());
        assert!(Output::open(Some("no such output")).err().unwrap().contains("no such sound output"));
    }

    /// A silent output with an exact clock, there while this is.
    struct Silent(Arc<Server>, u32);

    impl Silent {
        fn new() -> Silent {
            let s = Server::connect(|_, _| {}, ANSWER).unwrap();
            let a = s.ask(|t| Say::new(51, t).text(Some("module-null-sink")).text(Some("sink_name=reelport_test rate=48000 channels=2"))).unwrap();
            let n = Heard(&a).number().unwrap();
            Silent(s, n)
        }
    }

    impl Drop for Silent {
        fn drop(&mut self) {
            let _ = self.0.ask(|t| Say::new(52, t).number(self.1));
            self.0.close();
        }
    }

    #[test]
    fn the_clock_of_the_default_output_runs_evenly() {
        if server() {
            plays(None, 0.12, 0.4); // (it may be another computer's, by way of a network)
        }
    }

    /// A clock that asks every 100 ms (every 10 ms at first), the delay said being what `wrong` makes of the right one at
    /// each answer: how far the clock moved in every 5 ms, from half a second on, and how far off it was at the end.
    fn runs(seconds: f64, wrong: impl Fn(u32, f64) -> f64) -> (Vec<f64>, f64) {
        const RATE: f64 = 48000.0;
        const DELAY: f64 = 0.15;
        let s = Shared { place: Mutex::new(place()), rate: RATE, frame: 8, stream: 0, promised: 0.0 };
        let mut p = lock(&s.place);
        let zero = Instant::now();
        (p.running, p.since, p.written) = (true, zero, u64::MAX >> 16);
        let (mut steps, mut last, mut ask, mut n) = (Vec::new(), 0.0, 0.0, 0);
        for k in 1..(seconds * 200.0) as u32 {
            let t = k as f64 * 0.005;
            if t >= ask {
                (ask, n) = (t + if n < 30 { 0.01 } else { 0.1 }, n + 1);
                s.take(&mut p, wrong(n, t), (t * RATE) as i64 * 8, zero + Duration::from_secs_f64(t));
            }
            let (_, played, at) = p.known.unwrap();
            p.told = (played + (t - (at - zero).as_secs_f64()) * RATE).max(p.told);
            if t > 0.5 {
                steps.push(p.told / RATE - last);
            }
            last = p.told / RATE;
        }
        (steps, last - (seconds - 0.005 - DELAY))
    }

    fn unevenness(steps: &[f64]) -> f64 {
        steps.iter().map(|d| (d - 0.005).abs()).fold(0.0, f64::max)
    }

    #[test]
    fn a_delay_said_wrongly_never_stops_the_clock_or_makes_it_jump() {
        // right all along: the control
        let (steps, off) = runs(8.0, |_, _| 0.15);
        assert!(unevenness(&steps) < 1e-6 && off.abs() < 1e-3, "{} {off}", unevenness(&steps));
        // now and then 80 ms too long for a while, as an output that hands sound on in large pieces says it
        let (steps, off) = runs(12.0, |n, _| if n > 45 && n % 40 < 13 { 0.23 } else { 0.15 });
        println!("a second of 80 ms too long: at most {:.2} ms uneven in 5 ms, {:.1} ms off at the end", unevenness(&steps) * 1e3, off * 1e3);
        assert!(unevenness(&steps) < 0.0025, "{}", unevenness(&steps));
        // for good 60 ms longer (sound moved to another output): followed, and within seconds
        let (steps, off) = runs(12.0, |_, t| if t > 2.0 { 0.21 } else { 0.15 });
        println!("60 ms more from 2 s on: at most {:.2} ms uneven, {:.1} ms from the new place", unevenness(&steps) * 1e3, (off + 0.06) * 1e3);
        assert!(unevenness(&steps) < 0.0025 && (off + 0.06).abs() < 0.005, "{} {off}", unevenness(&steps));
        // half a second at once is no slip: taken at once
        let (steps, off) = runs(6.0, |_, t| if t > 2.0 { 0.65 } else { 0.15 });
        assert!((off + 0.5).abs() < 0.005 && unevenness(&steps) <= 0.0051, "{off}");
    }

    #[test]
    fn the_default_outputs_clock_never_stalls_in_five_seconds() {
        if !server() {
            return;
        }
        let s = Sound::open_on(None).unwrap();
        let ch = s.format.channels as usize;
        s.play_from(0.0);
        let start = Instant::now();
        let (mut last, mut then, mut stall, mut jump) = (0.0, Instant::now(), 0.0f64, 0.0f64);
        while start.elapsed().as_secs_f64() < 5.5 {
            let (epoch, free, _) = s.room();
            s.write(epoch, &vec![0.0; free as usize * ch]);
            std::thread::sleep(Duration::from_millis(4));
            let (t, now) = (s.now(), Instant::now());
            let (moved, real) = (t - last, (now - then).as_secs_f64());
            if start.elapsed().as_secs_f64() > 1.0 && moved > 0.0 {
                stall = stall.max(real - moved);
                jump = jump.max(moved - real);
            }
            if moved > 0.0 {
                (last, then) = (t, now);
            }
        }
        println!("the longest stall {:.1} ms, the largest jump {:.1} ms", stall * 1e3, jump * 1e3);
        assert!(stall < 0.01 && jump < 0.01, "{stall} {jump}");
    }

    #[test]
    fn the_clock_follows_the_sound_heard() {
        if server() {
            let _there = Silent::new();
            // with nothing to play, this output is 2 s of silence ahead, which it doesn't take back: another sound first
            let first = Sound::open_on(Some("reelport_test")).unwrap();
            let on = AtomicBool::new(true);
            std::thread::scope(|t| {
                t.spawn(|| {
                    first.play_from(0.0);
                    while on.load(Ordering::Relaxed) {
                        let (epoch, free, _) = first.room();
                        first.write(epoch, &vec![0.0; free as usize * 2]);
                        std::thread::sleep(Duration::from_millis(20));
                    }
                });
                std::thread::sleep(Duration::from_millis(2300));
                let r = std::panic::catch_unwind(|| plays(Some("reelport_test"), 0.01, 0.03));
                on.store(false, Ordering::Relaxed);
                r.unwrap_or_else(|e| std::panic::resume_unwind(e));
            });
        }
    }

    /// A very soft buzz (-66 dB) goes out: the clock runs as fast as the computer's, stands still in a pause and where the
    /// sound runs out, and what is heard is what the clock says is heard.
    fn plays(id: Option<&str>, stray: f64, apart: f64) {
        let tap = Loopback::open_on(id).unwrap();
        let s = Sound::open_on(id).unwrap();
        let ch = s.format.channels as usize;
        let rate = s.rate as f64;
        println!("{:?}, a buffer of {} frames", s.format, s.buffer_frames());
        assert_eq!(s.position(), Some(0.0));
        // the buzz starts 0.25 s into the sound
        let write = |until: f64| {
            let (epoch, free, at) = s.room();
            let n = free.min(((until - at) * rate).max(0.0) as u32) as usize;
            let first = (at * rate).round() as usize;
            let data: Vec<f32> = (first..first + n).flat_map(|i| vec![if i as f64 >= 0.25 * rate && i / 24 % 2 == 0 { 0.0005 } else { 0.0 }; ch]).collect();
            s.write(epoch, &data)
        };
        let begun = std::thread::spawn(move || {
            let mut at = None;
            tap.run(3.0, |t, v| {
                let ch = tap.format.channels as usize;
                at = v.chunks(ch).position(|f| f[0].abs() > 0.0002).map(|i| t + i as f64 / tap.format.rate as f64);
                at.is_none()
            });
            at
        });
        s.play_from(0.0);
        let (mut points, mut last) = (Vec::new(), 0.0);
        let start = crate::sys::qpc_seconds();
        while crate::sys::qpc_seconds() < start + 1.5 {
            write(10.0);
            std::thread::sleep(Duration::from_millis(5));
            let (now, t) = (crate::sys::qpc_seconds(), s.now());
            assert!(t >= last, "the clock went back from {last:.3} to {t:.3}");
            last = t;
            points.push((now, t));
        }
        // the clock against the computer's, once it runs
        let run: Vec<_> = points.iter().filter(|p| p.1 > 0.3).collect();
        let offs: Vec<f64> = run.iter().map(|p| p.0 - p.1).collect();
        let (low, high) = offs.iter().fold((f64::MAX, f64::MIN), |(l, h), &v| (l.min(v), h.max(v)));
        let zero = offs.iter().sum::<f64>() / offs.len() as f64;
        println!("sound began {:.0} ms after the start; the clock strays {:.1} ms in all; latency {:.0} ms", (zero - start) * 1e3, (high - low) * 1e3, s.latency() * 1e3);
        assert!(run.len() > 100 && high - low < stray, "{} points, {:.4}", run.len(), high - low);
        // a pause
        s.pause();
        let held = s.now();
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(s.now(), held);
        s.resume();
        let begun_again = Instant::now();
        while begun_again.elapsed() < Duration::from_millis(500) {
            write(10.0);
            std::thread::sleep(Duration::from_millis(5));
        }
        let (on, real) = (s.now() - held, begun_again.elapsed().as_secs_f64());
        println!("after a pause: {on:.3} s on in {real:.3} s");
        assert!((real - 0.3..real + 0.05 + stray).contains(&on), "{on} in {real}");
        // the sound runs out: the clock stands where it ended
        std::thread::sleep(Duration::from_millis(600));
        let (_, free, end) = s.room();
        assert!((s.now() - end).abs() < 1e-6 && free == s.buffer_frames(), "{} of {end}, {free} free", s.now());
        // a jump
        s.seek(100.0);
        write(200.0);
        std::thread::sleep(Duration::from_millis(400));
        assert!((100.0..100.5).contains(&s.now()), "{}", s.now());
        // when the buzz came out against when the clock says it did (what records the output hears it before its own delay)
        let heard = begun.join().unwrap().expect("the buzz is heard");
        println!("the buzz came {:.0} ms from where the clock has it", (heard - (zero + 0.25)) * 1e3);
        assert!((heard - (zero + 0.25)).abs() < apart, "{heard} {zero}");
    }
}
