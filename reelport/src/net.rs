//! Web files: http:// and https:// addresses read through WinHTTP, Windows' own HTTP client (TLS by SChannel under
//! it: the server's certificate is checked against Windows' certificate store and a failure refuses the address;
//! nothing here checks or overrides a certificate), declared by hand like the rest of the Windows pieces. `open`
//! gives a reader (Read + Seek) for a path or an address, so every reader in reelport (MP4, Matroska, MPEG, FLV,
//! AVI, the sound files, the probe) reads a web file as it reads a local one.
//!
//! An address is fetched once while it is open (`Remote`): its readers (the probe, the video, the sound) share it.
//! A fetch thread reads ahead of the readers into a bounded cache of BLOCK-sized pieces over one connection at a
//! time; a read outside what is cached or on its way gives up that connection for a range request where it is
//! wanted (a seek, an index at the end of the file). Redirects are followed by hand (at most MAX_REDIRECTS, a loop
//! refused, https to http refused); a connection that drops is resumed with a range from where it stopped (TRIES
//! tries, backing off); a server without ranges or a length plays from the start without seeking. Requests carry the
//! user agent (`set_user_agent`; "reelport/<version>" by default) and a Range header, and no cookies, referrer or
//! credentials; WinHTTP takes the system's proxy settings (its automatic proxy).
//!
//! Radio (radio.rs): an address's requests also ask for ICY metadata ("Icy-MetaData: 1"); an answer that gives an
//! icy-metaint has its metadata blocks taken out by the fetch thread before the octets reach the cache, so readers
//! see the sound alone, and the titles and the station's headers go to the address's `Station`. An address with no
//! length and no ranges is live: it is never sought, the cache keeps LIVE_CACHE of it, and a connection that drops
//! (or a radio server that ends one) is asked for again from where the stream is now, its octets going on after the
//! last ones (RADIO_TRIES tries, backing off), the gap counted. SHOUTcast v1's "ICY 200 OK" answer, which WinHTTP
//! refuses, is read over a socket of our own (radio::raw_get), plain http:// only. An answer that is a playlist
//! (PLS, ASX, XSPF, M3U: by its Content-Type, or its first octets when the type is text or unknown) is refused with
//! PLAYLIST, so the host reads its entries (lists.rs) instead.

#![allow(non_snake_case, clippy::upper_case_acronyms)]

use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

/// The cache's piece: what a range request starts on and what is kept or let go together.
pub const BLOCK: u64 = 64 * 1024;
/// Read ahead of each reader up to this far.
const AHEAD: u64 = 12 << 20;
/// The most an address keeps in all.
const CACHE: u64 = 20 << 20;
/// A read this far ahead of the connection is read through rather than asked with a new range.
const SKIP: u64 = 512 * 1024;
/// An address with no readers is kept this long (the next open of it, the player after the probe, goes on with it).
const LINGER: Duration = Duration::from_secs(5);
/// A live stream with no reader is kept LIVE_IDLE only (a provider may allow one connection at a time), and it is
/// behind the live point (a reader starts at its first octet): gone on with only when left this short a time (the
/// player after the probe) and first answered within LIVE_REUSE.
const LIVE_IDLE: Duration = Duration::from_secs(1);
const LIVE_REUSE: Duration = Duration::from_secs(10);
/// Tries to resume a dropped connection, the first after RETRY_WAIT, each later one waiting twice as long.
pub const TRIES: u32 = 3;
const RETRY_WAIT: Duration = Duration::from_millis(250);
pub const MAX_REDIRECTS: usize = 10;
/// WinHTTP's timeouts (ms): name lookup, connecting, sending, and each wait for an answer or data.
const TIMEOUTS: (i32, i32, i32, i32) = (10_000, 10_000, 10_000, 15_000);
/// A reader's wait is cut into slices this long, so a closing playback stops waiting at once.
const WAIT_SLICE: Duration = Duration::from_millis(50);
/// A live address (no length, no ranges): the most its cache keeps, and how far it reads ahead of a reader.
const LIVE_CACHE: u64 = 4 << 20;
const LIVE_AHEAD: u64 = 3 << 20;
/// Tries to get a live stream back after a drop (waits from RETRY_WAIT doubling up to RADIO_WAIT_MAX).
pub const RADIO_TRIES: u32 = 6;
/// A live answer that sends nothing for this long is given up and asked for again from "now" (a station's server that
/// stops sending is not waited on for the whole receive timeout: the sound comes back sooner).
const LIVE_STALL_MS: u32 = 3_000;
const RADIO_WAIT_MAX: Duration = Duration::from_secs(4);
/// A station that takes connections but sends nothing is asked this long, however many tries that takes (each is waited
/// on for LIVE_STALL_MS): it is there, and stalled.
const LIVE_PATIENCE: Duration = Duration::from_secs(30);
/// The first octets of an answer looked at for a playlist (when its type is text or unknown).
const SNIFF: usize = 4096;

// ---- what the errors say (one plain sentence each; `code_of` turns them into the interface's codes) ----------------
#[cfg(windows)]
pub const CERTIFICATE: &str = "isn't trusted by Windows";
#[cfg(not(windows))]
pub const CERTIFICATE: &str = "isn't trusted by this computer";
pub const NOT_FOUND: &str = "the server has no file at this address";
/// An address that is a list of addresses (its entries are read with lists::read, rp_read_list).
pub const PLAYLIST: &str = "the address is a playlist";
const NETWORK: [&str; 6] = ["can't reach the server", "the server refused", "the server failed", "redirects", "the connection was lost", "the secure connection failed"];

/// The interface's error code a reason carries: RP_E_CERTIFICATE, RP_E_NOT_FOUND, RP_E_PLAYLIST or RP_E_NETWORK
/// (None: not a network failure).
pub fn code_of(text: &str) -> Option<i32> {
    if [crate::rtsp::AUTH_NEEDED, crate::rtsp::AUTH_WRONG, crate::rtsp::AUTH_BASIC].iter().any(|a| text.contains(a)) {
        Some(crate::session::RP_E_AUTH)
    } else if text.contains(crate::disc::dvd::PROTECTED) {
        Some(crate::session::RP_E_PROTECTED)
    } else if text.contains(PLAYLIST) {
        Some(crate::session::RP_E_PLAYLIST)
    } else if text.contains(CERTIFICATE) {
        Some(crate::session::RP_E_CERTIFICATE)
    } else if text.contains(NOT_FOUND) {
        Some(crate::session::RP_E_NOT_FOUND)
    } else if NETWORK.iter().any(|p| text.contains(p)) {
        Some(crate::session::RP_E_NETWORK)
    } else {
        None
    }
}

// ---- the system's HTTP client ----------------------------------------------------------------------------------------
#[cfg(not(windows))]
#[path = "net/curl.rs"]
mod client;
#[cfg(windows)]
#[path = "net/winhttp.rs"]
mod client;
use client::{Session, Transfer};

/// The first part of an answer: its status, its status line and headers as sent, and where its body is read from.
struct Answer {
    status: u32,
    raw: String,
    body: Transfer,
}

/// Why there is no answer: the server's isn't HTTP, or the request failed (one plain sentence each).
enum Refused {
    NotHttp(String),
    Failed(String),
}

// ---- the user agent and the session -----------------------------------------------------------------------------------
static AGENT: Mutex<Option<String>> = Mutex::new(None);
static SESSION: Mutex<Option<(String, Arc<Session>)>> = Mutex::new(None);

/// The user agent sent with every request: printable ASCII, at most 128 characters (None: "reelport/<version>").
pub fn set_user_agent(agent: Option<&str>) -> Result<(), String> {
    if let Some(a) = agent {
        if a.is_empty() || a.len() > 128 || !a.bytes().all(|b| (0x20..0x7f).contains(&b)) {
            return Err("the user agent is 1 to 128 printable ASCII characters".into());
        }
    }
    *AGENT.lock().unwrap_or_else(|e| e.into_inner()) = agent.map(str::to_string);
    Ok(())
}

pub fn user_agent() -> String {
    AGENT.lock().unwrap_or_else(|e| e.into_inner()).clone().unwrap_or_else(|| format!("reelport/{}", env!("CARGO_PKG_VERSION")))
}

/// The HTTP client's session for the current user agent (made once; again when the agent changes).
fn session() -> Result<Arc<Session>, String> {
    let agent = user_agent();
    let mut s = SESSION.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((a, h)) = s.as_ref() {
        if *a == agent {
            return Ok(h.clone());
        }
    }
    let h = Arc::new(Session::new(&agent)?);
    *s = Some((agent, h.clone()));
    Ok(h)
}

// ---- addresses ----------------------------------------------------------------------------------------------------------
/// Whether a path is a web address (http:// or https://, any case).
pub fn is_url(path: &Path) -> bool {
    url_of(path).is_some()
}

/// The address a path holds (None: a local path).
pub fn url_of(path: &Path) -> Option<&str> {
    let s = path.to_str()?;
    let lower = s.get(..8).unwrap_or(s).to_ascii_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://")).then_some(s)
}

/// What a window title or an error names a file or an address by: the file's name, or the address's last part
/// (no query, %XX decoded), else its host.
pub fn file_name(path: &Path) -> String {
    // an rtsp address: its last part or host, never a user name or password in it
    if let Some(s) = path.to_str().filter(|s| crate::rtsp::is_rtsp(s)) {
        return crate::rtsp::name_of(s);
    }
    if let Some(name) = crate::disc::display_name(path) {
        return name;
    }
    let Some(url) = url_of(path) else {
        return path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    };
    match Target::parse(url) {
        Ok(t) => {
            let p = t.path.split(['?', '#']).next().unwrap_or("");
            let last = p.rsplit('/').find(|s| !s.is_empty()).map(percent_decode).unwrap_or_default();
            if last.is_empty() {
                t.host
            } else {
                last
            }
        }
        Err(_) => url.to_string(),
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = ((b[i + 1] as char).to_digit(16), (b[i + 2] as char).to_digit(16)) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A parsed address: scheme, host, port and the path with its query (what the request asks for).
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub secure: bool,
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl Target {
    pub fn parse(url: &str) -> Result<Target, String> {
        let bad = |why: &str| format!("not a web address reelport reads: {why}");
        let url = url.trim();
        if url.chars().any(|c| c.is_control() || c == ' ') {
            return Err(bad("it has spaces or control characters"));
        }
        let (scheme, rest) = url.split_once("://").ok_or_else(|| bad("no scheme"))?;
        let secure = match scheme.to_ascii_lowercase().as_str() {
            "http" => false,
            "https" => true,
            _ => return Err(bad("only http and https are read")),
        };
        let rest = rest.split('#').next().unwrap_or("");
        let cut = rest.find(['/', '?']).unwrap_or(rest.len());
        let (authority, path) = rest.split_at(cut);
        if authority.contains('@') {
            return Err(bad("addresses with a user name or password aren't read"));
        }
        let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
            let (h, after) = v6.split_once(']').ok_or_else(|| bad("an IPv6 host without its ]"))?;
            (h.to_string(), after.strip_prefix(':'))
        } else {
            match authority.rsplit_once(':') {
                Some((h, p)) => (h.to_string(), Some(p)),
                None => (authority.to_string(), None),
            }
        };
        if host.is_empty() {
            return Err(bad("no host"));
        }
        let port = match port {
            None | Some("") => {
                if secure {
                    443
                } else {
                    80
                }
            }
            Some(p) => p.parse::<u16>().ok().filter(|&p| p > 0).ok_or_else(|| bad("the port is not a number from 1 to 65535"))?,
        };
        let path = if path.is_empty() {
            "/".to_string()
        } else if path.starts_with('?') {
            format!("/{path}")
        } else {
            path.to_string()
        };
        Ok(Target { secure, host, port, path })
    }

    pub fn url(&self) -> String {
        let default = if self.secure { 443 } else { 80 };
        let host = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        let port = if self.port == default { String::new() } else { format!(":{}", self.port) };
        format!("{}://{host}{port}{}", if self.secure { "https" } else { "http" }, self.path)
    }

    /// Where a redirect's Location points from this address (absolute, from the host's root, or relative).
    pub fn join(&self, location: &str) -> Result<Target, String> {
        let l = location.trim();
        if l.contains("://") {
            return Target::parse(l);
        }
        if let Some(rest) = l.strip_prefix("//") {
            return Target::parse(&format!("{}://{rest}", if self.secure { "https" } else { "http" }));
        }
        let path = if l.starts_with('/') {
            l.to_string()
        } else {
            let base = self.path.split(['?', '#']).next().unwrap_or("/");
            let dir = &base[..base.rfind('/').map_or(0, |i| i + 1)];
            format!("{}{l}", if dir.is_empty() { "/" } else { dir })
        };
        Ok(Target { path, ..self.clone() })
    }
}

// ---- one request ------------------------------------------------------------------------------------------------------
/// The headers this reader cares about (from the client's raw headers).
#[derive(Debug, Default, PartialEq)]
pub struct Head {
    pub status: u32,
    pub length: Option<u64>,
    /// Content-Range: (first, last, total); total None for "*".
    pub range: Option<(u64, u64, Option<u64>)>,
    pub accept_ranges: bool,
    pub location: Option<String>,
    pub chunked: bool,
    /// The Content-Type's media type, lower case, without its parameters.
    pub content_type: Option<String>,
    /// ICY: sound octets between metadata blocks (as the server says; radio::Icy checks it).
    pub metaint: Option<u64>,
}

impl Head {
    /// Parses the header lines (the status line first, then "Name: value" lines).
    pub fn parse(raw: &str, status: u32) -> Head {
        #[cfg(test)]
        if raw.lines().any(|l| l.starts_with("X-Plant")) {
            panic!("planted panic (the mutation loop's control)");
        }
        let mut h = Head { status, ..Default::default() };
        for line in raw.lines().skip(1) {
            let Some((name, value)) = line.split_once(':') else { continue };
            let value = value.trim();
            match name.trim().to_ascii_lowercase().as_str() {
                "content-length" => h.length = value.parse().ok(),
                "accept-ranges" => h.accept_ranges = value.eq_ignore_ascii_case("bytes"),
                "location" => h.location = Some(value.to_string()),
                "transfer-encoding" => h.chunked = value.to_ascii_lowercase().contains("chunked"),
                "content-range" => h.range = parse_content_range(value),
                "content-type" => h.content_type = Some(value.split(';').next().unwrap_or("").trim().to_ascii_lowercase()),
                "icy-metaint" => h.metaint = value.parse().ok(),
                _ => {}
            }
        }
        h
    }

    /// Whether the answer may be a playlist: a list's type, a list's name (whatever type its server gives), or
    /// text, XML or no type at all that isn't a radio stream (its first octets then decide).
    fn maybe_list(&self, t: &Target) -> bool {
        let ty = self.content_type.as_deref().unwrap_or("");
        if crate::lists::is_list_type(ty) {
            return true;
        }
        let path = t.path.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
        let named = crate::lists::EXTENSIONS.iter().any(|e| path.ends_with(e));
        let vague = ty.is_empty() || ty.starts_with("text/") || ty == "application/octet-stream" || ty == "application/xml";
        named || vague && self.metaint.is_none()
    }
}

/// "bytes FIRST-LAST/TOTAL" (TOTAL may be "*"); None for anything else (and for "bytes */TOTAL").
pub fn parse_content_range(v: &str) -> Option<(u64, u64, Option<u64>)> {
    let v = v.trim();
    let rest = v.strip_prefix("bytes")?.trim_start();
    let (span, total) = rest.split_once('/')?;
    let (a, b) = span.trim().split_once('-')?;
    let (a, b) = (a.trim().parse::<u64>().ok()?, b.trim().parse::<u64>().ok()?);
    if b < a {
        return None;
    }
    let total = match total.trim() {
        "*" => None,
        t => Some(t.parse::<u64>().ok().filter(|&t| t > b)?),
    };
    Some((a, b, total))
}

/// Where an answer's body comes from: the system's HTTP client, or the socket of a SHOUTcast v1 answer (with the body octets read
/// with its head).
enum Body {
    Http(Transfer),
    Socket { s: std::net::TcpStream, rest: Vec<u8> },
}

/// An answer being read: where its body comes from and what its headers said.
struct Response {
    body: Body,
    head: Head,
    /// The Date header as sent (a DASH stream's clock when its manifest names no other).
    date: Option<String>,
    /// The status line and headers as sent, and "HTTP" or "ICY" (SHOUTcast v1's status line).
    raw: String,
    answer: &'static str,
}

impl Response {
    /// A live answer: a read that waits LIVE_STALL_MS for octets fails (and the stream is asked for again).
    fn set_live(&mut self) {
        match &mut self.body {
            Body::Http(t) => t.wait_at_most(LIVE_STALL_MS),
            Body::Socket { s, .. } => {
                let _ = s.set_read_timeout(Some(Duration::from_millis(LIVE_STALL_MS as u64)));
            }
        }
    }

    /// Up to `buf.len()` octets of the body: 0 at its end.
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        match &mut self.body {
            Body::Http(t) => t.read(buf),
            Body::Socket { s, rest } => {
                if !rest.is_empty() {
                    let n = rest.len().min(buf.len());
                    buf[..n].copy_from_slice(&rest[..n]);
                    rest.drain(..n);
                    return Ok(n);
                }
                s.read(buf).map_err(|e| match e.kind() {
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => "can't reach the server: it didn't answer in time".to_string(),
                    _ => format!("the connection was lost ({e})"),
                })
            }
        }
    }
}

/// The test switch REELPORT_TEST_NET=noreconnect (the recovery control): a dropped connection is not resumed.
fn no_reconnect() -> bool {
    std::env::var("REELPORT_TEST_NET").is_ok_and(|v| v == "noreconnect")
}

/// The test switch REELPORT_TEST_NET=noicy (the exact-sound gate's reference): no ICY metadata is asked for.
fn no_icy() -> bool {
    std::env::var("REELPORT_TEST_NET").is_ok_and(|v| v == "noicy")
}

/// A plain-http GET over our own socket, for the answers an HTTP client refuses (SHOUTcast v1's "ICY 200 OK").
fn get_raw(t: &Target, from: u64, icy: bool) -> Result<Response, String> {
    let (s, h) = crate::radio::raw_get(&t.host, t.port, &t.path, &user_agent(), from, icy, TIMEOUTS.1 as u64, TIMEOUTS.3 as u64)?;
    let date = h.raw.lines().skip(1).find_map(|l| l.split_once(':').filter(|(n, _)| n.trim().eq_ignore_ascii_case("date")).map(|(_, v)| v.trim().to_string()));
    let head = Head::parse(&h.raw, h.status);
    Ok(Response { body: Body::Socket { s, rest: h.rest }, head, date, raw: h.raw, answer: h.answer })
}

/// One GET of `t` from octet `from` on ("Range: bytes=FROM-"), or up to octet `to` too ("bytes=FROM-TO"), no
/// redirects followed; with "Icy-MetaData: 1" when `icy`. A server may take its whole time limit to answer: on a
/// playback's thread (set_cancel) the request has a thread of its own, left to end by itself once the playback closes.
fn get(session: &Arc<Session>, t: &Target, from: u64, to: Option<u64>, icy: bool, whole: bool) -> Result<Response, String> {
    let (s, t) = (session.clone(), t.clone());
    unless_closed("reelport-request", move || ask(&s, &t, from, to, icy, whole))?
}

/// An error once the playback this thread belongs to (set_cancel) has closed.
pub fn still_open() -> Result<(), String> {
    if CANCEL.with(|c| c.borrow().as_ref().is_some_and(|c| c.load(Ordering::Acquire))) {
        return Err("the request was cancelled".into());
    }
    Ok(())
}

/// What `f` gives. On a playback's thread (set_cancel) `f` runs on a thread of its own named `name`, and an error comes
/// as soon as the playback closes; `f` then ends by itself, and what it gives is dropped.
pub fn unless_closed<T: Send + 'static>(name: &str, f: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    still_open()?;
    if CANCEL.with(|c| c.borrow().is_none()) {
        return Ok(f());
    }
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let _ = tx.send(f());
        })
        .map_err(|e| format!("no thread to wait for the answer on ({e})"))?;
    loop {
        match rx.recv_timeout(Duration::from_millis(15)) {
            Ok(x) => return Ok(x),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => still_open()?,
            Err(_) => return Err("reelport failed reading the answer".into()),
        }
    }
}

fn ask(session: &Session, t: &Target, from: u64, to: Option<u64>, icy: bool, whole: bool) -> Result<Response, String> {
    // the tests' mutated playlists and answers can name any host: a test build reaches 127.0.0.1 only
    #[cfg(test)]
    if !matches!(t.host.as_str(), "127.0.0.1" | "localhost" | "::1") {
        return Err(format!("a test build of reelport connects to 127.0.0.1 only (not {})", t.host));
    }
    let answer = match session.get(t, from, to, icy, whole) {
        Ok(a) => a,
        // not an HTTP answer: SHOUTcast v1's "ICY 200 OK" is read over a socket of our own (plain http only)
        Err(Refused::NotHttp(_)) if !t.secure => return get_raw(t, from, icy),
        Err(Refused::NotHttp(why) | Refused::Failed(why)) => return Err(why),
    };
    let raw = answer.raw;
    let date = raw.lines().skip(1).find_map(|l| l.split_once(':').filter(|(n, _)| n.trim().eq_ignore_ascii_case("date")).map(|(_, v)| v.trim().to_string()));
    let head = Head::parse(&raw, answer.status);
    Ok(Response { body: Body::Http(answer.body), head, date, raw, answer: "HTTP" })
}

/// What a non-success status means.
fn status_reason(status: u32) -> String {
    match status {
        404 | 410 => format!("not found: {NOT_FOUND} (HTTP {status})"),
        401 | 407 => format!("the server refused: it asks for a password (HTTP {status})"),
        400..=499 => format!("the server refused the address (HTTP {status})"),
        _ => format!("the server failed (HTTP {status})"),
    }
}

/// A GET from `from` on (to `to` when given), following redirects by hand: (the address it ended at, the answer).
/// The first answer must be 200 or 206.
fn open_at(session: &Arc<Session>, start: &Target, from: u64, to: Option<u64>, icy: bool, whole: bool) -> Result<(Target, Response), String> {
    let mut t = start.clone();
    let mut seen = vec![t.url()];
    loop {
        let r = get(session, &t, from, to, icy, whole)?;
        match r.head.status {
            200 | 206 => return Ok((t, r)),
            301 | 302 | 303 | 307 | 308 => {
                let loc = r.head.location.clone().ok_or_else(|| format!("the server failed: a redirect (HTTP {}) with no address", r.head.status))?;
                let next = t.join(&loc)?;
                if t.secure && !next.secure {
                    return Err("the server refused: the address redirects from https to plain http, which is not followed".into());
                }
                let u = next.url();
                if seen.contains(&u) {
                    return Err("the address redirects in a loop".into());
                }
                if seen.len() > MAX_REDIRECTS {
                    return Err(format!("the address redirects more than {MAX_REDIRECTS} times"));
                }
                seen.push(u);
                t = next;
            }
            416 if from == 0 => return Ok((t, r)),
            s => return Err(status_reason(s)),
        }
    }
}

// ---- the shared fetch ---------------------------------------------------------------------------------------------------
/// What an address's reading has cost, for rp_stats.
#[derive(Clone, Debug, Default)]
pub struct Counters {
    pub bytes: u64,
    pub requests: u64,
    pub reconnects: u64,
    pub length: Option<u64>,
    pub seekable: bool,
}

#[derive(Default)]
struct State {
    len: Option<u64>,
    /// The server answers ranges (so seeks and resuming work).
    ranges: bool,
    /// Whole blocks by number (the file's last block may be shorter).
    blocks: HashMap<u64, Vec<u8>>,
    cached: u64,
    /// The block the connection is filling: its number and the octets so far.
    part: Option<(u64, Vec<u8>)>,
    /// Where the connection's next octet is (None: no connection, nothing read yet).
    conn: Option<u64>,
    /// An address with no length: where its stream ended.
    ended: Option<u64>,
    /// Each reader's position, and the block a reader waits for.
    readers: HashMap<u64, u64>,
    wants: HashMap<u64, u64>,
    error: Option<String>,
    exited: bool,
    idle_since: Option<Instant>,
    counters: Counters,
    /// No length and no ranges: a stream with no end (radio). Its cache keeps LIVE_CACHE, nothing behind the
    /// connection is asked for again, and a drop is asked for again from where the stream is now.
    live: bool,
    /// The connection's ICY metadata being taken out (None: none given), and whether requests still ask for it.
    icy: Option<crate::radio::Icy>,
    ask_icy: bool,
    /// The address's station (None: not a radio stream).
    radio: Option<crate::radio::Station>,
    /// When the live connection dropped (the gap runs until the next octet).
    dropped_at: Option<Instant>,
    /// The station's sound octets before this connection (where its blocks' places count from).
    conn_base: u64,
    /// The connection is to be given up and asked for again (its ICY interval turned out wrong).
    restart: bool,
    /// The first answer's Content-Type (lower case, no parameters).
    content_type: Option<String>,
    /// When the first answer came.
    born: Option<Instant>,
    /// Closed with its last reader, never gone on with (Web::let_go).
    let_go: bool,
}

impl State {
    fn cache_limit(&self) -> u64 {
        if self.live {
            LIVE_CACHE
        } else {
            CACHE
        }
    }

    /// Takes the octets of a new live answer's head: its ICY interval (when metadata was asked) and the station's
    /// headers.
    fn take_answer(&mut self, r: &Response, asked: bool) {
        // metadata is taken out of live answers only (an answer with a length and ranges is a file)
        self.icy = if asked && self.live { r.head.metaint.and_then(crate::radio::Icy::new) } else { None };
        let mut station = self.radio.take().unwrap_or_default();
        station.take_headers(&r.raw, r.answer);
        station.metaint = self.icy.as_ref().and(r.head.metaint);
        if asked && self.live && r.head.metaint.is_some() && self.icy.is_none() {
            station.icy_error = Some(format!("the radio server's icy-metaint ({}) is not an interval reelport takes (1 to {}): no titles", r.head.metaint.unwrap_or(0), crate::radio::MAX_METAINT));
            self.ask_icy = false;
            self.restart = true;
        }
        self.conn_base = station.sound_bytes;
        if self.live && station.played.is_none() {
            // a live stream's titles wait for the player to reach them (sound/stream.rs reports where it is)
            station.played = Some(0);
        }
        if self.live || station.icy {
            self.radio = Some(station);
        }
    }

    /// The body's next octets into the cache at the connection's place (the ICY metadata taken out first).
    fn take_body(&mut self, data: &[u8]) {
        if self.restart {
            return; // the connection is being given up: its octets are not the stream's
        }
        let mut sound = Vec::new();
        let data: &[u8] = match self.icy.as_mut() {
            None => data,
            Some(icy) => {
                let mut found = Vec::new();
                let before = (icy.blocks, icy.empty, icy.bad);
                let r = icy.feed(data, &mut sound, &mut found);
                let after = (icy.blocks, icy.empty, icy.bad);
                if let Some(st) = self.radio.as_mut() {
                    for b in &found {
                        st.take_block(b, self.conn_base);
                    }
                    st.blocks += after.0 - before.0;
                    st.empty_blocks += after.1 - before.1;
                    st.bad_blocks += after.2 - before.2;
                }
                if let Err(e) = r {
                    // the blocks aren't where icy-metaint says: the stream is asked for again without metadata (the
                    // octets after the second bad block are not taken)
                    if let Some(st) = self.radio.as_mut() {
                        st.icy_error = Some(format!("{e}: asked again without titles"));
                    }
                    self.ask_icy = false;
                    self.icy = None;
                    self.restart = true;
                }
                &sound
            }
        };
        if let Some(st) = self.radio.as_mut() {
            st.sound_bytes += data.len() as u64;
        }
        let mut c = self.conn.unwrap_or(0);
        let mut data = data;
        while !data.is_empty() {
            let b = c / BLOCK;
            if self.part.as_ref().is_none_or(|(pb, _)| *pb != b) {
                self.part = Some((b, Vec::with_capacity(BLOCK as usize)));
            }
            let take = (((b + 1) * BLOCK - c) as usize).min(data.len());
            if let Some((_, d)) = self.part.as_mut() {
                d.extend_from_slice(&data[..take]);
            }
            data = &data[take..];
            c += take as u64;
            if c.is_multiple_of(BLOCK) || self.len.is_some_and(|l| c >= l) {
                self.store_part();
            }
        }
        self.conn = Some(c);
    }

    /// Octets from `pos` into `buf` from the cache or the block being filled (None: not there yet).
    fn copy(&self, pos: u64, buf: &mut [u8]) -> Option<usize> {
        let b = pos / BLOCK;
        let off = (pos - b * BLOCK) as usize;
        let data = match self.blocks.get(&b) {
            Some(d) => d,
            None => match &self.part {
                Some((pb, d)) if *pb == b => d,
                _ => return None,
            },
        };
        if off >= data.len() {
            return None;
        }
        let n = (data.len() - off).min(buf.len());
        buf[..n].copy_from_slice(&data[off..off + n]);
        Some(n)
    }

    fn at_end(&self, pos: u64) -> bool {
        self.len.is_some_and(|l| pos >= l) || self.ended.is_some_and(|e| pos >= e)
    }

    fn has(&self, b: u64) -> bool {
        self.blocks.contains_key(&b)
    }

    /// How far block `b` is from the nearest reader (behind a reader counts four times: seeks back are rarer, so the
    /// cache keeps what is just behind each reader and lets go of what is far behind first).
    fn distance(&self, b: u64) -> u64 {
        let (lo, hi) = (b * BLOCK, (b + 1) * BLOCK);
        self.readers.values().map(|&p| if hi <= p { (p - hi) * 4 } else { lo.saturating_sub(p) }).min().unwrap_or(u64::MAX)
    }

    /// The block to fill next: a block a reader waits for first (the one nearest the connection), else the nearest
    /// missing one ahead of a reader; None: nothing to do.
    fn next(&self) -> Option<u64> {
        // a live stream is read on from where its connection is: what is behind it is gone
        let ahead_of_conn = |b: &u64| !self.live || self.conn.is_some_and(|c| (*b + 1) * BLOCK > c);
        let missing = |b: &u64| !self.has(*b) && self.len.is_none_or(|l| *b * BLOCK < l) && self.ended.is_none_or(|e| *b * BLOCK < e) && ahead_of_conn(b);
        if let Some(&b) = self.wants.values().filter(|b| missing(b)).min_by_key(|&&b| self.conn.map_or(u64::MAX, |c| (b * BLOCK).abs_diff(c))) {
            return Some(b);
        }
        let worst = if self.cached + BLOCK > self.cache_limit() { self.blocks.keys().map(|&b| self.distance(b)).max() } else { None };
        let mut best: Option<(u64, u64)> = None;
        let ahead = if self.live { LIVE_AHEAD } else { AHEAD };
        for &p in self.readers.values() {
            let first = p / BLOCK;
            let last = (p + ahead) / BLOCK;
            if let Some(b) = (first..=last).find(missing) {
                let d = (b * BLOCK).saturating_sub(p);
                if worst.is_some_and(|w| w <= d) {
                    continue; // the cache is full of blocks nearer than this one
                }
                if best.is_none_or(|(_, bd)| d < bd) {
                    best = Some((b, d));
                }
            }
        }
        best.map(|(b, _)| b)
    }

    /// Keeps the cache under CACHE, letting go of the blocks farthest from every reader.
    fn evict(&mut self) {
        while self.cached > self.cache_limit() {
            let Some((&b, _)) = self.blocks.iter().max_by_key(|(&b, _)| self.distance(b)) else { break };
            if let Some(d) = self.blocks.remove(&b) {
                self.cached -= d.len() as u64;
            }
        }
    }

    /// The block being filled is whole (or the file ended in it): into the cache.
    fn store_part(&mut self) {
        if let Some((b, d)) = self.part.take() {
            if !d.is_empty() && !self.blocks.contains_key(&b) {
                self.cached += d.len() as u64;
                self.blocks.insert(b, d);
                self.evict();
            }
        }
    }
}

/// One address being read: shared by its readers, filled by its fetch thread.
struct Remote {
    key: String,
    st: Mutex<State>,
    cv: Condvar,
}

static REMOTES: Mutex<Vec<(String, Weak<Remote>)>> = Mutex::new(Vec::new());
static FINISHED: Mutex<Vec<(String, Counters)>> = Mutex::new(Vec::new());
/// Addresses that failed lately: (address, when, why); kept FAILED_KEPT.
static FAILED: Mutex<Vec<(String, Instant, String)>> = Mutex::new(Vec::new());
const FAILED_KEPT: Duration = Duration::from_secs(3);
static NEXT_READER: AtomicU64 = AtomicU64::new(1);
/// Panics caught on fetch threads (the mutation loop counts them with its own).
#[cfg(test)]
static FETCH_PANICS: AtomicU64 = AtomicU64::new(0);

impl Remote {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The addresses being asked for, whose first answer isn't in yet.
static OPENING: Mutex<Vec<String>> = Mutex::new(Vec::new());
static OPENED: Condvar = Condvar::new();

/// One address being asked for by this thread, until dropped.
struct Opening(String);

impl Opening {
    /// Waits while another thread asks for the same address: that one's connection then serves both (a provider may
    /// allow one connection at a time).
    fn begin(url: &str) -> io::Result<Opening> {
        let cancel = CANCEL.with(|c| c.borrow().clone());
        let mut list = OPENING.lock().unwrap_or_else(|e| e.into_inner());
        while list.iter().any(|u| u == url) {
            if cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(io::Error::other("closed while waiting for the address"));
            }
            list = OPENED.wait_timeout(list, Duration::from_millis(50)).unwrap_or_else(|e| e.into_inner()).0;
        }
        list.push(url.to_string());
        Ok(Opening(url.to_string()))
    }
}

impl Drop for Opening {
    fn drop(&mut self) {
        OPENING.lock().unwrap_or_else(|e| e.into_inner()).retain(|u| *u != self.0);
        OPENED.notify_all();
    }
}

/// The address's Remote with reader `id` on it at octet 0: the one being read already (or lingering), else a new
/// one whose first answer is in (the reader is put on under the same lock that sees the fetch thread alive).
fn remote(url: &str, id: u64) -> io::Result<Arc<Remote>> {
    let _asking = Opening::begin(url)?;
    {
        let mut list = REMOTES.lock().unwrap_or_else(|e| e.into_inner());
        list.retain(|(_, w)| w.strong_count() > 0);
        if let Some(r) = list.iter().find(|(k, _)| k == url).and_then(|(_, w)| w.upgrade()) {
            let mut st = r.lock();
            // a live stream that has let go of its start is asked for anew (a reader starts at the start)
            let start_gone = st.live && !st.has(0) && st.part.as_ref().is_none_or(|(b, _)| *b != 0);
            // nor one left alone a while (a channel switched away from and back): its start is old news
            let stale = st.let_go
                || st.live
                    && st.readers.is_empty()
                    && (st.idle_since.is_some_and(|t| t.elapsed() > LIVE_IDLE) || st.born.is_some_and(|t| t.elapsed() > LIVE_REUSE));
            if !st.exited && !start_gone && !stale {
                st.readers.insert(id, 0);
                drop(st);
                r.cv.notify_all();
                return Ok(r);
            }
            drop(st);
            list.retain(|(k, _)| k != url);
        }
    }
    // an address that just failed (refused, not found, a playlist) fails again at once: a player opens a file more
    // than once at its start (what it is, its sound, its pictures), and a refused connection takes Windows 2 s
    {
        let mut failed = FAILED.lock().unwrap_or_else(|e| e.into_inner());
        failed.retain(|(_, at, _)| at.elapsed() < FAILED_KEPT);
        if let Some((_, _, e)) = failed.iter().find(|(k, _, _)| k == url) {
            return Err(io::Error::other(e.clone()));
        }
    }
    let r = remote_open(url, id);
    if let Err(e) = &r {
        let e = e.to_string();
        if code_of(&e).is_some() {
            FAILED.lock().unwrap_or_else(|e| e.into_inner()).push((url.to_string(), Instant::now(), e));
        }
    }
    r
}

/// Whether an address failed a moment ago (refused, not found, a playlist), so that nothing is connected to it.
pub fn just_failed(path: &Path) -> bool {
    url_of(path).is_some_and(|u| FAILED.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|(k, at, _)| k == u && at.elapsed() < FAILED_KEPT))
}

fn remote_open(url: &str, id: u64) -> io::Result<Arc<Remote>> {
    let bad = |e: String| io::Error::other(e);
    let target = Target::parse(url).map_err(bad)?;
    let session = session().map_err(bad)?;
    let ask_icy = !no_icy();
    let (target, mut resp) = open_at(&session, &target, 0, None, ask_icy, false).map_err(bad)?;
    let h = &resp.head;
    let (len, ranges) = match (h.status, h.range) {
        (206, Some((0, _, total))) => (total, total.is_some()),
        (206, _) => return Err(bad("the server failed: it answered the first range with another one".into())),
        (416, _) => (Some(0), false),
        _ => (if h.chunked { None } else { h.length }, h.accept_ranges && h.length.is_some() && !h.chunked),
    };
    // a playlist (by its type, or by its first octets when its type is text or unknown) is not played: its entries are
    let mut first_octets = Vec::new();
    let status = h.status;
    if status != 416 && h.maybe_list(&target) {
        let mut buf = vec![0u8; SNIFF];
        while first_octets.len() < SNIFF {
            match resp.read(&mut buf[..SNIFF - first_octets.len()]) {
                Ok(0) | Err(_) => break,
                Ok(n) => first_octets.extend_from_slice(&buf[..n]),
            }
        }
        if let Some(kind) = crate::lists::sniff(&first_octets).or_else(|| resp.head.content_type.as_deref().and_then(crate::lists::kind_of_type).filter(|_| first_octets.is_empty())) {
            return Err(bad(format!("{PLAYLIST} ({kind}): its entries are read and played in turn")));
        }
    }
    let live = len.is_none() && !ranges && status != 416;
    let mut readers = HashMap::new();
    readers.insert(id, 0);
    let mut state = State {
        len,
        ranges,
        conn: Some(0),
        part: Some((0, Vec::new())),
        readers,
        counters: Counters { requests: 1, length: len, seekable: ranges && len.is_some(), ..Default::default() },
        live,
        ask_icy,
        content_type: resp.head.content_type.clone(),
        born: Some(Instant::now()),
        ..Default::default()
    };
    state.take_answer(&resp, ask_icy);
    if live {
        resp.set_live();
    }
    state.counters.bytes += first_octets.len() as u64;
    state.take_body(&first_octets);
    let r = Arc::new(Remote { key: url.to_string(), st: Mutex::new(state), cv: Condvar::new() });
    let first = if resp.head.status == 416 { None } else { Some(resp) };
    let fetch = r.clone();
    let spawned = std::thread::Builder::new().name("reelport-net".into()).spawn(move || {
        let r = fetch.clone();
        // a failure on this thread becomes the readers' error (they never wait on a thread that is gone)
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(fetch, session, target, first))).is_err() {
            #[cfg(test)]
            FETCH_PANICS.fetch_add(1, Ordering::Relaxed);
            fail(&r, "the connection was lost: reelport failed reading this address".into());
            r.lock().exited = true;
        }
    });
    spawned.map_err(|e| bad(format!("can't start the network thread: {e}")))?;
    REMOTES.lock().unwrap_or_else(|e| e.into_inner()).push((url.to_string(), Arc::downgrade(&r)));
    Ok(r)
}

/// The fetch thread: fills the blocks readers want and reads ahead of them, one connection at a time.
fn run(r: Arc<Remote>, session: Arc<Session>, target: Target, first: Option<Response>) {
    let mut resp = first;
    let mut lost = false; // the last connection dropped: the next request resumes it
    let mut tries = 0u32;
    let mut since_retry = 0u64;
    // a live stream: when it was last asked for, when octets last came, when it last ran well (a whole block from one
    // answer), and whether its last answer went silent
    let mut asked = Instant::now();
    let mut came = asked;
    let mut well = asked;
    let mut silent = false;
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        // where the next octets come from: None, the connection open (or the dropped one, resumed where it stopped)
        let from = {
            let mut st = r.lock();
            loop {
                if st.readers.is_empty() {
                    let idle = *st.idle_since.get_or_insert_with(Instant::now);
                    if st.let_go || idle.elapsed() >= if st.live { LIVE_IDLE } else { LINGER } {
                        st.exited = true;
                        let c = st.counters.clone();
                        drop(st);
                        let mut f = FINISHED.lock().unwrap_or_else(|e| e.into_inner());
                        f.retain(|(k, _)| *k != r.key);
                        f.push((r.key.clone(), c));
                        if f.len() > 16 {
                            f.remove(0);
                        }
                        return;
                    }
                } else {
                    st.idle_since = None;
                }
                if st.error.is_none() {
                    if let Some(b) = st.next() {
                        let start = b * BLOCK;
                        // go on with the connection when the block is the one it fills, a little way ahead of it,
                        // or anywhere ahead of it when the server takes no ranges (read through)
                        let on = st.conn.is_some_and(|c| (c >= start && c < start + BLOCK) || (start > c && (start - c <= SKIP || !st.ranges)));
                        break if on { None } else { Some(start) };
                    }
                }
                st = r.cv.wait_timeout(st, Duration::from_millis(100)).map(|(g, _)| g).unwrap_or_else(|e| e.into_inner().0);
            }
        };
        let reopen = match from {
            Some(start) => Some(start),
            None if resp.is_none() => r.lock().conn,
            None => None,
        };
        if let Some(mut at) = reopen {
            resp = None;
            let (live, ask) = {
                let st = r.lock();
                (st.live, st.ask_icy)
            };
            if live {
                // a live stream is asked for again from where it is now: its octets go on after the last ones
                if lost && no_reconnect() {
                    fail(&r, "the connection was lost (resuming is turned off)".into());
                    continue;
                }
                if lost {
                    tries += 1;
                    if tries > RADIO_TRIES && !(silent && well.elapsed() < LIVE_PATIENCE) {
                        fail(&r, format!("the connection was lost and {RADIO_TRIES} tries to get the stream back failed"));
                        continue;
                    }
                    // (counted from the last request: a connection that went silent has been waited on already, and a
                    // station come back meanwhile should not find nobody asking)
                    std::thread::sleep((RETRY_WAIT * (1 << (tries - 1).min(8))).min(RADIO_WAIT_MAX).saturating_sub(asked.elapsed()));
                }
                asked = Instant::now();
                match open_at(&session, &target, 0, None, ask, false) {
                    Ok((_, mut x)) if matches!(x.head.status, 200 | 206) => {
                        let mut st = r.lock();
                        st.counters.requests += 1;
                        if lost {
                            st.counters.reconnects += 1;
                            if let Some(s) = st.radio.as_mut() {
                                s.reconnects += 1;
                            }
                        }
                        st.restart = false;
                        st.take_answer(&x, ask);
                        x.set_live();
                        lost = false;
                        since_retry = 0;
                        drop(st);
                        resp = Some(x);
                    }
                    Ok((_, x)) => {
                        r.lock().counters.requests += 1;
                        if !lost {
                            fail(&r, format!("the server failed: it answered with HTTP {}", x.head.status));
                        }
                        lost = true;
                        continue;
                    }
                    Err(e) => {
                        let hard = matches!(code_of(&e), Some(c) if c == crate::session::RP_E_NOT_FOUND || c == crate::session::RP_E_CERTIFICATE || c == crate::session::RP_E_PLAYLIST);
                        if !lost || hard {
                            fail(&r, e);
                        }
                        lost = true;
                        continue; // another try
                    }
                }
            } else {
                if lost && no_reconnect() {
                    fail(&r, "the connection was lost (resuming is turned off)".into());
                    continue;
                }
                let (ranges, len) = {
                    let mut st = r.lock();
                    // a resume keeps the octets of its block already in; else the block is read from its start
                    let b = at / BLOCK;
                    let covered = matches!(&st.part, Some((pb, d)) if *pb == b && b * BLOCK + d.len() as u64 == at);
                    if !covered {
                        at = b * BLOCK;
                        st.part = Some((b, Vec::new()));
                    }
                    (st.ranges, st.len)
                };
                if at > 0 && !ranges {
                    let why = if lost { "the connection was lost and the server can't resume it (it takes no ranges)" } else { "the server failed: it takes no ranges or gives no length, so this address can't seek" };
                    fail(&r, why.into());
                    continue;
                }
                if lost {
                    tries += 1;
                    if tries > TRIES {
                        fail(&r, format!("the connection was lost and {TRIES} tries to resume it failed"));
                        continue;
                    }
                    std::thread::sleep(RETRY_WAIT * (1 << (tries - 1)));
                }
                match open_at(&session, &target, at, None, ask, false) {
                    Ok((_, x)) => {
                        let good = match (x.head.status, x.head.range) {
                            (206, Some((a, _, total))) => a == at && total == len,
                            (200, _) => at == 0,
                            _ => false,
                        };
                        let mut st = r.lock();
                        st.counters.requests += 1;
                        if !good {
                            drop(st);
                            if !lost {
                                fail(&r, format!("the server failed: it answered a range from {at} with HTTP {}", x.head.status));
                            }
                            continue; // resuming: counts as a failed try
                        }
                        if lost {
                            st.counters.reconnects += 1;
                        }
                        lost = false;
                        since_retry = 0;
                        st.conn = Some(at);
                        drop(st);
                        resp = Some(x);
                    }
                    Err(e) => {
                        let hard = matches!(code_of(&e), Some(c) if c == crate::session::RP_E_NOT_FOUND || c == crate::session::RP_E_CERTIFICATE);
                        if !lost || hard {
                            fail(&r, e);
                        }
                        continue; // resuming: another try
                    }
                }
            }
        }
        // the next piece of the body
        let Some(x) = resp.as_mut() else { continue };
        let waited = Instant::now();
        let got = x.read(&mut buf);
        let mut st = r.lock();
        match got {
            Ok(0) => {
                let c = st.conn.unwrap_or(0);
                if st.len.is_some_and(|l| c < l) || (st.live && st.radio.as_ref().is_some_and(|s| s.icy)) {
                    // ended before its length, or a radio server ended it (a station never ends): a drop
                    lost = true;
                    silent = false;
                    st.dropped_at.get_or_insert(came);
                } else {
                    if st.len.is_none() {
                        st.ended = Some(c);
                    }
                    st.store_part();
                }
                resp = None;
            }
            Ok(n) => {
                came = Instant::now();
                st.counters.bytes += n as u64;
                since_retry += n as u64;
                if since_retry >= BLOCK {
                    tries = 0;
                    well = came;
                }
                if let Some(at) = st.dropped_at.take() {
                    let ms = at.elapsed().as_secs_f64() * 1000.0;
                    if let Some(s) = st.radio.as_mut() {
                        s.gap_last_ms = ms;
                        s.gap_total_ms += ms;
                    }
                }
                st.take_body(&buf[..n]);
                if st.restart {
                    // the ICY interval was wrong: asked for again without metadata
                    lost = true;
                    st.dropped_at = Some(Instant::now());
                    resp = None;
                }
            }
            Err(_) => {
                lost = true;
                // (an answer that breaks off in another way is no silence: such a server gets RADIO_TRIES)
                silent = waited.elapsed().as_millis() as u32 >= LIVE_STALL_MS / 4 * 3;
                if st.live {
                    st.dropped_at.get_or_insert(came);
                }
                resp = None;
            }
        }
        drop(st);
        r.cv.notify_all();
    }
}

/// A failure for good: the readers waiting are told why.
fn fail(r: &Remote, why: String) {
    let mut st = r.lock();
    if st.error.is_none() {
        st.error = Some(why);
    }
    st.conn = None;
    drop(st);
    r.cv.notify_all();
}

// ---- whole answers (HLS playlists, DASH manifests, keys and segments) ----------------------------------------------
/// One whole answer read into memory.
pub struct Fetched {
    pub data: Vec<u8>,
    /// The address it came from after redirects (relative addresses in a playlist are joined to this one).
    pub url: String,
    /// From asking to the last octet, seconds (what a bandwidth estimate is made from).
    pub seconds: f64,
    /// The server's Date header, as sent.
    pub date: Option<String>,
}

/// GETs `url` whole into memory, or octets `range` = (first, count) of it, following redirects as `open` does:
/// at most `limit` octets (more is an error), stopping with an error once `cancel` is set. A server that ignores the
/// range and answers 200 has the range cut out of its answer.
pub fn fetch(url: &str, range: Option<(u64, u64)>, limit: usize, cancel: Option<&AtomicBool>) -> Result<Fetched, String> {
    let t0 = Instant::now();
    let target = Target::parse(url)?;
    let session = session()?;
    let (from, to) = match range {
        Some((a, n)) if n > 0 => (a, Some(a + n - 1)),
        Some((a, _)) => (a, Some(a)),
        None => (0, None),
    };
    let (target, mut resp) = open_at(&session, &target, from, to, false, true)?;
    // what is skipped (a 200 to a range) and kept of the body
    let (mut skip, want) = match (resp.head.status, resp.head.range) {
        (206, Some((a, b, _))) if a == from => (0u64, Some(b - a + 1)),
        (206, _) => return Err(format!("the server failed: it answered a range from {from} with another one")),
        (416, _) => return Err("the server refused the range asked (HTTP 416)".into()),
        _ => (from, range.map(|(_, n)| n)),
    };
    // a 200 to a range of a file shorter than the range: its own length (none when chunked), not the range's
    let length = if resp.head.chunked { None } else { resp.head.length.map(|l| l.saturating_sub(skip)) };
    let expect = match (resp.head.status, want, length) {
        (206, w, _) => w,
        (_, Some(w), Some(l)) => Some(w.min(l)),
        (_, Some(_), None) => None,
        (_, None, l) => l,
    };
    if expect.is_some_and(|e| e > limit as u64) {
        return Err(format!("the server failed: an answer of {} octets is more than {limit} are read", expect.unwrap_or(0)));
    }
    let mut data = Vec::with_capacity(expect.unwrap_or(64 * 1024).min(limit as u64) as usize);
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err("the request was cancelled".into());
        }
        let n = resp.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let mut piece = &buf[..n];
        if skip > 0 {
            let k = (skip as usize).min(piece.len());
            skip -= k as u64;
            piece = &piece[k..];
        }
        if let Some(w) = want {
            let room = (w as usize).saturating_sub(data.len());
            piece = &piece[..piece.len().min(room)];
        }
        data.extend_from_slice(piece);
        if data.len() > limit {
            return Err(format!("the server failed: an answer of more than {limit} octets"));
        }
        if want.is_some_and(|w| data.len() as u64 >= w) {
            break;
        }
    }
    if expect.is_some_and(|e| (data.len() as u64) < e) {
        return Err(format!("the connection was lost after {} of {} octets", data.len(), expect.unwrap_or(0)));
    }
    Ok(Fetched { data, url: target.url(), seconds: t0.elapsed().as_secs_f64(), date: resp.date.take() })
}

/// The address's Remote being read (or lingering), if any.
fn remote_of(path: &Path) -> Option<Arc<Remote>> {
    let url = url_of(path)?;
    REMOTES.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(k, _)| k == url).and_then(|(_, w)| w.upgrade())
}

/// What an address has cost so far (the one being read, else the last reading of it): None for a local path.
pub fn counters(path: &Path) -> Option<Counters> {
    let url = url_of(path)?;
    if let Some(r) = remote_of(path) {
        return Some(r.lock().counters.clone());
    }
    Some(FINISHED.lock().unwrap_or_else(|e| e.into_inner()).iter().rev().find(|(k, _)| k == url).map(|(_, c)| c.clone()).unwrap_or_default())
}

/// The radio station an address being read is (None: not one, or not being read).
pub fn station(path: &Path) -> Option<crate::radio::Station> {
    remote_of(path).and_then(|r| r.lock().radio.clone())
}

/// Whether an address being read is live (no length, no ranges: radio).
pub fn is_live(path: &Path) -> bool {
    remote_of(path).is_some_and(|r| r.lock().live)
}

/// The Content-Type an address being read was given (lower case, no parameters).
pub fn content_type(path: &Path) -> Option<String> {
    remote_of(path).and_then(|r| r.lock().content_type.clone())
}

/// The player of a live address has reached sound octet `at`: the ICY titles whose blocks came before it are taken.
pub fn play_to(path: &Path, at: u64) {
    if let Some(r) = remote_of(path) {
        if let Some(s) = r.lock().radio.as_mut() {
            s.play_to(at);
        }
    }
}

/// A title the stream itself gave (a chained Ogg stream's new logical stream), kept as an ICY title is.
pub fn note_title(path: &Path, title: &str) {
    if let Some(r) = remote_of(path) {
        let mut st = r.lock();
        let live = st.live;
        let s = st.radio.get_or_insert_with(Default::default);
        if live || s.icy {
            s.take_title(title);
        }
    }
}

/// The network part of rp_stats' JSON (",\"network\":..."), to go before its closing brace; with a "radio" member
/// for a radio stream.
pub fn stats_json(path: &Path) -> String {
    match counters(path) {
        None => ",\"network\":false".into(),
        Some(c) => {
            let (live, radio) = remote_of(path).map(|r| {
                let st = r.lock();
                (st.live, st.radio.as_ref().map(|s| s.json()).unwrap_or_default())
            }).unwrap_or_default();
            format!(
                ",\"network\":true,\"bytes_read\":{},\"requests\":{},\"reconnects\":{},\"seekable\":{},\"length\":{},\"live\":{live}{radio}",
                c.bytes,
                c.requests,
                c.reconnects,
                c.seekable,
                c.length.map_or("null".to_string(), |l| l.to_string())
            )
        }
    }
}

// ---- readers ------------------------------------------------------------------------------------------------------------
thread_local! {
    static CANCEL: std::cell::RefCell<Option<Arc<AtomicBool>>> = const { std::cell::RefCell::new(None) };
}

/// Readers opened on this thread from now on stop waiting (with an error) once `flag` is set: a playback's threads
/// set their playback's closing flag, so closing never waits on the network.
pub fn set_cancel(flag: Option<Arc<AtomicBool>>) {
    CANCEL.with(|c| *c.borrow_mut() = flag);
}

/// A reader of an address: its own position in the shared fetch.
pub struct Web {
    remote: Arc<Remote>,
    id: u64,
    pos: u64,
    cancel: Option<Arc<AtomicBool>>,
}

impl Web {
    fn open(url: &str) -> io::Result<Web> {
        let id = NEXT_READER.fetch_add(1, Ordering::Relaxed);
        let remote = remote(url, id)?;
        Ok(Web { remote, id, pos: 0, cancel: CANCEL.with(|c| c.borrow().clone()) })
    }
}

impl Read for Web {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let r = &self.remote;
        let mut st = r.lock();
        loop {
            if let Some(n) = st.copy(self.pos, buf) {
                self.pos += n as u64;
                st.readers.insert(self.id, self.pos);
                st.wants.remove(&self.id);
                drop(st);
                r.cv.notify_all();
                return Ok(n);
            }
            if st.live && st.conn.is_some_and(|c| self.pos < c) {
                // behind the connection and not kept: a live stream isn't asked for again from there
                st.wants.remove(&self.id);
                return Err(io::Error::other("the live stream has moved on: what was here is no longer kept"));
            }
            if st.at_end(self.pos) {
                st.wants.remove(&self.id);
                return Ok(0);
            }
            if let Some(e) = &st.error {
                return Err(io::Error::other(e.clone()));
            }
            if self.cancel.as_ref().is_some_and(|c| c.load(Ordering::Acquire)) {
                st.wants.remove(&self.id);
                return Err(io::Error::other("playback is closing"));
            }
            st.readers.insert(self.id, self.pos);
            st.wants.insert(self.id, self.pos / BLOCK);
            r.cv.notify_all();
            st = r.cv.wait_timeout(st, WAIT_SLICE).map(|(g, _)| g).unwrap_or_else(|e| e.into_inner().0);
        }
    }
}

impl Seek for Web {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let mut st = self.remote.lock();
        let new = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            SeekFrom::End(d) => match st.len.or(st.ended) {
                Some(l) => l.checked_add_signed(d),
                None => return Err(io::Error::other("the server failed: it gives no length, so this address can't seek")),
            },
        };
        let new = new.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "a seek before the start"))?;
        self.pos = new;
        st.readers.insert(self.id, new);
        drop(st);
        self.remote.cv.notify_all();
        Ok(new)
    }
}

impl Web {
    /// No later reader goes on with this address's connection, and it closes with its last reader (a live channel
    /// switched away from: a provider may allow one connection at a time).
    pub fn let_go(&self) {
        self.remote.lock().let_go = true;
        self.remote.cv.notify_all();
    }
}

impl Drop for Web {
    fn drop(&mut self) {
        let mut st = self.remote.lock();
        st.readers.remove(&self.id);
        st.wants.remove(&self.id);
        drop(st);
        self.remote.cv.notify_all();
    }
}

// ---- what every reader opens ----------------------------------------------------------------------------------------------
/// A local file, a web address or a DVD title, read the same way.
pub enum Input {
    File(std::fs::File),
    Web(Web),
    /// A title of a DVD (disc::dvd: its cells' sectors as one stream).
    Title(Box<crate::disc::dvd::TitleReader>),
    /// A playlist of a Blu-ray (disc::bd: its play items' source packets as one stream).
    Playlist(Box<crate::disc::bd::PlaylistReader>),
    /// Nothing to read (a source FFmpeg reads itself).
    Nothing,
}

/// Opens a path, an address (http://, https://), a DVD title (a disc's path, with "|title=N" or alone) or a Blu-ray
/// playlist (with "|playlist=N" or alone).
pub fn open(path: &Path) -> io::Result<Input> {
    if crate::disc::dvd::is_disc(path) {
        return crate::disc::dvd::open_reader(path).map(|r| Input::Title(Box::new(r))).map_err(io::Error::other);
    }
    if crate::disc::bd::is_bluray(path) {
        return crate::disc::bd::open_reader(path).map(|r| Input::Playlist(Box::new(r))).map_err(io::Error::other);
    }
    match url_of(path) {
        Some(u) => Ok(Input::Web(Web::open(u)?)),
        None => Ok(Input::File(std::fs::File::open(path)?)),
    }
}

impl Read for Input {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Input::File(f) => f.read(buf),
            Input::Web(w) => w.read(buf),
            Input::Title(t) => t.read(buf),
            Input::Playlist(p) => p.read(buf),
            Input::Nothing => Ok(0),
        }
    }
}

impl Seek for Input {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        match self {
            Input::File(f) => f.seek(to),
            Input::Web(w) => w.seek(to),
            Input::Title(t) => t.seek(to),
            Input::Playlist(p) => p.seek(to),
            Input::Nothing => Ok(0),
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod radio_tests;
