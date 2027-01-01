//! RTSP (RFC 2326): an IP camera's live stream (or any RTSP server's), played as a live MPEG-TS channel is. The client
//! asks OPTIONS, DESCRIBE (the SDP, RFC 8866), SETUP for one video track and one sound track it plays, PLAY; it keeps
//! the session alive (GET_PARAMETER, else OPTIONS, at half the session's timeout), sends RTCP receiver reports, and
//! TEARDOWN when it closes. The RTP packets are put back in order (rtp::Jitter), their media taken out (rtp::Depack),
//! lined up by the RTCP sender reports (lip sync), and written as an MPEG transport stream (mux.rs) that tslive.rs
//! cuts into segments for hls.rs: so pictures, sound, live position and the player's handling are a live channel's.
//!
//! Transport: RTP over the RTSP connection (interleaved, RTP/AVP/TCP) first: nothing is listened on, so there's
//! nothing for a firewall to ask about, and it goes through NAT. UDP (RTP/AVP unicast) only when the server refuses
//! TCP (461, or an answer with no interleaved channels): its two sockets are bound to the local address of the RTSP
//! connection's own socket, never to every interface. Multicast RTSP and rtsps:// are refused by name.
//!
//! Passwords: Digest (RFC 7616; MD5 or SHA-256 from Windows' BCrypt) whenever the camera offers it; Basic (the password
//! readable on the network) only when it is the only scheme offered and the host said the user agreed
//! (Credentials::allow_basic). Credentials come with each playback (set_credentials on its threads, from
//! rp_set_credentials), or from user:password@ in the address; nothing keeps them past the playback, and no error text,
//! title or statistic holds them (`Url::shown` is the address without them).
//!
//! Live only: a server's a=range is not a length; PLAY asks from now and there is no seeking.
//! A stream that sends nothing for SILENCE, or whose connection drops, is reconnected: RECONNECT_WAITS between tries.

pub mod mux;
pub mod rtp;

use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub type Result<T> = std::result::Result<T, String>;

// ---- what the errors say (one plain sentence each; net::code_of turns them into the interface's codes) ------------
pub const AUTH_NEEDED: &str = "the camera asks for a user name and password";
pub const AUTH_WRONG: &str = "the camera refused the user name or password";
pub const AUTH_BASIC: &str = "the camera only takes a password sent readable on the network (Basic)";
pub const RTSPS: &str = "rtsps:// (RTSP over TLS) is not supported yet";
pub const MULTICAST: &str = "multicast RTSP is not supported yet";
pub const STOPPED: &str = "the connection was lost: the camera stopped sending";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
/// A reconnect's answers are waited for this long: a camera that has stopped answering is asked again sooner (the
/// next wait), rather than after ANSWER_TIMEOUT.
const RECONNECT_ANSWER: Duration = Duration::from_secs(3);
const MAX_HEAD: usize = 64 * 1024;
const MAX_BODY: usize = 1 << 20;
const MAX_REDIRECTS: usize = 10;
/// No RTP for this long: the stream is taken for lost and reconnected.
pub const SILENCE: Duration = Duration::from_secs(4);
/// Waits before each reconnect (then the stream is given up): 6 tries over about 15 s.
pub const RECONNECT_WAITS: [u64; 6] = [500, 1000, 2000, 4000, 4000, 4000];
/// Receiver reports this often.
const RR_EVERY: Duration = Duration::from_secs(2);
const PUMP_SLICE: Duration = Duration::from_millis(10);
/// Presentation times start here (90 kHz): positive, and room for a sound frame a little before the first picture.
const PTS_BASE: i64 = 90_000 * 10;
/// After a reconnect the times jump on by this much (a new run of segments, from its first keyframe).
const RECONNECT_JUMP: i64 = 90_000 * 10;
/// The first units wait at most this long for every track's first sender report (over UDP they come on sockets of
/// their own, a little after the first packets), so the tracks are lined up by them from the first unit on.
const SR_WAIT: Duration = Duration::from_millis(500);

// ---- credentials --------------------------------------------------------------------------------------------------------
/// A user name and password for one playback. Debug never shows the password; it is overwritten when dropped.
pub struct Credentials {
    pub user: String,
    pub password: String,
    pub allow_basic: bool,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Credentials {{ user: {:?}, password: (hidden), allow_basic: {} }}", self.user, self.allow_basic)
    }
}

impl Drop for Credentials {
    fn drop(&mut self) {
        // SAFETY: zeros are valid UTF-8; the string is dropped right after
        unsafe {
            for b in self.password.as_bytes_mut() {
                std::ptr::write_volatile(b, 0);
            }
        }
    }
}

thread_local! {
    static CREDS: std::cell::RefCell<Option<Arc<Credentials>>> = const { std::cell::RefCell::new(None) };
}

/// Streams opened on this thread from now on use `c` (a playback's threads set their playback's).
pub fn set_credentials(c: Option<Arc<Credentials>>) {
    CREDS.with(|x| *x.borrow_mut() = c);
}

pub fn credentials() -> Option<Arc<Credentials>> {
    CREDS.with(|x| x.borrow().clone())
}

// ---- addresses ----------------------------------------------------------------------------------------------------------
pub fn is_rtsp(path: &str) -> bool {
    let l = path.get(..8).unwrap_or(path).to_ascii_lowercase();
    l.starts_with("rtsp://") || l.starts_with("rtsps://")
}

#[derive(Clone, Debug, PartialEq)]
pub struct Url {
    pub host: String,
    pub port: u16,
    /// From the first / on (query kept).
    pub path: String,
    pub user: Option<String>,
    pub password: Option<String>,
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl Url {
    pub fn parse(url: &str) -> Result<Url> {
        let u = url.trim();
        let lower = u.get(..8).unwrap_or(u).to_ascii_lowercase();
        if lower.starts_with("rtsps://") {
            return Err(RTSPS.into());
        }
        if !lower.starts_with("rtsp://") {
            return Err("not an rtsp:// address".into());
        }
        let rest = &u[7..];
        let (auth_host, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let (userinfo, hostport) = match auth_host.rfind('@') {
            Some(i) => (Some(&auth_host[..i]), &auth_host[i + 1..]),
            None => (None, auth_host),
        };
        let (host, port) = if let Some(h) = hostport.strip_prefix('[') {
            let end = h.find(']').ok_or("not an rtsp address reelport reads: an unclosed [ in its host")?;
            let port = h[end + 1..].strip_prefix(':');
            (h[..end].to_string(), port)
        } else {
            match hostport.rsplit_once(':') {
                Some((h, p)) => (h.to_string(), Some(p)),
                None => (hostport.to_string(), None),
            }
        };
        if host.is_empty() {
            return Err("not an rtsp address reelport reads: it names no host".into());
        }
        let port = match port {
            None | Some("") => 554,
            Some(p) => p.parse::<u16>().ok().filter(|&p| p > 0).ok_or("not an rtsp address reelport reads: its port is not a number from 1 to 65535")?,
        };
        let (user, password) = match userinfo {
            Some(ui) => match ui.split_once(':') {
                Some((a, b)) => (Some(pct_decode(a)), Some(pct_decode(b))),
                None => (Some(pct_decode(ui)), None),
            },
            None => (None, None),
        };
        Ok(Url { host, port, path: path.to_string(), user, password })
    }

    fn host_port(&self) -> String {
        let h = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        if self.port == 554 {
            h
        } else {
            format!("{h}:{}", self.port)
        }
    }

    /// The address as sent in requests and shown anywhere: no user name or password.
    pub fn shown(&self) -> String {
        format!("rtsp://{}{}", self.host_port(), self.path)
    }

    /// A location (absolute, or a path on this server) as an address.
    fn join(&self, loc: &str) -> Result<Url> {
        if is_rtsp(loc) {
            return Url::parse(loc);
        }
        let mut u = self.clone();
        u.path = if loc.starts_with('/') { loc.to_string() } else { format!("{}/{}", self.path.trim_end_matches('/'), loc) };
        Ok(u)
    }
}

/// What a title or an error calls an rtsp address: its last path part (no query), else its host.
pub fn name_of(url: &str) -> String {
    match Url::parse(url) {
        Ok(u) => {
            let p = u.path.split(['?', '#']).next().unwrap_or("");
            let last = p.rsplit('/').find(|s| !s.is_empty()).map(pct_decode).unwrap_or_default();
            if last.is_empty() {
                u.host
            } else {
                last
            }
        }
        Err(_) => String::new(),
    }
}

/// An address with any user name and password taken out (for errors and logs).
pub fn shown(url: &str) -> String {
    Url::parse(url).map(|u| u.shown()).unwrap_or_else(|_| "the rtsp address".into())
}

// ---- hashes and random octets from Windows (bcrypt.dll; elsewhere: hash.rs) ----------------------------------------------------------------
#[cfg(windows)]
#[allow(non_snake_case)]
mod bcrypt {
    use std::ffi::c_void;
    windows_api! {
        #[link(name = "bcrypt")]
        extern "system" {
            pub fn BCryptOpenAlgorithmProvider(alg: *mut *mut c_void, id: *const u16, implementation: *const u16, flags: u32) -> i32;
            pub fn BCryptCloseAlgorithmProvider(alg: *mut c_void, flags: u32) -> i32;
            pub fn BCryptHash(alg: *mut c_void, secret: *const u8, secret_len: u32, input: *const u8, input_len: u32, output: *mut u8, output_len: u32) -> i32;
            pub fn BCryptGenRandom(alg: *mut c_void, buf: *mut u8, len: u32, flags: u32) -> i32;
        }
    }
}

/// The hash of `data` as lower-case hex: "MD5" or "SHA256".
#[cfg(not(windows))]
pub fn hash_hex(alg: &str, data: &[u8]) -> Result<String> {
    let of = |b: &[u8]| b.iter().map(|b| format!("{b:02x}")).collect();
    Ok(if alg == "MD5" { of(&crate::hash::md5(data)) } else { of(&crate::hash::sha256(data)) })
}

/// The hash of `data` as lower-case hex: "MD5" or "SHA256" by Windows' BCrypt.
#[cfg(windows)]
pub fn hash_hex(alg: &str, data: &[u8]) -> Result<String> {
    let id: Vec<u16> = alg.encode_utf16().chain(std::iter::once(0)).collect();
    let mut h = std::ptr::null_mut();
    // SAFETY: a NUL-terminated algorithm name; BCrypt writes the handle
    let s = unsafe { bcrypt::BCryptOpenAlgorithmProvider(&mut h, id.as_ptr(), std::ptr::null(), 0) };
    if s < 0 {
        return Err(format!("Windows' {alg} couldn't start (status 0x{:08x})", s as u32));
    }
    let mut out = [0u8; 32];
    let n = if alg == "MD5" { 16 } else { 32 };
    // SAFETY: the handle is live; input and output buffers are as long as given
    let s = unsafe { bcrypt::BCryptHash(h, std::ptr::null(), 0, data.as_ptr(), data.len() as u32, out.as_mut_ptr(), n) };
    // SAFETY: the handle BCrypt gave
    unsafe { bcrypt::BCryptCloseAlgorithmProvider(h, 0) };
    if s < 0 {
        return Err(format!("Windows' {alg} failed (status 0x{:08x})", s as u32));
    }
    Ok(out[..n as usize].iter().map(|b| format!("{b:02x}")).collect())
}

/// Fills `buf` with random octets.
fn random(buf: &mut [u8]) {
    #[cfg(not(windows))]
    crate::hash::random(buf);
    // SAFETY: the system's preferred generator (no handle), into a buffer as long as given
    #[cfg(windows)]
    unsafe {
        bcrypt::BCryptGenRandom(std::ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32, 2)
    };
}

fn random_hex(n: usize) -> String {
    let mut b = vec![0u8; n];
    random(&mut b);
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn random_u32() -> u32 {
    let mut b = [0u8; 4];
    random(&mut b);
    u32::from_le_bytes(b)
}

// ---- messages ---------------------------------------------------------------------------------------------------------
#[derive(Debug, Default)]
pub struct Reply {
    pub status: u32,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    pub fn all(&self, name: &str) -> Vec<&str> {
        self.headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str()).collect()
    }
    fn cseq(&self) -> Option<u32> {
        self.header("CSeq").and_then(|v| v.trim().parse().ok())
    }
}

/// What comes in on the RTSP connection: an interleaved packet, an answer, or a request from the server.
#[derive(Debug)]
pub enum Incoming {
    Data(u8, Vec<u8>),
    Reply(Reply),
    Request(String, u32),
}

/// Takes one message off the front of `buf` (None: more octets needed). Malformed input is an error.
pub fn take_message(buf: &mut Vec<u8>) -> Result<Option<Incoming>> {
    if buf.is_empty() {
        return Ok(None);
    }
    if buf[0] == b'$' {
        if buf.len() < 4 {
            return Ok(None);
        }
        let n = u16::from_be_bytes([buf[2], buf[3]]) as usize;
        if buf.len() < 4 + n {
            return Ok(None);
        }
        let ch = buf[1];
        let data = buf[4..4 + n].to_vec();
        buf.drain(..4 + n);
        return Ok(Some(Incoming::Data(ch, data)));
    }
    // a message's head ends at an empty line; stray octets before a message (a server's CRLF keep-alive) are skipped
    while buf.first().is_some_and(|&b| b == b'\r' || b == b'\n') {
        buf.remove(0);
    }
    if buf.is_empty() {
        return Ok(None);
    }
    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| (p, 4)).or_else(|| buf.windows(2).position(|w| w == b"\n\n").map(|p| (p, 2))) else {
        if buf.len() > MAX_HEAD {
            return Err("the server sent an answer whose head is too long".into());
        }
        return Ok(None);
    };
    let head = String::from_utf8_lossy(&buf[..end.0]).into_owned();
    let mut lines = head.lines();
    let first = lines.next().unwrap_or("").trim().to_string();
    let mut headers = Vec::new();
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            if headers.len() < 200 {
                headers.push((k.trim().to_string(), v.trim().to_string()));
            }
        }
    }
    let len = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("Content-Length")).map(|(_, v)| v.trim().parse::<usize>().map_err(|_| "the server sent an answer with a bad Content-Length".to_string())).transpose()?.unwrap_or(0);
    if len > MAX_BODY {
        return Err(format!("the server sent an answer of {len} octets (at most {MAX_BODY} are read)"));
    }
    let total = end.0 + end.1 + len;
    if buf.len() < total {
        return Ok(None);
    }
    let body = buf[end.0 + end.1..total].to_vec();
    buf.drain(..total);
    if let Some(rest) = first.strip_prefix("RTSP/") {
        let status = rest.split_whitespace().nth(1).and_then(|s| s.parse::<u32>().ok()).ok_or_else(|| "the server sent an answer with no status".to_string())?;
        return Ok(Some(Incoming::Reply(Reply { status, headers, body })));
    }
    let method = first.split_whitespace().next().unwrap_or("").to_string();
    let cseq = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("CSeq")).and_then(|(_, v)| v.trim().parse().ok()).unwrap_or(0);
    if method.is_empty() || !first.ends_with("RTSP/1.0") {
        return Err("the server sent something that is not RTSP".into());
    }
    Ok(Some(Incoming::Request(method, cseq)))
}

// ---- the SDP ----------------------------------------------------------------------------------------------------------
#[derive(Clone, Debug, Default)]
pub struct Media {
    pub kind: String,
    pub pt: u8,
    pub encoding: String,
    pub clock: u32,
    pub channels: u32,
    pub fmtp: HashMap<String, String>,
    pub control: String,
    pub multicast: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Sdp {
    pub control: String,
    pub media: Vec<Media>,
    pub range: Option<String>,
}

pub fn parse_sdp(text: &str) -> Sdp {
    let mut sdp = Sdp::default();
    let mut cur: Option<Media> = None;
    for line in text.lines().take(10_000) {
        let line = line.trim();
        if let Some(m) = line.strip_prefix("m=") {
            if let Some(c) = cur.take() {
                sdp.media.push(c);
            }
            let p: Vec<&str> = m.split_whitespace().collect();
            let pt = p.get(3).and_then(|x| x.parse::<u8>().ok()).unwrap_or(255);
            let (encoding, clock) = match pt {
                0 => ("PCMU", 8000),
                8 => ("PCMA", 8000),
                _ => ("", 90000),
            };
            cur = Some(Media { kind: p.first().unwrap_or(&"").to_ascii_lowercase(), pt, encoding: encoding.into(), clock, channels: 1, ..Default::default() });
            continue;
        }
        let Some(a) = line.strip_prefix("a=").or_else(|| line.strip_prefix("c=")) else { continue };
        if line.starts_with("c=") {
            // c=IN IP4 239.0.0.1/16: a multicast group
            let addr = a.split_whitespace().nth(2).unwrap_or("").split('/').next().unwrap_or("");
            let mc = addr.parse::<IpAddr>().is_ok_and(|ip| ip.is_multicast());
            if let Some(c) = cur.as_mut() {
                c.multicast = mc;
            }
            continue;
        }
        let (name, value) = a.split_once(':').unwrap_or((a, ""));
        match (cur.as_mut(), name.to_ascii_lowercase().as_str()) {
            (None, "control") => sdp.control = value.trim().to_string(),
            (None, "range") => sdp.range = Some(value.trim().to_string()),
            (Some(c), "control") => c.control = value.trim().to_string(),
            (Some(c), "rtpmap") => {
                let mut it = value.splitn(2, char::is_whitespace);
                if it.next().and_then(|x| x.trim().parse::<u8>().ok()) == Some(c.pt) {
                    let e: Vec<&str> = it.next().unwrap_or("").trim().split('/').collect();
                    c.encoding = e.first().unwrap_or(&"").to_string();
                    c.clock = e.get(1).and_then(|x| x.parse().ok()).filter(|&x| x > 0).unwrap_or(90000);
                    c.channels = e.get(2).and_then(|x| x.parse().ok()).filter(|&x| x > 0).unwrap_or(1);
                }
            }
            (Some(c), "fmtp") => {
                let mut it = value.splitn(2, char::is_whitespace);
                if it.next().and_then(|x| x.trim().parse::<u8>().ok()) == Some(c.pt) {
                    for kv in it.next().unwrap_or("").split(';') {
                        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
                        if !k.trim().is_empty() {
                            c.fmtp.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(c) = cur.take() {
        sdp.media.push(c);
    }
    sdp
}

/// A track reelport plays: its depacketizer set up from the SDP, and what goes into the transport stream.
pub struct TrackPlan {
    pub media: Media,
    pub depack: rtp::Depack,
    pub video: Option<mux::Video>,
    pub sound: Option<mux::Sound>,
    pub asc: Option<rtp::Asc>,
    pub name: &'static str,
}

/// The track plan for one SDP media section (Err: why it isn't played).
pub fn plan(m: &Media) -> Result<TrackPlan> {
    let enc = m.encoding.to_ascii_uppercase();
    let f = |k: &str| m.fmtp.get(k).map(String::as_str);
    let mut d;
    let (mut video, mut sound, mut asc, name) = (None, None, None, "");
    match (m.kind.as_str(), enc.as_str()) {
        ("video", "H264") => {
            if f("packetization-mode").is_some_and(|v| v.trim() == "2") {
                return Err("H.264 in interleaved mode (packetization-mode 2) is not played yet".into());
            }
            d = rtp::Depack::new(rtp::Codec::H264);
            for ps in f("sprop-parameter-sets").unwrap_or("").split(',') {
                if let Some(b) = rtp::base64(ps.trim()).filter(|b| !b.is_empty()) {
                    d.params.extend_from_slice(&[0, 0, 0, 1]);
                    d.params.extend_from_slice(&b);
                }
            }
            video = Some(mux::Video::H264);
            return Ok(TrackPlan { media: m.clone(), depack: d, video, sound, asc, name: "H.264" });
        }
        ("video", "H265" | "HEVC") => {
            d = rtp::Depack::new(rtp::Codec::Hevc);
            for k in ["sprop-vps", "sprop-sps", "sprop-pps"] {
                for ps in f(k).unwrap_or("").split(',') {
                    if let Some(b) = rtp::base64(ps.trim()).filter(|b| !b.is_empty()) {
                        d.params.extend_from_slice(&[0, 0, 0, 1]);
                        d.params.extend_from_slice(&b);
                    }
                }
            }
            d.donl = f("sprop-max-don-diff").and_then(|v| v.trim().parse::<u32>().ok()).unwrap_or(0) > 0;
            video = Some(mux::Video::Hevc);
            return Ok(TrackPlan { media: m.clone(), depack: d, video, sound, asc, name: "HEVC" });
        }
        ("audio", "MPEG4-GENERIC") => {
            let mode = f("mode").unwrap_or("").to_ascii_lowercase();
            if !mode.starts_with("aac") {
                return Err(format!("MPEG-4 sound in mode {mode} is not played yet (AAC-hbr and AAC-lbr are)"));
            }
            let cfg = rtp::hex(f("config").unwrap_or("")).ok_or("the camera's AAC has no configuration in its SDP")?;
            let a = rtp::asc(&mut rtp::Bits { d: &cfg, at: 0 }).ok_or("the camera's AAC configuration is not one reelport plays (AAC-LC, Main, SSR, LTP, or HE-AAC over them)")?;
            d = rtp::Depack::new(rtp::Codec::AacGeneric);
            let num = |k: &str, def: u32| f(k).and_then(|v| v.trim().parse::<u32>().ok()).unwrap_or(def).min(32);
            d.size_len = num("sizelength", 0);
            d.index_len = num("indexlength", 0);
            d.delta_len = num("indexdeltalength", 0);
            d.constant = num("constantsize", 0) as usize;
            d.frame = a.frame;
            asc = Some(a);
            sound = Some(mux::Sound::Adts);
            let _ = name;
            return Ok(TrackPlan { media: m.clone(), depack: d, video, sound, asc, name: "AAC" });
        }
        ("audio", "MP4A-LATM") => {
            if f("cpresent").is_some_and(|v| v.trim() != "0") {
                return Err("AAC in LATM with its configuration in the stream (cpresent=1) is not played yet".into());
            }
            let cfg = rtp::hex(f("config").unwrap_or("")).ok_or("the camera's LATM AAC has no configuration in its SDP")?;
            let a = rtp::latm_config(&cfg).ok_or("the camera's LATM configuration is not one reelport plays")?;
            d = rtp::Depack::new(rtp::Codec::AacLatm);
            d.frame = a.frame;
            asc = Some(a);
            sound = Some(mux::Sound::Adts);
            return Ok(TrackPlan { media: m.clone(), depack: d, video, sound, asc, name: "AAC (LATM)" });
        }
        ("audio", "OPUS") => {
            d = rtp::Depack::new(rtp::Codec::Opus);
            sound = Some(mux::Sound::Opus { channels: 2 });
            return Ok(TrackPlan { media: m.clone(), depack: d, video, sound, asc, name: "Opus" });
        }
        ("audio", "PCMU" | "PCMA") => {
            if m.channels != 1 || m.clock != 8000 {
                return Err(format!("G.711 at {} Hz with {} channels is not played yet (8,000 Hz mono is)", m.clock, m.channels));
            }
            let u = enc == "PCMU";
            d = rtp::Depack::new(if u { rtp::Codec::Pcmu } else { rtp::Codec::Pcma });
            sound = Some(if u { mux::Sound::Ulaw } else { mux::Sound::Alaw });
            return Ok(TrackPlan { media: m.clone(), depack: d, video, sound, asc, name: if u { "G.711 mu-law" } else { "G.711 A-law" } });
        }
        _ => {}
    }
    Err(format!("{} in {} is not played", if m.encoding.is_empty() { "payload type ".to_string() + &m.pt.to_string() } else { m.encoding.clone() }, m.kind))
}

// ---- the connection -----------------------------------------------------------------------------------------------------
#[derive(Clone, Debug)]
enum Auth {
    None,
    Basic,
    Digest { realm: String, nonce: String, opaque: Option<String>, qop: bool, sha256: bool, nc: u32 },
}

/// Test switches (REELPORT_TEST_RTSP, comma separated): nokeepalive (no keep-alive requests: the control for the
/// session timeout), nosr (sender reports ignored: lip sync from RTP-Info or arrival), nortpinfo (RTP-Info ignored),
/// udp (UDP asked first, as when TCP is refused), panic (a planted panic at the first packet depacketized: the
/// hostile loop's control), nocushion (playing starts with the first segment: hls.rs's start cushion's control),
/// noconceal (a picture with parts lost is not concealed and a damaged live MPEG-TS picture waits for the next keyframe
/// again, as before: the concealment's control; player.rs, mpeg.rs).
/// REELPORT_RTSP_DUMP=FILE writes the transport stream made (the tests compare its pictures).
#[derive(Clone, Debug, Default)]
pub struct Switches {
    pub no_keepalive: bool,
    pub no_sr: bool,
    pub no_rtp_info: bool,
    pub udp_first: bool,
    pub panic: bool,
    pub dump: Option<std::path::PathBuf>,
    /// How long an answer is waited for (None: ANSWER_TIMEOUT).
    pub answer_timeout: Option<Duration>,
    /// Reconnect waits (None: RECONNECT_WAITS).
    pub reconnect_waits: Option<Vec<u64>>,
}

impl Switches {
    pub fn from_env() -> Switches {
        let v = std::env::var("REELPORT_TEST_RTSP").unwrap_or_default();
        let has = |k: &str| v.split(',').any(|x| x.trim() == k);
        Switches { no_keepalive: has("nokeepalive"), no_sr: has("nosr"), no_rtp_info: has("nortpinfo"), udp_first: has("udp"), panic: has("panic"), dump: std::env::var_os("REELPORT_RTSP_DUMP").map(Into::into), ..Default::default() }
    }
}

struct Conn {
    sock: TcpStream,
    buf: Vec<u8>,
    /// Interleaved packets that came while an answer was waited for.
    early: VecDeque<(u8, Vec<u8>)>,
    cseq: u32,
    url: Url,
    session: Option<String>,
    timeout: u64,
    auth: Auth,
    creds: Option<Arc<Credentials>>,
    agent: String,
    public: String,
    stop: Arc<AtomicBool>,
    answer_timeout: Duration,
}

impl Conn {
    fn open(url: &Url, creds: Option<Arc<Credentials>>, stop: Arc<AtomicBool>, answer_timeout: Duration) -> Result<Conn> {
        let addrs: Vec<SocketAddr> = (url.host.as_str(), url.port).to_socket_addrs().map_err(|_| "can't reach the server: no network, or the server's name isn't known".to_string())?.collect();
        let mut last = String::from("can't reach the server: no address for its name");
        for a in addrs {
            match TcpStream::connect_timeout(&a, CONNECT_TIMEOUT) {
                Ok(sock) => {
                    let _ = sock.set_nodelay(true);
                    let _ = sock.set_read_timeout(Some(Duration::from_millis(20)));
                    let _ = sock.set_write_timeout(Some(Duration::from_secs(10)));
                    return Ok(Conn { sock, buf: Vec::new(), early: VecDeque::new(), cseq: 0, url: url.clone(), session: None, timeout: 60, auth: Auth::None, creds, agent: crate::net::user_agent(), public: String::new(), stop, answer_timeout });
                }
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => last = format!("can't reach the server: it didn't answer in {} s", CONNECT_TIMEOUT.as_secs()),
                Err(_) => last = "can't reach the server: the server refused the connection".into(),
            }
        }
        Err(last)
    }

    fn user_pass(&self) -> Option<(String, String, bool)> {
        if let Some(c) = &self.creds {
            return Some((c.user.clone(), c.password.clone(), c.allow_basic));
        }
        self.url.user.clone().map(|u| (u, self.url.password.clone().unwrap_or_default(), false))
    }

    fn authorization(&mut self, method: &str, uri: &str) -> Result<Option<String>> {
        let Some((user, pass, _)) = self.user_pass() else { return Ok(None) };
        Ok(match &mut self.auth {
            Auth::None => None,
            Auth::Basic => Some(format!("Basic {}", rtp::base64_encode(format!("{user}:{pass}").as_bytes()))),
            Auth::Digest { realm, nonce, opaque, qop, sha256, nc } => {
                let alg = if *sha256 { "SHA256" } else { "MD5" };
                let mut v = format!("Digest username=\"{user}\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{uri}\"");
                let resp = if *qop {
                    *nc += 1;
                    let cnonce = random_hex(8);
                    v += &format!(", qop=auth, nc={:08x}, cnonce=\"{cnonce}\"", *nc);
                    digest_response(alg, &user, realm, &pass, method, uri, nonce, Some((*nc, &cnonce)))?
                } else {
                    digest_response(alg, &user, realm, &pass, method, uri, nonce, None)?
                };
                v += &format!(", response=\"{resp}\"");
                if let Some(o) = opaque {
                    v += &format!(", opaque=\"{o}\"");
                }
                if *sha256 {
                    v += ", algorithm=SHA-256";
                }
                Some(v)
            }
        })
    }

    fn send(&mut self, method: &str, uri: &str, extra: &[(&str, String)]) -> Result<u32> {
        self.cseq += 1;
        let mut req = format!("{method} {uri} RTSP/1.0\r\nCSeq: {}\r\nUser-Agent: {}\r\n", self.cseq, self.agent);
        if let Some(a) = self.authorization(method, uri)? {
            req += &format!("Authorization: {a}\r\n");
        }
        if let Some(s) = &self.session {
            req += &format!("Session: {s}\r\n");
        }
        for (k, v) in extra {
            req += &format!("{k}: {v}\r\n");
        }
        req += "\r\n";
        self.sock.write_all(req.as_bytes()).map_err(|_| "the connection was lost: the camera closed it".to_string())?;
        Ok(self.cseq)
    }

    /// Reads what's there (Ok(false): nothing in the read's slice); an error when the connection closed.
    fn fill(&mut self) -> Result<bool> {
        let mut b = [0u8; 65536];
        match self.sock.read(&mut b) {
            Ok(0) => Err("the connection was lost: the camera closed it".into()),
            Ok(n) => {
                self.buf.extend_from_slice(&b[..n]);
                Ok(true)
            }
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => Ok(false),
            Err(_) => Err("the connection was lost: the camera closed it".into()),
        }
    }

    /// The answer to request `cseq` (packets that come first are kept for later).
    fn answer(&mut self, cseq: u32) -> Result<Reply> {
        let t0 = Instant::now();
        loop {
            while let Some(m) = take_message(&mut self.buf)? {
                match m {
                    Incoming::Data(ch, d) => {
                        if self.early.len() < 4096 {
                            self.early.push_back((ch, d));
                        }
                    }
                    Incoming::Reply(r) if r.cseq().is_none_or(|c| c == cseq) => return Ok(r),
                    Incoming::Reply(_) => {}
                    Incoming::Request(_, c) => self.not_implemented(c),
                }
            }
            if self.stop.load(Ordering::Acquire) {
                return Err("playback is closing".into());
            }
            if t0.elapsed() > self.answer_timeout {
                return Err(format!("the server didn't answer in time ({} s)", self.answer_timeout.as_secs_f64()));
            }
            self.fill()?;
        }
    }

    fn not_implemented(&mut self, cseq: u32) {
        let _ = self.sock.write_all(format!("RTSP/1.0 501 Not Implemented\r\nCSeq: {cseq}\r\n\r\n").as_bytes());
    }

    /// A request and its answer; a 401 is answered once with the credentials (Digest preferred).
    fn request(&mut self, method: &str, uri: &str, extra: &[(&str, String)]) -> Result<Reply> {
        let mut tried = false;
        loop {
            let c = self.send(method, uri, extra)?;
            let r = self.answer(c)?;
            if r.status != 401 {
                if let Some(s) = r.header("Session") {
                    let mut parts = s.split(';');
                    self.session = parts.next().map(|x| x.trim().to_string()).filter(|x| !x.is_empty());
                    for p in parts {
                        if let Some(t) = p.trim().strip_prefix("timeout=") {
                            self.timeout = t.trim().parse().ok().filter(|&t: &u64| t >= 2).unwrap_or(60);
                        }
                    }
                }
                return Ok(r);
            }
            // which schemes the camera offers
            let offers = r.all("WWW-Authenticate");
            let digest = offers.iter().filter(|o| o.to_ascii_lowercase().starts_with("digest")).map(|o| digest_params(&o[6..])).max_by_key(|p| p.get("algorithm").is_some_and(|a| a.eq_ignore_ascii_case("SHA-256")));
            let basic = offers.iter().any(|o| o.to_ascii_lowercase().starts_with("basic"));
            let stale = digest.as_ref().and_then(|p| p.get("stale")).is_some_and(|s| s.eq_ignore_ascii_case("true"));
            let Some((_, _, allow_basic)) = self.user_pass() else {
                return Err(if digest.is_none() && basic { format!("{AUTH_NEEDED}: {AUTH_BASIC}") } else { AUTH_NEEDED.into() });
            };
            if tried && !stale {
                return Err(AUTH_WRONG.into());
            }
            tried = true;
            if let Some(p) = digest {
                let alg = p.get("algorithm").map(|a| a.to_ascii_uppercase()).unwrap_or_else(|| "MD5".into());
                if alg != "MD5" && alg != "SHA-256" {
                    return Err(format!("{AUTH_NEEDED}, by a Digest kind reelport doesn't know ({alg})"));
                }
                let qop = p.get("qop").is_some_and(|q| q.split(',').any(|x| x.trim().eq_ignore_ascii_case("auth")));
                self.auth = Auth::Digest { realm: p.get("realm").cloned().unwrap_or_default(), nonce: p.get("nonce").cloned().unwrap_or_default(), opaque: p.get("opaque").cloned(), qop, sha256: alg == "SHA-256", nc: 0 };
            } else if basic {
                if !allow_basic {
                    return Err(AUTH_BASIC.into());
                }
                self.auth = Auth::Basic;
            } else {
                return Err(format!("{AUTH_NEEDED}, by a scheme reelport doesn't know"));
            }
        }
    }
}

/// A Digest response (RFC 7616 3.4.1; RFC 2069's form without qop): `alg` "MD5" or "SHA256"; `qop`: the nonce count
/// and client nonce when qop=auth.
#[allow(clippy::too_many_arguments)]
pub fn digest_response(alg: &str, user: &str, realm: &str, pass: &str, method: &str, uri: &str, nonce: &str, qop: Option<(u32, &str)>) -> Result<String> {
    let ha1 = hash_hex(alg, format!("{user}:{realm}:{pass}").as_bytes())?;
    let ha2 = hash_hex(alg, format!("{method}:{uri}").as_bytes())?;
    match qop {
        Some((nc, cnonce)) => hash_hex(alg, format!("{ha1}:{nonce}:{nc:08x}:{cnonce}:auth:{ha2}").as_bytes()),
        None => hash_hex(alg, format!("{ha1}:{nonce}:{ha2}").as_bytes()),
    }
}

pub(crate) fn digest_params(s: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() && out.len() < 32 {
        while i < b.len() && (b[i] == b' ' || b[i] == b',') {
            i += 1;
        }
        let Some(eq) = s[i..].find('=') else { break };
        let k = s[i..i + eq].trim().to_ascii_lowercase();
        i += eq + 1;
        let v = if b.get(i) == Some(&b'"') {
            let end = s[i + 1..].find('"').map_or(s.len(), |e| i + 1 + e);
            let v = s[i + 1..end].to_string();
            i = end + 1;
            v
        } else {
            let end = s[i..].find(',').map_or(s.len(), |e| i + e);
            let v = s[i..end].trim().to_string();
            i = end;
            v
        };
        out.insert(k, v);
    }
    out
}

// ---- statistics ----------------------------------------------------------------------------------------------------------
#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub transport: &'static str,
    pub state: &'static str,
    pub video: String,
    pub sound: String,
    pub auth: &'static str,
    pub lip_sync: &'static str,
    pub reconnects: u64,
    pub packets: u64,
    pub lost: u64,
    pub late: u64,
    pub repeated: u64,
    pub damaged_pictures: u64,
    pub skipped: u64,
    pub keepalives: u64,
    pub reports_sent: u64,
    pub reports_received: u64,
    pub sound_offset_ms: f64,
    pub last_error: String,
}

impl Stats {
    pub fn json(&self) -> String {
        format!(
            ",\"rtsp\":{{\"transport\":{},\"state\":{},\"video\":{},\"sound\":{},\"auth\":{},\"lip_sync\":{},\"reconnects\":{},\"packets\":{},\"lost\":{},\"late\":{},\"repeated\":{},\"damaged_pictures\":{},\"skipped\":{},\"keepalives\":{},\"reports_sent\":{},\"reports_received\":{},\"sound_offset_ms\":{:.1},\"last_error\":{}}}",
            crate::json_str(self.transport),
            crate::json_str(self.state),
            crate::json_str(&self.video),
            crate::json_str(&self.sound),
            crate::json_str(self.auth),
            crate::json_str(self.lip_sync),
            self.reconnects,
            self.packets,
            self.lost,
            self.late,
            self.repeated,
            self.damaged_pictures,
            self.skipped,
            self.keepalives,
            self.reports_sent,
            self.reports_received,
            self.sound_offset_ms,
            crate::json_str(&self.last_error)
        )
    }
}

// ---- a playing session ---------------------------------------------------------------------------------------------------
/// One track while playing.
struct Track {
    plan: TrackPlan,
    jitter: rtp::Jitter,
    /// Interleaved channel (TCP) of its RTP; UDP: its sockets' index.
    channel: u8,
    /// The extended time stamp (wraps at 2^32 unwrapped) and the last raw one.
    ext: Option<(i64, u32)>,
    /// (extended time stamp, seconds on the session's clock) a time stamp is placed from.
    anchor: Option<(i64, f64)>,
    /// The last sender report: (NTP seconds, RTP time stamp, when it came, its middle 32 bits).
    sr: Option<(f64, u32, Instant, u32)>,
    rtp_info: Option<u32>,
    ssrc: u32,
    /// RFC 3550 A.8 interarrival jitter (time stamp units) and the last transit time.
    jitter_est: f64,
    transit: Option<f64>,
    expected_prior: u64,
    received_prior: u64,
    udp: Option<(Arc<UdpSocket>, Arc<UdpSocket>, SocketAddr, SocketAddr)>,
}

impl Track {
    fn extend(&mut self, ts: u32) -> i64 {
        let e = match self.ext {
            None => ts as i64,
            Some((e, last)) => e + ts.wrapping_sub(last) as i32 as i64,
        };
        self.ext = Some((e, ts));
        e
    }
}

/// What a live RTSP stream is while being read: its transport stream comes out of `read`.
pub struct Stream {
    url: Url,
    creds: Option<Arc<Credentials>>,
    stop: Arc<AtomicBool>,
    conn: Option<Conn>,
    tracks: Vec<Track>,
    tcp: bool,
    udp_rx: Option<Receiver<(usize, bool, Vec<u8>)>>,
    udp_stop: Arc<AtomicBool>,
    mux: mux::Mux,
    out: Vec<u8>,
    out_at: usize,
    pub stats: Arc<Mutex<Stats>>,
    switches: Switches,
    started: Instant,
    last_packet: Instant,
    last_alive: Instant,
    last_rr: Instant,
    keepalive_method: &'static str,
    /// The session clock's origin (seconds of the anchor domain) and the PTS added (grows by RECONNECT_JUMP).
    t0: Option<f64>,
    pts_base: i64,
    last_pts: i64,
    domain: &'static str,
    sound_corrected: bool,
    dump: Option<std::fs::File>,
    ssrc: u32,
    /// Units held while the first sender reports are waited for (SR_WAIT), and when the first came.
    pending: Vec<(usize, rtp::Unit, Instant)>,
    first_unit: Option<Instant>,
    /// The camera was lost: why (it is reconnected on the next read), and whether the reader has been told
    /// (take_broke), so what it holds goes out before the waits.
    lost: Option<String>,
    broke: bool,
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.teardown();
    }
}

fn ntp_secs(sec: u32, frac: u32) -> f64 {
    sec as f64 + frac as f64 / 4_294_967_296.0
}

impl Stream {
    /// Connects, describes, sets up and plays `url` (Err: why not, the address shown without credentials).
    pub fn open(url: &str, creds: Option<Arc<Credentials>>, stop: Arc<AtomicBool>) -> Result<Stream> {
        Self::open_with(url, creds, stop, Switches::from_env())
    }

    pub fn open_with(url: &str, creds: Option<Arc<Credentials>>, stop: Arc<AtomicBool>, switches: Switches) -> Result<Stream> {
        let u = Url::parse(url)?;
        let dump = switches.dump.as_ref().and_then(|p| std::fs::File::create(p).ok());
        let mut s = Stream {
            url: u,
            creds,
            stop,
            conn: None,
            tracks: Vec::new(),
            tcp: true,
            udp_rx: None,
            udp_stop: Arc::new(AtomicBool::new(false)),
            mux: mux::Mux::new(None, None),
            out: Vec::new(),
            out_at: 0,
            stats: Arc::new(Mutex::new(Stats { state: "opening", auth: "none", lip_sync: "none", ..Default::default() })),
            switches,
            started: Instant::now(),
            last_packet: Instant::now(),
            last_alive: Instant::now(),
            last_rr: Instant::now(),
            keepalive_method: "OPTIONS",
            t0: None,
            pts_base: PTS_BASE,
            last_pts: PTS_BASE,
            domain: "arrival",
            sound_corrected: false,
            dump,
            ssrc: random_u32(),
            pending: Vec::new(),
            first_unit: None,
            lost: None,
            broke: false,
        };
        s.connect()?;
        s.stats().state = "playing";
        Ok(s)
    }

    fn stats(&self) -> std::sync::MutexGuard<'_, Stats> {
        self.stats.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The whole start: OPTIONS, DESCRIBE (following redirects), SETUP each track, PLAY.
    fn connect(&mut self) -> Result<()> {
        self.connect_waiting(self.switches.answer_timeout.unwrap_or(ANSWER_TIMEOUT))
    }

    /// `connect`, each answer waited for up to `wait` (the session's answers after it: ANSWER_TIMEOUT).
    fn connect_waiting(&mut self, wait: Duration) -> Result<()> {
        let mut url = self.url.clone();
        let mut seen = vec![url.shown()];
        let (mut conn, reply) = loop {
            // the credentials given (the player's box) are for the address opened: a redirect to another host is
            // never offered them, as a user:password@ address's are kept only on its own host (below)
            let same_host = url.host.eq_ignore_ascii_case(&self.url.host);
            let mut c = Conn::open(&url, if same_host { self.creds.clone() } else { None }, self.stop.clone(), wait)?;
            let moved = |e: String| {
                if same_host || crate::net::code_of(&e) != Some(crate::session::RP_E_AUTH) {
                    return e;
                }
                // not a sign-in error: the player would ask again for the first address, and send nothing there
                format!("the camera moved to {} on another host, which wants a sign-in: what was given for {} isn't sent there (open that address to sign in to it)", url.shown(), self.url.host)
            };
            let o = c.request("OPTIONS", &url.shown(), &[]).map_err(moved)?;
            if o.status == 200 {
                c.public = o.header("Public").unwrap_or("").to_ascii_uppercase();
            }
            let r = c.request("DESCRIBE", &url.shown(), &[("Accept", "application/sdp".into())]).map_err(moved)?;
            if matches!(r.status, 301 | 302 | 303 | 305 | 307) {
                let loc = r.header("Location").ok_or("the server redirects with no Location")?;
                let next = url.join(loc)?;
                // the redirect keeps the credentials of the address it came from when it goes to the same host
                let keep = (next.host == url.host).then(|| (url.user.clone(), url.password.clone()));
                let mut next = next;
                if let Some((u, p)) = keep {
                    if next.user.is_none() {
                        next.user = u;
                        next.password = p;
                    }
                }
                if seen.contains(&next.shown()) || seen.len() > MAX_REDIRECTS {
                    return Err(format!("the address redirects in a loop, or more than {MAX_REDIRECTS} times"));
                }
                seen.push(next.shown());
                url = next;
                continue;
            }
            break (c, r);
        };
        match reply.status {
            200 => {}
            404 => return Err(format!("not found: {} ({})", crate::net::NOT_FOUND, url.shown())),
            s => return Err(format!("the server refused the stream: {s} {}", reason(s))),
        }
        self.stats().auth = match conn.auth {
            Auth::None => "none",
            Auth::Basic => "basic",
            Auth::Digest { sha256: true, .. } => "digest SHA-256",
            Auth::Digest { .. } => "digest MD5",
        };
        if conn.public.contains("GET_PARAMETER") {
            self.keepalive_method = "GET_PARAMETER";
        }
        let sdp = parse_sdp(&String::from_utf8_lossy(&reply.body));
        // Content-Base, else Content-Location, else the address asked
        let base = reply.header("Content-Base").or_else(|| reply.header("Content-Location")).map(str::to_string).unwrap_or_else(|| url.shown());
        let base_url = Url::parse(&base).unwrap_or_else(|_| url.clone());
        let control_of = |c: &str| -> String {
            if c.is_empty() || c == "*" {
                base_url.shown()
            } else if is_rtsp(c) {
                Url::parse(c).map(|u| u.shown()).unwrap_or_else(|_| c.to_string())
            } else {
                format!("{}/{}", base_url.shown().trim_end_matches('/'), c)
            }
        };
        // one video track and one sound track that play
        let mut plans: Vec<TrackPlan> = Vec::new();
        let mut why = Vec::new();
        for m in &sdp.media {
            if plans.iter().any(|p| p.media.kind == m.kind) {
                continue;
            }
            match plan(m) {
                Ok(p) => plans.push(p),
                Err(e) => why.push(e),
            }
        }
        if plans.is_empty() {
            return Err(format!("the camera's stream has no video or sound reelport plays ({})", if why.is_empty() { "its description lists none".to_string() } else { why.join("; ") }));
        }
        plans.sort_by_key(|p| p.video.is_none());
        // SETUP: TCP interleaved first; UDP when TCP is refused
        let mut tcp = !self.switches.udp_first;
        self.tracks.clear();
        let local_ip = conn.sock.local_addr().map_err(|e| format!("the connection was lost ({e})"))?.ip();
        let (tx, rx) = std::sync::mpsc::channel();
        self.udp_stop.store(true, Ordering::Release);
        self.udp_stop = Arc::new(AtomicBool::new(false));
        for (k, p) in plans.into_iter().enumerate() {
            let uri = control_of(&p.media.control);
            let ch = (2 * k) as u8;
            let mut udp = None;
            let r = if tcp {
                let r = conn.request("SETUP", &uri, &[("Transport", format!("RTP/AVP/TCP;unicast;interleaved={}-{}", ch, ch + 1))])?;
                let interleaved = r.header("Transport").is_some_and(|t| t.to_ascii_lowercase().contains("interleaved="));
                if (r.status == 461 || (r.status == 200 && !interleaved)) && k == 0 {
                    tcp = false;
                    None
                } else {
                    Some(r)
                }
            } else {
                None
            };
            let r = match r {
                Some(r) => r,
                None => {
                    if local_ip.is_unspecified() {
                        return Err("can't receive over UDP: the connection has no local address".into());
                    }
                    let (a, b) = udp_pair(local_ip)?;
                    let (pa, pb) = (a.local_addr().map(|x| x.port()).unwrap_or(0), b.local_addr().map(|x| x.port()).unwrap_or(0));
                    let r = conn.request("SETUP", &uri, &[("Transport", format!("RTP/AVP;unicast;client_port={pa}-{pb}"))])?;
                    udp = Some((a, b));
                    r
                }
            };
            if r.status != 200 {
                return Err(format!("the server refused the stream: SETUP answered {} {}", r.status, reason(r.status)));
            }
            let transport = r.header("Transport").unwrap_or("").to_string();
            if transport.to_ascii_lowercase().contains("multicast") {
                return Err(MULTICAST.into());
            }
            let mut channel = ch;
            let mut udp_ends = None;
            if let Some((a, b)) = udp {
                // the server's ports: where receiver reports go and where packets come from
                let sp = transport.split(';').find_map(|x| x.trim().strip_prefix("server_port=").map(str::to_string));
                let peer = conn.sock.peer_addr().map_err(|e| format!("the connection was lost ({e})"))?;
                let (s1, s2) = match sp.as_deref().map(|v| v.split('-').filter_map(|x| x.trim().parse::<u16>().ok()).collect::<Vec<_>>()) {
                    Some(v) if !v.is_empty() => (v[0], *v.get(1).unwrap_or(&(v[0] + 1))),
                    _ => (0, 0),
                };
                let (a, b) = (Arc::new(a), Arc::new(b));
                for (sock, rtcp) in [(a.clone(), false), (b.clone(), true)] {
                    let tx: Sender<(usize, bool, Vec<u8>)> = tx.clone();
                    let stop = self.udp_stop.clone();
                    let _ = std::thread::Builder::new().name("reelport-rtp".into()).spawn(move || udp_reader(sock, k, rtcp, tx, stop));
                }
                udp_ends = Some((a, b, SocketAddr::new(peer.ip(), s1), SocketAddr::new(peer.ip(), s2)));
            } else if let Some(v) = transport.split(';').find_map(|x| x.trim().strip_prefix("interleaved=")) {
                channel = v.split('-').next().and_then(|x| x.trim().parse().ok()).unwrap_or(ch);
            }
            self.tracks.push(Track { plan: p, jitter: rtp::Jitter::default(), channel, ext: None, anchor: None, sr: None, rtp_info: None, ssrc: 0, jitter_est: 0.0, transit: None, expected_prior: 0, received_prior: 0, udp: udp_ends });
        }
        self.tcp = tcp;
        self.udp_rx = (!tcp).then_some(rx);
        let r = conn.request("PLAY", &base_url.shown(), &[("Range", "npt=0.000-".into())])?;
        if r.status != 200 {
            return Err(format!("the server refused the stream: PLAY answered {} {}", r.status, reason(r.status)));
        }
        // RTP-Info: each track's time stamp at the same instant (where playing starts)
        if let Some(info) = r.header("RTP-Info").filter(|_| !self.switches.no_rtp_info) {
            for part in info.split(',') {
                let mut url_part = "";
                let mut rtptime = None;
                for kv in part.split(';') {
                    let kv = kv.trim();
                    if let Some(v) = kv.strip_prefix("url=") {
                        url_part = v;
                    } else if let Some(v) = kv.strip_prefix("rtptime=") {
                        rtptime = v.trim().parse::<u32>().ok();
                    }
                }
                let i = self.tracks.iter().position(|t| {
                    let c = control_of(&t.plan.media.control);
                    !url_part.is_empty() && (c.ends_with(url_part) || url_part.ends_with(c.rsplit('/').next().unwrap_or("\u{0}")))
                });
                if let (Some(i), Some(rt)) = (i, rtptime) {
                    self.tracks[i].rtp_info = Some(rt);
                }
            }
        }
        let video = self.tracks.iter().find_map(|t| t.plan.video);
        let sound = self.tracks.iter().find_map(|t| t.plan.sound);
        {
            let mut st = self.stats();
            st.transport = if tcp { "tcp" } else { "udp" };
            st.video = self.tracks.iter().find(|t| t.plan.video.is_some()).map(|t| t.plan.name.to_string()).unwrap_or_default();
            st.sound = self.tracks.iter().find(|t| t.plan.sound.is_some()).map(|t| t.plan.name.to_string()).unwrap_or_default();
        }
        if self.mux.video != video || self.mux.sound != sound {
            self.mux = mux::Mux::new(video, sound);
        }
        self.url = url;
        let now = Instant::now();
        (self.last_packet, self.last_alive, self.last_rr) = (now, now, now);
        conn.answer_timeout = self.switches.answer_timeout.unwrap_or(ANSWER_TIMEOUT);
        self.conn = Some(conn);
        self.t0 = None;
        self.sound_corrected = false;
        self.domain = "arrival";
        self.pending.clear();
        self.first_unit = None;
        Ok(())
    }

    fn teardown(&mut self) {
        self.udp_stop.store(true, Ordering::Release);
        if let Some(mut c) = self.conn.take() {
            let _ = c.sock.set_write_timeout(Some(Duration::from_millis(500)));
            let uri = c.url.shown();
            if c.session.is_some() {
                let _ = c.send("TEARDOWN", &uri, &[]);
            }
            let _ = c.sock.shutdown(std::net::Shutdown::Both);
        }
    }

    /// The next octets of the transport stream (blocks until some come; Err: the stream is gone for good).
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        loop {
            if self.out_at < self.out.len() {
                let n = buf.len().min(self.out.len() - self.out_at);
                buf[..n].copy_from_slice(&self.out[self.out_at..self.out_at + n]);
                self.out_at += n;
                if self.out_at == self.out.len() {
                    self.out.clear();
                    self.out_at = 0;
                }
                return Ok(n);
            }
            if self.stop.load(Ordering::Acquire) {
                return Err("playback is closing".into());
            }
            if let Some(e) = self.lost.take() {
                self.reconnect(&e)?;
                continue;
            }
            if let Err(e) = self.pump() {
                if self.stop.load(Ordering::Acquire) {
                    return Err("playback is closing".into());
                }
                // 0 octets with take_broke() true: the reader lets out what it holds, then reads on (reconnecting)
                self.lost = Some(e);
                self.broke = true;
                return Ok(0);
            }
        }
    }

    /// Whether the camera was lost since the last call (read gave 0 octets for it; the next read reconnects).
    pub fn take_broke(&mut self) -> bool {
        std::mem::take(&mut self.broke)
    }

    /// The camera is lost: tries again RECONNECT_WAITS apart; the last error when every try failed.
    fn reconnect(&mut self, why: &str) -> Result<()> {
        if why.contains(AUTH_WRONG) || why.contains(AUTH_NEEDED) || why.contains(AUTH_BASIC) {
            return Err(why.into());
        }
        self.teardown();
        {
            let mut st = self.stats();
            st.state = "reconnecting";
            st.last_error = why.to_string();
        }
        let mut last = why.to_string();
        let waits = self.switches.reconnect_waits.clone().unwrap_or_else(|| RECONNECT_WAITS.to_vec());
        for (i, w) in waits.iter().enumerate() {
            let end = Instant::now() + Duration::from_millis(*w);
            while Instant::now() < end {
                if self.stop.load(Ordering::Acquire) {
                    return Err("playback is closing".into());
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            match self.connect_waiting(self.switches.answer_timeout.unwrap_or(RECONNECT_ANSWER).min(RECONNECT_ANSWER)) {
                Ok(()) => {
                    // a new run: the times jump on, so the segments start again from the next keyframe
                    self.pts_base = self.last_pts + RECONNECT_JUMP;
                    let mut st = self.stats();
                    st.reconnects += 1;
                    st.state = "playing";
                    let _ = i;
                    return Ok(());
                }
                Err(e) => {
                    if e.contains(AUTH_WRONG) || e.contains(AUTH_NEEDED) || e.contains(AUTH_BASIC) {
                        return Err(e);
                    }
                    last = e;
                }
            }
        }
        self.stats().state = "lost";
        Err(if last.contains("connection was lost") || last.contains("can't reach") { last } else { format!("the connection was lost: {last}") })
    }

    /// One round: what came in taken, put in order, depacketized and muxed; keep-alives and reports sent.
    fn pump(&mut self) -> Result<()> {
        let now = Instant::now();
        let mut got: Vec<(usize, bool, Vec<u8>)> = Vec::new();
        if let Some(c) = self.conn.as_mut() {
            while let Some((ch, d)) = c.early.pop_front() {
                if let Some(i) = self.tracks.iter().position(|t| t.channel == ch & !1) {
                    got.push((i, ch & 1 == 1, d));
                }
            }
        }
        if self.tcp {
            let c = self.conn.as_mut().ok_or("the connection was lost")?;
            c.fill()?;
            while let Some(m) = take_message(&mut c.buf)? {
                match m {
                    Incoming::Data(ch, d) => {
                        if let Some(i) = self.tracks.iter().position(|t| t.channel == ch & !1) {
                            got.push((i, ch & 1 == 1, d));
                        }
                    }
                    Incoming::Reply(_) => {}
                    Incoming::Request(_, cs) => c.not_implemented(cs),
                }
            }
        } else {
            // the RTSP connection still answers keep-alives and says when it closes
            if let Some(c) = self.conn.as_mut() {
                let _ = c.sock.set_nonblocking(true);
                let r = c.fill();
                let _ = c.sock.set_nonblocking(false);
                r?;
                while let Some(m) = take_message(&mut c.buf)? {
                    if let Incoming::Request(_, cs) = m {
                        c.not_implemented(cs);
                    }
                }
            }
            if let Some(rx) = &self.udp_rx {
                if let Ok(x) = rx.recv_timeout(PUMP_SLICE) {
                    got.push(x);
                    while let Ok(x) = rx.try_recv() {
                        got.push(x);
                        if got.len() > 4096 {
                            break;
                        }
                    }
                }
            }
        }
        let arrived = Instant::now();
        for (i, rtcp, d) in got {
            if rtcp {
                self.rtcp_in(i, &d, arrived);
                continue;
            }
            let Some(p) = rtp::parse(&d) else { continue };
            if p.pt != self.tracks[i].plan.media.pt {
                continue;
            }
            self.last_packet = arrived;
            let t = &mut self.tracks[i];
            t.ssrc = p.ssrc;
            // interarrival jitter (RFC 3550 6.4.1, A.8)
            let transit = arrived.duration_since(self.started).as_secs_f64() * t.plan.media.clock as f64 - p.ts as f64;
            if let Some(prev) = t.transit {
                let dd = (transit - prev).abs();
                if dd < 1e9 {
                    t.jitter_est += (dd - t.jitter_est) / 16.0;
                }
            }
            t.transit = Some(transit);
            let seq = p.seq;
            t.jitter.push(seq, d, arrived);
        }
        // in order, into the depacketizers and the mux
        for i in 0..self.tracks.len() {
            while let Some((d, lost)) = self.tracks[i].jitter.pop(Instant::now(), rtp::REORDER_WAIT) {
                let Some(p) = rtp::parse(&d) else { continue };
                if self.switches.panic {
                    panic!("planted: the hostile loop's control");
                }
                self.tracks[i].plan.depack.push(&p, lost);
                let units = self.tracks[i].plan.depack.take();
                for u in units {
                    self.take_unit(i, u, arrived);
                }
            }
        }
        if !self.pending.is_empty() && (self.tracks.iter().all(|t| t.sr.is_some()) || self.first_unit.is_some_and(|f| f.elapsed() >= SR_WAIT)) {
            self.flush_pending();
        }
        {
            let mut st = self.stats.lock().unwrap_or_else(|e| e.into_inner());
            st.packets = self.tracks.iter().map(|t| t.jitter.received).sum();
            st.lost = self.tracks.iter().map(|t| t.jitter.lost).sum();
            st.late = self.tracks.iter().map(|t| t.jitter.late).sum();
            st.repeated = self.tracks.iter().map(|t| t.jitter.repeated).sum();
            st.damaged_pictures = self.tracks.iter().filter(|t| t.plan.video.is_some()).map(|t| t.plan.depack.damaged_units).sum();
            st.skipped = self.tracks.iter().map(|t| t.plan.depack.skipped).sum();
            st.lip_sync = self.domain;
        }
        if let Some(f) = self.dump.as_mut() {
            let _ = f.write_all(&self.out[self.out_at..]);
        }
        // keep-alive at half the session's timeout
        if !self.switches.no_keepalive {
            if let Some(c) = self.conn.as_mut() {
                if now.duration_since(self.last_alive) >= Duration::from_secs(c.timeout.max(2)) / 2 {
                    self.last_alive = now;
                    let uri = c.url.shown();
                    let m = self.keepalive_method;
                    c.send(m, &uri, &[])?;
                    self.stats.lock().unwrap_or_else(|e| e.into_inner()).keepalives += 1;
                }
            }
        }
        if now.duration_since(self.last_rr) >= RR_EVERY {
            self.last_rr = now;
            self.send_reports();
        }
        if self.last_packet.elapsed() > SILENCE {
            return Err(format!("{STOPPED} (nothing came for {} s)", SILENCE.as_secs()));
        }
        Ok(())
    }

    fn rtcp_in(&mut self, i: usize, d: &[u8], arrived: Instant) {
        let mut at = 0;
        while at + 8 <= d.len() {
            let n = (u16::from_be_bytes([d[at + 2], d[at + 3]]) as usize + 1) * 4;
            if d[at + 1] == 200 && at + 28 <= d.len() && !self.switches.no_sr {
                let g = |o: usize| u32::from_be_bytes([d[at + o], d[at + o + 1], d[at + o + 2], d[at + o + 3]]);
                let (sec, frac, ts) = (g(8), g(12), g(16));
                let mid = (sec << 16) | (frac >> 16);
                if let Some(t) = self.tracks.get_mut(i) {
                    t.sr = Some((ntp_secs(sec, frac), ts, arrived, mid));
                }
                self.stats.lock().unwrap_or_else(|e| e.into_inner()).reports_received += 1;
            }
            at += n.max(4);
        }
    }

    /// Receiver reports (RFC 3550 6.4.2) for every track, each with an SDES CNAME that names nothing.
    fn send_reports(&mut self) {
        for i in 0..self.tracks.len() {
            let t = &mut self.tracks[i];
            if t.ssrc == 0 {
                continue;
            }
            let expected = t.jitter.expected();
            let received = t.jitter.received;
            let (de, dr) = (expected.saturating_sub(t.expected_prior), received.saturating_sub(t.received_prior));
            t.expected_prior = expected;
            t.received_prior = received;
            let fraction = if de == 0 || dr >= de { 0 } else { ((de - dr) * 256 / de).min(255) as u8 };
            let lost_total = (expected.saturating_sub(received)).min(0x7F_FFFF) as u32;
            let (lsr, dlsr) = t.sr.map_or((0, 0), |(_, _, at, mid)| (mid, (at.elapsed().as_secs_f64() * 65536.0) as u32));
            let mut p = vec![0x81, 201, 0, 7];
            p.extend_from_slice(&self.ssrc.to_be_bytes());
            p.extend_from_slice(&t.ssrc.to_be_bytes());
            p.extend_from_slice(&((fraction as u32) << 24 | lost_total).to_be_bytes());
            p.extend_from_slice(&((t.jitter.highest & 0xFFFF_FFFF) as u32).to_be_bytes());
            p.extend_from_slice(&(t.jitter_est as u32).to_be_bytes());
            p.extend_from_slice(&lsr.to_be_bytes());
            p.extend_from_slice(&dlsr.to_be_bytes());
            let cname = b"reelport";
            let mut sdes = vec![0x81, 202, 0, 0];
            sdes.extend_from_slice(&self.ssrc.to_be_bytes());
            sdes.extend_from_slice(&[1, cname.len() as u8]);
            sdes.extend_from_slice(cname);
            sdes.push(0);
            while sdes.len() % 4 != 0 {
                sdes.push(0);
            }
            let words = (sdes.len() / 4 - 1) as u16;
            sdes[2..4].copy_from_slice(&words.to_be_bytes());
            p.extend_from_slice(&sdes);
            let sent = if let Some((_, rtcp, _, to)) = &t.udp {
                to.port() != 0 && rtcp.send_to(&p, to).is_ok()
            } else if let Some(c) = self.conn.as_mut() {
                let ch = t.channel + 1;
                let mut f = vec![b'$', ch];
                f.extend_from_slice(&(p.len() as u16).to_be_bytes());
                f.extend_from_slice(&p);
                c.sock.write_all(&f).is_ok()
            } else {
                false
            };
            if sent {
                self.stats.lock().unwrap_or_else(|e| e.into_inner()).reports_sent += 1;
            }
        }
    }

    /// Seconds on the session's clock of track i's extended time stamp `e` (anchored on its first one).
    fn place(&mut self, i: usize, e: i64, arrived: Instant) -> f64 {
        let clock = self.tracks[i].plan.media.clock.max(1) as f64;
        if self.tracks[i].anchor.is_none() {
            // the clock's kind is chosen by the first track to come: sender reports for every track, else RTP-Info
            // for every track, else when packets arrive
            if self.t0.is_none() {
                self.domain = if self.tracks.iter().all(|t| t.sr.is_some()) {
                    "sender reports"
                } else if self.tracks.iter().all(|t| t.rtp_info.is_some()) {
                    "rtp-info"
                } else {
                    "arrival"
                };
            }
            let raw = self.tracks[i].ext.map_or(0, |x| x.1);
            let secs = match self.domain {
                "sender reports" => {
                    let (ntp, ts, _, _) = self.tracks[i].sr.unwrap_or((0.0, raw, arrived, 0));
                    ntp + raw.wrapping_sub(ts) as i32 as f64 / clock
                }
                "rtp-info" => {
                    let ts = self.tracks[i].rtp_info.unwrap_or(raw);
                    raw.wrapping_sub(ts) as i32 as f64 / clock
                }
                _ => arrived.duration_since(self.started).as_secs_f64(),
            };
            self.tracks[i].anchor = Some((e, secs));
        }
        let (ae, asecs) = self.tracks[i].anchor.unwrap_or((e, 0.0));
        asecs + (e - ae) as f64 / clock
    }

    /// Once sender reports have come for the video and the sound, the sound is placed by them (once: a later small
    /// drift is left alone).
    fn correct_sound(&mut self) {
        if self.sound_corrected || self.domain == "sender reports" {
            return;
        }
        let (Some(v), Some(a)) = (self.tracks.iter().position(|t| t.plan.video.is_some()), self.tracks.iter().position(|t| t.plan.sound.is_some())) else { return };
        let (Some((ntp_v, ts_v, _, _)), Some((ntp_a, ts_a, _, _))) = (self.tracks[v].sr, self.tracks[a].sr) else { return };
        let (Some((ve, vsecs)), Some((ae, asecs)), Some((_, vlast)), Some((_, alast))) = (self.tracks[v].anchor, self.tracks[a].anchor, self.tracks[v].ext, self.tracks[a].ext) else { return };
        let _ = (vlast, alast);
        let cv = self.tracks[v].plan.media.clock.max(1) as f64;
        let ca = self.tracks[a].plan.media.clock.max(1) as f64;
        // the sound's anchor time stamp's NTP time, the video's extended time stamp at that NTP time, its seconds
        let a_raw = (ae & 0xFFFF_FFFF) as u32;
        let ntp = ntp_a + a_raw.wrapping_sub(ts_a) as i32 as f64 / ca;
        let v_ts = ts_v as f64 + (ntp - ntp_v) * cv;
        let v_raw_anchor = (ve & 0xFFFF_FFFF) as u32 as f64;
        let mut dv = v_ts - v_raw_anchor;
        // nearest wrap
        let w = 4_294_967_296.0;
        while dv > w / 2.0 {
            dv -= w;
        }
        while dv < -w / 2.0 {
            dv += w;
        }
        let want = vsecs + dv / cv;
        self.sound_corrected = true;
        if (want - asecs).abs() > 0.005 && (want - asecs).abs() < 30.0 {
            self.tracks[a].anchor = Some((ae, want));
            self.stats.lock().unwrap_or_else(|e| e.into_inner()).sound_offset_ms = (want - asecs) * 1000.0;
        }
        self.domain = "sender reports";
    }

    /// A unit to place: held while nothing is placed yet and a track's first sender report is still waited for.
    fn take_unit(&mut self, i: usize, u: rtp::Unit, arrived: Instant) {
        if self.t0.is_none() && !self.switches.no_sr && !self.tracks.iter().all(|t| t.sr.is_some()) {
            let first = *self.first_unit.get_or_insert(arrived);
            if arrived.duration_since(first) < SR_WAIT && self.pending.len() < 4096 {
                self.pending.push((i, u, arrived));
                return;
            }
        }
        self.flush_pending();
        self.write_unit(i, u, arrived);
    }

    fn flush_pending(&mut self) {
        for (i, u, at) in std::mem::take(&mut self.pending) {
            self.write_unit(i, u, at);
        }
    }

    fn write_unit(&mut self, i: usize, u: rtp::Unit, arrived: Instant) {
        let e = self.tracks[i].extend(u.ts);
        self.correct_sound();
        let secs = self.place(i, e, arrived);
        let t0 = *self.t0.get_or_insert(secs);
        let pts = self.pts_base + ((secs - t0) * 90_000.0).round() as i64;
        let before = self.out.len();
        if self.tracks[i].plan.video.is_some() {
            self.last_pts = self.last_pts.max(pts);
            self.mux.picture_marked(&mut self.out, &u.data, pts, u.key, u.damaged);
        } else {
            let data = match (self.tracks[i].plan.sound, self.tracks[i].plan.asc) {
                (Some(mux::Sound::Adts), Some(a)) => {
                    let mut d = rtp::adts(&a, u.data.len()).to_vec();
                    d.extend_from_slice(&u.data);
                    d
                }
                _ => u.data,
            };
            if self.tracks.iter().all(|t| t.plan.video.is_none()) {
                self.last_pts = self.last_pts.max(pts);
            }
            self.mux.sound(&mut self.out, &data, pts);
        }
        let _ = before;
    }
}

fn reason(s: u32) -> &'static str {
    match s {
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        453 => "Not Enough Bandwidth",
        454 => "Session Not Found",
        455 => "Method Not Valid in This State",
        461 => "Unsupported Transport",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        _ => "",
    }
}

/// Two UDP sockets on the connection's own local address (never every interface): an even port and the next when
/// the system gives one, else any two.
fn udp_pair(ip: IpAddr) -> Result<(UdpSocket, UdpSocket)> {
    for _ in 0..8 {
        let a = UdpSocket::bind((ip, 0)).map_err(|e| format!("can't receive over UDP on {ip}: {e}"))?;
        let p = a.local_addr().map_err(|e| e.to_string())?.port();
        if p % 2 == 0 {
            if let Ok(b) = UdpSocket::bind((ip, p + 1)) {
                return Ok((a, b));
            }
        }
    }
    let a = UdpSocket::bind((ip, 0)).map_err(|e| format!("can't receive over UDP on {ip}: {e}"))?;
    let b = UdpSocket::bind((ip, 0)).map_err(|e| format!("can't receive over UDP on {ip}: {e}"))?;
    Ok((a, b))
}

fn udp_reader(sock: Arc<UdpSocket>, track: usize, rtcp: bool, tx: Sender<(usize, bool, Vec<u8>)>, stop: Arc<AtomicBool>) {
    crate::tslive::set_receive_buffer(&sock);
    let _ = sock.set_read_timeout(Some(Duration::from_millis(200)));
    let mut b = vec![0u8; 65536];
    while !stop.load(Ordering::Acquire) {
        match sock.recv(&mut b) {
            Ok(n) => {
                if tx.send((track, rtcp, b[..n].to_vec())).is_err() {
                    return;
                }
            }
            Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
            // Windows says ConnectionReset after an ICMP port unreachable: not the end
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
            Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests;
