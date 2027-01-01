//! Internet radio over HTTP: Icecast and SHOUTcast streams (ICY). A request carries "Icy-MetaData: 1"; a server that
//! takes it says how many sound octets come between its metadata blocks (icy-metaint) and puts a block after each
//! run: a length octet (times 16), then that many octets of `StreamTitle='...';StreamUrl='...';`, NUL-padded (0: no
//! new metadata). `Icy` takes the blocks out of the bytes before any reader sees them (a block may be split across
//! reads anywhere), so the readers get the sound alone, octet for octet as a request without metadata would. The
//! title is read as UTF-8 when it is valid UTF-8, else as Latin-1 (servers send both). A block that isn't ICY
//! metadata is ignored and counted; two in a row mean the server's icy-metaint is wrong (the blocks aren't where it
//! says), and the stream is asked again without metadata (the sound plays on, without titles).
//!
//! The station's own headers (icy-name, icy-genre, icy-br, icy-url, icy-description) and what the stream has done
//! (titles seen, reconnects and the gaps they left, octets) are kept in `Station` for the stats, the probe and the
//! host's title events.
//!
//! SHOUTcast v1 servers answer "ICY 200 OK", which is not an HTTP status line: WinHTTP refuses it (error 12152). For
//! that answer alone, on plain http:// addresses, `raw_get` asks again over a socket of its own (std::net, Windows'
//! Winsock under it): an HTTP/1.0 GET with the same headers, its answer read by hand. https:// never takes this way
//! (TLS stays Windows' own, through WinHTTP); the socket goes straight to the server (no proxy).

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

/// The largest metadata interval taken (Icecast sends 16,000, SHOUTcast 8,192 or 32,768; larger is a lie).
pub const MAX_METAINT: u64 = 1 << 19;
/// The most titles kept in the history (the stats give the count of all of them).
const HISTORY: usize = 32;
/// The longest title kept (a block is at most 4,080 octets).
const MAX_TITLE: usize = 1024;

/// One metadata block read: what it said, and how many sound octets came before it on this stream.
#[derive(Clone, Debug, PartialEq)]
pub struct Block {
    pub title: Option<String>,
    pub url: Option<String>,
    pub sound_at: u64,
}

/// Why the metadata can't be taken out: the server's icy-metaint is wrong.
pub const METAINT_WRONG: &str = "the radio server's metadata blocks aren't where its icy-metaint says";

/// The metadata blocks of one ICY answer taken out of its body.
pub struct Icy {
    metaint: usize,
    /// Sound octets left before the next length octet.
    left: usize,
    /// The block being read: its length and what came of it so far.
    meta: Option<(usize, Vec<u8>)>,
    /// Sound octets passed on so far.
    pub sound: u64,
    pub blocks: u64,
    pub empty: u64,
    pub bad: u64,
    bad_run: u32,
}

impl Icy {
    /// The parser for an answer whose icy-metaint is `metaint` (None: not a usable interval, 0 or past MAX_METAINT).
    pub fn new(metaint: u64) -> Option<Icy> {
        (1..=MAX_METAINT).contains(&metaint).then_some(Icy { metaint: metaint as usize, left: metaint as usize, meta: None, sound: 0, blocks: 0, empty: 0, bad: 0, bad_run: 0 })
    }

    /// The next octets of the body: the sound appended to `sound`, each block with something in it to `found`. Err
    /// (METAINT_WRONG) on the second block in a row that isn't metadata.
    pub fn feed(&mut self, mut d: &[u8], sound: &mut Vec<u8>, found: &mut Vec<Block>) -> Result<(), String> {
        while !d.is_empty() {
            match &mut self.meta {
                None if self.left > 0 => {
                    let k = self.left.min(d.len());
                    sound.extend_from_slice(&d[..k]);
                    self.left -= k;
                    self.sound += k as u64;
                    d = &d[k..];
                }
                None => {
                    let n = d[0] as usize * 16;
                    d = &d[1..];
                    if n == 0 {
                        self.blocks += 1;
                        self.empty += 1;
                        self.bad_run = 0;
                        self.left = self.metaint;
                    } else {
                        self.meta = Some((n, Vec::with_capacity(n)));
                    }
                }
                Some((n, buf)) => {
                    let k = (*n - buf.len()).min(d.len());
                    buf.extend_from_slice(&d[..k]);
                    d = &d[k..];
                    if buf.len() == *n {
                        let raw = std::mem::take(buf);
                        self.meta = None;
                        self.left = self.metaint;
                        self.blocks += 1;
                        match parse_block(&raw) {
                            Some(fields) => {
                                self.bad_run = 0;
                                let get = |k: &str| fields.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| decode(v));
                                found.push(Block { title: get("StreamTitle"), url: get("StreamUrl"), sound_at: self.sound });
                            }
                            None => {
                                self.bad += 1;
                                self.bad_run += 1;
                                if self.bad_run >= 2 {
                                    return Err(METAINT_WRONG.into());
                                }
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

/// A block's fields: `Key='value';` one after another (the NUL padding taken off), or None when it isn't that. A value
/// runs to the "';" that ends the block or comes before the next key, so a title may hold quotes and semicolons.
pub fn parse_block(raw: &[u8]) -> Option<Vec<(String, Vec<u8>)>> {
    #[cfg(test)]
    if raw.starts_with(b"StreamTitle='PLANTED PANIC") {
        panic!("planted panic (the ICY mutation loop's control)");
    }
    let end = raw.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1);
    let t = &raw[..end];
    let mut out = Vec::new();
    let mut i = 0;
    // a key: a letter, then letters, digits or '_', then "='"
    let key_at = |i: usize| -> Option<usize> {
        let first = *t.get(i)?;
        if !first.is_ascii_alphabetic() {
            return None;
        }
        let mut j = i + 1;
        while j < t.len() && (t[j].is_ascii_alphanumeric() || t[j] == b'_') {
            j += 1;
        }
        (t.get(j) == Some(&b'=') && t.get(j + 1) == Some(&b'\'')).then_some(j)
    };
    while i < t.len() {
        let eq = key_at(i)?;
        let key = String::from_utf8_lossy(&t[i..eq]).into_owned();
        let from = eq + 2;
        // the value's end: a "';" followed by the end or by the next key
        let mut j = from;
        let stop = loop {
            if j + 1 >= t.len() {
                // no "';": the last value runs to the end (a "'" there is its closing quote)
                break if t.last() == Some(&b'\'') && t.len() > from { t.len() - 1 } else { t.len() };
            }
            if t[j] == b'\'' && t[j + 1] == b';' && (j + 2 == t.len() || key_at(j + 2).is_some()) {
                break j;
            }
            j += 1;
        };
        let value = &t[from..stop.max(from)];
        // text, not binary: no control characters but tab
        if value.iter().any(|&b| b < 0x20 && b != b'\t') {
            return None;
        }
        out.push((key, value.to_vec()));
        i = (stop + 2).min(t.len());
    }
    Some(out)
}

/// A title's octets as text: UTF-8 when they are valid UTF-8, else Latin-1; cut to MAX_TITLE characters.
pub fn decode(v: &[u8]) -> String {
    let s = match std::str::from_utf8(v) {
        Ok(s) => s.to_string(),
        Err(_) => v.iter().map(|&b| b as char).collect(),
    };
    s.trim().chars().take(MAX_TITLE).collect()
}

// ---- the station ------------------------------------------------------------------------------------------------------
/// What a radio address is and has done.
#[derive(Clone, Debug, Default)]
pub struct Station {
    /// The server answered with ICY headers (icy-name and the like, or icy-metaint).
    pub icy: bool,
    pub name: String,
    pub genre: String,
    pub url: String,
    pub description: String,
    /// icy-br: the stream's bit rate in kbit/s.
    pub bitrate: Option<u32>,
    /// The interval in use (None: no metadata asked or given).
    pub metaint: Option<u64>,
    /// "HTTP" or "ICY" (SHOUTcast v1's status line, read over the socket of our own).
    pub answer: &'static str,
    /// The title now (None before the first block with one), its number (titles seen so far) and the history:
    /// (seconds since the first block, the title, the sound octet its block came after, the sound octet the player
    /// had reached when it took it). A title read ahead of the sound waits in `pending` until the player reaches its
    /// place (`play_to`), so it changes with the song, not seconds before it.
    pub title: Option<String>,
    pub title_url: Option<String>,
    pub titles_seen: u64,
    pub history: Vec<(f64, String, u64, u64)>,
    /// Where the title now changed: sound octets of the stream (all connections) before its block.
    pub title_at: u64,
    pub pending: std::collections::VecDeque<(u64, String)>,
    /// The sound octet the player has reached (None: no player reports it, and titles are taken as read).
    pub played: Option<u64>,
    pub blocks: u64,
    pub empty_blocks: u64,
    pub bad_blocks: u64,
    /// Why metadata isn't asked any more (the server's icy-metaint was wrong), when so.
    pub icy_error: Option<String>,
    pub reconnects: u64,
    /// The gaps reconnects left (from the drop to the first new octet): count, last and total, ms.
    pub gap_last_ms: f64,
    pub gap_total_ms: f64,
    /// Sound octets (the metadata taken out).
    pub sound_bytes: u64,
    started: Option<Instant>,
}

impl Station {
    /// Takes an answer's icy-* headers (`raw`: the header block).
    pub fn take_headers(&mut self, raw: &str, answer: &'static str) {
        self.answer = answer;
        for line in raw.lines().skip(1) {
            let Some((n, v)) = line.split_once(':') else { continue };
            let v = decode(v.trim().as_bytes());
            match n.trim().to_ascii_lowercase().as_str() {
                "icy-name" | "ice-name" => (self.name, self.icy) = (v, true),
                "icy-genre" | "ice-genre" => (self.genre, self.icy) = (v, true),
                "icy-url" | "ice-url" => (self.url, self.icy) = (v, true),
                "icy-description" | "ice-description" => (self.description, self.icy) = (v, true),
                "icy-br" | "ice-bitrate" => (self.bitrate, self.icy) = (v.split([',', ';']).next().and_then(|b| b.trim().parse().ok()), true),
                "icy-metaint" => self.icy = true,
                _ => {}
            }
        }
        if answer == "ICY" {
            self.icy = true;
        }
    }

    /// A metadata block read: a new title (one that differs from the one before it) waits for the player to reach
    /// its place, or is taken at once when no player reports where it is.
    pub fn take_block(&mut self, b: &Block, base: u64) {
        self.started.get_or_insert_with(Instant::now);
        if let Some(t) = &b.title {
            let last = self.pending.back().map(|(_, t)| t.as_str()).or(self.title.as_deref());
            if last != Some(t.as_str()) && self.pending.len() < HISTORY {
                self.pending.push_back((base + b.sound_at, t.clone()));
            }
        }
        if b.url.is_some() {
            self.title_url = b.url.clone();
        }
        if self.played.is_none() {
            self.play_to(u64::MAX);
            self.played = None;
        }
    }

    /// The player has reached sound octet `at`: the titles whose blocks came before it are taken, in order.
    pub fn play_to(&mut self, at: u64) {
        self.played = Some(at);
        let started = *self.started.get_or_insert_with(Instant::now);
        while self.pending.front().is_some_and(|(p, _)| *p <= at) {
            let (p, t) = self.pending.pop_front().unwrap();
            self.title = Some(t.clone());
            self.titles_seen += 1;
            self.title_at = p;
            self.history.push((started.elapsed().as_secs_f64(), t, p, at.min(self.sound_bytes.max(p))));
            if self.history.len() > HISTORY {
                self.history.remove(0);
            }
        }
    }

    /// A title from the stream itself (a chained Ogg stream's new logical stream and its comments), taken when the
    /// player decodes that stream: at once.
    pub fn take_title(&mut self, t: &str) {
        self.started.get_or_insert_with(Instant::now);
        if self.title.as_deref() != Some(t) {
            let at = self.played.unwrap_or(self.sound_bytes);
            self.pending.clear();
            self.pending.push_back((at, t.to_string()));
            self.play_to(at);
        }
    }

    /// The "radio" member of the stats and the probe (",\"radio\":{...}").
    pub fn json(&self) -> String {
        use crate::json_str as s;
        let opt = |v: &Option<String>| v.as_deref().map_or("null".to_string(), s);
        let hist: Vec<String> = self.history.iter().map(|(t, x, at, heard)| format!("[{t:.3},{},{at},{heard}]", s(x))).collect();
        format!(
            ",\"radio\":{{\"icy\":{},\"answer\":{},\"station\":{},\"genre\":{},\"url\":{},\"description\":{},\"bitrate\":{},\"metaint\":{},\"title\":{},\"title_url\":{},\"titles_seen\":{},\"title_at\":{},\"history\":[{}],\"blocks\":{},\"empty_blocks\":{},\"bad_blocks\":{},\"icy_error\":{},\"reconnects\":{},\"gap_last_ms\":{:.1},\"gap_total_ms\":{:.1},\"bytes\":{}}}",
            self.icy,
            s(self.answer),
            s(&self.name),
            s(&self.genre),
            s(&self.url),
            s(&self.description),
            self.bitrate.map_or("null".into(), |b| b.to_string()),
            self.metaint.map_or("null".into(), |m| m.to_string()),
            // before the first title is heard: the one read (a probe has no player)
            opt(&self.title.clone().or_else(|| self.pending.front().map(|p| p.1.clone()))),
            opt(&self.title_url),
            self.titles_seen,
            self.title_at,
            hist.join(","),
            self.blocks,
            self.empty_blocks,
            self.bad_blocks,
            opt(&self.icy_error),
            self.reconnects,
            self.gap_last_ms,
            self.gap_total_ms,
            self.sound_bytes
        )
    }
}

// ---- SHOUTcast v1's "ICY 200 OK", over a socket of our own --------------------------------------------------------------
/// The answer's head as read: its status line and headers (CRLF lines), the status, and body octets read with it.
pub struct RawHead {
    pub raw: String,
    pub status: u32,
    pub answer: &'static str,
    pub rest: Vec<u8>,
}

/// The longest answer head read (a radio server's is a few hundred octets).
const MAX_HEAD: usize = 16 << 10;

/// A GET of http://`host`:`port``path` over a plain socket: "HTTP/1.0" with Host, User-Agent, Range (when `from` > 0),
/// Icy-MetaData (when `icy`) and nothing else. Its head is read by hand: an "ICY nnn" or "HTTP/1.x nnn" status line,
/// then the headers. Timeouts as WinHTTP's (connect `connect_ms`, each read `read_ms`).
#[allow(clippy::too_many_arguments)]
pub fn raw_get(host: &str, port: u16, path: &str, agent: &str, from: u64, icy: bool, connect_ms: u64, read_ms: u64) -> Result<(TcpStream, RawHead), String> {
    let addrs: Vec<_> = (host, port).to_socket_addrs().map_err(|e| format!("can't reach the server: no network, or its name isn't known ({e})"))?.collect();
    let mut last = String::from("can't reach the server: its name gives no address");
    let mut stream = None;
    for a in addrs {
        match TcpStream::connect_timeout(&a, Duration::from_millis(connect_ms)) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(e) => last = format!("can't reach the server: it refused the connection ({e})"),
        }
    }
    let mut s = stream.ok_or(last)?;
    let _ = s.set_read_timeout(Some(Duration::from_millis(read_ms)));
    let _ = s.set_write_timeout(Some(Duration::from_millis(read_ms)));
    let host_header = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
    let mut req = format!("GET {path} HTTP/1.0\r\nHost: {host_header}\r\nUser-Agent: {agent}\r\nAccept: */*\r\n");
    if from > 0 {
        req += &format!("Range: bytes={from}-\r\n");
    }
    if icy {
        req += "Icy-MetaData: 1\r\n";
    }
    req += "Connection: close\r\n\r\n";
    s.write_all(req.as_bytes()).map_err(|e| format!("the connection was lost sending the request ({e})"))?;
    let mut head = Vec::new();
    let mut buf = [0u8; 2048];
    let end = loop {
        if let Some(i) = head.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        // a bare-LF server
        if let Some(i) = head.windows(2).position(|w| w == b"\n\n") {
            break i + 2;
        }
        if head.len() > MAX_HEAD {
            return Err("the server failed: its answer's headers are too long".into());
        }
        let n = s.read(&mut buf).map_err(|e| format!("the connection was lost reading the answer ({e})"))?;
        if n == 0 {
            return Err("the connection was lost: the server closed it before its answer".into());
        }
        head.extend_from_slice(&buf[..n]);
    };
    let rest = head.split_off(end);
    let raw: String = head.iter().map(|&b| b as char).collect::<String>().replace("\r\n", "\n").replace('\n', "\r\n");
    let first = raw.lines().next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let proto = parts.next().unwrap_or("");
    let answer = if proto.eq_ignore_ascii_case("ICY") {
        "ICY"
    } else if proto.starts_with("HTTP/") {
        "HTTP"
    } else {
        return Err("the server failed: its answer isn't HTTP".into());
    };
    let status = parts.next().and_then(|c| c.parse::<u32>().ok()).filter(|c| (100..1000).contains(c)).ok_or("the server failed: its answer has no status")?;
    Ok((s, RawHead { raw, status, answer, rest }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(text: &[u8]) -> Vec<u8> {
        let n = text.len().div_ceil(16);
        let mut b = vec![n as u8];
        b.extend_from_slice(text);
        b.resize(1 + n * 16, 0);
        b
    }

    /// A stream of `sound` with a block after every `metaint` octets (the blocks given in turn, then empty ones).
    fn icy_stream(sound: &[u8], metaint: usize, blocks: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        for (i, c) in sound.chunks(metaint).enumerate() {
            out.extend_from_slice(c);
            if c.len() == metaint {
                out.extend_from_slice(blocks.get(i).map_or(&[0u8][..], |b| b));
            }
        }
        out
    }

    #[test]
    fn blocks_parse_with_quotes_and_semicolons_inside_and_garbage_is_not_metadata() {
        let f = parse_block(b"StreamTitle='Rock 'n' Roll; Part 2';StreamUrl='http://x/y';\0\0\0").unwrap();
        assert_eq!(f, vec![("StreamTitle".into(), b"Rock 'n' Roll; Part 2".to_vec()), ("StreamUrl".into(), b"http://x/y".to_vec())]);
        let f = parse_block(b"StreamTitle='Quote';Semicolon at Night';StreamUrl='';").unwrap();
        assert_eq!(f[0].1, b"Quote';Semicolon at Night".to_vec());
        assert_eq!(f[1].1, b"".to_vec());
        assert_eq!(parse_block(b"StreamTitle='';").unwrap(), vec![("StreamTitle".into(), Vec::new())]);
        assert_eq!(parse_block(b"\0\0\0\0").unwrap(), vec![]);
        // no closing "';" (some servers): the value runs to the end
        assert_eq!(parse_block(b"StreamTitle='Open end").unwrap()[0].1, b"Open end".to_vec());
        // the controls: binary, or text that isn't key='value'
        assert!(parse_block(&[0x9c, 0x11, 0xff, 0x00, 0x42]).is_none());
        assert!(parse_block(b"hello world").is_none());
        assert!(parse_block(b"StreamTitle='a\x01b';").is_none());
    }

    #[test]
    fn titles_are_utf8_else_latin1() {
        assert_eq!(decode("Björk - Jóga".as_bytes()), "Björk - Jóga");
        assert_eq!(decode(b"Bj\xf6rk - J\xf3ga"), "Björk - Jóga");
        assert_eq!(decode("東京ラジオ".as_bytes()), "東京ラジオ");
        // control: Latin-1 read as UTF-8 would not give the letters
        assert_ne!(String::from_utf8_lossy(b"Bj\xf6rk"), "Björk");
    }

    /// The sound out equals the sound in at every split of the stream into two reads (blocks split anywhere), and
    /// every title is found at the right place. Control: a stream read with no parser keeps the blocks (it differs).
    #[test]
    fn blocks_split_across_reads_anywhere_come_out_and_the_sound_is_whole() {
        let sound: Vec<u8> = (0..5000u32).map(|i| (i * 7 + i / 13) as u8).collect();
        let titles = [block(b"StreamTitle='One';StreamUrl='u';"), vec![0], block("StreamTitle='Två';".as_bytes()), block(b"StreamTitle='Bj\xf6rk';")];
        let stream = icy_stream(&sound, 700, &titles);
        for cut in 0..stream.len() {
            let mut icy = Icy::new(700).unwrap();
            let (mut out, mut found) = (Vec::new(), Vec::new());
            icy.feed(&stream[..cut], &mut out, &mut found).unwrap();
            icy.feed(&stream[cut..], &mut out, &mut found).unwrap();
            assert_eq!(out, sound, "split at {cut}");
            let t: Vec<_> = found.iter().map(|b| (b.title.clone().unwrap(), b.sound_at)).collect();
            assert_eq!(t, vec![("One".into(), 700), ("Två".into(), 2100), ("Björk".into(), 2800)], "split at {cut}");
        }
        // byte by byte
        let mut icy = Icy::new(700).unwrap();
        let (mut out, mut found) = (Vec::new(), Vec::new());
        for b in &stream {
            icy.feed(std::slice::from_ref(b), &mut out, &mut found).unwrap();
        }
        assert_eq!((out, found.len(), icy.blocks, icy.empty), (sound.clone(), 3, 7, 4));
        assert_ne!(stream, sound);
    }

    /// A wrong icy-metaint: the blocks aren't where it says, found on the second bad block; a single garbage block
    /// is ignored and counted. Usable intervals only.
    #[test]
    fn a_wrong_metaint_is_found_and_one_garbage_block_is_ignored() {
        let sound: Vec<u8> = (0..20_000u32).map(|i| (i * 131 + 7) as u8 | 0x80).collect();
        let stream = icy_stream(&sound, 1000, &[block(b"StreamTitle='A';")]);
        let mut icy = Icy::new(1500).unwrap();
        let (mut out, mut found) = (Vec::new(), Vec::new());
        assert_eq!(icy.feed(&stream, &mut out, &mut found).unwrap_err(), METAINT_WRONG);
        let mut garbage = vec![255u8];
        garbage.extend((0..255 * 16).map(|i| (i * 37 + 11) as u8));
        let stream = icy_stream(&sound, 1000, &[block(b"StreamTitle='A';"), garbage, block(b"StreamTitle='B';")]);
        let mut icy = Icy::new(1000).unwrap();
        let (mut out, mut found) = (Vec::new(), Vec::new());
        icy.feed(&stream, &mut out, &mut found).unwrap();
        assert_eq!((out, icy.bad, found.iter().filter_map(|b| b.title.clone()).collect::<Vec<_>>()), (sound, 1, vec!["A".to_string(), "B".to_string()]));
        assert!(Icy::new(0).is_none() && Icy::new(MAX_METAINT + 1).is_none() && Icy::new(16000).is_some());
    }

    #[test]
    fn station_headers_and_titles() {
        let mut s = Station::default();
        s.take_headers("HTTP/1.0 200 OK\r\nContent-Type: audio/mpeg\r\nicy-name: Pure Tech Test Radio\r\nicy-genre: Test;Electronic\r\nicy-br: 128\r\nicy-url: http://x/\r\n", "HTTP");
        assert!(s.icy && s.name == "Pure Tech Test Radio" && s.genre == "Test;Electronic" && s.bitrate == Some(128) && s.url == "http://x/");
        let b = |t: &str| Block { title: Some(t.into()), url: None, sound_at: 10 };
        s.take_block(&b("One"), 0);
        s.take_block(&b("One"), 100);
        s.take_block(&b("Two"), 200);
        assert_eq!((s.titles_seen, s.title.as_deref(), s.title_at, s.history.len()), (2, Some("Two"), 210, 2));
        let j = s.json();
        assert!(j.contains("\"title\":\"Two\"") && j.contains("\"titles_seen\":2") && j.contains("\"station\":\"Pure Tech Test Radio\""), "{j}");
        let mut plain = Station::default();
        plain.take_headers("HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\n", "HTTP");
        assert!(!plain.icy);
    }
}
