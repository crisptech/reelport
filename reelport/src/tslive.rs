//! Live MPEG-TS: an endless transport stream, the classic IPTV channel, over http(s) (an answer with no length and no
//! ranges whose octets are transport stream packets, or that names itself one: video/mp2t, a .ts name) or over UDP
//! unicast (`udp://@127.0.0.1:PORT`, `udp://127.0.0.1:PORT`: the named local address is listened on, nothing else).
//!
//! A listener joins anywhere, mid-packet: the packet sync is found (188, 192 or 204 octets a packet, five syncs in a
//! row), octets before it are skipped and counted, and nothing is played before the first keyframe (an IDR picture
//! for H.264, an IRAP picture for HEVC, an I picture for MPEG-2 video; any sound frame for a stream with no video).
//! The stream is then cut into short segments, each a little transport stream of its own (the program's PAT and PMT
//! first, every PES packet whole: a cut is made at a video PES start, and a sound PES packet not yet all there goes to
//! the next segment), and played through hls.rs's session as a live playlist of them: the first segment goes out
//! FIRST_TARGET seconds after the first keyframe, so the first picture comes that soon, and playing starts with
//! START_CUSHION seconds in hand. A time stamp that jumps (back, or ahead by more than JUMP_S) or a lost sync begins a
//! new run (a discontinuity) from the next keyframe. Segments of the last KEEP_S seconds are kept.
//!
//! Refused by name: a stream with no packet sync in its first SYNC_LIMIT octets, multicast groups (MULTICAST: joining
//! one means listening on a network interface, which can't be tested here without a firewall prompt), and
//! `udp://@:PORT` (every interface).
//!
//! An rtsp:// address is read the same way: rtsp.rs makes the transport stream from the camera's RTP packets.

use crate::hls::{Media, Segment};
use crate::net;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

pub type Result<T> = std::result::Result<T, String>;

/// A segment is cut at the first picture this long (seconds of video) after its start.
const TARGET: f64 = 0.2;
/// The first segment: shorter still, so the first keyframe is shown at once, while what playing starts with is coming,
/// but with enough pictures to tell how long one lasts (FIRST_PICTURES, or FIRST_REORDERED when they come out of order:
/// a pyramid of B-frames), unless they take longer than FIRST_MOST.
const FIRST_TARGET: f64 = 0.1;
const FIRST_MOST: f64 = 0.25;
const FIRST_PICTURES: usize = 3;
const FIRST_REORDERED: usize = 5;
/// Playing starts once this much of the stream from the start segment has come (the first picture is on show before):
/// its segments are cut as pictures come, so with less the next one would be due the moment it is made, and a picture a
/// little late would be dropped. The third segment brings it: 0.52 s at 25 pictures a second (python
/// tests/test_rtsp_warm.py).
pub const START_CUSHION: f64 = 0.5;
/// How often a session looks for new segments (seconds).
pub const LOOK_S: f64 = 0.05;
/// A keyframe starts a new segment, however short the one being built is, once this long has gone by since the last one that
/// did: a segment that starts on one is where a reader can start.
const KEY_EVERY: f64 = 0.5;
/// Segments kept while a reader stands still (paused): this many seconds, and at most KEEP_BYTES.
const KEEP_S: f64 = 60.0;
const KEEP_BYTES: usize = 48 << 20;
/// Behind the readers (nothing seeks in a live stream): this many seconds, and back to the keyframe before, for a reader
/// opened anew.
const BEHIND_S: f64 = 5.0;
/// The room a segment being made starts with (octets).
const SPARE: usize = 256 << 10;
/// The packet sync must be found in this many octets.
pub const SYNC_LIMIT: usize = 1 << 20;
/// The first segment must be out by then (the first keyframe and TARGET after it).
const FIRST_WAIT: Duration = Duration::from_secs(20);
/// The most packets of a sound PES packet kept back until it is whole.
const HELD_PACKETS: usize = 2000;
/// A UDP stream that sends nothing for this long is lost.
const UDP_SILENCE: Duration = Duration::from_secs(10);
/// A time stamp step larger than this (or back) begins a new run.
const JUMP_S: f64 = 3.0;
/// The most a video PES packet's start is looked at for its picture type.
const HEAD_LOOK: usize = 64 * 1024;
/// What an address's first octets are looked at for packets: five syncs from anywhere in a packet fit (4 x 204 + 204
/// octets); a slow stream (a radio station's) is never waited on longer.
const SNIFF: usize = 2048;
const TICKS: f64 = 90_000.0;
pub const MULTICAST: &str = "multicast addresses are not supported yet";
/// What a stream with no packet sync is told.
pub const NOT_TS: &str = "not an MPEG transport stream";

// ---- what is a live transport stream ------------------------------------------------------------------------------------
pub fn is_udp(path: &str) -> bool {
    path.get(..6).is_some_and(|s| s.eq_ignore_ascii_case("udp://"))
}

/// Addresses looked at lately: (address, live TS, when).
static KNOWN: Mutex<Vec<(String, bool, Instant)>> = Mutex::new(Vec::new());
const KNOWN_KEPT: Duration = Duration::from_secs(60);

/// Streams that failed to start lately: (address, why, when). The probe, the video and the sound open an address in
/// turn, and a channel's connection isn't gone on with, so the next one fails at once, for the same reason, instead
/// of reading the stream again.
static FAILED: Mutex<Vec<(String, String, Instant)>> = Mutex::new(Vec::new());
const FAILED_KEPT: Duration = Duration::from_secs(3);

/// Whether a path is a live transport stream: a udp:// address, or an http(s) address whose answer is live (no
/// length, no ranges) and whose first octets are packets (or whose type or name says MPEG-TS). The answer is kept a
/// minute (the probe, the video and the sound ask in turn; the address's connection is shared and lingers); no answer,
/// or one cut short, says nothing about the next.
pub fn is_live_ts(path: &Path) -> bool {
    let s = path.to_string_lossy();
    if is_udp(&s) || crate::rtsp::is_rtsp(&s) {
        return true;
    }
    let Some(url) = net::url_of(path) else { return false };
    let main = url.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
    if main.ends_with(".m3u8") || main.ends_with(".mpd") || crate::lists::is_list_name(url) {
        return false;
    }
    {
        let mut k = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
        k.retain(|(_, _, at)| at.elapsed() < KNOWN_KEPT);
        if let Some((_, v, _)) = k.iter().find(|(u, _, _)| u == url) {
            return *v;
        }
    }
    let v = (|| {
        let mut f = net::open(path).ok()?;
        if !net::is_live(path) {
            return Some(false);
        }
        let ty = net::content_type(path).unwrap_or_default();
        if ty.starts_with("audio/") || ty == "application/ogg" {
            return Some(false); // a radio station: never waited on
        }
        if ty == "video/mp2t" || ty == "video/mpeg" || [".ts", ".m2ts", ".mts", ".trp"].iter().any(|e| main.ends_with(e)) {
            return Some(true); // whatever its first octets are: its reader finds the packets, or says there are none
        }
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        while buf.len() < SNIFF {
            if find_sync(&buf).is_some() {
                return Some(true);
            }
            match f.read(&mut chunk[..SNIFF - buf.len()]) {
                Ok(0) => break,
                Err(_) => return None,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        Some(find_sync(&buf).is_some())
    })();
    let Some(v) = v else { return false };
    let mut k = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    k.retain(|(u, _, _)| u != url);
    k.push((url.to_string(), v, Instant::now()));
    v
}

/// Where the packets start and their size: five syncs (0x47) in a row, 188 (plain), 192 (four octets before each)
/// or 204 (sixteen after) octets apart, looked for in the first packet's worth of offsets. (offset of the first
/// packet, packet size, offset of the sync in a packet)
pub fn find_sync(d: &[u8]) -> Option<(usize, usize, usize)> {
    for (size, lead) in [(188usize, 0usize), (192, 4), (204, 0)] {
        let need = lead + size * 4 + 1;
        if d.len() < need {
            continue;
        }
        for p in 0..(d.len() - need + 1).min(size) {
            if (0..5).all(|k| d[p + lead + k * size] == 0x47) {
                return Some((p, size, lead));
            }
        }
    }
    None
}

// ---- the sources ----------------------------------------------------------------------------------------------------------
/// A udp:// address: the local address and port to listen on (a multicast group or every interface: refused by name).
pub fn udp_target(url: &str) -> Result<std::net::SocketAddrV4> {
    let rest = &url[6..];
    let rest = rest.split(['?', '#', '/']).next().unwrap_or("");
    // VLC's form: [source]@[bind address]:port; the address listened on follows the @
    let bind = rest.rsplit_once('@').map_or(rest, |(_, b)| b);
    let (host, port) = bind.rsplit_once(':').ok_or_else(|| format!("not a udp address reelport reads: no port in {url}"))?;
    let port: u16 = port.parse().ok().filter(|&p| p > 0).ok_or_else(|| format!("not a udp address reelport reads: the port in {url} is not a number from 1 to 65535"))?;
    if host.is_empty() || host == "0.0.0.0" {
        return Err(format!("udp://@:{port} (every network interface) is not supported yet: name the local address to listen on, as udp://@127.0.0.1:{port}"));
    }
    let ip: std::net::Ipv4Addr = host.trim_matches(['[', ']']).parse().map_err(|_| format!("not a udp address reelport reads: {host} is not an IPv4 address"))?;
    if ip.is_multicast() {
        return Err(format!("{MULTICAST} ({ip}): only unicast udp:// addresses play"));
    }
    Ok(std::net::SocketAddrV4::new(ip, port))
}

enum Source {
    Web(net::Input),
    Udp { sock: std::net::UdpSocket, last: Instant },
    Rtsp(Box<crate::rtsp::Stream>),
}

impl Drop for Source {
    /// The channel's connection closes now: nothing goes on with it (it falls behind the channel once nobody reads
    /// it), and a provider may allow one connection at a time.
    fn drop(&mut self) {
        if let Source::Web(net::Input::Web(w)) = self {
            w.let_go();
        }
    }
}

impl Source {
    fn open(url: &str, creds: Option<Arc<crate::rtsp::Credentials>>, stop: &Arc<AtomicBool>) -> Result<Source> {
        if crate::rtsp::is_rtsp(url) {
            return Ok(Source::Rtsp(Box::new(crate::rtsp::Stream::open(url, creds, stop.clone())?)));
        }
        if is_udp(url) {
            let at = udp_target(url)?;
            let sock = std::net::UdpSocket::bind(at).map_err(|e| format!("can't listen on {url}: {e}"))?;
            set_receive_buffer(&sock);
            sock.set_read_timeout(Some(Duration::from_millis(200))).map_err(|e| format!("can't listen on {url}: {e}"))?;
            return Ok(Source::Udp { sock, last: Instant::now() });
        }
        Ok(Source::Web(net::open(Path::new(url)).map_err(|e| e.to_string())?))
    }

    /// Whether a 0 from `read` was an RTSP camera lost (it reconnects on the next read), not the end.
    fn take_broke(&mut self) -> bool {
        match self {
            Source::Rtsp(r) => r.take_broke(),
            _ => false,
        }
    }

    /// The next octets (0: the stream ended).
    fn read(&mut self, buf: &mut [u8], stop: &AtomicBool) -> Result<usize> {
        match self {
            Source::Web(f) => f.read(buf).map_err(|e| e.to_string()),
            Source::Rtsp(r) => r.read(buf),
            Source::Udp { sock, last } => loop {
                if stop.load(Ordering::Acquire) {
                    return Err("playback is closing".into());
                }
                match sock.recv(buf) {
                    Ok(n) => {
                        *last = Instant::now();
                        return Ok(n);
                    }
                    Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                        if last.elapsed() > UDP_SILENCE {
                            return Err(format!("the connection was lost: nothing came for {} s", UDP_SILENCE.as_secs()));
                        }
                    }
                    Err(e) => return Err(format!("the connection was lost ({e})")),
                }
            },
        }
    }
}

/// A larger receive buffer (4 MB): a burst of datagrams waits there while the cutter is busy (Windows' default of 64 KB
/// drops them; other systems grow theirs, and hold 200 KB from the start).
#[cfg(not(windows))]
pub fn set_receive_buffer(_: &std::net::UdpSocket) {}

#[cfg(windows)]
pub fn set_receive_buffer(sock: &std::net::UdpSocket) {
    use std::os::windows::io::AsRawSocket;
    windows_api! {
        #[link(name = "ws2_32")]
        extern "system" {
            fn setsockopt(s: usize, level: i32, name: i32, value: *const u8, len: i32) -> i32;
        }
    }
    const SOL_SOCKET: i32 = 0xFFFF;
    const SO_RCVBUF: i32 = 0x1002;
    let size: i32 = 4 << 20;
    // SAFETY: a live socket; the option is an i32
    unsafe { setsockopt(sock.as_raw_socket() as usize, SOL_SOCKET, SO_RCVBUF, (&size as *const i32).cast(), 4) };
}

// ---- the cutter -------------------------------------------------------------------------------------------------------------
/// A segment out: its octets (188-octet packets), its length in seconds, its run, whether it starts on a keyframe.
#[derive(Clone)]
pub struct Seg {
    pub msn: u64,
    pub data: Arc<Vec<u8>>,
    pub duration: f64,
    pub disc: u64,
    pub key: bool,
    /// The stream time (seconds) that sits at the segment's start on the time line: its run's first picture is shown
    /// where the run begins.
    pub base: f64,
}

/// A segment being made.
struct Building {
    data: Vec<u8>,
    first: f64,
    key: bool,
    disc: u64,
    duration: f64,
    /// Its pictures so far, and whether one of them is shown at another time than it is decoded.
    pictures: usize,
    reordered: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Video {
    H264,
    Hevc,
    Mpeg2,
}

/// A video PES packet's start waiting for its picture type: its time, and the packets from it on.
struct Pending {
    t: Option<i64>,
    /// How much later it is shown than decoded, seconds.
    lead: f64,
    es: Vec<u8>,
    packets: Vec<[u8; 188]>,
}

/// Cuts a transport stream into segments.
#[derive(Default)]
pub struct Cutter {
    /// Octets not yet a whole packet, and the packet size found (None: sync not found yet).
    buf: Vec<u8>,
    form: Option<(usize, usize)>,
    pub skipped: u64,
    pub resyncs: u64,
    pmt_pid: Option<u16>,
    pat: Option<[u8; 188]>,
    pmt: Option<[u8; 188]>,
    video: Option<(u16, Video)>,
    /// Sound PIDs (kept whole across a cut) and every elementary PID of the program.
    sound: HashSet<u16>,
    es: HashSet<u16>,
    /// Each sound PID's PES packet not yet whole: it goes to the segment being made when its last octets have come, so
    /// a cut never waits for it.
    held: HashMap<u16, Vec<[u8; 188]>>,
    cur: Option<Building>,
    /// The last segment's buffer, for the next one: what is kept is packed to its size (publish).
    spare: Vec<u8>,
    pending: Option<Pending>,
    disc: u64,
    /// The last video (or sound, with no video) time, unwrapped ticks, and in seconds.
    near: Option<i64>,
    last_t: Option<f64>,
    /// The time from one picture to the next, as last seen.
    step: Option<f64>,
    /// How much later than decoded the last keyframe is shown, and the first one of the run being cut.
    key_lead: f64,
    /// Where the last segment that starts on a keyframe starts (seconds, as last_t).
    key_at: f64,
    lead: f64,
    pub out: Vec<Seg>,
    next_msn: u64,
    pub runs: u64,
}

impl Cutter {
    pub fn new() -> Cutter {
        Cutter::default()
    }

    /// Takes the next octets of the stream.
    pub fn feed(&mut self, data: &[u8]) -> Result<()> {
        self.buf.extend_from_slice(data);
        let mut at = 0;
        loop {
            let Some((size, lead)) = self.form else {
                match find_sync(&self.buf[at..]) {
                    Some((p, size, lead)) => {
                        self.skipped += p as u64;
                        at += p;
                        self.form = Some((size, lead));
                        continue;
                    }
                    None => {
                        // keep the last few packets' worth to look in again
                        let keep = (self.buf.len() - at).min(204 * 5);
                        let drop = self.buf.len() - at - keep;
                        self.skipped += drop as u64;
                        at += drop;
                        if self.skipped as usize > SYNC_LIMIT && self.runs == 0 && self.cur.is_none() && self.out.is_empty() {
                            return Err(format!("{NOT_TS}: no packet sync in its first {SYNC_LIMIT} octets"));
                        }
                        break;
                    }
                }
            };
            if self.buf.len() - at < size {
                break;
            }
            let p = &self.buf[at + lead..at + lead + 188];
            if p[0] != 0x47 {
                // the sync is lost (a reconnect mid-packet, damage): found again, and a new run from the next keyframe
                self.form = None;
                self.resyncs += 1;
                self.discontinuity();
                at += 1;
                self.skipped += 1;
                continue;
            }
            let mut pkt = [0u8; 188];
            pkt.copy_from_slice(p);
            at += size;
            self.packet(pkt);
        }
        self.buf.drain(..at);
        Ok(())
    }

    fn packet(&mut self, p: [u8; 188]) {
        let pid = (u16::from(p[1] & 0x1F) << 8) | u16::from(p[2]);
        let pusi = p[1] & 0x40 != 0;
        let afc = (p[3] >> 4) & 3;
        let start = if afc & 2 != 0 { 5 + p[4] as usize } else { 4 };
        let payload: &[u8] = if afc & 1 != 0 && start < 188 { &p[start..] } else { &[] };
        if pid == 0 {
            if pusi {
                self.take_pat(payload);
                self.pat = Some(p);
            }
            self.route_psi(p);
            return;
        }
        if Some(pid) == self.pmt_pid {
            if pusi {
                self.take_pmt(payload);
                self.pmt = Some(p);
            }
            self.route_psi(p);
            return;
        }
        if !self.es.contains(&pid) {
            return; // other programs, the SDT, EIT and the like: not needed
        }
        let video = self.video.map(|(v, _)| v);
        if self.pending.is_some() {
            if Some(pid) == video && pusi {
                // the next picture began before the last one's type was found: not a keyframe
                self.decide(false);
            } else {
                if let Some(pend) = self.pending.as_mut() {
                    if Some(pid) == video && pend.es.len() < HEAD_LOOK {
                        pend.es.extend_from_slice(payload);
                    }
                    pend.packets.push(p);
                }
                if Some(pid) == video {
                    if let Some(key) = self.picture_kind() {
                        self.decide(key);
                    }
                }
                return;
            }
        }
        if pusi && Some(pid) == video {
            let t = pes_time(payload);
            let lead = t.zip(pes_stamp(payload, false)).map_or(0.0, |(d, p)| (p - d).rem_euclid(1 << 33) as f64 / TICKS);
            let es = pes_payload(payload).to_vec();
            self.pending = Some(Pending { t, lead, es, packets: vec![p] });
            if let Some(key) = self.picture_kind() {
                self.decide(key);
            }
            return;
        }
        if pusi && video.is_none() && self.sound.iter().min() == Some(&pid) {
            // no video: segments are cut at the first sound PID's PES starts, each a start
            let t = pes_time(payload);
            self.whole(pid);
            self.at_start(t, true);
        }
        self.route(pid, pusi, p);
    }

    /// The pending picture's type from its first octets: Some(key) once a picture's data is found.
    fn picture_kind(&self) -> Option<bool> {
        let (_, kind) = self.video?;
        let d = &self.pending.as_ref()?.es;
        let mut i = 0;
        while i + 4 < d.len() {
            if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 {
                let b = d[i + 3];
                match kind {
                    Video::H264 => {
                        let t = b & 0x1F;
                        if (1..=5).contains(&t) {
                            return Some(t == 5);
                        }
                    }
                    Video::Hevc => {
                        let t = (b >> 1) & 0x3F;
                        if t < 32 {
                            return Some((16..=23).contains(&t));
                        }
                    }
                    Video::Mpeg2 => {
                        if b == 0x00 {
                            let c = *d.get(i + 5)?;
                            return Some((c >> 3) & 7 == 1);
                        }
                    }
                }
                i += 3;
            } else {
                i += 1;
            }
        }
        (d.len() >= HEAD_LOOK).then_some(false)
    }

    /// The pending picture is known: a cut there when due, then its packets go where they belong.
    fn decide(&mut self, key: bool) {
        let Some(pend) = self.pending.take() else { return };
        if key {
            self.key_lead = pend.lead;
        }
        self.at_start(pend.t, key);
        if let Some(c) = self.cur.as_mut() {
            c.pictures += 1;
            c.reordered |= pend.lead > 0.0;
        }
        let video = self.video.map(|(v, _)| v);
        for p in pend.packets {
            let pid = (u16::from(p[1] & 0x1F) << 8) | u16::from(p[2]);
            let pusi = p[1] & 0x40 != 0;
            if Some(pid) == video || self.es.contains(&pid) {
                self.route(pid, pusi, p);
            } else {
                self.route_psi(p);
            }
        }
    }

    /// A picture (or a sound frame with no video) starts at time `t` (raw ticks): a new run on a jump, a cut when the
    /// segment is long enough, the first segment at a keyframe.
    fn at_start(&mut self, t: Option<i64>, key: bool) {
        let Some(raw) = t else {
            // no time stamp: goes on in the segment it is in
            return;
        };
        let ticks = match self.near {
            Some(n) => crate::mpeg::unwrap(raw, n),
            None => raw,
        };
        let secs = ticks as f64 / TICKS;
        if let Some(last) = self.last_t {
            if secs < last - 1e-3 || secs - last > JUMP_S {
                self.discontinuity();
            } else if secs > last {
                self.step = Some(secs - last);
            }
        }
        self.near = Some(ticks);
        self.last_t = Some(secs);
        match self.cur.as_ref() {
            None => {
                if key {
                    self.lead = self.key_lead;
                    self.cur = Some(self.building(secs, true));
                    self.runs += 1;
                }
            }
            Some(c) => {
                let dur = secs - c.first;
                let due = if self.next_msn == 0 {
                    let enough = c.pictures >= if c.reordered { FIRST_REORDERED } else { FIRST_PICTURES };
                    dur >= if enough || self.video.is_none() { FIRST_TARGET } else { FIRST_MOST } - 1e-3
                } else {
                    dur >= TARGET - 1e-3
                };
                if due || (key && secs - self.key_at >= KEY_EVERY - 1e-3) {
                    self.cut(secs, key);
                }
            }
        }
    }

    fn building(&mut self, first: f64, key: bool) -> Building {
        if key {
            self.key_at = first;
        }
        let mut data = std::mem::take(&mut self.spare);
        data.reserve(SPARE);
        for t in [self.pat, self.pmt].into_iter().flatten() {
            data.extend_from_slice(&t);
        }
        Building { data, first, key, disc: self.disc, duration: 0.0, pictures: 0, reordered: false }
    }

    fn cut(&mut self, secs: f64, key: bool) {
        if let Some(mut c) = self.cur.take() {
            c.duration = (secs - c.first).max(0.0);
            self.publish(c);
        }
        self.cur = Some(self.building(secs, key));
    }

    /// The sound PES packet of `pid` is whole: into the segment being made.
    fn whole(&mut self, pid: u16) {
        if let (Some(h), Some(c)) = (self.held.remove(&pid), self.cur.as_mut()) {
            h.iter().for_each(|p| c.data.extend_from_slice(p));
        }
    }

    /// A new run: what is being made goes out as it is, and nothing more until the next keyframe.
    fn discontinuity(&mut self) {
        if let Some(p) = self.pending.take() {
            if let Some(c) = self.cur.as_mut() {
                for pk in p.packets {
                    c.data.extend_from_slice(&pk);
                }
            }
        }
        for pid in self.held.keys().copied().collect::<Vec<_>>() {
            self.whole(pid);
        }
        if let Some(mut c) = self.cur.take() {
            // (to the end of its last picture)
            c.duration = self.last_t.map_or(TARGET, |l| (l - c.first).max(0.0) + self.step.filter(|s| *s < 0.25).unwrap_or(0.04));
            self.publish(c);
            self.disc += 1;
        }
        self.near = None;
        self.last_t = None;
    }

    fn publish(&mut self, mut b: Building) {
        let msn = self.next_msn;
        self.next_msn += 1;
        // a minute of these is kept: each in a buffer of its own size, and the roomy one (unless one long segment made it
        // huge) goes to the next segment
        let data = b.data.as_slice().to_vec();
        if b.data.capacity() <= 4 * SPARE {
            b.data.clear();
            self.spare = b.data;
        }
        self.out.push(Seg { msn, data: Arc::new(data), duration: b.duration.max(0.001), disc: b.disc, key: b.key, base: b.first + self.lead });
    }

    fn route_psi(&mut self, p: [u8; 188]) {
        if let Some(pend) = self.pending.as_mut() {
            pend.packets.push(p);
        } else if let Some(c) = self.cur.as_mut() {
            c.data.extend_from_slice(&p);
        }
    }

    fn route(&mut self, pid: u16, pusi: bool, p: [u8; 188]) {
        if self.cur.is_none() {
            return;
        }
        if self.sound.contains(&pid) {
            if pusi || self.held.get(&pid).is_some_and(|h| h.len() >= HELD_PACKETS) {
                self.whole(pid);
            }
            // (from a packet's start on)
            if pusi {
                self.held.insert(pid, vec![p]);
            } else if let Some(h) = self.held.get_mut(&pid) {
                h.push(p);
            } else if let Some(c) = self.cur.as_mut() {
                c.data.extend_from_slice(&p);
            }
        } else if let Some(c) = self.cur.as_mut() {
            c.data.extend_from_slice(&p);
        }
    }

    fn take_pat(&mut self, payload: &[u8]) {
        let Some(sec) = section(payload) else { return };
        if sec.first() != Some(&0x00) || sec.len() < 12 {
            return;
        }
        let end = sec.len() - 4;
        let mut i = 8;
        while i + 4 <= end {
            let num = u16::from_be_bytes([sec[i], sec[i + 1]]);
            let pid = u16::from_be_bytes([sec[i + 2], sec[i + 3]]) & 0x1FFF;
            if num != 0 {
                if self.pmt_pid != Some(pid) {
                    self.pmt_pid = Some(pid);
                }
                return;
            }
            i += 4;
        }
    }

    fn take_pmt(&mut self, payload: &[u8]) {
        let Some(sec) = section(payload) else { return };
        if sec.first() != Some(&0x02) || sec.len() < 16 {
            return;
        }
        let end = sec.len() - 4;
        let info = (usize::from(sec[10] & 0x0F) << 8) | usize::from(sec[11]);
        let mut i = 12 + info;
        let (mut video, mut sound, mut es) = (None, HashSet::new(), HashSet::new());
        while i + 5 <= end {
            let ty = sec[i];
            let pid = u16::from_be_bytes([sec[i + 1], sec[i + 2]]) & 0x1FFF;
            let len = (usize::from(sec[i + 3] & 0x0F) << 8) | usize::from(sec[i + 4]);
            es.insert(pid);
            match ty {
                0x1B if video.is_none() => video = Some((pid, Video::H264)),
                0x24 if video.is_none() => video = Some((pid, Video::Hevc)),
                0x01 | 0x02 if video.is_none() => video = Some((pid, Video::Mpeg2)),
                0x03 | 0x04 | 0x0F | 0x11 | 0x81 | 0x87 => {
                    sound.insert(pid);
                }
                // private data: sound when registered as Opus (ETSI TS 102 366), or as G.711 by rtsp.rs ("ULAW",
                // "ALAW")
                0x06 if registered_sound(sec.get(i + 5..(i + 5 + len).min(end)).unwrap_or(&[])) => {
                    sound.insert(pid);
                }
                _ => {}
            }
            i += 5 + len;
        }
        if es.is_empty() {
            return;
        }
        if self.video.is_some() && video.is_some() && self.video.map(|v| v.0) != video.map(|v| v.0) {
            // another picture stream: a new run
            self.discontinuity();
        }
        self.video = video;
        self.sound = sound;
        self.es = es;
    }

    /// Segments made since the last call.
    pub fn take(&mut self) -> Vec<Seg> {
        std::mem::take(&mut self.out)
    }
}

/// Whether an elementary stream's descriptors register it as sound reelport plays from private data: Opus, or
/// rtsp.rs's G.711 ("ULAW", "ALAW").
fn registered_sound(mut d: &[u8]) -> bool {
    while d.len() >= 2 {
        let (tag, n) = (d[0], usize::from(d[1]));
        let body = d.get(2..2 + n).unwrap_or(&[]);
        if tag == 0x05 && matches!(body.get(..4), Some(b"Opus" | b"ULAW" | b"ALAW")) {
            return true;
        }
        d = d.get(2 + n..).unwrap_or(&[]);
    }
    false
}

/// A PSI section from a packet's payload (pointer field first), as much of it as is in this packet.
fn section(payload: &[u8]) -> Option<&[u8]> {
    let ptr = *payload.first()? as usize;
    let s = payload.get(1 + ptr..)?;
    if s.len() < 3 {
        return None;
    }
    let len = ((usize::from(s[1] & 0x0F)) << 8) | usize::from(s[2]);
    s.get(..3 + len)
}

/// A PES packet's decoding time (else its presentation time), raw 33-bit ticks.
fn pes_time(p: &[u8]) -> Option<i64> {
    pes_stamp(p, true)
}

/// A PES packet's presentation time, or its decoding time when it has one and that is asked for.
fn pes_stamp(p: &[u8], decoding: bool) -> Option<i64> {
    if p.len() < 14 || p[..3] != [0, 0, 1] {
        return None;
    }
    let flags = p[7] >> 6;
    let stamp = |d: &[u8]| -> i64 { (i64::from(d[0] >> 1) & 7) << 30 | i64::from(d[1]) << 22 | (i64::from(d[2]) >> 1) << 15 | i64::from(d[3]) << 7 | i64::from(d[4]) >> 1 };
    match flags {
        3 if decoding && p.len() >= 19 => Some(stamp(&p[14..19])),
        2 | 3 => Some(stamp(&p[9..14])),
        _ => None,
    }
}

/// A PES packet's data after its header.
fn pes_payload(p: &[u8]) -> &[u8] {
    if p.len() < 9 || p[..3] != [0, 0, 1] {
        return &[];
    }
    p.get(9 + p[8] as usize..).unwrap_or(&[])
}

// ---- the feed -------------------------------------------------------------------------------------------------------------
#[derive(Default)]
struct FeedSt {
    /// Whether the program has pictures (false: sound only), once its table has come.
    pictures: Option<bool>,
    segs: VecDeque<Seg>,
    kept: usize,
    error: Option<String>,
    skipped: u64,
    resyncs: u64,
    runs: u64,
    bytes: u64,
}

/// Nobody reads the segments yet (Shared::reading).
pub const NOBODY: u64 = u64::MAX;

struct Shared {
    st: Mutex<FeedSt>,
    cv: Condvar,
    stop: Arc<AtomicBool>,
    /// A session reads it (Feed::open), not only a look at what it holds.
    taken: AtomicBool,
    /// The segment the reader furthest behind is at (NOBODY: none reads yet).
    reading: AtomicU64,
    /// An RTSP stream's counts (rtsp.rs keeps them).
    rtsp: Mutex<Option<Arc<Mutex<crate::rtsp::Stats>>>>,
}

/// A live transport stream being read and cut, for one session (stopped when dropped).
pub struct Feed {
    url: String,
    shared: Arc<Shared>,
    /// When its reading began.
    began: Instant,
}

/// The feed last begun to see whether its stream has pictures (Feed::pictures), until Feed::open takes it.
static BEGUN: Mutex<Option<(Feed, Instant)>> = Mutex::new(None);
/// One nobody takes is kept, and reads, this long.
const UNTAKEN: Duration = Duration::from_secs(5);

/// Feeds running (rp_debug_live and the tests count them).
pub static FEEDS: AtomicU64 = AtomicU64::new(0);
/// Panics caught on feed threads (the RTSP hostile loop counts them).
#[cfg(test)]
pub(crate) static PANICS: AtomicU64 = AtomicU64::new(0);

impl Drop for Feed {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.cv.notify_all();
    }
}

impl Feed {
    /// Whether the stream at `url` has pictures, by its program's table (sound or neither: false or true), as soon as
    /// that has come; None when it could not be read. The reading goes on: `open` takes it over.
    pub fn pictures(url: &str) -> Option<bool> {
        let feed = match Self::begun(url) {
            Some(f) => f,
            None => Self::begin(url).ok()?,
        };
        let t0 = Instant::now();
        let got = {
            let mut st = feed.shared.st.lock().unwrap_or_else(|e| e.into_inner());
            while st.pictures.is_none() && st.error.is_none() && t0.elapsed() < FIRST_WAIT {
                st = feed.shared.cv.wait_timeout(st, Duration::from_millis(50)).map(|(g, _)| g).unwrap_or_else(|e| e.into_inner().0);
            }
            st.pictures
        };
        *BEGUN.lock().unwrap_or_else(|e| e.into_inner()) = Some((feed, Instant::now()));
        got
    }

    /// The feed `pictures` began for `url`, if it was just now.
    fn begun(url: &str) -> Option<Feed> {
        let mut b = BEGUN.lock().unwrap_or_else(|e| e.into_inner());
        let (feed, at) = b.take()?;
        if feed.url != url && at.elapsed() < UNTAKEN {
            *b = Some((feed, at));
            return None;
        }
        (feed.url == url && at.elapsed() < UNTAKEN).then_some(feed)
    }

    /// Starts reading `url` and waits for its first segment (or why there is none).
    pub fn open(url: &str) -> Result<Feed> {
        {
            let mut f = FAILED.lock().unwrap_or_else(|e| e.into_inner());
            f.retain(|(_, _, at)| at.elapsed() < FAILED_KEPT);
            if let Some((_, why, _)) = f.iter().find(|(u, _, _)| u == url) {
                return Err(why.clone());
            }
        }
        let r = Self::start(url);
        if let Err(why) = &r {
            // a camera asking for a password is asked again at once, with one
            let auth = [crate::rtsp::AUTH_NEEDED, crate::rtsp::AUTH_WRONG, crate::rtsp::AUTH_BASIC].iter().any(|a| why.contains(a));
            if !auth {
                FAILED.lock().unwrap_or_else(|e| e.into_inner()).push((url.to_string(), why.clone(), Instant::now()));
            }
        }
        r
    }

    /// Starts reading `url`.
    fn begin(url: &str) -> Result<Feed> {
        if is_udp(url) {
            udp_target(url)?;
        }
        let shared = Arc::new(Shared { st: Mutex::new(FeedSt::default()), cv: Condvar::new(), taken: AtomicBool::new(false), reading: AtomicU64::new(NOBODY), stop: Arc::new(AtomicBool::new(false)), rtsp: Mutex::new(None) });
        let sh = shared.clone();
        let name = url.to_string();
        // the playback's credentials (set on the thread that opens the stream) go with the stream's own thread
        let creds = crate::rtsp::credentials();
        let rtsp = crate::rtsp::is_rtsp(url);
        std::thread::Builder::new()
            .name("reelport-ts".into())
            .spawn(move || {
                FEEDS.fetch_add(1, Ordering::Relaxed);
                // opened here: its reads stop when this feed stops, not when the playback that opened it closes
                net::set_cancel(Some(sh.stop.clone()));
                let shown_t = if rtsp { crate::rtsp::shown(&name) } else { name.clone() };
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match Source::open(&name, creds, &sh.stop) {
                    Ok(mut source) => {
                        if let Source::Rtsp(r) = &source {
                            *sh.rtsp.lock().unwrap_or_else(|e| e.into_inner()) = Some(r.stats.clone());
                        }
                        run(&mut source, &sh)
                    }
                    Err(e) => sh.st.lock().unwrap_or_else(|e| e.into_inner()).error = Some(e),
                }));
                if r.is_err() {
                    #[cfg(test)]
                    PANICS.fetch_add(1, Ordering::Relaxed);
                    sh.st.lock().unwrap_or_else(|e| e.into_inner()).error = Some(format!("reelport failed reading {shown_t}"));
                }
                sh.cv.notify_all();
                FEEDS.fetch_sub(1, Ordering::Relaxed);
            })
            .map_err(|e| format!("can't start the stream's thread: {e}"))?;
        Ok(Feed { url: url.to_string(), shared, began: Instant::now() })
    }

    fn start(url: &str) -> Result<Feed> {
        let feed = match Self::begun(url) {
            Some(f) => f,
            None => Self::begin(url)?,
        };
        feed.shared.taken.store(true, Ordering::Release);
        let shown = if feed.is_rtsp() { crate::rtsp::shown(url) } else { url.to_string() };
        let t0 = Instant::now();
        let mut st = feed.shared.st.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if !st.segs.is_empty() {
                break;
            }
            if let Some(e) = &st.error {
                return Err(e.clone());
            }
            // a stream without a packet has had its time when `pictures` waited for one
            let since = if st.pictures.is_none() && st.skipped + 5 * 204 >= st.bytes { feed.began } else { t0 };
            if since.elapsed() > FIRST_WAIT {
                let why = if st.bytes == 0 {
                    format!("can't reach the server: nothing came from {shown} in {} s", FIRST_WAIT.as_secs())
                } else if st.skipped + 5 * 204 >= st.bytes {
                    // every octet so far skipped looking for the packet sync (a slow stream: before SYNC_LIMIT)
                    format!("{NOT_TS}: no packet sync in the {} octets of its first {} s", st.bytes, FIRST_WAIT.as_secs())
                } else {
                    format!("the stream has no picture to start from: no keyframe in its first {} s", FIRST_WAIT.as_secs())
                };
                return Err(why);
            }
            st = feed.shared.cv.wait_timeout(st, Duration::from_millis(50)).map(|(g, _)| g).unwrap_or_else(|e| e.into_inner().0);
        }
        drop(st);
        Ok(feed)
    }

    /// The live playlist of the segments kept.
    pub fn media(&self) -> Result<Media> {
        let st = self.shared.st.lock().unwrap_or_else(|e| e.into_inner());
        if st.segs.is_empty() {
            if let Some(e) = &st.error {
                return Err(e.clone());
            }
        }
        let mut m = Media { target: 1.0, delay: Some(1.0), refresh: Some(LOOK_S), ..Default::default() };
        m.first_msn = st.segs.front().map_or(0, |s| s.msn);
        let mut keys = BTreeSet::new();
        for s in &st.segs {
            if s.key {
                keys.insert(s.msn);
            }
            m.segments.push(Segment { msn: s.msn, uri: format!("{}#segment-{}", self.url, s.msn), duration: s.duration, range: None, key: None, map: None, disc: s.disc, gap: false, at: None });
        }
        m.keys = Some(keys);
        Ok(m)
    }

    /// Its reader furthest behind is at segment `msn` (NOBODY: there is none): what is well behind it isn't kept.
    pub fn reading(&self, msn: u64) {
        self.shared.reading.store(msn, Ordering::Release);
    }

    /// The stream time (ns) at segment `msn`'s start (Seg::base).
    pub fn base(&self, msn: u64) -> Option<i64> {
        let st = self.shared.st.lock().unwrap_or_else(|e| e.into_inner());
        st.segs.iter().find(|s| s.msn == msn).map(|s| (s.base * 1e9).round() as i64)
    }

    /// Segment `msn`'s octets (the ones kept here, not a copy).
    pub fn segment(&self, msn: u64) -> Result<Arc<Vec<u8>>> {
        let st = self.shared.st.lock().unwrap_or_else(|e| e.into_inner());
        match st.segs.iter().find(|s| s.msn == msn) {
            Some(s) => Ok(s.data.clone()),
            None => Err(format!("not found: {} (a live segment no longer kept)", net::NOT_FOUND)),
        }
    }

    /// The stream part of the stats: octets skipped before the first packet, syncs lost, runs.
    pub fn stats_json(&self) -> String {
        let st = self.shared.st.lock().unwrap_or_else(|e| e.into_inner());
        let rtsp = self.shared.rtsp.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|r| r.lock().unwrap_or_else(|e| e.into_inner()).json()).unwrap_or_default();
        format!(",\"ts_skipped\":{},\"ts_resyncs\":{},\"ts_runs\":{},\"ts_bytes\":{}{rtsp}", st.skipped, st.resyncs, st.runs, st.bytes)
    }

    pub fn is_rtsp(&self) -> bool {
        crate::rtsp::is_rtsp(&self.url)
    }

    pub fn is_udp(&self) -> bool {
        is_udp(&self.url)
    }
}

/// How many of the oldest segments nobody needs, when the reader furthest behind is at segment `reading` (which may not be
/// there yet): those before the last keyframe segment that starts BEHIND_S or more before it.
fn behind(segs: &VecDeque<Seg>, reading: u64) -> usize {
    if reading == NOBODY {
        return 0;
    }
    let (mut i, mut s) = (segs.iter().position(|s| s.msn >= reading).unwrap_or(segs.len()), 0.0);
    while i > 0 && s < BEHIND_S {
        i -= 1;
        s += segs[i].duration;
    }
    if s < BEHIND_S { 0 } else { (0..=i).rev().find(|&k| segs[k].key).unwrap_or(0) }
}

/// The feed thread: reads, cuts, keeps the segments the readers need, at most the last KEEP_S seconds.
fn run(source: &mut Source, sh: &Shared) {
    let mut cut = Cutter::new();
    let began = Instant::now();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        // (one started to be looked at, and never gone on with, ends by itself)
        if sh.stop.load(Ordering::Acquire) || !sh.taken.load(Ordering::Acquire) && began.elapsed() > UNTAKEN {
            return;
        }
        let got = source.read(&mut buf, &sh.stop);
        let n = match got {
            Ok(0) if source.take_broke() => {
                // an RTSP camera lost: the segment being made goes out now (its pictures play on while the camera is
                // reconnected), not when the next run's first picture comes
                cut.discontinuity();
                0
            }
            Ok(0) => {
                let mut st = sh.st.lock().unwrap_or_else(|e| e.into_inner());
                st.error.get_or_insert_with(|| "the connection was lost: the live stream ended".into());
                return;
            }
            Ok(n) => n,
            Err(e) => {
                let mut st = sh.st.lock().unwrap_or_else(|e| e.into_inner());
                if !sh.stop.load(Ordering::Acquire) {
                    st.error.get_or_insert(e);
                }
                return;
            }
        };
        let r = cut.feed(&buf[..n]);
        let made = cut.take();
        let mut st = sh.st.lock().unwrap_or_else(|e| e.into_inner());
        st.bytes += n as u64;
        st.skipped = cut.skipped;
        st.resyncs = cut.resyncs;
        st.runs = cut.runs;
        if !cut.es.is_empty() {
            st.pictures = Some(cut.video.is_some() || cut.sound.is_empty());
        }
        for s in made {
            st.kept += s.data.len();
            st.segs.push_back(s);
        }
        for _ in 0..behind(&st.segs, sh.reading.load(Ordering::Acquire)) {
            if let Some(s) = st.segs.pop_front() {
                st.kept -= s.data.len();
            }
        }
        // the window: KEEP_S seconds and KEEP_BYTES at most (the newest always kept)
        while st.segs.len() > 1 && (st.kept > KEEP_BYTES || st.segs.iter().map(|s| s.duration).sum::<f64>() > KEEP_S) {
            if let Some(s) = st.segs.pop_front() {
                st.kept -= s.data.len();
            }
        }
        if let Err(e) = r {
            st.error = Some(e);
            drop(st);
            sh.cv.notify_all();
            return;
        }
        drop(st);
        sh.cv.notify_all();
    }
}

#[cfg(test)]
pub(crate) mod tests;
