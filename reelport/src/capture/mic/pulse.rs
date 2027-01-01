//! Microphones through PulseAudio's own protocol (which PipeWire answers too), the connection and values of
//! clock/pulse.rs: the server's sources (what an output plays, its monitor, is left out of the list), and a record
//! stream of floats in the source's own rate and channels, read into the same queue of packets as on Windows. Each
//! packet's time is when its first frame was captured, on the clock `qpc_seconds` reads: when it arrived, less its
//! own length and the stream's latency, the middle of the last second's answers to smooth the arrivals out.

#[cfg(test)]
use super::Mic;
use super::{take_packet, Info, Queue, Shared};
use crate::capture::{Error, Kind};
use crate::clock::pulse::{addresses, command, mask, Event, Heard, Say, Server, NONE, STRANGE};
use crate::clock::Format;
use crate::sys::qpc_seconds;
use std::collections::VecDeque;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const ANSWER: Duration = crate::clock::pulse::ANSWER;
/// Pieces of sound of 1/200 s are asked for.
const PIECES_PER_S: u32 = 200;

// ---- what the server says ---------------------------------------------------------------------------------------------

/// A source as the server describes it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Source {
    pub name: String,
    pub title: String,
    pub format: Format,
    /// What an output plays, not a microphone.
    pub monitor: bool,
}

pub(crate) fn source(h: &mut Heard) -> Option<Source> {
    h.number()?;
    let (name, title) = (h.text()?, h.text()?);
    let (channels, rate) = h.sample_spec()?;
    let places = h.places()?;
    h.number()?;
    h.skip()?; // volume
    h.yes()?;
    let monitor = h.number()? != NONE;
    h.text()?;
    // latency, driver, flags, properties, latency asked for, base volume, state, volume steps, card
    (0..9).try_for_each(|_| h.skip())?;
    let channels_ok = (1..=32).contains(&channels) && (8000..=768_000).contains(&rate) && places.len() as u32 == channels;
    let format = Format { rate, channels, mask: if channels_ok { mask(places) } else { 0 }, float: true, bits: 32 };
    Some(Source { name, title, format, monitor })
}

fn usable(f: &Format) -> bool {
    (1..=32).contains(&f.channels) && (8000..=768_000).contains(&f.rate) && f.mask != 0
}

/// The server's default output and default source (either may be none).
pub(crate) fn defaults(a: &[u8]) -> Option<(String, String)> {
    let mut h = Heard(a);
    // the server's name and version, user, host, default format
    (0..5).try_for_each(|_| h.skip())?;
    Some((h.text()?, h.text()?))
}

pub(crate) fn sources(a: &[u8]) -> Option<Vec<Source>> {
    let (mut h, mut out) = (Heard(a), Vec::new());
    while !h.0.is_empty() && out.len() < 64 {
        out.push(source(&mut h)?);
    }
    Some(out)
}

/// The source `open(None)` takes: the server's default one, or the first microphone when the default is a monitor.
pub(crate) fn pick<'a>(all: &'a [Source], default: &str) -> Option<&'a Source> {
    all.iter().find(|s| !s.monitor && s.name == default).or_else(|| all.iter().find(|s| !s.monitor))
}

/// The plain words for a server's refusal ("the sound server: error 5", ...).
pub(crate) fn server_error(e: &str, doing: &str) -> Error {
    if e.ends_with("access denied") {
        Error::new(Kind::Denied, format!("The sound server refused access to the microphone ({doing}: access denied)."))
    } else if e.ends_with("error 5") {
        Error::new(Kind::NotFound, "The microphone isn't connected (or was just unplugged).")
    } else if e.ends_with("error 26") {
        Error::new(Kind::Busy, "The microphone is in use by another app. Close that app (or stop it using the microphone) and try again.")
    } else {
        Error::new(Kind::Device, format!("The microphone failed ({doing}: {e})."))
    }
}

fn connect_error(list: &[PathBuf], e: &str) -> Error {
    let refused = list.iter().any(|a| UnixStream::connect(a).is_err_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied));
    if refused {
        Error::new(Kind::Denied, "This user may not use the sound server (permission denied on its socket).")
    } else {
        server_error(e, "connecting")
    }
}

fn ask(s: &Server, doing: &str, make: impl FnOnce(u32) -> Say) -> Result<Vec<u8>, Error> {
    s.ask(make).map_err(|e| server_error(&e, doing))
}

fn strange(doing: &str) -> Error {
    server_error(STRANGE, doing)
}

fn all_sources(s: &Server) -> Result<Vec<Source>, Error> {
    let a = ask(s, "listing the microphones", |t| Say::new(command::GET_SOURCE_INFO_LIST, t))?;
    sources(&a).ok_or_else(|| strange("listing the microphones"))
}

fn server_defaults(s: &Server) -> Result<(String, String), Error> {
    let a = ask(s, "asking for the default microphone", |t| Say::new(command::GET_SERVER_INFO, t))?;
    defaults(&a).ok_or_else(|| strange("asking for the default microphone"))
}

pub(crate) fn list_at(at: &[PathBuf]) -> Result<Vec<Info>, Error> {
    let s = Server::connect_at(at, |_, _| {}, ANSWER).map_err(|e| connect_error(at, &e))?;
    let found = server_defaults(&s).and_then(|d| Ok((d.1, all_sources(&s)?)));
    s.close();
    let (default, all) = found?;
    let chosen = pick(&all, &default).map(|s| s.name.clone());
    Ok(all
        .into_iter()
        .filter(|s| !s.monitor)
        .map(|s| Info { default: chosen.as_deref() == Some(s.name.as_str()), name: if s.title.is_empty() { s.name.clone() } else { s.title }, id: s.name })
        .collect())
}

pub(crate) fn list() -> Result<Vec<Info>, Error> {
    list_at(&addresses())
}

/// The source to record: `id` (None: the default); for loopback the monitor of output `id` (None: the default one).
fn find(s: &Server, id: Option<&str>, loopback: bool) -> Result<Source, Error> {
    let doing = "finding the microphone";
    let name = if loopback {
        let sink = match id {
            Some(i) => i.to_string(),
            None => server_defaults(s)?.0,
        };
        if sink.is_empty() {
            return Err(Error::new(Kind::NotFound, "There is no sound output to record."));
        }
        let a = ask(s, doing, |t| Say::new(command::GET_SINK_INFO, t).number(NONE).text(Some(&sink)))?;
        monitor_of(&a).ok_or_else(|| strange(doing))?
    } else if let Some(i) = id {
        i.to_string()
    } else {
        let default = server_defaults(s)?.1;
        let all = all_sources(s)?;
        pick(&all, &default).map(|s| s.name.clone()).ok_or_else(|| Error::new(Kind::NotFound, "There is no microphone (the sound server lists no sound input)."))?
    };
    // (a name no source can have, "invalid argument", is a source that isn't there)
    let a = ask(s, doing, |t| Say::new(command::GET_SOURCE_INFO, t).number(NONE).text(Some(&name))).map_err(|e| if e.text.ends_with("error 3).") { server_error("error 5", doing) } else { e })?;
    let found = source(&mut Heard(&a)).ok_or_else(|| strange(doing))?;
    if usable(&found.format) {
        Ok(found)
    } else {
        Err(Error::new(Kind::Format, format!("The microphone's format ({} channels at {} Hz) isn't one reelport takes.", found.format.channels, found.format.rate)))
    }
}

/// The monitor source's name in a sink's description.
pub(crate) fn monitor_of(a: &[u8]) -> Option<String> {
    let mut h = Heard(a);
    h.number()?;
    h.text()?;
    h.text()?;
    h.sample_spec()?;
    h.places()?;
    h.number()?;
    h.skip()?; // volume
    h.yes()?;
    h.number()?;
    h.text().filter(|n| !n.is_empty())
}

/// The new record stream's number and the source latency (seconds) the server set it up with.
pub(crate) fn created(a: &[u8]) -> Option<(u32, f64)> {
    let mut h = Heard(a);
    let stream = h.number()?;
    // the stream's number with the source, the most held, the pieces' size, format, places, the source's number and name, asleep
    (0..8).try_for_each(|_| h.skip())?;
    Some((stream, h.long(b'U')?.clamp(0, 2_000_000) as f64 / 1e6))
}

/// The stream's latency (seconds) as GET_RECORD_LATENCY answers it: the source's own delay and what the server still
/// holds, less the delay of the output a monitor listens to (what it takes is heard that much later).
pub(crate) fn latency(a: &[u8], bytes_per_s: f64) -> Option<f64> {
    let mut h = Heard(a);
    let (sink, source) = (h.long(b'U')?, h.long(b'U')?);
    h.yes()?;
    h.skip()?;
    h.skip()?;
    let (written, read) = (h.long(b'r')?, h.long(b'r')?);
    let held = written.saturating_sub(read).max(0) as f64 / bytes_per_s;
    Some((source.clamp(0, 2_000_000) as f64 / 1e6 - sink.clamp(0, 2_000_000) as f64 / 1e6 + held.min(2.0)).clamp(-2.0, 2.0))
}

// ---- the times --------------------------------------------------------------------------------------------------------

/// Gives each packet the time of its first frame. What arrives is late by changing amounts, so the time is the stream's
/// frame count at its rate from a zero that is the middle of what the last second's packets say it is. A difference of
/// over 100 ms that stays for half a second is a gap in the sound: counted afresh from there.
pub(crate) struct Stamps {
    rate: f64,
    frames: u64,
    zeros: VecDeque<(u64, f64)>,
    /// The frame count since which the packets have disagreed.
    far_since: Option<u64>,
    last: f64,
}

impl Stamps {
    pub(crate) fn new(rate: u32) -> Stamps {
        Stamps { rate: rate as f64, frames: 0, zeros: VecDeque::new(), far_since: None, last: f64::MIN }
    }

    fn middle(&self) -> Option<f64> {
        let mut v: Vec<f64> = self.zeros.iter().map(|z| z.1).collect();
        v.sort_by(f64::total_cmp);
        v.get(v.len() / 2).copied()
    }

    /// The packet of `frames` frames that arrived at `arrived` with the stream `latency` behind: its first frame's time,
    /// and whether there was a gap before it.
    pub(crate) fn stamp(&mut self, arrived: f64, frames: usize, latency: f64) -> (f64, bool) {
        let at = self.frames as f64 / self.rate;
        let zero = arrived - latency - (self.frames + frames as u64) as f64 / self.rate;
        let mut gap = false;
        let far = self.middle().is_some_and(|m| (zero - m).abs() > 0.1);
        if !far {
            self.far_since = None;
            self.zeros.push_back((self.frames, zero));
        } else {
            let since = *self.far_since.get_or_insert(self.frames);
            if (self.frames - since) as f64 > 0.5 * self.rate {
                self.zeros.clear();
                self.zeros.push_back((self.frames, zero));
                (self.far_since, gap) = (None, true);
            }
        }
        while self.zeros.front().is_some_and(|z| (self.frames - z.0) as f64 > self.rate) {
            self.zeros.pop_front();
        }
        // (nothing left within the last second while the packets disagree: the latest says it)
        let time = self.middle().unwrap_or(zero) + at;
        // never back, not even when the middle moves
        self.last = time.max(self.last);
        self.frames += frames as u64;
        (self.last, gap)
    }
}

// ---- an open stream ---------------------------------------------------------------------------------------------------

struct Stream {
    server: Arc<Server>,
    index: u32,
    format: Format,
    latency: f64,
    heard: std::sync::mpsc::Receiver<(f64, Vec<u8>)>,
    killed: Arc<AtomicBool>,
}

fn open_stream(at: &[PathBuf], id: Option<&str>, loopback: bool) -> Result<Stream, Error> {
    let (tx, heard) = std::sync::mpsc::channel();
    let killed = Arc::new(AtomicBool::new(false));
    let gone = killed.clone();
    let server = Server::connect_at(
        at,
        move |_, e| match e {
            Some(Event::Sound(b)) => {
                let _ = tx.send((qpc_seconds(), b.to_vec()));
            }
            Some(Event::Command(command::RECORD_STREAM_KILLED, _)) => gone.store(true, Ordering::Release),
            _ => {}
        },
        ANSWER,
    )
    .map_err(|e| connect_error(at, &e))?;
    let made = (|| {
        let src = find(&server, id, loopback)?;
        let f = src.format;
        let doing = "starting the microphone";
        let a = ask(&server, doing, |t| {
            let s = Say::new(command::CREATE_RECORD_STREAM, t).sound(&f).number(NONE).text(Some(&src.name)).number(NONE).yes(false);
            // pieces of 5 ms; not moved to another source (unplugging it ends the stream); the delay kept short
            let s = s.number(f.rate / PIECES_PER_S * f.channels * 4).no(5).yes(true).no(1).no(1).yes(true);
            s.properties(&[("media.name", if loopback { "Loopback" } else { "Microphone" })]).number(NONE).no(3)
        })?;
        let (index, latency) = created(&a).ok_or_else(|| strange(doing))?;
        Ok((index, f, latency))
    })();
    match made {
        Ok((index, format, latency)) => Ok(Stream { server, index, format, latency, heard, killed }),
        Err(e) => {
            server.close();
            Err(e)
        }
    }
}

fn gone(s: &Shared) {
    let mut q = s.queue.lock().unwrap_or_else(|e| e.into_inner());
    q.error = Some(Error::new(Kind::Gone, "The microphone was unplugged or switched off while in use."));
    q.ended = true;
}

fn run(st: &mut Stream, s: &Shared) {
    let ch = st.format.channels as usize;
    let frame = 4 * ch;
    let bytes_per_s = st.format.rate as f64 * frame as f64;
    let mut stamps = Stamps::new(st.format.rate);
    let mut rest = Vec::new();
    let (mut asked, mut ask_at, mut quick) = (None::<(u32, Instant)>, Instant::now(), 30u32);
    while !s.stop.load(Ordering::Acquire) {
        if let Some((tag, when)) = asked {
            match st.server.answered(tag) {
                Some(a) => {
                    asked = None;
                    if let Some(l) = a.ok().and_then(|a| latency(&a, bytes_per_s)) {
                        st.latency = l;
                    }
                }
                None if when.elapsed() > ANSWER => asked = None,
                None => {}
            }
        }
        let now = Instant::now();
        if asked.is_none() && now >= ask_at && !st.server.dead() {
            ask_at = now + Duration::from_millis(if quick > 0 { 10 } else { 100 });
            quick = quick.saturating_sub(1);
            let index = st.index;
            asked = Some((st.server.tell(true, |t| Say::new(command::GET_RECORD_LATENCY, t).number(index).raw(b'T', &[0; 8])), now));
        }
        match st.heard.recv_timeout(Duration::from_millis(5)) {
            Ok((arrived, octets)) => {
                rest.extend_from_slice(&octets);
                let whole = rest.len() / frame * frame;
                if whole == 0 {
                    continue;
                }
                let f: Vec<f32> = rest[..whole].as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
                rest.drain(..whole);
                let (t, gap) = stamps.stamp(arrived, whole / frame, st.latency);
                take_packet(s, t, f, gap, qpc_seconds());
            }
            // the server hung up (the reader ended) or closed the stream
            Err(RecvTimeoutError::Disconnected) => return gone(s),
            Err(RecvTimeoutError::Timeout) => {
                if st.server.dead() {
                    return gone(s);
                }
            }
        }
        if st.killed.load(Ordering::Acquire) {
            return gone(s);
        }
    }
}

/// The capture thread's work: opens the stream, says so to `tx`, and reads it until stopped or lost.
pub(super) fn capture(at: &[PathBuf], id: Option<&str>, loopback: bool, tx: Sender<Result<Arc<Shared>, Error>>) {
    match open_stream(at, id, loopback) {
        Ok(mut st) => {
            let shared = Arc::new(Shared { queue: Mutex::new(Queue::default()), stop: AtomicBool::new(false), format: st.format, loopback, tap: Mutex::new(None) });
            let _ = tx.send(Ok(shared.clone()));
            run(&mut st, &shared);
            let index = st.index;
            st.server.tell(false, |t| Say::new(command::DELETE_RECORD_STREAM, t).number(index));
            st.server.close();
        }
        Err(e) => {
            let _ = tx.send(Err(e));
        }
    }
}

/// `Mic::open` on the sockets given.
#[cfg(test)]
pub(super) fn open_at(at: &[PathBuf], id: Option<&str>, loopback: bool) -> Result<Mic, Error> {
    let (tx, rx) = std::sync::mpsc::channel();
    let (at, id) = (at.to_vec(), id.map(str::to_string));
    let thread = std::thread::spawn(move || capture(&at, id.as_deref(), loopback, tx));
    match rx.recv().expect("the thread answers") {
        Ok(shared) => {
            super::LIVE.fetch_add(1, Ordering::AcqRel);
            Ok(Mic { shared, thread: Some(thread) })
        }
        Err(e) => {
            let _ = thread.join();
            Err(e)
        }
    }
}

#[cfg(test)]
#[path = "pulse_tests.rs"]
mod tests;
