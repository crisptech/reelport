//! HLS, HTTP Live Streaming (RFC 8216): `.m3u8` addresses and files. A master playlist's variants (the same
//! programme at several sizes and bit rates), alternate sound renditions and WebVTT subtitles, and media
//! playlists of MPEG-TS or fragmented MP4 (CMAF) segments, whole or as byte ranges of one file, clear or encrypted
//! with AES-128 (decrypted by Windows' BCrypt, never by code of reelport's own). Video on demand and live.
//!
//! One `Session` per address, shared by the readers of a playback (the video, the sound, the probe, a subtitle
//! track) and by the next playback for LINGER after: its fetch thread loads the playlists (live ones again every
//! target duration), fetches the segments the readers wait for and reads ahead of them (AHEAD_S of media), keeps
//! what it fetched in a bounded cache, measures the bandwidth from the segments' downloads and picks the variant
//! the next segment comes from (ABR). Segments are fed to the readers reelport has (mpeg.rs for TS, mp4.rs for
//! fMP4), each on its own, and their pictures and sound placed on one time line: within a discontinuity run (the
//! segments between two EXT-X-DISCONTINUITY tags) by their own time stamps counted from the run's first segment
//! read, which sits where the playlist puts it. Matching segments of every variant and rendition carry the same
//! time stamps (RFC 8216 6.2.4), so one origin a run serves them all.
//!
//! The player changes variant (and crosses a discontinuity) at a segment boundary: the video reader stops there
//! (`boundary`) and hands on a reader for the new segment (`split`), which the player decodes with a decoder of its
//! own and shows from the first picture after the old one's last.
//!
//! Refused by name: SAMPLE-AES and SAMPLE-AES-CTR, any key format but "identity" (FairPlay, Widevine, PlayReady),
//! I-frame-only playlists. Nothing is kept but the cache in memory; requests carry net.rs's user agent and nothing
//! else of the user's.
//!
//! DASH (dash.rs) plays through the same session: its manifest gives the variants (a video AdaptationSet's
//! representations) and renditions (sound and text sets), and each list key's media list (segments with their init
//! sections and their times on the time line, a Period being a discontinuity, live windows on the server's clock).

use crate::dash;
use crate::demux::{Demuxer, Packet, Video as VideoInfo};
use crate::net;
use std::collections::HashMap;
use std::io::Cursor;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

pub type Result<T> = std::result::Result<T, String>;

/// The largest playlist read (a VOD playlist of a very long programme is a few MB).
const MAX_PLAYLIST: usize = 16 << 20;
/// The largest segment or init section read.
const MAX_SEGMENT: usize = 96 << 20;
/// The most segments a playlist may list.
const MAX_SEGMENTS: usize = 500_000;
/// Read ahead of each reader up to this much media (seconds).
pub const AHEAD_S: f64 = 12.0;
/// The most the cache keeps (octets).
const CACHE: usize = 64 << 20;
/// A live stream starts this many target durations before its end (RFC 8216 6.3.3: no less than three).
const LIVE_START: f64 = 3.0;
/// After a stall, a live stream whose next segment starts more than this many target durations before the window's
/// end goes on from the live start (catching up) instead of playing on further behind.
const CATCH_UP: f64 = LIVE_START + 2.0;
/// A session with no readers is kept this long (the player after the probe goes on with it).
const LINGER: Duration = Duration::from_secs(5);
/// A live one only this long: it goes on reading the channel, and a provider may allow one connection at a time (a
/// channel switched away from must let go before the next one asks).
const LIVE_LINGER: Duration = Duration::from_secs(1);
/// How far a live MPEG-TS is looked through for its next sound frame, in seconds.
const SOUND_LOOK: f64 = 2.0;
const NO_SOUND_FRAME: &str = "no complete sound frame";
/// The longest a live stream's start waits for its cushion.
pub const START_WAIT: Duration = Duration::from_secs(2);
/// A request that failed is tried again after RETRY_WAIT, doubling up to RETRY_MAX, while a reader waits up to
/// WAIT_LIMIT for it.
const RETRY_WAIT: Duration = Duration::from_millis(250);
const RETRY_MAX: Duration = Duration::from_secs(4);
const WAIT_LIMIT: Duration = Duration::from_secs(45);
/// A reader's wait is cut into slices this long, so a closing playback stops waiting at once.
const WAIT_SLICE: Duration = Duration::from_millis(50);
/// Bandwidth: the share of the estimate a variant may take, and the two averages' weights (fast and slow).
const SAFETY: f64 = 0.8;
const FAST: f64 = 0.5;
const SLOW: f64 = 0.15;
/// A video reader waiting this long for the next segment (playing on) counts a stall.
const STALL_S: f64 = 0.25;
/// A download shorter than this tells nothing of the bandwidth.
const MIN_SAMPLE: usize = 32 * 1024;
/// The 90 kHz clock's wrap (33 bits), nanoseconds: TS time stamps are folded across it.
const WRAP_NS: i64 = (1i64 << 33) * 1_000_000_000 / 90_000;

pub mod aes;
#[cfg(test)]
pub(crate) mod tests;

// ---- what is HLS ------------------------------------------------------------------------------------------------------
/// Whether a path or address is an HLS playlist: an address whose path ends in .m3u8, or a local .m3u8 file holding
/// HLS tags (a plain .m3u8 list of files is not).
pub fn is_hls(path: &Path) -> bool {
    let s = path.to_string_lossy();
    let main = s.split(['?', '#']).next().unwrap_or("");
    if !main.to_ascii_lowercase().ends_with(".m3u8") {
        return false;
    }
    if net::url_of(path).is_some() {
        return true;
    }
    let Ok(mut f) = std::fs::File::open(path) else { return false };
    let mut head = vec![0u8; 64 * 1024];
    let n = std::io::Read::read(&mut f, &mut head).unwrap_or(0);
    let text = String::from_utf8_lossy(&head[..n]);
    let text = text.trim_start_matches('\u{feff}').trim_start();
    text.starts_with("#EXTM3U") && ["#EXT-X-TARGETDURATION", "#EXT-X-STREAM-INF", "#EXT-X-MEDIA-SEQUENCE", "#EXT-X-ENDLIST", "#EXT-X-MEDIA:"].iter().any(|t| text.contains(t))
}

/// Whether a path or address is a segmented stream this session plays: HLS or DASH.
pub fn is_stream(path: &Path) -> bool {
    is_hls(path) || dash::is_dash(path) || crate::tslive::is_live_ts(path)
}

// ---- locations (an address or a local path) ---------------------------------------------------------------------------
fn is_web(loc: &str) -> bool {
    net::url_of(Path::new(loc)).is_some()
}

/// RFC 3986 5.2.4: "." and ".." taken out of a path.
fn remove_dots(path: &str) -> String {
    let (p, rest) = match path.find(['?', '#']) {
        Some(i) => path.split_at(i),
        None => (path, ""),
    };
    let mut out: Vec<&str> = Vec::new();
    let parts: Vec<&str> = p.split('/').collect();
    for (i, seg) in parts.iter().enumerate() {
        match *seg {
            "." => {
                if i + 1 == parts.len() {
                    out.push("");
                }
            }
            ".." => {
                if out.len() > 1 {
                    out.pop();
                }
                if i + 1 == parts.len() {
                    out.push("");
                }
            }
            s => out.push(s),
        }
    }
    let mut j = out.join("/");
    if !j.starts_with('/') {
        j.insert(0, '/');
    }
    j + rest
}

/// Where `uri` in a playlist at `base` points. A web playlist leads to web addresses only (a local path or another
/// scheme in it is refused); a local playlist's relative names are files beside it.
pub fn join(base: &str, uri: &str) -> Result<String> {
    let uri = uri.trim();
    if uri.is_empty() {
        return Err("the HLS playlist names an empty address".into());
    }
    let lower = uri.to_ascii_lowercase();
    if is_web(base) {
        if lower.contains("://") && !(lower.starts_with("http://") || lower.starts_with("https://")) {
            return Err(format!("the HLS playlist names an address reelport doesn't read ({})", uri.split("://").next().unwrap_or("")));
        }
        let t = net::Target::parse(base)?.join(uri)?;
        let t = net::Target { path: remove_dots(&t.path), ..t };
        return Ok(t.url());
    }
    if lower.starts_with("http://") || lower.starts_with("https://") {
        return Ok(uri.to_string());
    }
    if lower.contains("://") {
        return Err(format!("the HLS playlist names an address reelport doesn't read ({})", uri.split("://").next().unwrap_or("")));
    }
    let rel = crate::elsewhere::slashes(uri.split(['?', '#']).next().unwrap_or(""));
    let p = Path::new(&rel);
    let joined = if p.is_absolute() { p.to_path_buf() } else { Path::new(base).parent().unwrap_or(Path::new("")).join(p) };
    // lexically: "a\..\b" is "b"
    let mut out = std::path::PathBuf::new();
    for c in joined.components() {
        match c {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            c => out.push(c),
        }
    }
    Ok(out.to_string_lossy().into_owned())
}

/// Reads a whole address or local file (or octets `range` = (first, count) of it): (octets, the location it ended
/// at after redirects, seconds taken).
pub(crate) fn load(loc: &str, range: Option<(u64, u64)>, limit: usize, cancel: Option<&AtomicBool>) -> Result<(Vec<u8>, String, f64)> {
    if is_web(loc) {
        let f = net::fetch(loc, range, limit, cancel)?;
        return Ok((f.data, f.url, f.seconds));
    }
    let t0 = Instant::now();
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(loc).map_err(|e| format!("can't open {}: {e}", Path::new(loc).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()))?;
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let (from, n) = match range {
        Some((a, n)) => (a, n),
        None => (0, len),
    };
    if from.saturating_add(n) > len {
        return Err(format!("{} is shorter than the byte range the playlist gives", Path::new(loc).display()));
    }
    if n > limit as u64 {
        return Err(format!("{} is more than {limit} octets", Path::new(loc).display()));
    }
    let mut data = vec![0u8; n as usize];
    f.seek(SeekFrom::Start(from)).and_then(|_| f.read_exact(&mut data)).map_err(|e| format!("can't read {}: {e}", Path::new(loc).display()))?;
    Ok((data, loc.to_string(), t0.elapsed().as_secs_f64()))
}

// ---- playlists (RFC 8216 4) -------------------------------------------------------------------------------------------
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Variant {
    pub uri: String,
    pub bandwidth: u64,
    pub average: Option<u64>,
    pub resolution: Option<(u32, u32)>,
    pub frame_rate: Option<f64>,
    pub codecs: String,
    pub audio: Option<String>,
    pub subtitles: Option<String>,
}

impl Variant {
    /// No picture: CODECS names sound only, or no RESOLUTION and a sound codec alone.
    pub fn sound_only(&self) -> bool {
        let c = self.codecs.to_ascii_lowercase();
        !c.is_empty() && c.split(',').all(|x| ["mp4a", "ac-3", "ec-3", "mp3", "opus", "flac", "alac", "fla"].iter().any(|s| x.trim().starts_with(s)))
    }

    /// "1280x720, 2.97 Mbit/s" (what the stats and the track list call it).
    pub fn label(&self) -> String {
        if self.bandwidth == 0 {
            // a media playlist opened by itself says neither
            return self.resolution.map_or(String::new(), |(w, h)| format!("{w}x{h}"));
        }
        let rate = format!("{:.2} Mbit/s", self.bandwidth as f64 / 1e6);
        match self.resolution {
            Some((w, h)) => format!("{w}x{h}, {rate}"),
            None if self.sound_only() => format!("sound only, {rate}"),
            None => rate,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Audio,
    Subtitles,
    Video,
    Captions,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Rendition {
    pub kind: Kind,
    pub group: String,
    pub name: String,
    pub language: String,
    pub default: bool,
    pub autoselect: bool,
    pub forced: bool,
    pub uri: Option<String>,
    pub channels: String,
    /// The codecs it names (DASH; HLS renditions name none).
    pub codecs: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Master {
    pub variants: Vec<Variant>,
    pub renditions: Vec<Rendition>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Key {
    pub uri: String,
    /// The IV the playlist gives; None: each segment's media sequence number (RFC 8216 5.2).
    pub iv: Option<[u8; 16]>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Map {
    pub uri: String,
    pub range: Option<(u64, u64)>,
    pub key: Option<Key>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Segment {
    pub msn: u64,
    pub uri: String,
    pub duration: f64,
    /// EXT-X-BYTERANGE: (first octet, count).
    pub range: Option<(u64, u64)>,
    pub key: Option<Key>,
    pub map: Option<Map>,
    /// The discontinuity sequence number (EXT-X-DISCONTINUITY-SEQUENCE plus the tags before it).
    pub disc: u64,
    pub gap: bool,
    /// Its start on the time line when the list gives it (DASH); None: after the segment before (HLS).
    pub at: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Media {
    pub target: f64,
    pub first_msn: u64,
    /// EXT-X-ENDLIST: no more segments come.
    pub ended: bool,
    /// EXT-X-PLAYLIST-TYPE: EVENT (segments only added) or VOD.
    pub event: bool,
    pub vod: bool,
    pub segments: Vec<Segment>,
    /// Live: how far before the end playback starts (DASH's suggestedPresentationDelay; None: LIVE_START target
    /// durations).
    pub delay: Option<f64>,
    /// Live: seconds until loading the list again is worth it (DASH: its next segment's availability; None: by the
    /// target duration).
    pub refresh: Option<f64>,
    /// The segments that start on a keyframe, when not all do (a live MPEG-TS cut by tslive.rs): a live start is one.
    pub keys: Option<std::collections::BTreeSet<u64>>,
}

impl Media {
    pub fn live(&self) -> bool {
        !self.ended && !self.vod
    }

    pub fn segment(&self, msn: u64) -> Option<&Segment> {
        let i = msn.checked_sub(self.first_msn)?;
        self.segments.get(usize::try_from(i).ok()?)
    }

    pub fn last_msn(&self) -> Option<u64> {
        self.segments.last().map(|s| s.msn)
    }

    /// Where a live stream starts: the segment LIVE_START target durations (or the list's own delay) before the end
    /// (the first one when the playlist is shorter).
    pub fn live_start(&self) -> u64 {
        let mut left = self.delay.unwrap_or(LIVE_START * self.target);
        let mut at = self.first_msn;
        for s in self.segments.iter().rev() {
            at = s.msn;
            left -= s.duration;
            if left <= 1e-6 {
                break;
            }
        }
        // the keyframe segment at or before it (else the first one after)
        if let Some(keys) = &self.keys {
            let first = self.segments.first().map_or(self.first_msn, |s| s.msn);
            if let Some(&k) = keys.range(first..=at).next_back().or_else(|| keys.range(at..).next()) {
                return k;
            }
        }
        at
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Playlist {
    Master(Master),
    Media(Media),
}

/// An attribute list (RFC 8216 4.2): NAME=value pairs, quoted strings kept whole.
fn attrs(s: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        while i < b.len() && (b[i] == b',' || b[i] == b' ') {
            i += 1;
        }
        let name_start = i;
        while i < b.len() && b[i] != b'=' && b[i] != b',' {
            i += 1;
        }
        let name = s[name_start..i].trim().to_ascii_uppercase();
        if i >= b.len() || b[i] != b'=' {
            if !name.is_empty() {
                out.push((name, String::new()));
            }
            i += 1;
            continue;
        }
        i += 1;
        let value = if i < b.len() && b[i] == b'"' {
            let start = i + 1;
            let end = s[start..].find('"').map_or(s.len(), |k| start + k);
            i = (end + 1).min(s.len());
            s[start..end].to_string()
        } else {
            let start = i;
            while i < b.len() && b[i] != b',' {
                i += 1;
            }
            s[start..i].trim().to_string()
        };
        if !name.is_empty() {
            out.push((name, value));
        }
    }
    out
}

fn attr<'a>(a: &'a [(String, String)], name: &str) -> Option<&'a str> {
    a.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
}

fn yes(a: &[(String, String)], name: &str) -> bool {
    attr(a, name).is_some_and(|v| v.eq_ignore_ascii_case("YES"))
}

/// A hexadecimal-sequence (0x...) of at most 16 octets as a right-aligned 16-octet value.
fn iv_of(v: &str) -> Result<[u8; 16]> {
    let h = v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")).ok_or("the HLS key's IV is not a hexadecimal number")?;
    if h.is_empty() || h.len() > 32 || !h.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err("the HLS key's IV is not a 128-bit hexadecimal number".into());
    }
    let padded = format!("{h:0>32}");
    let mut iv = [0u8; 16];
    for (i, o) in iv.iter_mut().enumerate() {
        *o = u8::from_str_radix(&padded[2 * i..2 * i + 2], 16).map_err(|_| "the HLS key's IV is not a hexadecimal number")?;
    }
    Ok(iv)
}

/// The DRM a key format names, for the refusal.
fn drm_name(format: &str) -> String {
    let f = format.to_ascii_lowercase();
    if f.contains("streamingkeydelivery") {
        "FairPlay".into()
    } else if f.contains("edef8ba9-79d6-4ace-a3c8-27dcd51d21ed") || f.contains("widevine") {
        "Widevine".into()
    } else if f.contains("9a04f079-9840-4286-ab92-e65be0885f95") || f.contains("playready") {
        "PlayReady".into()
    } else {
        format!("the key format \"{format}\"")
    }
}

/// An EXT-X-KEY (or EXT-X-SESSION-KEY): None for METHOD=NONE; AES-128 with its key's address and IV; anything
/// else refused by name.
fn key_of(a: &[(String, String)], base: &str) -> Result<Option<Key>> {
    let method = attr(a, "METHOD").unwrap_or("");
    if method.eq_ignore_ascii_case("NONE") {
        return Ok(None);
    }
    if let Some(f) = attr(a, "KEYFORMAT") {
        if !f.eq_ignore_ascii_case("identity") {
            return Err(format!("the stream is protected by {} (DRM), which reelport doesn't play", drm_name(f)));
        }
    }
    match method.to_ascii_uppercase().as_str() {
        "AES-128" => {
            let uri = attr(a, "URI").ok_or("the HLS key has no URI")?;
            let iv = attr(a, "IV").map(iv_of).transpose()?;
            Ok(Some(Key { uri: join(base, uri)?, iv }))
        }
        "SAMPLE-AES" | "SAMPLE-AES-CTR" => Err(format!("the stream is encrypted with {method}, which goes with DRM; reelport doesn't play it")),
        m => Err(format!("the stream is encrypted with \"{m}\", which reelport doesn't know")),
    }
}

fn number(v: &str, what: &str) -> Result<u64> {
    v.trim().parse::<u64>().map_err(|_| format!("the HLS playlist's {what} is not a number"))
}

/// Reads a playlist (`base`: where it came from; addresses in it are made whole from it).
pub fn parse(text: &str, base: &str) -> Result<Playlist> {
    let text = text.trim_start_matches('\u{feff}');
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    if lines.next() != Some("#EXTM3U") {
        return Err("not an HLS playlist (it doesn't start with #EXTM3U)".into());
    }
    let mut master = Master::default();
    let mut media = Media { target: 0.0, ..Default::default() };
    let (mut is_master, mut is_media) = (false, false);
    let mut pending_variant: Option<Variant> = None;
    // the next segment's tags
    let mut dur: Option<f64> = None;
    let mut range: Option<(u64, Option<u64>)> = None;
    let mut disc = 0u64;
    let mut disc_base = 0u64;
    let mut key: Option<Key> = None;
    let mut map: Option<Map> = None;
    let mut gap = false;
    let mut last_end: HashMap<String, u64> = HashMap::new();
    let mut seq: Option<u64> = None;
    for line in lines {
        if let Some(tag) = line.strip_prefix('#') {
            if !tag.starts_with("EXT") {
                continue; // a comment
            }
            let (name, value) = tag.split_once(':').unwrap_or((tag, ""));
            match name {
                "EXT-X-STREAM-INF" => {
                    is_master = true;
                    let a = attrs(value);
                    let bandwidth = number(attr(&a, "BANDWIDTH").ok_or("an HLS variant has no BANDWIDTH")?, "BANDWIDTH")?;
                    let resolution = attr(&a, "RESOLUTION").and_then(|r| {
                        let (w, h) = r.split_once(['x', 'X'])?;
                        Some((w.trim().parse().ok()?, h.trim().parse().ok()?))
                    });
                    pending_variant = Some(Variant {
                        uri: String::new(),
                        bandwidth,
                        average: attr(&a, "AVERAGE-BANDWIDTH").and_then(|v| v.parse().ok()),
                        resolution,
                        frame_rate: attr(&a, "FRAME-RATE").and_then(|v| v.parse().ok()).filter(|f: &f64| f.is_finite() && *f > 0.0),
                        codecs: attr(&a, "CODECS").unwrap_or("").to_string(),
                        audio: attr(&a, "AUDIO").map(str::to_string),
                        subtitles: attr(&a, "SUBTITLES").map(str::to_string),
                    });
                }
                "EXT-X-MEDIA" => {
                    is_master = true;
                    let a = attrs(value);
                    let kind = match attr(&a, "TYPE").unwrap_or("").to_ascii_uppercase().as_str() {
                        "AUDIO" => Kind::Audio,
                        "SUBTITLES" => Kind::Subtitles,
                        "VIDEO" => Kind::Video,
                        "CLOSED-CAPTIONS" => Kind::Captions,
                        _ => continue,
                    };
                    let uri = match attr(&a, "URI") {
                        Some(u) if kind != Kind::Captions => Some(join(base, u)?),
                        _ => None,
                    };
                    master.renditions.push(Rendition {
                        kind,
                        group: attr(&a, "GROUP-ID").unwrap_or("").to_string(),
                        name: attr(&a, "NAME").unwrap_or("").to_string(),
                        language: attr(&a, "LANGUAGE").unwrap_or("").to_string(),
                        default: yes(&a, "DEFAULT"),
                        autoselect: yes(&a, "AUTOSELECT"),
                        forced: yes(&a, "FORCED"),
                        uri,
                        channels: attr(&a, "CHANNELS").unwrap_or("").to_string(),
                        codecs: String::new(),
                    });
                }
                "EXT-X-SESSION-KEY" => {
                    is_master = true;
                    key_of(&attrs(value), base)?;
                }
                "EXT-X-I-FRAME-STREAM-INF" | "EXT-X-SESSION-DATA" | "EXT-X-CONTENT-STEERING" => is_master = true,
                "EXT-X-TARGETDURATION" => {
                    is_media = true;
                    media.target = number(value, "target duration")?.min(86_400) as f64;
                }
                "EXT-X-MEDIA-SEQUENCE" => {
                    is_media = true;
                    seq = Some(number(value, "media sequence number")?.min(u64::MAX / 4));
                }
                "EXT-X-DISCONTINUITY-SEQUENCE" => {
                    disc_base = number(value, "discontinuity sequence number")?.min(u64::MAX / 4);
                    disc = disc_base;
                }
                "EXT-X-ENDLIST" => media.ended = true,
                "EXT-X-PLAYLIST-TYPE" => match value.trim().to_ascii_uppercase().as_str() {
                    "VOD" => media.vod = true,
                    "EVENT" => media.event = true,
                    _ => {}
                },
                "EXT-X-I-FRAMES-ONLY" => return Err("an HLS I-frame playlist (for fast-forward pictures only), not a programme to play".into()),
                "EXTINF" => {
                    is_media = true;
                    let d = value.split(',').next().unwrap_or("").trim().parse::<f64>().map_err(|_| "an HLS segment's EXTINF is not a number")?;
                    if !d.is_finite() || d < 0.0 {
                        return Err("an HLS segment's EXTINF is not a length".into());
                    }
                    dur = Some(d.min(86_400.0));
                }
                "EXT-X-BYTERANGE" => {
                    let (n, o) = value.split_once('@').map_or((value, None), |(n, o)| (n, Some(o)));
                    let n = number(n, "byte range")?;
                    let o = o.map(|o| number(o, "byte range")).transpose()?;
                    range = Some((n, o));
                }
                "EXT-X-DISCONTINUITY" => disc = disc.saturating_add(1),
                "EXT-X-KEY" => key = key_of(&attrs(value), base)?,
                "EXT-X-MAP" => {
                    let a = attrs(value);
                    let uri = join(base, attr(&a, "URI").ok_or("an HLS EXT-X-MAP has no URI")?)?;
                    let r = match attr(&a, "BYTERANGE") {
                        Some(v) => {
                            let (n, o) = v.split_once('@').ok_or("an HLS EXT-X-MAP byte range has no offset")?;
                            Some((number(o, "byte range")?, number(n, "byte range")?))
                        }
                        None => None,
                    };
                    map = Some(Map { uri, range: r, key: key.clone() });
                }
                "EXT-X-GAP" => gap = true,
                #[cfg(test)]
                "EXT-X-PLANTED-PANIC" => panic!("planted panic (the HLS mutation loop's control)"),
                _ => {} // EXT-X-VERSION, -PROGRAM-DATE-TIME, -INDEPENDENT-SEGMENTS, -START, low-latency parts, unknown tags
            }
            continue;
        }
        // a URI line
        if let Some(mut v) = pending_variant.take() {
            v.uri = join(base, line)?;
            master.variants.push(v);
            continue;
        }
        let Some(d) = dur.take() else { continue }; // a URI without EXTINF is not a segment
        if media.segments.len() >= MAX_SEGMENTS {
            return Err(format!("the HLS playlist lists more than {MAX_SEGMENTS} segments"));
        }
        let uri = join(base, line)?;
        let range = match range.take() {
            Some((n, Some(o))) => Some((o, n)),
            Some((n, None)) => Some((*last_end.get(&uri).ok_or("an HLS byte range without an offset follows no range of the same file")?, n)),
            None => None,
        };
        if let Some((o, n)) = range {
            last_end.insert(uri.clone(), o.saturating_add(n));
        }
        let msn = seq.unwrap_or(0).saturating_add(media.segments.len() as u64);
        media.segments.push(Segment { msn, uri, duration: d, range, key: key.clone(), map: map.clone(), disc, gap: std::mem::take(&mut gap), at: None });
    }
    if is_master && is_media {
        return Err("the HLS playlist mixes master and media playlist tags".into());
    }
    if is_master {
        if master.variants.is_empty() {
            return Err("the HLS master playlist lists no variant".into());
        }
        return Ok(Playlist::Master(master));
    }
    if !is_media {
        return Err("not an HLS playlist (no segments or variants)".into());
    }
    media.first_msn = seq.unwrap_or(0);
    if media.target <= 0.0 {
        media.target = media.segments.iter().map(|s| s.duration).fold(0.0, f64::max).ceil().max(1.0);
    }
    let _ = disc_base;
    Ok(Playlist::Media(media))
}

// ---- the time line ----------------------------------------------------------------------------------------------------
/// A discontinuity run's origin: the stream time (ns, on its own clock) that sits at `start` seconds, and whether
/// its clock is the 90 kHz one that wraps.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Run {
    base_ns: i64,
    start: f64,
    wraps: bool,
}

impl Run {
    /// The time-line seconds of stream time `ns`.
    fn place(&self, ns: i64) -> f64 {
        let mut d = ns - self.base_ns;
        if self.wraps {
            d = d.rem_euclid(WRAP_NS);
            if d > WRAP_NS / 2 {
                d -= WRAP_NS;
            }
        }
        self.start + d as f64 / 1e9
    }

    /// The stream time (ns) at time-line `t`.
    fn back(&self, t: f64) -> i64 {
        self.base_ns + ((t - self.start) * 1e9).round() as i64
    }
}

/// A bandwidth estimate: two moving averages of the segments' download rates; the lower one counts.
#[derive(Clone, Copy, Debug, Default)]
struct Estimate {
    fast: f64,
    slow: f64,
    samples: u64,
}

impl Estimate {
    fn add(&mut self, bits_per_s: f64) {
        if self.samples == 0 {
            self.fast = bits_per_s;
            self.slow = bits_per_s;
        } else if bits_per_s < self.fast.min(self.slow) {
            // a drop counts at once (from a fast link, the averages took 8 slow segments to come down while the
            // read-ahead went on fetching a variant the link could no longer carry); rises come in slowly
            self.fast = bits_per_s;
            self.slow = bits_per_s;
        } else {
            self.fast += FAST * (bits_per_s - self.fast);
            self.slow += SLOW * (bits_per_s - self.slow);
        }
        self.samples += 1;
    }

    fn bps(&self) -> Option<f64> {
        (self.samples > 0).then(|| self.fast.min(self.slow))
    }
}

/// The best variant for an estimate (among those with pictures unless none has): the one with the highest bandwidth
/// within SAFETY of it, else the lowest.
fn choose(variants: &[Variant], estimate: f64) -> usize {
    let video: Vec<usize> = (0..variants.len()).filter(|&i| !variants[i].sound_only()).collect();
    let pool = if video.is_empty() { (0..variants.len()).collect() } else { video };
    let fits = pool.iter().copied().filter(|&i| variants[i].bandwidth as f64 <= estimate * SAFETY).max_by_key(|&i| variants[i].bandwidth);
    fits.unwrap_or_else(|| pool.iter().copied().min_by_key(|&i| variants[i].bandwidth).unwrap_or(0))
}

// ---- the session --------------------------------------------------------------------------------------------------------
/// A media playlist in use: the latest load, each segment's start on the time line (live windows slide; times
/// are kept by media sequence number) and when to load it again.
#[derive(Default)]
struct List {
    media: Option<Arc<Media>>,
    times: HashMap<u64, f64>,
    loaded: Option<Instant>,
    /// The last load brought new segments (live: reload after a target duration, else after half of one).
    changed: bool,
    /// Moved onto the time line by a segment's own time stamps (once).
    aligned: bool,
    error: Option<String>,
    failures: u32,
}

impl List {
    fn start_of(&self, msn: u64) -> Option<f64> {
        self.times.get(&msn).copied()
    }

    /// The time line's window: the first segment's start and the last one's end.
    fn window(&self) -> Option<(f64, f64)> {
        let m = self.media.as_ref()?;
        let first = m.segments.first()?;
        let last = m.segments.last()?;
        Some((self.start_of(first.msn)?, self.start_of(last.msn)? + last.duration))
    }

    /// The segment whose time holds `t` (the first or last when `t` is outside the window).
    fn find(&self, t: f64) -> Option<u64> {
        let m = self.media.as_ref()?;
        let mut best = m.segments.first()?.msn;
        for s in &m.segments {
            match self.start_of(s.msn) {
                Some(st) if st <= t + 1e-6 => best = s.msn,
                Some(_) => break,
                None => {}
            }
        }
        Some(best)
    }

    /// Takes a new load: segments known before keep their times, new ones follow on. A list giving every segment's
    /// time (DASH) is placed by those times.
    fn take(&mut self, m: Media) {
        if !m.segments.is_empty() && m.segments.iter().all(|s| s.at.is_some()) {
            self.changed = self.media.as_ref().is_none_or(|o| o.last_msn() != m.last_msn() || o.ended != m.ended);
            self.times = m.segments.iter().map(|s| (s.msn, s.at.unwrap_or(0.0))).collect();
            self.aligned = true;
            self.media = Some(Arc::new(m));
            self.loaded = Some(Instant::now());
            self.error = None;
            self.failures = 0;
            return;
        }
        let mut prev: Option<(u64, f64, f64)> = None; // msn, start, duration of the last placed
        if let Some(old) = self.media.as_ref() {
            if let Some(s) = old.segments.last() {
                if let Some(t) = self.start_of(s.msn) {
                    prev = Some((s.msn, t, s.duration));
                }
            }
        }
        let known = m.segments.iter().position(|s| self.times.contains_key(&s.msn));
        let mut times = HashMap::new();
        match known {
            Some(k) => {
                // back from the first known segment, on from it
                let mut t = self.times[&m.segments[k].msn];
                for s in m.segments[..k].iter().rev() {
                    t -= s.duration;
                    times.insert(s.msn, t);
                }
                let mut t = self.times[&m.segments[k].msn];
                for s in &m.segments[k..] {
                    times.insert(s.msn, self.times.get(&s.msn).copied().unwrap_or(t));
                    t = times[&s.msn] + s.duration;
                }
            }
            None => {
                // nothing in common: on from the last known segment (missed ones a target duration each), else 0
                let mut t = match (prev, m.segments.first()) {
                    (Some((pm, pt, pd)), Some(f)) if f.msn > pm => pt + pd + (f.msn - pm - 1) as f64 * m.target,
                    _ => 0.0,
                };
                for s in &m.segments {
                    times.insert(s.msn, t);
                    t += s.duration;
                }
            }
        }
        self.changed = self.media.as_ref().is_none_or(|o| o.last_msn() != m.last_msn() || o.ended != m.ended);
        self.times = times;
        self.media = Some(Arc::new(m));
        self.loaded = Some(Instant::now());
        self.error = None;
        self.failures = 0;
    }

    /// Moves the whole list by `d` seconds (its times put where its segments' time stamps say).
    fn shift(&mut self, d: f64) {
        for t in self.times.values_mut() {
            *t += d;
        }
    }

    fn backoff(&self) -> f64 {
        (RETRY_WAIT.as_secs_f64() * (1u32 << self.failures.min(4)) as f64).min(RETRY_MAX.as_secs_f64())
    }

    fn reload_due(&self) -> bool {
        let Some(m) = self.media.as_ref() else { return self.loaded.is_none_or(|l| l.elapsed().as_secs_f64() >= self.backoff()) };
        if !m.live() {
            return false;
        }
        let wait = match m.refresh {
            Some(r) => r,
            None if self.changed => m.target,
            None => m.target / 2.0,
        };
        let wait = if self.error.is_some() { self.backoff().min(m.target.max(0.5)) } else { wait };
        self.loaded.is_none_or(|l| l.elapsed().as_secs_f64() >= wait.max(if m.refresh.is_some() { 0.05 } else { 0.2 }))
    }
}

/// A segment fetched (decrypted; an fMP4 segment with its init section before it).
struct Seg {
    list: String,
    msn: u64,
    variant: Option<usize>,
    data: Arc<Vec<u8>>,
    disc: u64,
    used: Instant,
}

/// What a reader reads: one of the video time line's variants (any of them when switching is allowed), or a
/// rendition's playlist.
#[derive(Clone, Debug, PartialEq)]
enum Line {
    Video { prefer: usize, switch: bool },
    List(String),
}

/// A reader's place: what it reads (None: holding the session, reading nothing yet) and the segment it is at.
#[derive(Clone, Debug)]
struct Pos {
    line: Option<Line>,
    msn: u64,
}

/// A segment a reader waits for.
#[derive(Clone, Debug)]
struct Want {
    reader: u64,
    line: Line,
    msn: u64,
    since: Instant,
}

/// What a reader is given for a segment it asked for.
#[derive(Clone)]
pub(crate) enum Got {
    Segment { data: Arc<Vec<u8>>, variant: Option<usize>, disc: u64, start: f64, duration: f64 },
    /// No such segment yet (live): the list ends before it.
    NotYet,
    /// The end of a VOD (or ended) playlist.
    End,
    /// A live window that has moved past it.
    Behind,
}

#[derive(Clone, Debug, Default)]
pub struct Counters {
    pub segments: u64,
    pub bytes: u64,
    pub requests: u64,
    pub failures: u64,
    pub switches: u64,
    pub variant: Option<usize>,
    pub estimate: Option<f64>,
    /// Waits of STALL_S or more for a video segment while playing on (not at an open or a seek), and their time.
    pub stalls: u64,
    pub stall_s: f64,
    pub live: bool,
    pub window: Option<(f64, f64)>,
    pub edge_age: f64,
    pub label: String,
    /// DASH: the stream is DASH, and where its live clock came from.
    pub dash: bool,
    pub clock: String,
}

type InitKey = (String, Option<(u64, u64)>);

#[derive(Default)]
struct St {
    lists: HashMap<String, List>,
    cache: Vec<Seg>,
    cached: usize,
    wants: Vec<Want>,
    readers: HashMap<u64, Pos>,
    keys: HashMap<String, std::result::Result<[u8; 16], String>>,
    /// Init sections by address and byte range.
    inits: HashMap<InitKey, Arc<Vec<u8>>>,
    runs: HashMap<u64, Run>,
    est: Estimate,
    /// The variant the next video segment fetched (when switching is allowed) comes from.
    abr: usize,
    /// The variant of the last video segment fetched for a reader that allows switching.
    last_variant: Option<usize>,
    /// A failure every reader is told (a playlist that can't be read any more).
    error: Option<String>,
    exited: bool,
    idle_since: Option<Instant>,
    counters: Counters,
    /// Segments that failed for good (a reader waiting for one is told why).
    failed: HashMap<(String, u64), String>,
}

/// Drops the cached segments that a live playlist no longer lists: nothing can go back to them. Those a reader has still
/// to come to (a paused one) stay.
fn let_go(st: &mut St) {
    let St { cache, readers, cached, lists, .. } = st;
    cache.retain(|c| {
        let first = lists.get(&c.list).and_then(|l| l.media.as_ref()).filter(|m| m.live()).map_or(0, |m| m.first_msn);
        let keep = c.msn >= first || readers.values().any(|p| p.line.is_some() && c.msn >= p.msn);
        *cached -= if keep { 0 } else { c.data.len() };
        keep
    });
}

/// Addresses named .m3u8 found to be IPTV lists lately, and when (LIST_KEPT).
static LISTS_SEEN: Mutex<Vec<ListSeen>> = Mutex::new(Vec::new());

struct ListSeen {
    url: String,
    at: std::time::Instant,
    /// The list itself and the address it came from, until lists::read takes them (`take_list`).
    data: Option<(Vec<u8>, String)>,
}
const LIST_KEPT: Duration = Duration::from_secs(10);

pub struct Session {
    pub url: String,
    pub master: Option<Master>,
    /// The video time line's playlists: the master's variants, or the one media playlist opened.
    pub variants: Vec<Variant>,
    /// The variant playback starts with (the master's first listed; RFC 8216 6.3.1 lets it choose).
    pub first_variant: usize,
    /// A DASH manifest's (its lists are made from it, not read as playlists).
    pub dash: Option<dash::Manifest>,
    /// A live MPEG-TS's (its one list is the segments tslive.rs cuts from the stream).
    pub ts: Option<crate::tslive::Feed>,
    st: Mutex<St>,
    cv: Condvar,
    cancel: AtomicBool,
}

static SESSIONS: Mutex<Vec<(String, Weak<Session>)>> = Mutex::new(Vec::new());
/// Serialises opening: two readers opening the same address make one session.
static OPENING: Mutex<()> = Mutex::new(());
static FINISHED: Mutex<Vec<(String, Counters)>> = Mutex::new(Vec::new());
static NEXT_READER: AtomicU64 = AtomicU64::new(1);
/// Panics caught on fetch threads (the mutation loop counts them).
#[cfg(test)]
pub(crate) static FETCH_PANICS: AtomicU64 = AtomicU64::new(0);

fn key_of_path(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

impl Session {
    fn lock(&self) -> MutexGuard<'_, St> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The address's session: the one open (or lingering), else a new one whose playlists are read and whose first
    /// segment is in (its time stamps set the time line's origin). `reader` is put on it at once.
    fn get(path: &Path, reader: u64) -> Result<Arc<Session>> {
        let url = key_of_path(path);
        let _g = OPENING.lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut list = SESSIONS.lock().unwrap_or_else(|e| e.into_inner());
            list.retain(|(_, w)| w.strong_count() > 0);
            if let Some(s) = list.iter().find(|(k, _)| *k == url).and_then(|(_, w)| w.upgrade()) {
                let mut st = s.lock();
                if !st.exited {
                    st.readers.insert(reader, Pos { line: None, msn: 0 });
                    st.idle_since = None;
                    drop(st);
                    return Ok(s);
                }
            }
        }
        let s = Arc::new(Session::open(&url)?);
        s.lock().readers.insert(reader, Pos { line: None, msn: 0 });
        let fetch = s.clone();
        std::thread::Builder::new()
            .name("reelport-hls".into())
            .spawn(move || {
                // counted while it runs (rp_debug_live): it ends LINGER after its last reader
                let _live = crate::session::Live::new(&crate::session::LIVE_THREADS);
                let r = fetch.clone();
                if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| fetch.run())).is_err() {
                    #[cfg(test)]
                    FETCH_PANICS.fetch_add(1, Ordering::Relaxed);
                    let mut st = r.lock();
                    st.error = Some(format!("reelport failed reading this {} stream", r.protocol()));
                    st.exited = true;
                    drop(st);
                    r.cv.notify_all();
                }
            })
            .map_err(|e| format!("can't start the HLS thread: {e}"))?;
        SESSIONS.lock().unwrap_or_else(|e| e.into_inner()).push((url, Arc::downgrade(&s)));
        Ok(s)
    }

    /// Whether a live MPEG-TS has pictures (None: not known; when it is open already, its probe tells at once). Its
    /// reading is begun here, for the session that opens it next.
    fn pictures(path: &Path) -> Option<bool> {
        let url = key_of_path(path);
        let _g = OPENING.lock().unwrap_or_else(|e| e.into_inner());
        let open = SESSIONS.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|(k, w)| *k == url && w.upgrade().is_some_and(|s| !s.lock().exited));
        if open { None } else { crate::tslive::Feed::pictures(&url) }
    }

    /// Reads the playlist at `url` (master or media) and the first variant's playlist; a DASH manifest and its first
    /// representation's list.
    fn open(url: &str) -> Result<Session> {
        if crate::tslive::is_live_ts(Path::new(url)) {
            let feed = crate::tslive::Feed::open(url)?;
            let variants = vec![Variant { uri: url.to_string(), ..Default::default() }];
            let s = Session { url: url.to_string(), master: None, variants, first_variant: 0, dash: None, ts: Some(feed), st: Mutex::new(St::default()), cv: Condvar::new(), cancel: AtomicBool::new(false) };
            let m = s.load_list(url)?;
            {
                let mut st = s.lock();
                st.counters.variant = Some(0);
                st.counters.requests += 1;
                st.lists.entry(url.to_string()).or_default().take(m);
            }
            return Ok(s);
        }
        if dash::is_dash(Path::new(url)) {
            let (man, master) = dash::Manifest::open(url)?;
            let variants = master.variants.clone();
            let first_variant = (0..variants.len()).find(|&i| !variants[i].sound_only()).unwrap_or(0);
            let s = Session { url: url.to_string(), master: Some(master), variants, first_variant, dash: Some(man), ts: None, st: Mutex::new(St::default()), cv: Condvar::new(), cancel: AtomicBool::new(false) };
            {
                let mut st = s.lock();
                st.abr = first_variant;
                st.counters.variant = Some(first_variant);
                st.counters.label = s.variants[first_variant].label();
                st.counters.requests += 1;
            }
            let uri = s.variants[first_variant].uri.clone();
            let m = s.load_list(&uri)?;
            s.lock().lists.entry(uri).or_default().take(m);
            return Ok(s);
        }
        // an IPTV list at an address named .m3u8 (no HLS tags): its entries are played, not it (said again without
        // asking the server while LIST_KEPT lasts: the probe, the video and the sound each open the address)
        let refused = || format!("{} (M3U): its entries are read and played in turn", net::PLAYLIST);
        {
            let mut seen = LISTS_SEEN.lock().unwrap_or_else(|e| e.into_inner());
            seen.retain(|l| l.at.elapsed() < LIST_KEPT);
            if seen.iter().any(|l| l.url == url) {
                return Err(refused());
            }
        }
        let (data, at, _) = load(url, None, MAX_PLAYLIST, None)?;
        if crate::lists::sniff(&data) == Some("M3U") {
            LISTS_SEEN.lock().unwrap_or_else(|e| e.into_inner()).push(ListSeen { url: url.to_string(), at: std::time::Instant::now(), data: Some((data, at)) });
            return Err(refused());
        }
        let text = String::from_utf8_lossy(&data);
        let (master, variants) = match parse(&text, &at)? {
            Playlist::Master(m) => {
                let v = m.variants.clone();
                (Some(m), v)
            }
            Playlist::Media(_) => (None, vec![Variant { uri: at.clone(), ..Default::default() }]),
        };
        // the first listed variant with pictures (RFC 8216 6.3.1: a client may start anywhere; the first is the
        // one the author picked), else the first
        let first_variant = (0..variants.len()).find(|&i| !variants[i].sound_only()).unwrap_or(0);
        let s = Session { url: url.to_string(), master, variants, first_variant, dash: None, ts: None, st: Mutex::new(St::default()), cv: Condvar::new(), cancel: AtomicBool::new(false) };
        {
            let mut st = s.lock();
            st.abr = first_variant;
            st.counters.variant = Some(first_variant);
            st.counters.label = s.variants[first_variant].label();
            if let Playlist::Media(m) = parse(&text, &at)? {
                let mut l = List::default();
                l.take(m);
                st.counters.requests += 1;
                st.lists.insert(at.clone(), l);
            }
        }
        // the first variant's playlist (a master's) now: an error there is the open's
        let uri = s.variants[first_variant].uri.clone();
        if !s.lock().lists.contains_key(&uri) {
            let m = s.load_list(&uri)?;
            let mut st = s.lock();
            st.lists.entry(uri).or_default().take(m);
        }
        Ok(s)
    }

    /// Loads and reads one media playlist (DASH: makes the list from the manifest, read again when due).
    fn load_list(&self, uri: &str) -> Result<Media> {
        if let Some(f) = &self.ts {
            return f.media();
        }
        if let Some(d) = &self.dash {
            return d.media(uri, Some(&self.cancel));
        }
        let (data, at, _) = load(uri, None, MAX_PLAYLIST, Some(&self.cancel))?;
        self.lock().counters.requests += 1;
        match parse(&String::from_utf8_lossy(&data), &at)? {
            Playlist::Media(m) => Ok(m),
            Playlist::Master(_) => Err("an HLS variant's playlist is another master playlist".into()),
        }
    }

    /// The fetch thread: reloads live playlists, fetches what readers wait for, then reads ahead of them.
    fn run(self: Arc<Self>) {
        loop {
            let job = {
                let mut st = self.lock();
                loop {
                    if st.readers.is_empty() {
                        let idle = *st.idle_since.get_or_insert_with(Instant::now);
                        let live = self.ts.is_some() || st.lists.values().any(|l| l.media.as_ref().is_some_and(|m| m.live()));
                        if idle.elapsed() >= if live { LIVE_LINGER } else { LINGER } {
                            st.exited = true;
                            let c = st.counters.clone();
                            drop(st);
                            self.cancel.store(true, Ordering::Release);
                            let mut f = FINISHED.lock().unwrap_or_else(|e| e.into_inner());
                            f.retain(|(k, _)| *k != self.url);
                            f.push((self.url.clone(), c));
                            if f.len() > 16 {
                                f.remove(0);
                            }
                            return;
                        }
                    } else {
                        st.idle_since = None;
                    }
                    if let Some(j) = self.next_job(&st) {
                        break j;
                    }
                    // (a live transport stream's segments are short and made here: looked for more often)
                    let look = if self.ts.is_some() { crate::tslive::LOOK_S / 2.0 } else { 0.1 };
                    st = self.cv.wait_timeout(st, Duration::from_secs_f64(look)).map(|(g, _)| g).unwrap_or_else(|e| e.into_inner().0);
                }
            };
            self.perform(job);
            self.cv.notify_all();
        }
    }

    /// The lists readers use now (their own, the video variants being read and the ABR's).
    fn lists_in_use(&self, st: &St) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        let mut add = |u: &str| {
            if !out.iter().any(|x| x == u) {
                out.push(u.to_string());
            }
        };
        for p in st.readers.values() {
            match &p.line {
                Some(Line::Video { prefer, switch }) => {
                    add(&self.variants[*prefer].uri);
                    if *switch {
                        add(&self.variants[st.abr].uri);
                    }
                }
                Some(Line::List(u)) => add(u),
                None => {}
            }
        }
        // lists asked for (a reader waiting in `list`)
        for (u, l) in &st.lists {
            if l.media.is_none() {
                add(u);
            }
        }
        out
    }

    /// The list a video segment comes from for a reader: its own variant, or the ABR's when it may switch.
    fn video_list(&self, st: &St, prefer: usize, switch: bool) -> usize {
        if switch {
            st.abr
        } else {
            prefer
        }
    }

    /// A cached segment for (line, msn).
    fn cached(&self, st: &St, line: &Line, msn: u64) -> Option<usize> {
        match line {
            Line::List(u) => st.cache.iter().position(|c| c.list == *u && c.msn == msn),
            Line::Video { prefer, switch } => {
                let own = &self.variants[*prefer].uri;
                st.cache.iter().position(|c| c.list == *own && c.msn == msn).or_else(|| if *switch { st.cache.iter().position(|c| c.variant.is_some() && c.msn == msn) } else { None })
            }
        }
    }

    fn next_job(&self, st: &St) -> Option<Job> {
        // playlists first: those never loaded that readers use, then live ones due again
        for u in self.lists_in_use(st) {
            match st.lists.get(&u) {
                None => return Some(Job::List(u)),
                Some(l) if l.reload_due() => return Some(Job::List(u)),
                _ => {}
            }
        }
        // a segment a reader waits for (the oldest want first)
        let mut wants = st.wants.clone();
        wants.sort_by_key(|w| w.since);
        for w in &wants {
            if self.cached(st, &w.line, w.msn).is_none() {
                if let Some(j) = self.segment_job(st, &w.line, w.msn) {
                    return Some(j);
                }
            }
        }
        // read ahead: each reader's next segments within AHEAD_S (the reader furthest behind first)
        let mut readers: Vec<&Pos> = st.readers.values().collect();
        readers.sort_by_key(|p| p.msn);
        for p in readers {
            let Some(line) = &p.line else { continue };
            let uri = match line {
                Line::Video { prefer, switch } => &self.variants[self.video_list(st, *prefer, *switch)].uri,
                Line::List(u) => u,
            };
            let Some(l) = st.lists.get(uri) else { continue };
            let Some(m) = l.media.as_ref() else { continue };
            let Some(t0) = l.start_of(p.msn) else { continue };
            let mut msn = p.msn;
            while let Some(s) = m.segment(msn) {
                if l.start_of(msn).is_some_and(|t| t - t0 > AHEAD_S) {
                    break;
                }
                if st.cached + 1 > CACHE && msn > p.msn + 1 {
                    break;
                }
                if !s.gap && self.cached(st, line, msn).is_none() && !st.failed.contains_key(&(uri.clone(), msn)) {
                    if let Some(j) = self.segment_job(st, line, msn) {
                        return Some(j);
                    }
                }
                msn += 1;
            }
        }
        None
    }

    fn segment_job(&self, st: &St, line: &Line, msn: u64) -> Option<Job> {
        let (uri, variant) = match line {
            Line::Video { prefer, switch } => {
                let v = self.video_list(st, *prefer, *switch);
                (self.variants[v].uri.clone(), Some(v))
            }
            Line::List(u) => (u.clone(), None),
        };
        if st.failed.contains_key(&(uri.clone(), msn)) {
            return None;
        }
        let l = st.lists.get(&uri)?;
        let m = l.media.as_ref()?;
        let seg = m.segment(msn)?.clone();
        Some(Job::Segment { list: uri, variant, seg: Box::new(seg), start: l.start_of(msn).unwrap_or(0.0) })
    }

    fn perform(&self, job: Job) {
        match job {
            Job::List(uri) => {
                let got = self.load_list(&uri);
                let mut st = self.lock();
                match got {
                    Ok(m) => {
                        let l = st.lists.entry(uri.clone()).or_default();
                        let first_load = l.media.is_none();
                        l.take(m);
                        // a variant loaded after another: its segments sit where the other's of the same number do
                        if first_load && self.variants.iter().any(|v| v.uri == uri) {
                            let mut shift = None;
                            if let Some(m) = st.lists[&uri].media.clone() {
                                'o: for v in self.variants.iter().filter(|v| v.uri != uri) {
                                    if let Some(ol) = st.lists.get(&v.uri) {
                                        for s in &m.segments {
                                            if let (Some(a), Some(b)) = (ol.start_of(s.msn), st.lists[&uri].start_of(s.msn)) {
                                                shift = Some(a - b);
                                                break 'o;
                                            }
                                        }
                                    }
                                }
                            }
                            if let (Some(d), Some(l)) = (shift, st.lists.get_mut(&uri)) {
                                l.shift(d);
                                l.aligned = true;
                            }
                        }
                    }
                    Err(e) => {
                        let l = st.lists.entry(uri.clone()).or_default();
                        l.failures += 1;
                        l.loaded = Some(Instant::now());
                        let fatal = l.media.is_none() && l.failures > 6 || net::code_of(&e) == Some(crate::session::RP_E_NOT_FOUND) && l.media.as_ref().is_none_or(|m| !m.live());
                        l.error = Some(e.clone());
                        st.counters.failures += 1;
                        if fatal {
                            st.error = Some(e);
                        }
                    }
                }
            }
            Job::Segment { list, variant, seg, start } => {
                let got = self.fetch_segment(&list, &seg);
                let mut st = self.lock();
                match got {
                    Ok((data, bytes, seconds)) => {
                        st.counters.segments += 1;
                        st.counters.bytes += bytes as u64;
                        if bytes >= MIN_SAMPLE && seconds > 0.0 {
                            st.est.add(bytes as f64 * 8.0 / seconds);
                            st.counters.estimate = st.est.bps();
                            if self.variants.len() > 1 {
                                st.abr = choose(&self.variants, st.est.bps().unwrap_or(0.0));
                            }
                        }
                        st.failed.remove(&(list.clone(), seg.msn));
                        let n = data.len();
                        st.cache.retain(|c| !(c.list == list && c.msn == seg.msn));
                        st.cache.push(Seg { list, msn: seg.msn, variant, data, disc: seg.disc, used: Instant::now() });
                        st.cached += n;
                        let _ = start;
                        self.evict(&mut st);
                    }
                    Err(e) => {
                        st.counters.failures += 1;
                        let hard = e.starts_with("the stream is") || matches!(net::code_of(&e), Some(c) if c == crate::session::RP_E_CERTIFICATE) || e.contains("decrypt");
                        let gone = net::code_of(&e) == Some(crate::session::RP_E_NOT_FOUND);
                        let live = st.lists.get(&list).and_then(|l| l.media.as_ref()).is_some_and(|m| m.live());
                        if hard || gone && !live {
                            st.failed.insert((list, seg.msn), e);
                        } else {
                            // tried again while a reader waits (a short wait first)
                            drop(st);
                            let tries = 1 + self.lock().counters.failures.min(6) as u32;
                            std::thread::sleep((RETRY_WAIT * (1 << tries.min(4))).min(RETRY_MAX));
                            if gone && live {
                                // the window may have moved on: the playlist again
                                if let Some(l) = self.lock().lists.get_mut(&list) {
                                    l.loaded = None;
                                    l.changed = true;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// One segment: its key, its init section, its octets, decrypted; (data, octets fetched, seconds).
    fn fetch_segment(&self, _list: &str, seg: &Segment) -> Result<(Arc<Vec<u8>>, usize, f64)> {
        if let Some(f) = &self.ts {
            let d = f.segment(seg.msn)?;
            let n = d.len();
            return Ok((d, n, 0.0));
        }
        let (raw, _, seconds) = load(&seg.uri, seg.range, MAX_SEGMENT, Some(&self.cancel))?;
        self.lock().counters.requests += 1;
        let fetched = raw.len();
        let data = match &seg.key {
            Some(k) => {
                let key = self.key(&k.uri)?;
                let iv = k.iv.unwrap_or_else(|| (seg.msn as u128).to_be_bytes());
                aes::decrypt_cbc(&key, &iv, &raw)?
            }
            None => raw,
        };
        let data = match &seg.map {
            Some(map) => {
                let init = self.init(map, seg.msn)?;
                let mut v = Vec::with_capacity(init.len() + data.len());
                v.extend_from_slice(&init);
                v.extend_from_slice(&data);
                v
            }
            None => data,
        };
        Ok((Arc::new(data), fetched, seconds))
    }

    /// A key (16 octets), fetched once.
    fn key(&self, uri: &str) -> Result<[u8; 16]> {
        if let Some(k) = self.lock().keys.get(uri) {
            return k.clone();
        }
        let got = load(uri, None, 1024, Some(&self.cancel)).and_then(|(d, _, _)| <[u8; 16]>::try_from(d.as_slice()).map_err(|_| format!("the HLS key is {} octets, not 16 (AES-128)", d.len())));
        let mut st = self.lock();
        st.counters.requests += 1;
        // a network failure is tried again next time; a wrong key is kept
        if got.as_ref().err().is_none_or(|e| net::code_of(e).is_none()) {
            st.keys.insert(uri.to_string(), got.clone());
        }
        got
    }

    /// An init section (EXT-X-MAP), fetched once and decrypted when a key applies to it.
    fn init(&self, map: &Map, msn: u64) -> Result<Arc<Vec<u8>>> {
        let k = (map.uri.clone(), map.range);
        if let Some(d) = self.lock().inits.get(&k) {
            return Ok(d.clone());
        }
        let (raw, _, _) = load(&map.uri, map.range, MAX_SEGMENT, Some(&self.cancel))?;
        let data = match &map.key {
            Some(key) => aes::decrypt_cbc(&self.key(&key.uri)?, &key.iv.unwrap_or_else(|| (msn as u128).to_be_bytes()), &raw)?,
            None => raw,
        };
        let d = Arc::new(data);
        let mut st = self.lock();
        st.counters.requests += 1;
        st.inits.insert(k, d.clone());
        Ok(d)
    }

    /// Keeps the cache under CACHE: segments behind every reader go first, then the least recently used. What a
    /// live stream's window has left behind goes at once.
    fn evict(&self, st: &mut St) {
        let_go(st);
        while st.cached > CACHE && !st.cache.is_empty() {
            let behind = |c: &Seg| st.readers.values().all(|p| c.msn < p.msn);
            let i = st.cache.iter().position(behind).or_else(|| st.cache.iter().enumerate().min_by_key(|(_, c)| c.used).map(|(i, _)| i)).unwrap_or(0);
            let c = st.cache.remove(i);
            st.cached -= c.data.len();
        }
    }

    /// Tells a live MPEG-TS feed where the reader furthest behind is.
    fn tell_feed(&self, st: &St) {
        if let Some(f) = &self.ts {
            f.reading(st.readers.values().filter(|p| p.line.is_some()).map(|p| p.msn).min().unwrap_or(crate::tslive::NOBODY));
        }
    }

    /// The segment `msn` of `line` for reader `id`: waits for it (fetched by the fetch thread) up to WAIT_LIMIT, or
    /// until `cancel` is set.
    fn segment(&self, id: u64, line: &Line, msn: u64, cancel: Option<&AtomicBool>) -> Result<Got> {
        self.segment_as(id, line, line, msn, cancel)
    }

    /// As `segment`, the reader reading ahead as `ahead` meanwhile: a video reader's first segment is its own
    /// variant's, but what follows comes from the bandwidth's (read ahead from it at once, not after the reader has
    /// woken up: the fetch thread would otherwise fetch the next segment from the first's variant too).
    fn segment_as(&self, id: u64, line: &Line, ahead: &Line, msn: u64, cancel: Option<&AtomicBool>) -> Result<Got> {
        let since = Instant::now();
        let mut st = self.lock();
        st.readers.insert(id, Pos { line: Some(ahead.clone()), msn });
        self.tell_feed(&st);
        loop {
            if let Some(i) = self.cached(&st, line, msn) {
                st.wants.retain(|w| w.reader != id);
                st.cache[i].used = Instant::now();
                let c = &st.cache[i];
                let (data, variant, disc, list) = (c.data.clone(), c.variant, c.disc, c.list.clone());
                if let (Line::Video { switch: true, .. }, Some(v)) = (ahead, variant) {
                    if st.last_variant.is_some_and(|l| l != v) {
                        st.counters.switches += 1;
                    }
                    st.last_variant = Some(v);
                    st.counters.variant = Some(v);
                    st.counters.label = self.variants[v].label();
                }
                let l = st.lists.get(&list);
                let start = l.and_then(|l| l.start_of(msn)).unwrap_or(0.0);
                let duration = l.and_then(|l| l.media.as_ref()).and_then(|m| m.segment(msn)).map_or(0.0, |s| s.duration);
                drop(st);
                self.cv.notify_all();
                return Ok(Got::Segment { data, variant, disc, start, duration });
            }
            if let Some(e) = &st.error {
                return Err(e.clone());
            }
            // where it stands in its playlist
            let uri = match line {
                Line::Video { prefer, switch } => self.variants[self.video_list(&st, *prefer, *switch)].uri.clone(),
                Line::List(u) => u.clone(),
            };
            if let Some(e) = st.failed.get(&(uri.clone(), msn)) {
                return Err(e.clone());
            }
            if let Some(m) = st.lists.get(&uri).and_then(|l| l.media.clone()) {
                if msn < m.first_msn {
                    st.wants.retain(|w| w.reader != id);
                    return Ok(if m.live() { Got::Behind } else { Got::End });
                }
                if m.last_msn().is_none_or(|l| msn > l) {
                    st.wants.retain(|w| w.reader != id);
                    return Ok(if m.live() { Got::NotYet } else { Got::End });
                }
                if m.segment(msn).is_some_and(|s| s.gap) {
                    st.wants.retain(|w| w.reader != id);
                    return Ok(Got::NotYet);
                }
            }
            if !st.wants.iter().any(|w| w.reader == id && w.msn == msn && w.line == *line) {
                st.wants.retain(|w| w.reader != id);
                st.wants.push(Want { reader: id, line: line.clone(), msn, since: Instant::now() });
            }
            if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                st.wants.retain(|w| w.reader != id);
                return Err("playback is closing".into());
            }
            if since.elapsed() > WAIT_LIMIT {
                st.wants.retain(|w| w.reader != id);
                let why = st.lists.get(&uri).and_then(|l| l.error.clone()).unwrap_or_else(|| "nothing came".into());
                return Err(format!("the connection was lost: the {} stream stopped arriving ({why})", self.protocol()));
            }
            self.cv.notify_all();
            st = self.cv.wait_timeout(st, WAIT_SLICE).map(|(g, _)| g).unwrap_or_else(|e| e.into_inner().0);
        }
    }

    /// Waits until `uri`'s playlist is loaded; its media.
    fn list(&self, uri: &str, cancel: Option<&AtomicBool>) -> Result<Arc<Media>> {
        let since = Instant::now();
        let mut st = self.lock();
        loop {
            if let Some(m) = st.lists.get(uri).and_then(|l| l.media.clone()) {
                return Ok(m);
            }
            if let Some(e) = st.lists.get(uri).and_then(|l| l.error.clone()).filter(|_| st.lists[uri].failures > 3) {
                return Err(e);
            }
            if let Some(e) = &st.error {
                return Err(e.clone());
            }
            if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
                return Err("playback is closing".into());
            }
            if since.elapsed() > WAIT_LIMIT {
                return Err(format!("the connection was lost: {}", if self.dash.is_some() { "the DASH manifest didn't arrive" } else { "an HLS playlist didn't arrive" }));
            }
            // the fetch thread loads every list asked for that has none yet
            st.lists.entry(uri.to_string()).or_default();
            self.cv.notify_all();
            st = self.cv.wait_timeout(st, WAIT_SLICE).map(|(g, _)| g).unwrap_or_else(|e| e.into_inner().0);
        }
    }

    /// The run of discontinuity sequence `disc`: its origin, set by the first segment of it read, `msn` (stream time
    /// `origin_ns` at time-line `start`; a live MPEG-TS's segments say what sits there themselves, as the reader may be
    /// the sound's, whose packets go to the segment they end in).
    fn run_for(&self, disc: u64, msn: u64, origin_ns: i64, start: f64, wraps: bool) -> Run {
        let origin_ns = self.ts.as_ref().and_then(|t| t.base(msn)).unwrap_or(origin_ns);
        *self.lock().runs.entry(disc).or_insert(Run { base_ns: origin_ns, start, wraps })
    }

    /// Whether playing may start at segment `msn`: a live transport stream or an RTSP camera has its start cushion of
    /// the stream from there on (tslive::START_CUSHION). Anything else always may.
    fn cushioned(&self, msn: u64) -> bool {
        let Some(f) = self.ts.as_ref() else { return true };
        if std::env::var("REELPORT_TEST_RTSP").is_ok_and(|v| v.split(',').any(|x| x.trim() == "nocushion")) {
            return true; // the control: no cushion
        }
        let Ok(m) = f.media() else { return true };
        let have: f64 = m.segments.iter().filter(|s| s.msn >= msn).map(|s| s.duration).sum();
        have >= crate::tslive::START_CUSHION - 1e-3
    }

    /// Waits for the start cushion from segment `msn` on, up to START_WAIT or until `cancel`.
    fn start_cushion(&self, msn: u64, cancel: Option<&AtomicBool>) {
        let since = Instant::now();
        while since.elapsed() < START_WAIT && !cancel.is_some_and(|c| c.load(Ordering::Acquire)) && !self.cushioned(msn) {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Waits up to `limit` for run `disc`'s origin to be set (by the video's reader).
    fn wait_run(&self, disc: u64, limit: Duration, cancel: Option<&AtomicBool>) {
        let since = Instant::now();
        let mut st = self.lock();
        while !st.runs.contains_key(&disc) && since.elapsed() < limit && !cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            if self.variants.iter().all(|v| v.sound_only()) {
                return;
            }
            st = self.cv.wait_timeout(st, WAIT_SLICE).map(|(g, _)| g).unwrap_or_else(|e| e.into_inner().0);
        }
    }

    /// Puts a list's times where its segments' own time stamps say (once, from the first segment read): a
    /// rendition's live window loaded at another moment than the video's. A live MPEG-TS's list is where its segments
    /// say (`run_for`), and a segment's first sound may be from long before it.
    fn align(&self, list: &str, msn: u64, true_start: f64) {
        if self.ts.is_some() {
            return;
        }
        let mut st = self.lock();
        if let Some(l) = st.lists.get_mut(list) {
            if !l.aligned {
                if let Some(t) = l.start_of(msn) {
                    l.shift(true_start - t);
                }
                l.aligned = true;
            }
        }
    }

    fn leave(&self, id: u64) {
        let mut st = self.lock();
        st.readers.remove(&id);
        st.wants.retain(|w| w.reader != id);
        drop(st);
        self.cv.notify_all();
    }

    /// The video time line's list for variant `v`, its window and whether it is live.
    fn window(&self, v: usize) -> Option<(f64, f64, bool)> {
        let st = self.lock();
        let l = st.lists.get(&self.variants[v].uri)?;
        let (a, b) = l.window()?;
        Some((a, b, l.media.as_ref().is_some_and(|m| m.live())))
    }

    /// Where a live reader that has just waited for segment `msn` of variant `v` goes on: the live start, when `msn`
    /// starts more than CATCH_UP target durations before the window's end (the stream went on while it waited).
    fn catch_up(&self, v: usize, msn: u64) -> Option<u64> {
        let st = self.lock();
        let l = st.lists.get(&self.variants[v].uri)?;
        let m = l.media.as_ref().filter(|m| m.live())?;
        let (_, end) = l.window()?;
        let to = m.live_start();
        (to > msn && end - l.start_of(msn)? > CATCH_UP * m.target).then_some(to)
    }

    pub fn counters(&self) -> Counters {
        let st = self.lock();
        let mut c = st.counters.clone();
        let v = c.variant.unwrap_or(self.first_variant);
        if let Some(l) = st.lists.get(&self.variants[v].uri) {
            c.live = l.media.as_ref().is_some_and(|m| m.live());
            c.window = l.window();
            c.edge_age = l.loaded.map_or(0.0, |t| t.elapsed().as_secs_f64());
        }
        if let Some(d) = &self.dash {
            c.dash = true;
            if d.dynamic() {
                c.clock = d.clock_source();
            }
        }
        c
    }

    /// "DASH" or "HLS", for what the stream is called.
    pub fn protocol(&self) -> &'static str {
        if self.dash.is_some() {
            "DASH"
        } else if self.ts.as_ref().is_some_and(|f| f.is_rtsp()) {
            "RTSP"
        } else if self.ts.is_some() {
            "MPEG-TS"
        } else {
            "HLS"
        }
    }

    /// A video reader's wait for its next segment that counts as a stall: a live MPEG-TS's segments come as the
    /// stream does (a reader at the edge waits for each), so only a wait of several of them is one.
    fn stall_after(&self) -> f64 {
        if self.ts.is_some() {
            1.5
        } else {
            STALL_S
        }
    }
}

enum Job {
    List(String),
    Segment { list: String, variant: Option<usize>, seg: Box<Segment>, start: f64 },
}

/// The counters of the address's session (the one open, else its last), for rp_stats; None when it isn't HLS.
pub fn counters(path: &Path) -> Option<Counters> {
    let url = key_of_path(path);
    let live = SESSIONS.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(k, _)| *k == url).and_then(|(_, w)| w.upgrade());
    if let Some(s) = live {
        return Some(s.counters());
    }
    FINISHED.lock().unwrap_or_else(|e| e.into_inner()).iter().rev().find(|(k, _)| *k == url).map(|(_, c)| c.clone())
}

/// The stream part of rp_stats' JSON (",\"hls\":{...}" for HLS, ",\"dash\":{...}" with the same fields for DASH,
/// whose variant is the representation and which says where its live clock came from), empty for anything else.
/// `position`: the playback's, for the live latency (the live edge, the end of the newest segment listed, minus it).
pub fn stats_json(path: &Path, position: f64) -> String {
    // (only what is kept of a stream being played is looked at: whether an address is one would be asked of its server)
    let Some(c) = counters(path) else { return String::new() };
    // a live MPEG-TS: its feed's counts (octets skipped before the first packet, syncs lost, runs)
    let url = key_of_path(path);
    let ts = SESSIONS.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(k, _)| *k == url).and_then(|(_, w)| w.upgrade()).and_then(|s| s.ts.as_ref().map(|f| f.stats_json()));
    let rtsp = crate::rtsp::is_rtsp(&url);
    let num = |v: Option<f64>| v.map_or("null".to_string(), |x| format!("{x:.3}"));
    let (ws, we) = c.window.map_or((None, None), |(a, b)| (Some(a), Some(b)));
    let latency = if c.live { we.map(|e| e - position) } else { None };
    let part = if c.dash { "dash" } else { "hls" };
    let clock = if c.dash { format!(",\"clock\":{}", crate::json_str(&c.clock)) } else { String::new() };
    format!(
        ",\"{part}\":{{\"protocol\":{},\"variant\":{},\"variant_label\":{},\"bandwidth_bps\":{},\"segments\":{},\"switches\":{},\"stalls\":{},\"stall_s\":{:.3},\"bytes\":{},\"requests\":{},\"failures\":{},\"live\":{},\"window_start\":{},\"window_end\":{},\"live_latency\":{},\"playlist_age\":{:.3}{clock}{}}}",
        crate::json_str(if c.dash { "DASH" } else if rtsp { "RTSP" } else if ts.is_some() { "MPEG-TS" } else { "HLS" }),
        c.variant.map_or("null".to_string(), |v| v.to_string()),
        crate::json_str(&c.label),
        c.estimate.map_or("null".to_string(), |e| format!("{e:.0}")),
        c.segments,
        c.switches,
        c.stalls,
        c.stall_s,
        c.bytes,
        c.requests,
        c.failures,
        c.live,
        num(ws),
        num(we),
        num(latency),
        c.edge_age,
        ts.unwrap_or_default()
    )
}

thread_local! {
    static CANCEL: std::cell::RefCell<Option<Arc<AtomicBool>>> = const { std::cell::RefCell::new(None) };
}

/// Readers opened on this thread from now on stop waiting once `flag` is set (net::set_cancel's twin).
pub fn set_cancel(flag: Option<Arc<AtomicBool>>) {
    CANCEL.with(|c| *c.borrow_mut() = flag);
}

fn cancel_flag() -> Option<Arc<AtomicBool>> {
    CANCEL.with(|c| c.borrow().clone())
}

/// A segment's octets for a reader (Cursor wants AsRef<[u8]>).
#[derive(Clone)]
struct Bytes(Arc<Vec<u8>>);

impl AsRef<[u8]> for Bytes {
    fn as_ref(&self) -> &[u8] {
        self.0.as_slice()
    }
}

/// Stream time (ns) of a TS segment's zero: its program's start. MP4 segments are read with their own clock.
fn ts_origin(dm: &Demuxer) -> Option<i64> {
    match dm {
        Demuxer::Mpeg { v, .. } => Some((v.origin() as i128 * 1_000_000_000 / crate::mpeg::TICKS as i128) as i64),
        _ => None,
    }
}

/// What a segment's reader reads: "MPEG-TS", "fMP4" or "WebM".
fn segment_kind(dm: Option<&Demuxer>, wraps: bool) -> &'static str {
    match dm {
        Some(Demuxer::Mkv { .. }) => "WebM",
        _ if wraps => "MPEG-TS",
        _ => "fMP4",
    }
}

/// The ID3 PRIV frame Apple's packed audio puts its first frame's time in (HLS, RFC 8216 3.4).
const PACKED_OWNER: &[u8] = b"com.apple.streaming.transportStreamTimestamp\0";

/// A packed audio segment (RFC 8216 3.4: ADTS AAC frames after an ID3 tag whose PRIV frame holds the first frame's
/// 33-bit 90 kHz time stamp): (the time in ns, 0 when the tag has none; where the frames start). None for anything
/// else (a transport stream starts with 0x47).
fn packed_audio(data: &[u8]) -> Option<(i64, usize)> {
    let tag = crate::sound::mpa::id3v2_len(data.get(..10)?) as usize;
    if tag == 0 {
        return crate::sound::mpa::adts_header(data).map(|_| (0, 0));
    }
    let frames = data.get(tag..)?;
    crate::sound::mpa::adts_header(frames)?;
    // the tag's frames: an ID, a size (synchsafe in ID3v2.4, plain in 2.3), flags, the body
    let v4 = data[3] >= 4;
    let mut at = 10;
    let mut ns = 0;
    while at + 10 <= tag.min(data.len()) {
        let id = &data[at..at + 4];
        let s = &data[at + 4..at + 8];
        let size = if v4 { (s[0] as usize & 0x7F) << 21 | (s[1] as usize & 0x7F) << 14 | (s[2] as usize & 0x7F) << 7 | (s[3] as usize & 0x7F) } else { u32::from_be_bytes([s[0], s[1], s[2], s[3]]) as usize };
        if id == [0, 0, 0, 0] || size == 0 || at + 10 + size > tag {
            break;
        }
        let body = &data[at + 10..at + 10 + size];
        if id == b"PRIV" && body.len() >= PACKED_OWNER.len() + 8 && body.starts_with(PACKED_OWNER) {
            let b = &body[PACKED_OWNER.len()..PACKED_OWNER.len() + 8];
            let pts = u64::from_be_bytes(b.try_into().unwrap()) & 0x1_FFFF_FFFF;
            ns = (pts as i128 * 1_000_000_000 / 90_000) as i64;
        }
        at += 10 + size;
    }
    Some((ns, tag))
}

/// Whether a segment is Matroska/WebM (DASH: an init segment and a Cluster).
fn is_webm(data: &[u8]) -> bool {
    data.len() >= 4 && data[..4] == [0x1A, 0x45, 0xDF, 0xA3]
}

/// Opens a segment's video track: (the reader, what it holds, its zero's stream time, whether that clock wraps).
/// `after`: the reader's video so far, when this segment goes on from the one before (a live MPEG-TS's segments need
/// not start on a keyframe).
fn open_video_segment(data: &Arc<Vec<u8>>, after: Option<&VideoInfo>) -> Result<(Demuxer, VideoInfo, Cursor<Bytes>, i64, bool)> {
    if packed_audio(data).is_some() {
        return Err("no video track (packed audio: sound only)".into());
    }
    let mut cur = Cursor::new(Bytes(data.clone()));
    if is_webm(data) {
        // a DASH WebM segment: read on its own clock (frame times as the Clusters give them)
        let m = crate::mkv::read_live(&mut cur, 0)?;
        let (dm, v) = Demuxer::from_mkv(&mut cur, m, None)?;
        return Ok((dm, v, cur, 0, false));
    }
    let mp4 = data.len() >= 8 && matches!(&data[4..8], b"ftyp" | b"styp" | b"moov" | b"moof" | b"sidx");
    if mp4 {
        let movie = crate::mp4::read_raw(&mut cur)?;
        let (dm, v) = Demuxer::from_movie(movie, None)?;
        return Ok((dm, v, cur, 0, false));
    }
    let (dm, v) = match after {
        Some(prev) => Demuxer::open_mpeg_after(&mut cur, prev)?,
        None => Demuxer::open_choice(&mut cur, None)?,
    };
    let origin = ts_origin(&dm).ok_or("a segment is neither MPEG-TS, fragmented MP4 nor WebM")?;
    Ok((dm, v, cur, origin, true))
}

// ---- the video reader -----------------------------------------------------------------------------------------------------
/// The video of an HLS address, segment after segment on one time line (`Demuxer::Hls`).
pub struct Video {
    session: Arc<Session>,
    id: u64,
    pub variant: usize,
    /// A variant asked for (a video track chosen): no switching.
    pinned: bool,
    /// Where a live stream's playing starts (its start cushion is counted from there).
    opened: u64,
    msn: u64,
    inner: Option<(Demuxer, Cursor<Bytes>)>,
    run: Run,
    disc: u64,
    /// The segment after this reader's last: another variant or another run, for `split`.
    boundary: Option<Boundary>,
    /// The first seek to 0 of a live stream goes to its live start.
    live_start_pending: bool,
    cancel: Option<Arc<AtomicBool>>,
    pub info: VideoInfo,
    ended: bool,
    /// The stream time (ns) of the segment's reader's zero (a TS program's start; 0 for MP4, read with its own clock).
    origin: i64,
}

struct Boundary {
    msn: u64,
    data: Arc<Vec<u8>>,
    variant: Option<usize>,
    disc: u64,
    start: f64,
}

impl Drop for Video {
    fn drop(&mut self) {
        self.session.leave(self.id);
    }
}

impl Video {
    /// Opens an HLS address's video: variant `choice` (a video track's number, 1 for the first variant; None: the
    /// first, then whichever the bandwidth allows), from the start (VOD) or the live start.
    pub fn open(path: &Path, choice: Option<u64>) -> Result<(Video, VideoInfo)> {
        let id = NEXT_READER.fetch_add(1, Ordering::Relaxed);
        let session = Session::get(path, id)?;
        let pinned = choice.is_some();
        let variant = match choice {
            Some(c) => usize::try_from(c).ok().and_then(|c| c.checked_sub(1)).filter(|&v| v < session.variants.len()).ok_or("no such video track")?,
            None => session.first_variant,
        };
        if session.variants[variant].sound_only() {
            session.leave(id);
            return Err(format!("no video track (the {} stream is sound only)", session.protocol()));
        }
        let cancel = cancel_flag();
        let media = match session.list(&session.variants[variant].uri, cancel.as_deref()) {
            Ok(m) => m,
            Err(e) => {
                session.leave(id);
                return Err(e);
            }
        };
        // (a live stream's start cushion is waited for with its first picture on show: `cushioned`)
        let msn = if media.live() { media.live_start() } else { media.first_msn };
        let mut v = Video {
            session,
            id,
            variant,
            pinned,
            opened: msn,
            msn,
            inner: None,
            run: Run { base_ns: 0, start: 0.0, wraps: false },
            disc: 0,
            boundary: None,
            live_start_pending: media.live(),
            cancel,
            info: VideoInfo {
                codec: crate::demux::Codec::H264,
                tag: String::new(),
                config: Vec::new(),
                width: 0,
                height: 0,
                frame: 0.0,
                duration: 0.0,
                matrix: None,
                full_range: None,
                transfer: None,
                rotation: 0,
                sar: None,
                container: "HLS",
                derive_pts: false,
                chunk: 0.0,
            },
            ended: false,
            origin: 0,
        };
        let info = v.enter(msn, true)?.ok_or_else(|| format!("the {} stream has no segment to play", v.session.protocol()))?;
        v.info = info.clone();
        Ok((v, info))
    }

    fn line(&self) -> Line {
        Line::Video { prefer: self.variant, switch: !self.pinned }
    }

    /// Whether playing may start where the reader opened: a live stream's start cushion has come.
    pub fn cushioned(&self) -> bool {
        self.session.cushioned(self.opened)
    }

    /// Whether this is an RTSP camera (a run after a reconnect: the player waits RTSP_REJOIN before it).
    pub fn is_rtsp(&self) -> bool {
        self.session.ts.as_ref().is_some_and(|f| f.is_rtsp())
    }

    /// A live stream that may lose data on the way (an RTSP camera, live MPEG-TS): damaged pictures are shown
    /// concealed rather than waited past.
    pub fn is_lossy(&self) -> bool {
        self.session.ts.is_some()
    }

    /// The picture read last lost data on the way (its segment's reader says).
    pub fn last_damaged(&self) -> bool {
        self.inner.as_ref().is_some_and(|(dm, _)| dm.last_damaged())
    }

    /// Opens segment `msn` (fetched through the session) as the one being read; `first`: the reader's first (a
    /// switch or a new run is taken here rather than stopped at). Some(info) when a segment was entered; None at the
    /// end.
    fn enter(&mut self, mut msn: u64, first: bool) -> Result<Option<VideoInfo>> {
        let line = if first { Line::Video { prefer: self.variant, switch: false } } else { self.line() };
        let since = Instant::now();
        let mut behind = 0;
        loop {
            if since.elapsed() > WAIT_LIMIT {
                return Err(format!("the connection was lost: the live {} stream stopped adding segments", self.session.protocol()));
            }
            let got = self.session.segment_as(self.id, &line, &self.line(), msn, self.cancel.as_deref())?;
            // the whole wait for this segment (the list reloaded meanwhile), playing on: a stall
            let waited = since.elapsed().as_secs_f64();
            let stalled = !first && waited >= self.session.stall_after() && matches!(got, Got::Segment { .. });
            if stalled {
                let mut st = self.session.lock();
                st.counters.stalls += 1;
                st.counters.stall_s += waited;
            }
            if stalled {
                // live, and the stream went on while this reader waited: on from the live start (the player
                // moves its clock there at the boundary), not further and further behind
                if let Some(to) = self.session.catch_up(self.variant, msn) {
                    if let Got::Segment { data, variant, disc, start, .. } = self.session.segment(self.id, &Line::Video { prefer: self.variant, switch: false }, to, self.cancel.as_deref())? {
                        self.boundary = Some(Boundary { msn: to, data, variant, disc, start });
                        return Ok(None);
                    }
                }
            }
            match got {
                Got::Segment { data, variant, disc, start, duration } => {
                    // read ahead from here as the reader goes on (from the bandwidth's variant), not as its first
                    // segment was asked for (its own)
                    if let Some(p) = self.session.lock().readers.get_mut(&self.id) {
                        p.line = Some(self.line());
                    }
                    let v = variant.unwrap_or(self.variant);
                    if !first && (v != self.variant || disc != self.disc) {
                        self.boundary = Some(Boundary { msn, data, variant, disc, start });
                        return Ok(None);
                    }
                    return self.open_segment(msn, data, v, disc, start, duration, !first).map(Some);
                }
                Got::End => {
                    self.ended = true;
                    return Ok(None);
                }
                Got::NotYet => std::thread::sleep(WAIT_SLICE),
                Got::Behind => {
                    // fallen out of the live window: on from the live start again (a few times at most: playlists
                    // that keep disagreeing on where the window is are an error, not a loop)
                    let m = self.session.list(&self.session.variants[self.variant].uri, self.cancel.as_deref())?;
                    let to = m.live_start();
                    behind += 1;
                    if behind > 4 {
                        return Err(format!("the live {} stream's lists don't agree on which segments are in its window (or its segments aren't there)", self.session.protocol()));
                    }
                    if first {
                        msn = to;
                        self.msn = to;
                        continue;
                    }
                    match self.session.segment(self.id, &Line::Video { prefer: self.variant, switch: false }, to, self.cancel.as_deref())? {
                        Got::Segment { data, variant, disc, start, .. } => {
                            self.boundary = Some(Boundary { msn: to, data, variant, disc, start });
                            return Ok(None);
                        }
                        _ => std::thread::sleep(WAIT_SLICE),
                    }
                }
            }
            if self.cancel.as_ref().is_some_and(|c| c.load(Ordering::Acquire)) {
                return Err("playback is closing".into());
            }
        }
    }

    fn enter_at(&mut self, msn: u64) -> Result<Option<VideoInfo>> {
        self.msn = msn;
        self.enter(msn, true)
    }

    /// `goes_on`: the segment after the reader's last in the same run (a live MPEG-TS's may start between keyframes:
    /// read from its first picture with the stream's settings so far).
    #[allow(clippy::too_many_arguments)]
    fn open_segment(&mut self, msn: u64, data: Arc<Vec<u8>>, variant: usize, disc: u64, start: f64, _duration: f64, goes_on: bool) -> Result<VideoInfo> {
        let after = (goes_on && self.session.ts.is_some()).then(|| self.info.clone());
        let (mut dm, mut info, mut cur, origin, wraps) = open_video_segment(&data, after.as_ref()).map_err(|e| format!("{} segment {msn}: {e}", self.session.protocol()))?;
        if self.is_lossy() && !crate::player::no_conceal() {
            // live MPEG-TS and RTSP: a damaged picture is handed on with what came of it (mpeg::VideoTrack::conceal)
            dm.set_conceal(true);
        }
        // the run's origin: this segment's first picture (or its program's start) where the playlist puts it
        let first_ns = match &dm {
            Demuxer::Mp4 { track, .. } => track.samples.iter().map(|s| (s.pts as i128 * 1_000_000_000 / track.timescale.max(1) as i128) as i64).min().unwrap_or(0),
            Demuxer::Mkv { m, walker } => {
                let mut w = (**walker).clone();
                let mut b = Vec::new();
                let mut first = None;
                for _ in 0..16 {
                    match w.read(&mut cur, m, &mut b) {
                        Ok(Some(f)) => first = Some(first.map_or(f.time, |x: i64| x.min(f.time))),
                        _ => break,
                    }
                    b.clear();
                }
                cur.set_position(0);
                first.unwrap_or(0)
            }
            _ => origin,
        };
        self.run = self.session.run_for(disc, msn, first_ns, start, wraps);
        self.session.align(&self.session.variants[variant].uri.clone(), msn, self.run.place(first_ns));
        self.variant = variant;
        self.disc = disc;
        self.msn = msn;
        self.inner = Some((dm, cur));
        self.origin = origin;
        info.duration = self.duration();
        info.container = match (self.session.dash.is_some(), segment_kind(self.inner.as_ref().map(|i| &i.0), wraps)) {
            _ if self.session.ts.is_some() => "MPEG-TS (live)",
            (false, "MPEG-TS") => "HLS (MPEG-TS)",
            (false, _) => "HLS (fMP4)",
            (true, "MPEG-TS") => "DASH (MPEG-TS)",
            (true, "WebM") => "DASH (WebM)",
            (true, _) => "DASH (fMP4)",
        };
        Ok(info)
    }

    /// The length: a VOD's, or a live window's end (it grows).
    pub fn duration(&self) -> f64 {
        self.session.window(self.variant).map_or(0.0, |(_, end, _)| end)
    }

    /// A live stream's window on the time line (None for VOD).
    pub fn live_window(&self) -> Option<(f64, f64)> {
        self.session.window(self.variant).filter(|w| w.2).map(|(a, b, _)| (a, b))
    }

    /// The next frame's data in decoding order (into `buf`), its time on the HLS time line; None at the end and at a
    /// boundary (another variant or run follows: `split`).
    pub fn next(&mut self, buf: &mut Vec<u8>) -> crate::demux::Result<Option<Packet>> {
        loop {
            if self.boundary.is_some() || self.ended {
                return Ok(None);
            }
            if let Some((dm, cur)) = self.inner.as_mut() {
                if let Some(p) = dm.next(cur, buf)? {
                    let ns = if matches!(dm, Demuxer::Mpeg { .. }) { p.pts + self.origin } else { p.pts };
                    let t = self.run.place(ns);
                    return Ok(Some(Packet { pts: (t * 1e9).round() as i64, ..p }));
                }
            }
            let next = self.msn + 1;
            self.inner = None;
            if self.enter(next, false)?.is_none() {
                if self.boundary.is_none() && !self.ended {
                    continue;
                }
                return Ok(None);
            }
        }
    }

    /// Whether the reader stopped at a boundary (another variant or run next).
    pub fn at_boundary(&self) -> bool {
        self.boundary.is_some()
    }

    /// Whether a seek to `seconds` lands in another discontinuity run (a Period) than the one read now: its pictures
    /// may be of another size or codec, so the player reads it with a new stream (`reader_at`), as at a boundary.
    pub fn other_run_at(&self, seconds: f64) -> bool {
        // (the run read last, also once the reader has read to the end)
        if self.live_start_pending {
            return false;
        }
        let uri = &self.session.variants[self.variant].uri;
        let st = self.session.lock();
        let Some(l) = st.lists.get(uri) else { return false };
        let Some(m) = l.media.as_ref() else { return false };
        l.find(seconds).and_then(|msn| m.segment(msn)).is_some_and(|s| s.disc != self.disc)
    }

    /// A new reader, as after a boundary, for the segment holding `seconds` (in the variant read now), and its time.
    pub fn reader_at(&mut self, seconds: f64) -> Result<Option<(Video, VideoInfo, f64)>> {
        let uri = self.session.variants[self.variant].uri.clone();
        let msn = {
            let st = self.session.lock();
            let l = st.lists.get(&uri).ok_or("the stream's list of segments is gone")?;
            l.find(seconds).ok_or("the stream's list has no segments")?
        };
        match self.session.segment(self.id, &Line::Video { prefer: self.variant, switch: false }, msn, self.cancel.as_deref())? {
            Got::Segment { data, variant, disc, start, .. } => {
                self.boundary = Some(Boundary { msn, data, variant, disc, start });
                self.split()
            }
            _ => Ok(None),
        }
    }

    /// The reader for the segment after a boundary (its first frame a keyframe), and its time.
    pub fn split(&mut self) -> Result<Option<(Video, VideoInfo, f64)>> {
        let Some(b) = self.boundary.take() else { return Ok(None) };
        let id = NEXT_READER.fetch_add(1, Ordering::Relaxed);
        let variant = b.variant.unwrap_or(self.variant);
        self.session.lock().readers.insert(id, Pos { line: Some(Line::Video { prefer: variant, switch: !self.pinned }), msn: b.msn });
        let mut v = Video {
            session: self.session.clone(),
            id,
            variant,
            pinned: self.pinned,
            opened: b.msn,
            msn: b.msn,
            inner: None,
            run: self.run,
            disc: b.disc,
            boundary: None,
            live_start_pending: false,
            cancel: self.cancel.clone(),
            info: self.info.clone(),
            ended: false,
            origin: 0,
        };
        let info = v.open_segment(b.msn, b.data, variant, b.disc, b.start, 0.0, false)?;
        v.info = info.clone();
        // this reader is done (the old decoder plays out what it has)
        self.ended = true;
        self.session.leave(self.id);
        Ok(Some((v, info, b.start)))
    }

    /// Positions the reader so that the next frame is the keyframe at or before `seconds` (the segment's first when
    /// it has none before); that keyframe's time. A live stream's first seek to 0 goes to its live start; a time
    /// before a live window goes to its start.
    pub fn seek(&mut self, seconds: f64) -> crate::demux::Result<f64> {
        self.boundary = None;
        self.ended = false;
        let uri = self.session.variants[self.variant].uri.clone();
        let media = self.session.list(&uri, self.cancel.as_deref())?;
        let live_start = std::mem::take(&mut self.live_start_pending) && seconds <= 1e-6;
        let msn = {
            let st = self.session.lock();
            let l = st.lists.get(&uri).ok_or("the stream's list of segments is gone")?;
            if live_start {
                media.live_start()
            } else {
                l.find(seconds).ok_or("the stream's list has no segments")?
            }
        };
        if live_start {
            self.opened = msn;
        }
        // a live MPEG-TS: from the keyframe segment at or before it
        let msn = media.keys.as_ref().and_then(|k| k.range(..=msn).next_back().copied()).unwrap_or(msn);
        let placed = self.seek_in(msn, seconds, live_start)?;
        // The playlist's times place a segment by its start, and a muxed segment starts with its sound, its first
        // picture up to a frame or more later: the frame on show at `seconds` can be the last of the segment
        // before: when the picture a frame before this keyframe would be the one on show (the player shows the
        // first picture from half a frame before the time), seek from the segment before (in the same
        // discontinuity run, so on the same time line).
        let frame = if self.info.frame > 0.0 { self.info.frame } else { 0.04 };
        let before = msn.checked_sub(1).filter(|&p| {
            let (a, b) = (media.segment(p), media.segment(msn));
            a.is_some_and(|a| b.is_some_and(|b| a.disc == b.disc && !a.gap)) && media.keys.as_ref().is_none_or(|k| k.contains(&p))
        });
        match before {
            Some(p) if !live_start && placed - frame >= seconds - frame / 2.0 - 1e-6 => self.seek_in(p, seconds, false),
            _ => Ok(placed),
        }
    }

    /// Seeks within segment `msn`: its keyframe at or before `seconds` (the segment's first for a live start), placed
    /// on the time line.
    fn seek_in(&mut self, msn: u64, seconds: f64, live_start: bool) -> crate::demux::Result<f64> {
        let same = self.msn == msn && self.inner.is_some();
        if !same {
            self.inner = None;
            self.enter_at(msn)?.ok_or("the segment to seek to isn't there")?;
        }
        let (dm, cur) = self.inner.as_mut().ok_or("the segment to seek to isn't there")?;
        let target = if live_start { f64::NEG_INFINITY } else { seconds };
        let rel = if target.is_finite() {
            let ns = self.run.back(target);
            let rel_ns = if matches!(dm, Demuxer::Mpeg { .. }) { ns - self.origin } else { ns };
            rel_ns as f64 / 1e9
        } else {
            -1.0
        };
        let key = dm.seek(cur, rel.max(-1.0))?;
        let ns = (key * 1e9).round() as i64;
        let ns = if matches!(dm, Demuxer::Mpeg { .. }) { ns + self.origin } else { ns };
        Ok(self.run.place(ns))
    }

    pub fn describe(&self) -> String {
        if let Some(f) = &self.session.ts {
            return format!("MPEG-TS (live, over {})", if f.is_rtsp() { "RTSP" } else if f.is_udp() { "UDP" } else { "HTTP" });
        }
        let v = &self.session.variants[self.variant];
        let n = self.session.variants.len();
        let kind = ["fMP4", "WebM", "MPEG-TS"].into_iter().find(|k| self.info.container.contains(k)).unwrap_or("MPEG-TS");
        let live = if self.live_window().is_some() { "live" } else { "on demand" };
        let (proto, unit) = if self.session.dash.is_some() { ("DASH", "representation") } else { ("HLS", "variant") };
        if n > 1 {
            format!("{proto} ({kind} segments, {live}), {unit} {} of {n}: {}", self.variant + 1, v.label())
        } else {
            format!("{proto} ({kind} segments, {live})")
        }
    }
}

// ---- the sound reader -----------------------------------------------------------------------------------------------------
enum SoundInner {
    Ts { cur: Cursor<Bytes>, st: Box<crate::mpeg::SoundTrack>, origin_ns: i64 },
    Mp4 { cur: Cursor<Bytes>, track: Box<crate::mp4::Track>, next: usize },
    /// A DASH WebM segment (read on its own clock).
    Mkv { cur: Cursor<Bytes>, m: Box<crate::mkv::Matroska>, walker: Box<crate::mkv::Walker> },
    /// HLS packed audio: ADTS frames from `at`, the first at `origin_ns`, `n` read so far.
    Packed { data: Arc<Vec<u8>>, at: usize, origin_ns: i64, n: i64 },
}

/// The sound of an HLS address: a rendition's playlist, or the sound inside the video's segments.
pub struct Sound {
    session: Arc<Session>,
    id: u64,
    line: Line,
    msn: u64,
    inner: Option<SoundInner>,
    run: Run,
    pub rate: u32,
    pub channels: u32,
    /// The AAC AudioSpecificConfig the decoder is set up with.
    pub config: Vec<u8>,
    /// Opus (DASH WebM): its OpusHead, which the decoder is set up with instead; and its codec delay (ns), taken
    /// off the frames' times.
    pub opus_head: Option<Vec<u8>>,
    /// G.711 from an RTSP camera (mpeg::Es::Ulaw or Alaw): its frames are handed on as 16-bit PCM.
    pub g711: Option<crate::mpeg::Es>,
    delay_ns: i64,
    next_pos: Option<i64>,
    cancel: Option<Arc<AtomicBool>>,
    ended: bool,
    pub name: String,
}

impl Drop for Sound {
    fn drop(&mut self) {
        self.session.leave(self.id);
    }
}

/// Sound track numbers: 1 for the sound inside the variants' segments, 100 + n for the n-th sound rendition
/// (EXT-X-MEDIA TYPE=AUDIO with a URI, counted from 1); subtitles 200 + n.
pub const MUXED_SOUND: u64 = 1;
pub const SOUND_BASE: u64 = 100;
pub const SUBTITLE_BASE: u64 = 200;

impl Session {
    /// The sound renditions with their own playlists, in the master's order.
    fn sound_renditions(&self) -> Vec<&Rendition> {
        self.master.as_ref().map(|m| m.renditions.iter().filter(|r| r.kind == Kind::Audio && r.uri.is_some()).collect()).unwrap_or_default()
    }

    fn subtitle_renditions(&self) -> Vec<&Rendition> {
        self.master.as_ref().map(|m| m.renditions.iter().filter(|r| r.kind == Kind::Subtitles && r.uri.is_some()).collect()).unwrap_or_default()
    }

    /// The sound played when none is chosen: the first variant's sound group's default rendition (else its first),
    /// else the sound in the segments.
    fn default_sound(&self) -> u64 {
        let group = self.variants.get(self.first_variant).and_then(|v| v.audio.clone());
        let r = self.sound_renditions();
        let pick = |only_default: bool| r.iter().position(|x| group.as_ref().is_none_or(|g| *g == x.group) && (!only_default || x.default));
        match pick(true).or_else(|| pick(false)) {
            Some(i) => SOUND_BASE + 1 + i as u64,
            None => MUXED_SOUND,
        }
    }
}

impl Sound {
    /// Opens the sound track `choice` (None: the default) of an HLS address.
    pub fn open(path: &Path, choice: Option<u64>) -> Result<Sound> {
        let id = NEXT_READER.fetch_add(1, Ordering::Relaxed);
        let session = Session::get(path, id)?;
        let s = Self::open_on(session.clone(), id, choice, true);
        if s.is_err() {
            session.leave(id);
        }
        s
    }

    /// `play`: to be played (a live stream's start cushion is waited for), not only looked at.
    fn open_on(session: Arc<Session>, id: u64, choice: Option<u64>, play: bool) -> Result<Sound> {
        let choice = choice.unwrap_or_else(|| session.default_sound());
        let (line, name) = if choice == MUXED_SOUND {
            (Line::Video { prefer: session.first_variant, switch: true }, String::new())
        } else {
            let r = session.sound_renditions();
            let k = choice.checked_sub(SOUND_BASE + 1).and_then(|k| usize::try_from(k).ok()).and_then(|k| r.get(k)).ok_or("no such sound track")?;
            (Line::List(k.uri.clone().unwrap_or_default()), k.name.clone())
        };
        let cancel = cancel_flag();
        let uri = match &line {
            Line::Video { prefer, .. } => session.variants[*prefer].uri.clone(),
            Line::List(u) => u.clone(),
        };
        let media = session.list(&uri, cancel.as_deref())?;
        let msn = if media.live() {
            // where the video starts (its run's origin is set) else the live start
            media.live_start()
        } else {
            media.first_msn
        };
        if media.live() && play {
            session.start_cushion(msn, cancel.as_deref());
        }
        let mut s = Sound { session, id, line, msn, inner: None, run: Run { base_ns: 0, start: 0.0, wraps: false }, rate: 0, channels: 0, config: Vec::new(), opus_head: None, g711: None, delay_ns: 0, next_pos: None, cancel, ended: false, name };
        s.enter(msn)?;
        if s.inner.is_none() {
            return Err(format!("no sound track (the {} stream ended before its first segment)", s.session.protocol()));
        }
        Ok(s)
    }

    /// Opens segment `msn`'s sound (fetched through the session): false at the end. A live MPEG-TS may have segments
    /// without any (a sound packet goes to the one it ends in): the next with some within SOUND_LOOK seconds.
    fn enter(&mut self, mut msn: u64) -> Result<bool> {
        let since = Instant::now();
        let mut silent = 0.0;
        let mut behind = 0;
        loop {
            if since.elapsed() > WAIT_LIMIT {
                return Err(format!("the connection was lost: the live {} stream stopped adding segments", self.session.protocol()));
            }
            match self.session.segment(self.id, &self.line, msn, self.cancel.as_deref())? {
                Got::Segment { data, disc, start, duration, .. } => match self.open_segment(msn, data, disc, start) {
                    Err(e) if self.session.ts.is_some() && e.contains(NO_SOUND_FRAME) && silent < SOUND_LOOK => {
                        silent += duration;
                        msn += 1;
                    }
                    r => return r.map(|()| true),
                },
                Got::End => {
                    self.ended = true;
                    return Ok(false);
                }
                Got::NotYet => std::thread::sleep(WAIT_SLICE),
                Got::Behind => {
                    let uri = self.list_uri();
                    let m = self.session.list(&uri, self.cancel.as_deref())?;
                    behind += 1;
                    if behind > 4 {
                        return Err(format!("the live {} stream's lists don't agree on which segments are in its window (or its segments aren't there)", self.session.protocol()));
                    }
                    msn = m.live_start();
                    self.msn = msn;
                    continue;
                }
            }
            if self.cancel.as_ref().is_some_and(|c| c.load(Ordering::Acquire)) {
                return Err("playback is closing".into());
            }
        }
    }

    fn list_uri(&self) -> String {
        match &self.line {
            Line::Video { prefer, .. } => {
                let st = self.session.lock();
                self.session.variants[st.last_variant.unwrap_or(*prefer)].uri.clone()
            }
            Line::List(u) => u.clone(),
        }
    }

    fn open_segment(&mut self, msn: u64, data: Arc<Vec<u8>>, disc: u64, start: f64) -> Result<()> {
        let mut cur = Cursor::new(Bytes(data.clone()));
        let mp4 = data.len() >= 8 && matches!(&data[4..8], b"ftyp" | b"styp" | b"moov" | b"moof" | b"sidx");
        let proto = self.session.protocol();
        // the run's origin when this segment sets it: the pictures' first time when they are in it too (fMP4), as the
        // video's reader sets it, so the time line doesn't depend on which reader comes first
        let mut picture_origin: Option<i64> = None;
        let (inner, first_ns, wraps) = if is_webm(&data) {
            let m = crate::mkv::read_live(&mut cur, 0).map_err(|e| format!("{proto} segment {msn}: {e}"))?;
            let t = m.sound_tracks().next().ok_or("no sound track in the DASH segments")?.clone();
            match t.codec_id.as_str() {
                "A_OPUS" => {
                    let head = crate::sound::opus::Head::parse(&t.private)?;
                    // CodecDelay, else the pre-skip (as reelport's Matroska reader takes it)
                    self.delay_ns = if t.codec_delay > 0 { t.codec_delay.min(1 << 40) as i64 } else { head.pre_skip as i64 * 1_000_000_000 / 48_000 };
                    self.opus_head = Some(t.private.clone());
                    self.rate = crate::sound::opus::RATE;
                    self.channels = head.channels as u32;
                }
                "A_AAC" if !t.private.is_empty() => {
                    self.config = t.private.clone();
                    self.rate = t.audio.as_ref().map_or(48_000.0, |a| a.rate).round().max(1.0) as u32;
                    self.channels = t.audio.as_ref().map_or(2, |a| a.channels as u32);
                }
                id => return Err(format!("{proto} sound in {id} is not played yet (AAC and Opus are)")),
            }
            let walker = crate::mkv::Walker::new(&m, t.number);
            let mut w = walker.clone();
            let mut b = Vec::new();
            let first = w.read(&mut cur, &m, &mut b)?.map_or(0, |f| f.time);
            cur.set_position(0);
            (SoundInner::Mkv { cur, m: Box::new(m), walker: Box::new(walker) }, first - self.delay_ns, false)
        } else if let Some((origin_ns, at)) = packed_audio(&data) {
            let h = crate::sound::mpa::adts_header(&data[at..]).ok_or("damaged stream: the first ADTS header does not parse")?;
            if h.blocks != 1 {
                return Err(format!("ADTS frames of {} raw data blocks are not supported (1 is)", h.blocks));
            }
            self.config = h.config();
            self.rate = h.rate.max(1);
            self.channels = h.channel_config as u32;
            // 33-bit time stamps wrap as a transport stream's do
            (SoundInner::Packed { data: data.clone(), at, origin_ns, n: 0 }, origin_ns, true)
        } else if mp4 {
            let movie = crate::mp4::read_raw(&mut cur).map_err(|e| format!("{proto} segment {msn}: {e}"))?;
            let t = movie.tracks.iter().find(|t| &t.handler == b"soun" && !t.samples.is_empty()).ok_or_else(|| format!("no sound track in the {proto} segments"))?.clone();
            let (kind, config) = t.config.clone().unwrap_or_default();
            if &kind != b"esds" {
                let name: String = t.codec.iter().map(|&c| if c.is_ascii_graphic() { c as char } else { '?' }).collect();
                return Err(format!("{proto} sound in {name} is not played yet (AAC is)"));
            }
            let (oti, dsi) = crate::sound::aac::esds(&config)?;
            if oti != 0x40 || dsi.is_empty() {
                return Err(format!("{proto} sound that isn't MPEG-4 AAC is not played yet"));
            }
            self.config = dsi;
            self.rate = t.sample_rate.max(1);
            self.channels = t.channels as u32;
            let first = t.samples.iter().map(|s| (s.pts as i128 * 1_000_000_000 / t.timescale.max(1) as i128) as i64).min().unwrap_or(0);
            picture_origin = movie
                .tracks
                .iter()
                .find(|v| &v.handler == b"vide" && !v.samples.is_empty())
                .and_then(|v| v.samples.iter().map(|s| (s.pts as i128 * 1_000_000_000 / v.timescale.max(1) as i128) as i64).min());
            (SoundInner::Mp4 { cur, track: Box::new(t), next: 0 }, first, false)
        } else {
            let m = crate::mpeg::read(&mut cur).map_err(|e| format!("{proto} segment {msn}: {e}"))?;
            use crate::mpeg::Es;
            // AAC in ADTS; from an RTSP camera also Opus and G.711 (rtsp.rs's own transport stream)
            let si = m.streams.iter().position(|s| matches!(s.es, Es::Adts | Es::Opus | Es::Ulaw | Es::Alaw)).ok_or_else(|| {
                let other: Vec<&str> = m.streams.iter().filter(|s| s.es.kind() == crate::mpeg::Kind::Audio).map(|s| s.es.name()).collect();
                if other.is_empty() { "no sound track".to_string() } else { format!("{proto} sound in {} is not played yet (AAC is)", other.join(", ")) }
            })?;
            let es = m.streams[si].es;
            let mut st = Box::new(crate::mpeg::SoundTrack::open(&m, si));
            let origin_ns = (st.t0 as i128 * 1_000_000_000 / crate::mpeg::TICKS as i128) as i64;
            // the configuration from the first frame's ADTS header (read again from the start after)
            let first = st.next(&mut cur)?.ok_or_else(|| format!("{NO_SOUND_FRAME} in the {proto} segment"))?;
            if es == Es::Adts {
                let h = crate::sound::mpa::adts_header(&first.1.data).ok_or("damaged stream: the first ADTS header does not parse")?;
                if h.blocks != 1 {
                    return Err(format!("ADTS frames of {} raw data blocks are not supported (1 is)", h.blocks));
                }
                self.config = h.config();
                self.channels = h.channel_config as u32;
            } else if es == Es::Opus {
                // RTP's Opus is decoded to two channels (RFC 7587 7), with no pre-skip
                let mut head = b"OpusHead".to_vec();
                head.extend_from_slice(&[1, 2, 0, 0]);
                head.extend_from_slice(&48_000u32.to_le_bytes());
                head.extend_from_slice(&[0, 0, 0]);
                self.opus_head = Some(head);
                self.channels = 2;
            } else {
                self.g711 = Some(es);
                self.channels = 1;
            }
            self.rate = first.1.rate.max(1);
            let first_ns = origin_ns + (first.0 as i128 * 1_000_000_000 / self.rate as i128) as i64;
            let mut st2 = Box::new(crate::mpeg::SoundTrack::open(&m, si));
            st2.rate = self.rate;
            drop(st);
            cur.set_position(0);
            (SoundInner::Ts { cur, st: st2, origin_ns }, first_ns, true)
        };
        // the video's segment sets a run's origin when there is video (the sound's own first time stamp may be a
        // little earlier or later than the pictures')
        if matches!(self.line, Line::List(_)) {
            self.session.wait_run(disc, Duration::from_secs(3), self.cancel.as_deref());
        }
        let origin = match (&self.line, picture_origin) {
            (Line::Video { .. }, Some(o)) => o,
            (Line::Video { .. }, None) if wraps => origin_of_ts(&inner).unwrap_or(first_ns),
            _ => first_ns,
        };
        self.run = self.session.run_for(disc, msn, origin, start, wraps);
        let uri = self.list_uri();
        // (by the pictures' first time stamp where they share the segment, as the pictures' reader does)
        self.session.align(&uri, msn, self.run.place(origin));
        self.msn = msn;
        self.inner = Some(inner);
        Ok(())
    }

    /// The next AAC frame (its ADTS header taken off) and its first sample's place on the time line, in samples at
    /// `rate`; None at the end.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<(i64, Vec<u8>)>> {
        loop {
            if self.ended {
                return Ok(None);
            }
            let got = match self.inner.as_mut() {
                Some(SoundInner::Ts { cur, st, origin_ns }) => match st.next(cur)? {
                    Some((pos, f)) => {
                        let ns = *origin_ns + (pos as i128 * 1_000_000_000 / f.rate.max(1) as i128) as i64;
                        if st.stream.es == crate::mpeg::Es::Adts {
                            let skip = crate::sound::mpa::adts_header(&f.data).map_or(0, |h| h.header);
                            Some((ns, f.data[skip.min(f.data.len())..].to_vec()))
                        } else {
                            let skip = crate::mpeg::control_frame(&f.data).map_or(0, |(h, _)| h);
                            let body = &f.data[skip.min(f.data.len())..];
                            match st.stream.es {
                                crate::mpeg::Es::Ulaw => Some((ns, body.iter().flat_map(|&b| crate::rtsp::rtp::ulaw(b).to_le_bytes()).collect())),
                                crate::mpeg::Es::Alaw => Some((ns, body.iter().flat_map(|&b| crate::rtsp::rtp::alaw(b).to_le_bytes()).collect())),
                                _ => Some((ns, body.to_vec())),
                            }
                        }
                    }
                    None => None,
                },
                Some(SoundInner::Mp4 { cur, track, next }) => match track.samples.get(*next).copied() {
                    Some(s) => {
                        *next += 1;
                        let mut b = Vec::new();
                        crate::mp4::read_sample(cur, &s, &mut b)?;
                        Some(((s.pts as i128 * 1_000_000_000 / track.timescale.max(1) as i128) as i64, b))
                    }
                    None => None,
                },
                Some(SoundInner::Mkv { cur, m, walker }) => {
                    let mut b = Vec::new();
                    walker.read(cur, m, &mut b)?.map(|f| (f.time - self.delay_ns, b))
                }
                Some(SoundInner::Packed { data, at, origin_ns, n }) => match crate::sound::mpa::adts_header(&data[(*at).min(data.len())..]) {
                    Some(h) if *at + h.size <= data.len() => {
                        let frame = data[*at + h.header..*at + h.size].to_vec();
                        let ns = *origin_ns + (*n as i128 * 1024 * 1_000_000_000 / self.rate.max(1) as i128) as i64;
                        *at += h.size;
                        *n += 1;
                        Some((ns, frame))
                    }
                    // the end, or damage: the segment's frames end here
                    _ => None,
                },
                None => None,
            };
            match got {
                Some((ns, data)) => {
                    let t = self.run.place(ns);
                    let mut pos = (t * self.rate as f64).round() as i64;
                    // on from the frame before when within two samples (time stamps are rounded; WebM's to the
                    // millisecond: within half of one)
                    let slack = if self.opus_head.is_some() || matches!(self.inner, Some(SoundInner::Mkv { .. })) { self.rate as i64 / 2000 } else { 2 };
                    if let Some(n) = self.next_pos {
                        if (pos - n).abs() <= slack {
                            pos = n;
                        }
                    }
                    let samples = if self.opus_head.is_some() {
                        crate::sound::opus::Decoder::packet_samples(&data) as i64
                    } else if self.g711.is_some() {
                        data.len() as i64 / 2
                    } else {
                        1024
                    };
                    self.next_pos = Some(pos + samples.max(1));
                    return Ok(Some((pos, data)));
                }
                None => {
                    self.inner = None;
                    if !self.enter(self.msn + 1)? {
                        return Ok(None);
                    }
                }
            }
        }
    }

    /// Positions the reader so that the frames that follow start at or before `seconds`, `back` frames earlier.
    pub fn seek(&mut self, seconds: f64, back: u32) -> Result<()> {
        self.ended = false;
        self.next_pos = None;
        let uri = self.list_uri();
        self.session.list(&uri, self.cancel.as_deref())?;
        let msn = self.session.lock().lists.get(&uri).and_then(|l| l.find(seconds)).ok_or("the HLS playlist has no segments")?;
        self.inner = None;
        if !self.enter(msn)? {
            return Ok(());
        }
        let ns = self.run.back(seconds);
        match self.inner.as_mut() {
            Some(SoundInner::Ts { cur, st, origin_ns }) => {
                let rel = ((ns - *origin_ns) as i128 * crate::mpeg::TICKS as i128 / 1_000_000_000) as i64;
                st.seek(cur, rel.max(0), back)?;
            }
            Some(SoundInner::Mp4 { track, next, .. }) => {
                let at = track.samples.iter().position(|s| (s.pts as i128 * 1_000_000_000 / track.timescale.max(1) as i128) as i64 > ns).unwrap_or(track.samples.len());
                *next = at.saturating_sub(1 + back as usize);
            }
            Some(SoundInner::Mkv { cur, m, walker }) => {
                // `back` frames of 20 ms before (Opus' pre-roll), the codec delay put back on
                walker.seek(cur, m, (ns + self.delay_ns - back as i64 * 20_000_000).max(0))?;
            }
            Some(SoundInner::Packed { data, at, origin_ns, n }) => {
                // frame by frame to the one holding `ns`, `back` before it
                let want = ((ns - *origin_ns).max(0) as i128 * self.rate as i128 / 1024 / 1_000_000_000) as i64 - back as i64;
                while *n < want {
                    match crate::sound::mpa::adts_header(&data[(*at).min(data.len())..]) {
                        Some(h) if *at + h.size <= data.len() => {
                            *at += h.size;
                            *n += 1;
                        }
                        _ => break,
                    }
                }
            }
            None => {}
        }
        Ok(())
    }

    pub fn duration(&self) -> f64 {
        let st = self.session.lock();
        let uri = match &self.line {
            Line::Video { prefer, .. } => self.session.variants[st.last_variant.unwrap_or(*prefer)].uri.clone(),
            Line::List(u) => u.clone(),
        };
        st.lists.get(&uri).and_then(|l| l.window()).map_or(0.0, |w| w.1)
    }

    pub fn live(&self) -> bool {
        let uri = self.list_uri();
        self.session.lock().lists.get(&uri).and_then(|l| l.media.as_ref()).is_some_and(|m| m.live())
    }

    /// "DASH" or "HLS".
    pub fn protocol(&self) -> &'static str {
        self.session.protocol()
    }
}

// ---- subtitles ---------------------------------------------------------------------------------------------------------------
/// The WebVTT subtitle rendition `id` (SUBTITLE_BASE + n) as one track: every segment listed (a live window's
/// segments as they are now), cues placed on the time line by X-TIMESTAMP-MAP.
pub fn subtitle_track(path: &Path, id: u64) -> Result<crate::subs::Track> {
    let rid = NEXT_READER.fetch_add(1, Ordering::Relaxed);
    let session = Session::get(path, rid)?;
    let out = (|| {
        let r = session.subtitle_renditions();
        let k = id.checked_sub(SUBTITLE_BASE + 1).and_then(|k| usize::try_from(k).ok()).and_then(|k| r.get(k)).ok_or("no such subtitle track")?;
        let uri = k.uri.clone().unwrap_or_default();
        let cancel = cancel_flag();
        let m = match &session.dash {
            Some(d) => d.media(&uri, cancel.as_deref())?,
            None => {
                let (data, at, _) = load(&uri, None, MAX_PLAYLIST, None)?;
                let Playlist::Media(m) = parse(&String::from_utf8_lossy(&data), &at)? else { return Err("an HLS subtitle playlist is a master playlist".to_string()) };
                m
            }
        };
        let mut cues = Vec::new();
        let mut t = 0.0;
        for s in &m.segments {
            if cancel.as_deref().is_some_and(|c| c.load(Ordering::Acquire)) {
                return Err("stopped".to_string());
            }
            let (bytes, _, _) = load(&s.uri, s.range, MAX_SEGMENT, cancel.as_deref())?;
            let text = String::from_utf8_lossy(&bytes).into_owned();
            // X-TIMESTAMP-MAP=MPEGTS:<90 kHz>,LOCAL:<cue time>: cue time LOCAL is stream time MPEGTS; a DASH text
            // file's cue times count from its Period's start
            let mut shift_ms = if session.dash.is_some() { s.at.unwrap_or(0.0) * 1000.0 } else { 0.0 };
            if let Some(line) = text.lines().take(8).find(|l| l.starts_with("X-TIMESTAMP-MAP=")) {
                let mut mpegts: Option<i64> = None;
                let mut local = 0.0;
                for part in line["X-TIMESTAMP-MAP=".len()..].split(',') {
                    if let Some(v) = part.trim().strip_prefix("MPEGTS:") {
                        mpegts = v.trim().parse().ok();
                    } else if let Some(v) = part.trim().strip_prefix("LOCAL:") {
                        local = vtt_time_ms(v.trim()).unwrap_or(0.0);
                    }
                }
                if let Some(ts) = mpegts {
                    let run = session.lock().runs.get(&s.disc).copied();
                    let ns = (ts as i128 * 1_000_000_000 / 90_000) as i64;
                    let at_s = match run {
                        Some(r) => r.place(ns),
                        None => ns as f64 / 1e9,
                    };
                    shift_ms = at_s * 1000.0 - local;
                }
            }
            if let Ok(track) = crate::subs::read(text.as_bytes(), &crate::subs::Options::default()) {
                for mut c in track.cues {
                    c.start_ms += shift_ms;
                    c.end_ms += shift_ms;
                    cues.push(c);
                }
            }
            t += s.duration;
        }
        let _ = t;
        cues.sort_by(|a, b| a.start_ms.total_cmp(&b.start_ms));
        Ok(crate::subs::Track { format: crate::subs::Format::WebVtt, code_page: 65001, fps: None, fps_assumed: false, cues, script: None })
    })();
    session.leave(rid);
    out
}

/// A WebVTT time (hh:mm:ss.ttt or mm:ss.ttt) in milliseconds.
fn vtt_time_ms(s: &str) -> Option<f64> {
    let parts: Vec<&str> = s.split(':').collect();
    let (h, m, sec) = match parts.as_slice() {
        [h, m, s] => (h.parse::<f64>().ok()?, m.parse::<f64>().ok()?, s.parse::<f64>().ok()?),
        [m, s] => (0.0, m.parse::<f64>().ok()?, s.parse::<f64>().ok()?),
        _ => return None,
    };
    Some(((h * 60.0 + m) * 60.0 + sec) * 1000.0)
}

/// A TS segment's program start (ns), the run origin the video's reader of the same segment takes.
fn origin_of_ts(inner: &SoundInner) -> Option<i64> {
    match inner {
        SoundInner::Ts { origin_ns, .. } | SoundInner::Packed { origin_ns, .. } => Some(*origin_ns),
        SoundInner::Mp4 { .. } | SoundInner::Mkv { .. } => None,
    }
}

// ---- the probe ------------------------------------------------------------------------------------------------------------
fn codec_name(c: &str) -> &'static str {
    let c = c.trim().to_ascii_lowercase();
    match () {
        _ if c.starts_with("avc1") || c.starts_with("avc3") => "H.264",
        _ if c.starts_with("hvc1") || c.starts_with("hev1") => "HEVC",
        _ if c.starts_with("av01") => "AV1",
        _ if c.starts_with("vp09") => "VP9",
        _ if c.starts_with("mp4a") => "AAC",
        _ if c.starts_with("ac-3") => "AC-3",
        _ if c.starts_with("ec-3") => "E-AC-3",
        _ if c.starts_with("opus") => "Opus",
        _ => "",
    }
}

/// What an HLS address holds: its variants as video tracks (1 on), its sound (1: in the segments; 101 on: the
/// renditions) and subtitles (201 on), the length (0 live).
pub fn probe(path: &Path) -> Result<crate::media::Media> {
    use crate::media::{Kind as K, Media, TrackInfo};
    let rid = NEXT_READER.fetch_add(1, Ordering::Relaxed);
    let session = Session::get(path, rid)?;
    let out = (|| {
        let mut m = Media { container: session.protocol().into(), ..Default::default() };
        let media = session.list(&session.variants[session.first_variant].uri, None)?;
        m.duration = if media.live() { 0.0 } else { media.segments.iter().map(|s| s.duration).sum() };
        // a live MPEG-TS is live as a station is: no length, no seeking
        m.live = session.ts.is_some();
        let has_video_variant = session.variants.iter().any(|v| !v.sound_only());
        // the first segment's video (what the codec names don't say, the size of a lone media playlist)
        let opened = if has_video_variant { Some(Video::open(path, None).map(|(_, i)| i)) } else { None };
        let failed = opened.as_ref().and_then(|o| o.as_ref().err().cloned());
        let first = opened.and_then(|o| o.ok());
        // a lone media playlist (no CODECS to say so) whose first segment holds no pictures is sound only (radio)
        let no_pictures = failed.as_ref().is_some_and(|e| e.contains("no video track")) && session.master.is_none();
        for (i, v) in session.variants.iter().enumerate() {
            if v.sound_only() || no_pictures {
                continue;
            }
            let mut t = TrackInfo::new(K::Video, i as u64 + 1);
            let named = v.codecs.split(',').map(codec_name).find(|c| matches!(*c, "H.264" | "HEVC" | "AV1" | "VP9"));
            t.codec = named.map(str::to_string).or_else(|| first.as_ref().map(|f| f.codec.name().to_string())).unwrap_or_default();
            let (w, h) = v.resolution.or_else(|| first.as_ref().map(|f| (f.width, f.height))).unwrap_or((0, 0));
            (t.width, t.height) = (w, h);
            t.fps = v.frame_rate.or_else(|| first.as_ref().filter(|f| f.frame > 0.0).map(|f| 1.0 / f.frame)).unwrap_or(0.0);
            t.name = if session.variants.len() > 1 { v.label() } else { String::new() };
            t.default = i == session.first_variant;
            t.playable = matches!(t.codec.as_str(), "H.264" | "HEVC" | "AV1" | "VP9");
            if let Some(e) = failed.as_ref().filter(|_| i == session.first_variant) {
                (t.playable, t.why) = (false, e.clone());
            } else if !t.playable {
                t.why = format!("{} video in {} is not played", session.protocol(), if t.codec.is_empty() { "this codec" } else { &t.codec });
            }
            m.tracks.push(t);
        }
        let renditions: Vec<Rendition> = session.sound_renditions().into_iter().cloned().collect();
        let default_sound = session.default_sound();
        if renditions.is_empty() || session.variants.iter().all(|v| v.audio.is_none()) {
            let mut t = TrackInfo::new(K::Sound, MUXED_SOUND);
            match Sound::open_on(session.clone(), NEXT_READER.fetch_add(1, Ordering::Relaxed), Some(MUXED_SOUND), false) {
                Ok(s) => {
                    (t.codec, t.rate, t.channels, t.playable, t.default) = ("AAC".into(), s.rate, s.channels, true, true);
                }
                Err(e) if e == "no sound track" => t.why = String::new(),
                Err(e) => t.why = e,
            }
            if t.playable || !t.why.is_empty() {
                m.tracks.push(t);
            }
        }
        for (i, r) in renditions.iter().enumerate() {
            let id = SOUND_BASE + 1 + i as u64;
            let mut t = TrackInfo::new(K::Sound, id);
            t.name = r.name.clone();
            t.language = r.language.clone();
            t.default = id == default_sound;
            let named = r.codecs.split(',').map(codec_name).find(|c| !c.is_empty()).unwrap_or("AAC");
            t.codec = named.into();
            t.channels = r.channels.split('/').next().and_then(|c| c.parse().ok()).unwrap_or(0);
            t.playable = matches!(named, "AAC" | "Opus");
            if !t.playable {
                t.why = format!("{} sound in {named} is not played yet (AAC and Opus are)", session.protocol());
            }
            m.tracks.push(t);
        }
        for (i, r) in session.subtitle_renditions().iter().enumerate() {
            let mut t = TrackInfo::new(K::Subtitle, SUBTITLE_BASE + 1 + i as u64);
            (t.name, t.language, t.default, t.forced) = (r.name.clone(), r.language.clone(), r.default, r.forced);
            t.codec = if r.codecs.to_ascii_lowercase().contains("stpp") || r.codecs.to_ascii_lowercase().contains("ttml") { "ttml".into() } else { "webvtt".into() };
            t.playable = true;
            m.tracks.push(t);
        }
        let n = session.variants.len();
        m.note = match &session.dash {
            None if session.ts.is_some() => "MPEG-TS: live".to_string(),
            Some(d) => {
                let p = d.periods();
                format!("DASH: {} {}{}{}", n, if n == 1 { "representation" } else { "representations" }, if p > 1 { format!(", {p} Periods") } else { String::new() }, if media.live() { ", live" } else { "" })
            }
            None => format!("HLS: {} {}{}", n, if n == 1 { "variant" } else { "variants" }, if media.live() { ", live" } else { "" }),
        };
        Ok(m)
    })();
    session.leave(rid);
    out
}

/// Whether an address named as an HLS playlist turned out to be a list of channels a moment ago (nothing is connected
/// to it).
pub fn was_list(path: &Path) -> bool {
    let url = key_of_path(path);
    LISTS_SEEN.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|l| l.url == url && l.at.elapsed() < LIST_KEPT)
}

/// The list of channels that opening `url` came upon a moment ago, with the address it came from: reading its entries
/// next needn't ask the server again. Given once, so a list read again is asked for anew.
pub fn take_list(url: &str) -> Option<(Vec<u8>, String)> {
    let mut seen = LISTS_SEEN.lock().unwrap_or_else(|e| e.into_inner());
    seen.iter_mut().find(|l| l.url == url && l.at.elapsed() < LIST_KEPT)?.data.take()
}

/// Asks for an address about to be played: the playback that opens it next goes on with this connection (and, for a live
/// MPEG-TS, with the reading begun here); one nobody opens is let go.
pub fn ask_ahead(path: &Path) {
    if crate::tslive::is_live_ts(path) {
        let _ = Session::pictures(path);
    }
}

/// Whether an HLS address plays as sound only (no variant with pictures).
pub fn sound_only(path: &Path) -> bool {
    // a live MPEG-TS says so in its program's table, before its first segment
    if crate::tslive::is_live_ts(path) {
        if let Some(p) = Session::pictures(path) {
            return !p;
        }
    }
    probe(path).is_ok_and(|m| m.tracks.iter().all(|t| t.kind != crate::media::Kind::Video))
}
