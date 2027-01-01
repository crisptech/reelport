//! DASH, Dynamic Adaptive Streaming over HTTP (ISO/IEC 23009-1): `.mpd` addresses and files. The manifest (MPD) is
//! read by reelport's own XML reader (xml.rs: no DTD, no entities but XML's five, limits on depth and size), its
//! durations and times by the ISO 8601 readers here. Each Period's video AdaptationSet gives the representations
//! (the same programme at several sizes and bit rates), its sound AdaptationSets the sound tracks and its text ones
//! (WebVTT or TTML files) the subtitles. A representation's segments are addressed by SegmentTemplate ($Number$,
//! $Time$ with a SegmentTimeline), SegmentList (files or byte ranges) or SegmentBase (one file, its sidx read by a
//! byte range); BaseURLs are resolved at every level.
//!
//! What plays them is hls.rs's session (one implementation for both): this module turns a representation into the
//! same media list an HLS media playlist is (segments with their init section, their times on the time line, a
//! Period being a discontinuity), and hls.rs fetches, caches, reads ahead, measures the bandwidth, switches
//! representations at segment boundaries and keeps to a live window.
//!
//! Live (type="dynamic"): the clock is the server's, from the MPD's UTCTiming (an ISO time from an address, a Date
//! header, or the time given) or else the Date header the MPD came with; segments become available as that clock
//! passes their ends and leave after timeShiftBufferDepth; the MPD is read again every minimumUpdatePeriod.
//!
//! Refused by name: ContentProtection of any DRM scheme (CENC, Widevine, PlayReady, FairPlay, ClearKey), XLink
//! (remote Periods or sets), $SubNumber$, a sidx of sidxes. Ignored: text in MP4 segments (stpp, wvtt: text is read
//! from whole files only), events, roles but "main", trick-mode and unknown EssentialProperty sets,
//! ProducerReferenceTime, low-latency chunks.

use crate::hls::{self, Kind, Map, Master, Media, Rendition, Segment, Variant};
use crate::xml::{self, Element};
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

pub type Result<T> = std::result::Result<T, String>;

/// The largest MPD read.
const MAX_MPD: usize = 16 << 20;
/// The largest sidx read (a few thousand references).
const MAX_INDEX: u64 = 4 << 20;
/// The most segments a representation may list (as HLS).
const MAX_SEGMENTS: usize = 500_000;
/// minimumUpdatePeriod is taken as at least this (seconds): a 0 would read the MPD over and over.
const MIN_UPDATE: f64 = 0.5;

#[cfg(test)]
mod tests;

// ---- what is DASH --------------------------------------------------------------------------------------------------------
/// Whether a path or address is a DASH manifest: an address whose path ends in .mpd, or a local .mpd file whose
/// start holds an MPD element.
pub fn is_dash(path: &Path) -> bool {
    let s = path.to_string_lossy();
    let main = s.split(['?', '#']).next().unwrap_or("");
    if !main.to_ascii_lowercase().ends_with(".mpd") {
        return false;
    }
    if crate::net::url_of(path).is_some() {
        return true;
    }
    let Ok(mut f) = std::fs::File::open(path) else { return false };
    let mut head = vec![0u8; 16 * 1024];
    let n = std::io::Read::read(&mut f, &mut head).unwrap_or(0);
    String::from_utf8_lossy(&head[..n]).contains("<MPD")
}

// ---- ISO 8601 and HTTP times ------------------------------------------------------------------------------------------------
/// An xs:duration ("PT1M0.5S", "P1DT2H"): seconds. Years count 365 days and months 30; a negative one is refused.
pub fn duration(s: &str) -> Result<f64> {
    let bad = || format!("the DASH manifest's duration \"{}\" is not an ISO 8601 duration", s.chars().take(40).collect::<String>());
    let t = s.trim();
    let rest = t.strip_prefix('P').ok_or_else(bad)?;
    let (date, time) = match rest.split_once('T') {
        Some((d, t)) => (d, Some(t)),
        None => (rest, None),
    };
    let mut total = 0.0;
    let mut any = false;
    let mut take = |part: &str, units: &[(char, f64)]| -> Result<()> {
        let mut num = String::new();
        let mut next_unit = 0;
        for c in part.chars() {
            if c.is_ascii_digit() || c == '.' {
                num.push(c);
                continue;
            }
            let k = units.iter().position(|u| u.0 == c).filter(|&k| k >= next_unit).ok_or_else(bad)?;
            let v: f64 = num.parse().map_err(|_| bad())?;
            if !v.is_finite() {
                return Err(bad());
            }
            total += v * units[k].1;
            any = true;
            num.clear();
            next_unit = k + 1;
        }
        if num.is_empty() {
            Ok(())
        } else {
            Err(bad())
        }
    };
    take(date, &[('Y', 365.0 * 86400.0), ('M', 30.0 * 86400.0), ('W', 7.0 * 86400.0), ('D', 86400.0)])?;
    if let Some(time) = time {
        if time.is_empty() {
            return Err(bad());
        }
        take(time, &[('H', 3600.0), ('M', 60.0), ('S', 1.0)])?;
    }
    if !any || !total.is_finite() {
        return Err(bad());
    }
    Ok(total)
}

/// Days from 1970-01-01 to a date of the proleptic Gregorian calendar.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// An xs:dateTime ("2026-12-01T06:12:34.5Z", "+01:00" or no zone: UTC): seconds since 1970 (UTC).
pub fn date_time(s: &str) -> Result<f64> {
    let bad = || format!("the DASH manifest's time \"{}\" is not an ISO 8601 date and time", s.chars().take(40).collect::<String>());
    let t = s.trim();
    let (date, rest) = t.split_once('T').ok_or_else(bad)?;
    let mut dp = date.split('-');
    let y: i64 = dp.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
    let mo: i64 = dp.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
    let d: i64 = dp.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
    if dp.next().is_some() || !(1..=12).contains(&mo) || !(1..=31).contains(&d) || !(0..=9999).contains(&y) {
        return Err(bad());
    }
    // the zone: Z, +hh:mm, -hh:mm or none
    let (clock, zone) = if let Some(c) = rest.strip_suffix('Z').or_else(|| rest.strip_suffix('z')) {
        (c, 0.0)
    } else if let Some(k) = rest.rfind(['+', '-']) {
        let (c, z) = rest.split_at(k);
        let sign = if z.starts_with('-') { -1.0 } else { 1.0 };
        let (h, m) = z[1..].split_once(':').unwrap_or((&z[1..], "0"));
        let (h, m): (f64, f64) = (h.parse().map_err(|_| bad())?, m.parse().map_err(|_| bad())?);
        (c, sign * (h * 3600.0 + m * 60.0))
    } else {
        (rest, 0.0)
    };
    let mut cp = clock.split(':');
    let h: f64 = cp.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
    let mi: f64 = cp.next().ok_or_else(bad)?.parse().map_err(|_| bad())?;
    let sec: f64 = cp.next().unwrap_or("0").parse().map_err(|_| bad())?;
    if cp.next().is_some() || !(0.0..=24.0).contains(&h) || !(0.0..60.0).contains(&mi) || !(0.0..61.0).contains(&sec) {
        return Err(bad());
    }
    Ok(days_from_civil(y, mo, d) as f64 * 86400.0 + h * 3600.0 + mi * 60.0 + sec - zone)
}

/// An HTTP date (RFC 9110 IMF-fixdate, "Tue, 01 Dec 2026 06:12:34 GMT"): seconds since 1970.
pub fn http_date(s: &str) -> Option<f64> {
    let p: Vec<&str> = s.split_whitespace().collect();
    let [_, d, mon, y, clock, ..] = p.as_slice() else { return None };
    let m = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"].iter().position(|x| x.eq_ignore_ascii_case(mon))? as i64 + 1;
    let c: Vec<f64> = clock.split(':').map(|x| x.parse().ok()).collect::<Option<Vec<f64>>>()?;
    let [h, mi, sec] = c.as_slice() else { return None };
    Some(days_from_civil(y.parse().ok()?, m, d.parse().ok()?) as f64 * 86400.0 + h * 3600.0 + mi * 60.0 + sec)
}

fn wall_now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

// ---- the manifest's model -----------------------------------------------------------------------------------------------
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum How {
    /// SegmentTemplate: by $Number$ (a duration or a timeline) or $Time$ (a timeline).
    #[default]
    Template,
    /// SegmentList: SegmentURL files or byte ranges.
    List,
    /// SegmentBase: one file, its segments in its sidx.
    Base,
    /// A BaseURL alone: the whole file is one segment (a subtitle file, say).
    Whole,
}

/// A SegmentList's SegmentURL: its media address and its mediaRange (first octet, count).
pub type SegmentUrl = (Option<String>, Option<(u64, u64)>);

/// A SegmentBase file's index (its sidx): the timescale, and for each segment (offset in the file, octets, start in
/// the timescale, duration).
pub type Index = (u64, Vec<(u64, u64, u64, u64)>);

/// A representation's segment information, inherited from Period to AdaptationSet to Representation.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Addressing {
    pub how: How,
    pub timescale: u64,
    pub duration: Option<u64>,
    pub start_number: u64,
    pub pto: u64,
    /// SegmentTemplate@initialization, or Initialization@sourceURL.
    pub init: Option<String>,
    pub init_range: Option<(u64, u64)>,
    pub media: Option<String>,
    pub index_range: Option<(u64, u64)>,
    /// S elements: (t, d, r).
    pub timeline: Option<Vec<(Option<u64>, u64, i64)>>,
    /// SegmentURL elements: (media, mediaRange).
    pub urls: Vec<SegmentUrl>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetKind {
    Video,
    Audio,
    Text,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Rep {
    pub id: String,
    pub bandwidth: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub frame_rate: Option<f64>,
    pub codecs: String,
    pub mime: String,
    /// Where its addresses are made whole from (every BaseURL above it applied).
    pub base: String,
    pub addressing: Addressing,
    /// The DRM systems its ContentProtection names (empty: clear).
    pub protection: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Set {
    pub kind: SetKind,
    pub lang: String,
    pub label: String,
    pub main: bool,
    pub reps: Vec<Rep>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Period {
    pub id: String,
    /// Its start on the presentation's clock (seconds from availabilityStartTime when live).
    pub start: f64,
    /// Its end when known (its duration, the next Period's start, or the presentation's length).
    pub end: Option<f64>,
    pub sets: Vec<Set>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Mpd {
    pub dynamic: bool,
    /// availabilityStartTime, seconds since 1970.
    pub ast: Option<f64>,
    pub length: Option<f64>,
    pub min_update: Option<f64>,
    pub time_shift: Option<f64>,
    pub delay: Option<f64>,
    pub utc: Vec<(String, String)>,
    pub location: Option<String>,
    pub periods: Vec<Period>,
}

fn num(e: &Element, name: &str) -> Result<Option<u64>> {
    e.attr(name).map(|v| v.trim().parse::<u64>().map_err(|_| format!("the DASH manifest's {name} \"{}\" is not a number", v.chars().take(30).collect::<String>()))).transpose()
}

fn range(v: &str) -> Result<(u64, u64)> {
    let (a, b) = v.trim().split_once('-').ok_or_else(|| format!("the DASH byte range \"{v}\" has no '-'"))?;
    let (a, b): (u64, u64) = (a.trim().parse().map_err(|_| "a DASH byte range is not a number")?, b.trim().parse().map_err(|_| "a DASH byte range is not a number")?);
    if b < a {
        return Err("a DASH byte range ends before it starts".into());
    }
    Ok((a, b - a + 1))
}

/// Where `rel` at `base` points (a base ending in '/' is a folder).
pub fn resolve(base: &str, rel: &str) -> Result<String> {
    let b = if base.ends_with(['/', '\\']) { format!("{base}_") } else { base.to_string() };
    let mut out = hls::join(&b, rel)?;
    if rel.trim().ends_with('/') && !out.ends_with(['/', '\\']) {
        out.push(if crate::net::url_of(Path::new(&out)).is_some() { '/' } else { std::path::MAIN_SEPARATOR });
    }
    Ok(out)
}

fn base_of(e: &Element, base: &str) -> Result<String> {
    match e.first("BaseURL").map(|b| b.text.trim()).filter(|t| !t.is_empty()) {
        Some(t) => resolve(base, t),
        None => Ok(base.to_string()),
    }
}

/// The DRM system a ContentProtection names, by its scheme.
fn drm_system(cp: &Element) -> String {
    let s = cp.attr("schemeIdUri").unwrap_or("").to_ascii_lowercase();
    let uuid = s.strip_prefix("urn:uuid:").unwrap_or("");
    match uuid {
        "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed" => "Widevine".into(),
        "9a04f079-9840-4286-ab92-e65be0885f95" | "79f0049a-4098-8642-ab92-e65be0885f95" => "PlayReady".into(),
        "94ce86fb-07ff-4f43-adb8-93d2fa968ca2" => "FairPlay".into(),
        "e2719d58-a985-b3c9-781a-b030af78d30e" | "1077efec-c0b2-4d02-ace3-3c1e52e2fb4b" => "ClearKey".into(),
        "f239e769-efa3-4850-9c16-a903c6932efb" => "Adobe Primetime".into(),
        "" if s == "urn:mpeg:dash:mp4protection:2011" => format!("Common Encryption ({})", cp.attr("value").unwrap_or("cenc")),
        "" => format!("the scheme \"{}\"", cp.attr("schemeIdUri").unwrap_or("")),
        u => format!("the DRM system {u}"),
    }
}

/// The DRM names of every ContentProtection in `els` (systems first; Common Encryption alone when no system is named).
fn protections(els: &[&Element]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for e in els {
        for cp in e.all("ContentProtection") {
            let n = drm_system(cp);
            if !out.contains(&n) {
                out.push(n);
            }
        }
    }
    if out.iter().any(|n| !n.starts_with("Common Encryption")) {
        out.retain(|n| !n.starts_with("Common Encryption"));
    }
    out
}

/// The segment information of a representation: SegmentTemplate, SegmentList and SegmentBase at the Period, the
/// AdaptationSet and the Representation, the innermost attribute winning; the kind is the innermost element's.
fn addressing(levels: &[&Element]) -> Result<Addressing> {
    let mut a = Addressing { timescale: 1, start_number: 1, how: How::Whole, ..Default::default() };
    for l in levels {
        for kind in ["SegmentBase", "SegmentList", "SegmentTemplate"] {
            let Some(e) = l.first(kind) else { continue };
            a.how = match kind {
                "SegmentTemplate" => How::Template,
                "SegmentList" => How::List,
                _ => How::Base,
            };
            if let Some(v) = num(e, "timescale")? {
                if v == 0 {
                    return Err("the DASH manifest's timescale is 0".into());
                }
                a.timescale = v;
            }
            if let Some(v) = num(e, "duration")? {
                a.duration = Some(v);
            }
            if let Some(v) = num(e, "startNumber")? {
                a.start_number = v;
            }
            if let Some(v) = num(e, "presentationTimeOffset")? {
                a.pto = v;
            }
            if let Some(v) = e.attr("indexRange") {
                a.index_range = Some(range(v)?);
            }
            if let Some(v) = e.attr("initialization") {
                a.init = Some(v.to_string());
                a.init_range = None;
            }
            if let Some(v) = e.attr("media") {
                a.media = Some(v.to_string());
            }
            if let Some(i) = e.first("Initialization") {
                a.init = i.attr("sourceURL").map(str::to_string);
                a.init_range = i.attr("range").map(range).transpose()?;
                if a.init.is_none() && a.init_range.is_none() {
                    a.init = Some(String::new());
                }
            }
            if let Some(tl) = e.first("SegmentTimeline") {
                let mut v = Vec::new();
                for s in tl.all("S") {
                    let d = num(s, "d")?.ok_or("a DASH SegmentTimeline S has no d")?;
                    let r = match s.attr("r") {
                        Some(r) => r.trim().parse::<i64>().map_err(|_| "a DASH SegmentTimeline S's r is not a number")?,
                        None => 0,
                    };
                    if d == 0 || r < -1 {
                        return Err("a DASH SegmentTimeline S has a duration of 0 or a repeat below -1".into());
                    }
                    v.push((num(s, "t")?, d, r));
                    if v.len() > MAX_SEGMENTS {
                        return Err(format!("the DASH SegmentTimeline lists more than {MAX_SEGMENTS} entries"));
                    }
                }
                a.timeline = Some(v);
            }
            if kind == "SegmentList" && e.first("SegmentURL").is_some() {
                a.urls = e.all("SegmentURL").map(|u| Ok((u.attr("media").map(str::to_string), u.attr("mediaRange").map(range).transpose()?))).collect::<Result<_>>()?;
                if a.urls.len() > MAX_SEGMENTS {
                    return Err(format!("the DASH SegmentList lists more than {MAX_SEGMENTS} segments"));
                }
            }
        }
    }
    Ok(a)
}

/// What an AdaptationSet holds, from contentType, mimeType or its representations' mimeType.
fn set_kind(a: &Element) -> Option<SetKind> {
    let mut mimes: Vec<String> = vec![a.attr("contentType").unwrap_or("").to_string(), a.attr("mimeType").unwrap_or("").to_string()];
    mimes.extend(a.all("Representation").map(|r| r.attr("mimeType").unwrap_or("").to_string()));
    for m in mimes {
        let m = m.to_ascii_lowercase();
        if m.starts_with("video") {
            return Some(SetKind::Video);
        }
        if m.starts_with("audio") {
            return Some(SetKind::Audio);
        }
        if m.starts_with("text") || m == "application/ttml+xml" || m.contains("vtt") {
            return Some(SetKind::Text);
        }
    }
    None
}

/// XLink: refused (a remote Period or set), but resolve-to-zero, which means the element is not there.
fn xlink(e: &Element) -> Result<bool> {
    match e.attr_local("href") {
        Some((n, v)) if n.starts_with("xlink:") || n.ends_with(":href") => {
            if v.trim() == "urn:mpeg:dash:resolve-to-zero:2013" {
                Ok(false)
            } else {
                Err(format!("the DASH manifest has a remote {} (XLink), which reelport doesn't read", e.name()))
            }
        }
        _ => Ok(true),
    }
}

/// Reads an MPD (`base`: where it came from; addresses in it are made whole from it).
pub fn parse(text: &str, base: &str) -> Result<Mpd> {
    let root = xml::parse(text)?;
    if root.name() != "MPD" {
        return Err(format!("not a DASH manifest (its root element is <{}>, not <MPD>)", root.qname.chars().take(40).collect::<String>()));
    }
    #[cfg(test)]
    if root.first("PlantedPanic").is_some() {
        panic!("planted panic (the DASH mutation loop's control)");
    }
    let dynamic = match root.attr("type").unwrap_or("static") {
        "static" => false,
        "dynamic" => true,
        t => return Err(format!("the DASH manifest's type \"{}\" is neither static nor dynamic", t.chars().take(30).collect::<String>())),
    };
    let opt_dur = |name: &str| root.attr(name).map(duration).transpose();
    let mut mpd = Mpd {
        dynamic,
        ast: root.attr("availabilityStartTime").map(date_time).transpose()?,
        length: opt_dur("mediaPresentationDuration")?,
        min_update: opt_dur("minimumUpdatePeriod")?,
        time_shift: opt_dur("timeShiftBufferDepth")?,
        delay: opt_dur("suggestedPresentationDelay")?,
        utc: root.all("UTCTiming").map(|u| (u.attr("schemeIdUri").unwrap_or("").to_string(), u.attr("value").unwrap_or("").to_string())).collect(),
        location: root.first("Location").map(|l| l.text.trim().to_string()).filter(|l| !l.is_empty()).map(|l| resolve(base, &l)).transpose()?,
        periods: Vec::new(),
    };
    if dynamic && mpd.ast.is_none() {
        return Err("the live DASH manifest has no availabilityStartTime".into());
    }
    let mpd_base = base_of(&root, base)?;
    let periods: Vec<&Element> = root.all("Period").filter_map(|p| xlink(p).map(|keep| keep.then_some(p)).transpose()).collect::<Result<_>>()?;
    let mut prev_end: Option<f64> = Some(0.0);
    for (pi, p) in periods.iter().enumerate() {
        // a Period's start: its own, else where the one before ends (the first: 0 when static)
        let start = match p.attr("start").map(duration).transpose()? {
            Some(s) => s,
            None => prev_end.ok_or("a DASH Period has no start and the one before it no end")?,
        };
        let own_end = p.attr("duration").map(duration).transpose()?.map(|d| start + d);
        let next_start = periods.get(pi + 1).and_then(|n| n.attr("start")).map(duration).transpose()?;
        let end = own_end.or(next_start).or(if pi + 1 == periods.len() && !dynamic { mpd.length } else { None });
        prev_end = end;
        let pbase = base_of(p, &mpd_base)?;
        let mut sets = Vec::new();
        for a in p.all("AdaptationSet") {
            if !xlink(a)? {
                continue;
            }
            let Some(kind) = set_kind(a) else { continue };
            // trick-mode sets and unknown essential properties are left alone (ISO/IEC 23009-1 5.8.4.8)
            if a.all("EssentialProperty").next().is_some() {
                continue;
            }
            let abase = base_of(a, &pbase)?;
            let role = a.all("Role").find(|r| r.attr("schemeIdUri") == Some("urn:mpeg:dash:role:2011")).and_then(|r| r.attr("value")).unwrap_or("");
            let mut reps = Vec::new();
            for r in a.all("Representation") {
                if !xlink(r)? {
                    continue;
                }
                let rbase = base_of(r, &abase)?;
                let codecs = r.attr("codecs").or(a.attr("codecs")).unwrap_or("").to_string();
                let mime = r.attr("mimeType").or(a.attr("mimeType")).unwrap_or("").to_string();
                let fr = r.attr("frameRate").or(a.attr("frameRate")).and_then(|f| match f.split_once('/') {
                    Some((n, d)) => Some(n.trim().parse::<f64>().ok()? / d.trim().parse::<f64>().ok()?),
                    None => f.trim().parse().ok(),
                });
                let addr = addressing(&[p, a, r])?;
                reps.push(Rep {
                    id: r.attr("id").unwrap_or("").to_string(),
                    bandwidth: num(r, "bandwidth")?.unwrap_or(0),
                    width: num(r, "width")?.or(num(a, "width")?).map(|w| w.min(65_535) as u32),
                    height: num(r, "height")?.or(num(a, "height")?).map(|h| h.min(65_535) as u32),
                    frame_rate: fr.filter(|f| f.is_finite() && *f > 0.0),
                    codecs,
                    mime,
                    base: rbase,
                    addressing: addr,
                    protection: protections(&[a, r]),
                });
            }
            if !reps.is_empty() {
                sets.push(Set { kind, lang: a.attr("lang").unwrap_or("").to_string(), label: a.first("Label").map(|l| l.text.trim().to_string()).unwrap_or_default(), main: role == "main", reps });
            }
        }
        mpd.periods.push(Period { id: p.attr("id").map_or_else(|| format!("#{pi}"), str::to_string), start, end, sets });
    }
    if mpd.periods.is_empty() {
        return Err("the DASH manifest has no Period".into());
    }
    Ok(mpd)
}

/// A $Identifier$ template with its values: $RepresentationID$, $Number$, $Bandwidth$, $Time$ (each with an
/// optional %0Nd width), $$ for a dollar.
pub fn fill(template: &str, id: &str, number: u64, bandwidth: u64, time: u64) -> Result<String> {
    let mut out = String::new();
    let mut rest = template;
    while let Some(k) = rest.find('$') {
        out.push_str(&rest[..k]);
        let after = &rest[k + 1..];
        let end = after.find('$').ok_or("a DASH template has a '$' that isn't closed")?;
        let ident = &after[..end];
        let (name, fmt) = ident.split_once('%').unwrap_or((ident, ""));
        let width: usize = if fmt.is_empty() {
            0
        } else {
            let f = fmt.strip_suffix('d').ok_or("a DASH template's format is not %0Nd")?;
            f.trim_start_matches('0').parse::<usize>().unwrap_or(0).min(32)
        };
        let v = match name {
            "" => {
                out.push('$');
                rest = &after[end + 1..];
                continue;
            }
            "RepresentationID" => {
                out.push_str(id);
                rest = &after[end + 1..];
                continue;
            }
            "Number" => number,
            "Bandwidth" => bandwidth,
            "Time" => time,
            "SubNumber" => return Err("the DASH manifest addresses segments by $SubNumber$ (low-latency parts), which reelport doesn't read".into()),
            n => return Err(format!("the DASH template has ${}$, which reelport doesn't know", n.chars().take(30).collect::<String>())),
        };
        out.push_str(&format!("{v:0width$}"));
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// One segment of a representation in a Period: its number, its start on the presentation's clock (seconds), its
/// length, where it is.
#[derive(Clone, Debug, PartialEq)]
pub struct SegInfo {
    pub number: u64,
    pub start: f64,
    pub duration: f64,
    pub uri: String,
    pub range: Option<(u64, u64)>,
}

/// A sidx box's references: (offset of the segment in the file, octets, start in the sidx's timescale, duration),
/// and the timescale.
pub fn read_sidx(data: &[u8], at: u64) -> Result<Index> {
    let bad = || "the DASH index (sidx) is damaged".to_string();
    let rd = |p: usize, n: usize| -> Result<u64> { data.get(p..p + n).map(|b| b.iter().fold(0u64, |a, &x| a << 8 | x as u64)).ok_or_else(bad) };
    // the box: size, 'sidx' (other boxes before it, e.g. a styp, are skipped)
    let mut p = 0usize;
    let (size, body) = loop {
        let size = rd(p, 4)?;
        let kind = data.get(p + 4..p + 8).ok_or_else(bad)?;
        let (size, head) = if size == 1 { (rd(p + 8, 8)?, 16) } else { (size, 8) };
        if size < head as u64 {
            return Err(bad());
        }
        if kind == b"sidx" {
            break (size, p + head);
        }
        p = usize::try_from(p as u64 + size).map_err(|_| bad())?;
    };
    let box_end = (p as u64).checked_add(size).ok_or_else(bad)?;
    if box_end > data.len() as u64 {
        return Err(bad());
    }
    let version = rd(body, 1)?;
    let timescale = rd(body + 8, 4)?;
    if timescale == 0 {
        return Err("the DASH index (sidx) has a timescale of 0".into());
    }
    let (ept, first, mut q) = if version == 0 { (rd(body + 12, 4)?, rd(body + 16, 4)?, body + 20) } else { (rd(body + 12, 8)?, rd(body + 20, 8)?, body + 28) };
    let count = rd(q + 2, 2)? as usize;
    q += 4;
    let mut off = at.checked_add(box_end).and_then(|x| x.checked_add(first)).ok_or_else(bad)?;
    let mut t = ept;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let a = rd(q, 4)?;
        let d = rd(q + 4, 4)?;
        q += 12;
        if a >> 31 == 1 {
            return Err("the DASH index (sidx) points at other indexes (a hierarchical sidx), which reelport doesn't read".into());
        }
        let n = a & 0x7FFF_FFFF;
        out.push((off, n, t, d));
        off = off.checked_add(n).ok_or_else(bad)?;
        t = t.checked_add(d).ok_or_else(bad)?;
    }
    Ok((timescale, out))
}

/// The segments of representation `r` in Period `p` (all of them; live: those available at `now`, seconds on the
/// presentation's clock), and its init section. `sidx`: the index of a SegmentBase file, read already.
pub fn segments(mpd: &Mpd, p: &Period, r: &Rep, now: Option<f64>, sidx: Option<&Index>) -> Result<(Option<Map>, Vec<SegInfo>)> {
    let a = &r.addressing;
    let ts = a.timescale.max(1) as f64;
    let end = p.end;
    let shift = mpd.time_shift;
    // live: a segment is there from its end until timeShiftBufferDepth after it
    let available = |s: f64, d: f64| now.is_none_or(|n| s + d <= n + 1e-6 && shift.is_none_or(|sh| s + d >= n - sh - 1e-6));
    let in_period = |s: f64| end.is_none_or(|e| s < e - 1e-6);
    let init = |a: &Addressing| -> Result<Option<Map>> {
        Ok(match (&a.init, a.init_range) {
            (Some(i), range) if a.how == How::Template => Some(Map { uri: resolve(&r.base, &fill(i, &r.id, a.start_number, r.bandwidth, 0)?)?, range, key: None }),
            (Some(i), range) => Some(Map { uri: if i.is_empty() { r.base.clone() } else { resolve(&r.base, i)? }, range, key: None }),
            (None, Some(range)) => Some(Map { uri: r.base.clone(), range: Some(range), key: None }),
            (None, None) => None,
        })
    };
    let mut out = Vec::new();
    let push = |out: &mut Vec<SegInfo>, s: SegInfo| -> Result<()> {
        if out.len() >= MAX_SEGMENTS {
            return Err(format!("the DASH representation has more than {MAX_SEGMENTS} segments"));
        }
        out.push(s);
        Ok(())
    };
    // (number, media time, duration in timescale units) of a timeline, its repeats expanded up to the Period's end
    let expand = |tl: &[(Option<u64>, u64, i64)]| -> Result<Vec<(u64, u64, u64)>> {
        let mut v = Vec::new();
        let mut t = 0u64;
        let mut n = a.start_number;
        for (i, &(st, d, rpt)) in tl.iter().enumerate() {
            if let Some(st) = st {
                t = st;
            }
            let reps = if rpt >= 0 {
                rpt as u64 + 1
            } else {
                // -1: up to the next S's t, else the Period's end (else, live, the time now)
                let until = match tl.get(i + 1).and_then(|x| x.0) {
                    Some(nt) => nt as f64,
                    None => match end.or(now) {
                        Some(e) => (e - p.start) * ts + a.pto as f64,
                        None => return Err("a DASH SegmentTimeline repeats to an end that isn't given".into()),
                    },
                };
                ((until - t as f64) / d as f64).ceil().max(0.0) as u64
            };
            for _ in 0..reps {
                if v.len() >= MAX_SEGMENTS {
                    return Err(format!("the DASH SegmentTimeline makes more than {MAX_SEGMENTS} segments"));
                }
                v.push((n, t, d));
                t = t.checked_add(d).ok_or("a DASH SegmentTimeline runs past its clock")?;
                n += 1;
            }
        }
        Ok(v)
    };
    let place = |t: u64| p.start + (t as f64 - a.pto as f64) / ts;
    match a.how {
        How::Template => {
            let media = a.media.as_deref().ok_or("a DASH SegmentTemplate has no media template")?;
            if let Some(tl) = &a.timeline {
                for (n, t, d) in expand(tl)? {
                    let (s, dur) = (place(t), d as f64 / ts);
                    if !in_period(s) {
                        break;
                    }
                    if available(s, dur) {
                        push(&mut out, SegInfo { number: n, start: s, duration: dur, uri: resolve(&r.base, &fill(media, &r.id, n, r.bandwidth, t)?)?, range: None })?;
                    }
                }
            } else {
                let d = a.duration.filter(|&d| d > 0).ok_or("a DASH SegmentTemplate has neither a duration nor a timeline")? as f64 / ts;
                // the segments within [from, to) of the Period
                let total = match end {
                    Some(e) => ((e - p.start) / d - 1e-9).ceil().max(0.0),
                    None if now.is_some() => f64::INFINITY,
                    None => return Err("the DASH Period's length isn't given (no duration, no next Period, no mediaPresentationDuration)".into()),
                };
                let (first, last) = match now {
                    Some(n) => {
                        let last = ((n - p.start) / d + 1e-9).floor() - 1.0;
                        let first = match shift {
                            Some(sh) => ((n - sh - p.start) / d - 1e-9).ceil() - 1.0,
                            None => 0.0,
                        };
                        (first.max(0.0), last.min(total - 1.0))
                    }
                    None => (0.0, total - 1.0),
                };
                if last >= first {
                    if last - first >= MAX_SEGMENTS as f64 {
                        return Err(format!("the DASH representation has more than {MAX_SEGMENTS} segments"));
                    }
                    for k in first as u64..=last as u64 {
                        let s = p.start + k as f64 * d;
                        let dur = end.map_or(d, |e| d.min(e - s));
                        let n = a.start_number.saturating_add(k);
                        let t = a.pto.saturating_add((k as f64 * d * ts).round() as u64);
                        push(&mut out, SegInfo { number: n, start: s, duration: dur, uri: resolve(&r.base, &fill(media, &r.id, n, r.bandwidth, t)?)?, range: None })?;
                    }
                }
            }
        }
        How::List => {
            let times: Vec<(u64, f64, f64)> = match &a.timeline {
                Some(tl) => expand(tl)?.into_iter().map(|(n, t, d)| (n, place(t), d as f64 / ts)).collect(),
                None => {
                    let d = a.duration.filter(|&d| d > 0).ok_or("a DASH SegmentList has neither a duration nor a timeline")? as f64 / ts;
                    (0..a.urls.len()).map(|k| (a.start_number.saturating_add(k as u64), p.start + k as f64 * d, end.map_or(d, |e| d.min(e - p.start - k as f64 * d)))).collect()
                }
            };
            for ((n, s, dur), (m, rg)) in times.into_iter().zip(&a.urls) {
                if !in_period(s) {
                    break;
                }
                if available(s, dur) {
                    let uri = match m {
                        Some(m) => resolve(&r.base, m)?,
                        None => r.base.clone(),
                    };
                    push(&mut out, SegInfo { number: n, start: s, duration: dur, uri, range: *rg })?;
                }
            }
        }
        How::Base => {
            let (sts, refs) = sidx.ok_or("the DASH representation's index wasn't read")?;
            let sts = *sts as f64;
            for (k, &(off, n, t, d)) in refs.iter().enumerate() {
                let s = p.start + (t as f64 - a.pto as f64 * sts / ts) / sts;
                let dur = d as f64 / sts;
                if !in_period(s) {
                    break;
                }
                if available(s, dur) {
                    push(&mut out, SegInfo { number: k as u64, start: s, duration: dur, uri: r.base.clone(), range: Some((off, n)) })?;
                }
            }
        }
        How::Whole => {
            let dur = end.map_or(0.0, |e| e - p.start);
            if available(p.start, dur) {
                push(&mut out, SegInfo { number: 0, start: p.start, duration: dur, uri: r.base.clone(), range: None })?;
            }
        }
    }
    let map = match a.how {
        How::Base => {
            // the init section: Initialization's range, else what comes before the index
            let ir = a.index_range.ok_or("a DASH SegmentBase has no indexRange")?;
            Some(Map { uri: r.base.clone(), range: Some(a.init_range.unwrap_or((0, ir.0))), key: None })
        }
        How::Whole => None,
        _ => init(a)?,
    };
    Ok((map, out))
}

// ---- the representations a session reads ------------------------------------------------------------------------------
/// The codecs reelport decodes as video (a representation naming another is left out when one it plays is there).
fn video_codec_played(codecs: &str) -> bool {
    let c = codecs.trim().to_ascii_lowercase();
    c.is_empty() || ["avc1", "avc3", "hvc1", "hev1", "av01", "vp09", "vp9", "vp8"].iter().any(|p| c.starts_with(p))
}

/// What a list key names: the n-th video representation (a variant), sound set or text set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pick {
    Video(usize),
    Audio(usize),
    Text(usize),
}

const KEY_MARK: &str = "#reelport-dash-";

fn key(url: &str, p: Pick) -> String {
    match p {
        Pick::Video(i) => format!("{url}{KEY_MARK}video-{i}"),
        Pick::Audio(i) => format!("{url}{KEY_MARK}audio-{i}"),
        Pick::Text(i) => format!("{url}{KEY_MARK}text-{i}"),
    }
}

fn pick_of(k: &str) -> Option<Pick> {
    let rest = &k[k.rfind(KEY_MARK)? + KEY_MARK.len()..];
    let (kind, n) = rest.split_once('-')?;
    let n = n.parse().ok()?;
    match kind {
        "video" => Some(Pick::Video(n)),
        "audio" => Some(Pick::Audio(n)),
        "text" => Some(Pick::Text(n)),
        _ => None,
    }
}

/// A Period's playable sets of a kind, in order (protected representations left out; sets left empty dropped).
fn sets_of(p: &Period, kind: SetKind) -> Vec<Set> {
    p.sets
        .iter()
        .filter(|s| s.kind == kind)
        .map(|s| {
            let mut s = s.clone();
            s.reps.retain(|r| r.protection.is_empty());
            if kind == SetKind::Video && s.reps.iter().any(|r| video_codec_played(&r.codecs)) {
                s.reps.retain(|r| video_codec_played(&r.codecs));
            }
            if kind == SetKind::Text {
                // text in MP4 segments (stpp, wvtt) is not read: files only
                s.reps.retain(|r| !r.mime.to_ascii_lowercase().contains("mp4"));
            }
            s
        })
        .filter(|s| !s.reps.is_empty())
        .collect()
}

/// The DRM named by the representations of a kind in the first Period, when every one of them is protected.
fn refused_drm(mpd: &Mpd, kind: SetKind) -> Option<String> {
    let p = mpd.periods.first()?;
    let reps: Vec<&Rep> = p.sets.iter().filter(|s| s.kind == kind).flat_map(|s| &s.reps).collect();
    if reps.is_empty() || reps.iter().any(|r| r.protection.is_empty()) {
        return None;
    }
    let mut names: Vec<String> = Vec::new();
    for r in reps {
        for n in &r.protection {
            if !names.contains(n) {
                names.push(n.clone());
            }
        }
    }
    let list = match names.len() {
        0 | 1 => names.concat(),
        n => format!("{} and {}", names[..n - 1].join(", "), names[n - 1]),
    };
    Some(format!("the stream is protected by {list} (DRM), which reelport doesn't play"))
}

/// The representation of `pick` in Period `p`: the video set's representation with the first Period's one's id,
/// else at the same place (the last when fewer), else the nearest bandwidth; a sound or text set of the same
/// language, else at the same place.
fn rep_in(first: &Period, p: &Period, pick: Pick) -> Option<Rep> {
    let (kind, i) = match pick {
        Pick::Video(i) => (SetKind::Video, i),
        Pick::Audio(i) => (SetKind::Audio, i),
        Pick::Text(i) => (SetKind::Text, i),
    };
    let first_sets = sets_of(first, kind);
    let here = sets_of(p, kind);
    match pick {
        Pick::Video(i) => {
            let want = first_sets.first()?.reps.get(i)?;
            let set = here.first()?;
            set.reps.iter().find(|r| r.id == want.id && !want.id.is_empty()).or_else(|| set.reps.get(i)).or_else(|| set.reps.iter().min_by_key(|r| r.bandwidth.abs_diff(want.bandwidth))).cloned()
        }
        _ => {
            let want = first_sets.get(i)?;
            let same: Vec<usize> = (0..first_sets.len()).filter(|&k| first_sets[k].lang == want.lang).collect();
            let nth = same.iter().position(|&k| k == i).unwrap_or(0);
            let mine: Vec<usize> = (0..here.len()).filter(|&k| here[k].lang == want.lang).collect();
            let k = mine.get(nth).or(mine.first()).copied().or(if here.len() > i { Some(i) } else { None })?;
            // a sound or text set's representation: the one with the most bandwidth (sound is not switched)
            here[k].reps.iter().max_by_key(|r| r.bandwidth).cloned()
        }
    }
}

struct State {
    mpd: Arc<Mpd>,
    /// When the MPD was read, and from where it is read again.
    fetched: Instant,
    at: String,
    /// The server's clock less this machine's, seconds.
    offset: f64,
    /// Live: the time line's zero (seconds since 1970): the first window's start.
    origin: Option<f64>,
    /// Each Period's discontinuity number, by id (kept while it scrolls out).
    discs: HashMap<String, u64>,
    /// The sequence number of each list's first segment of each Period, by (list key, Period id).
    numbering: HashMap<(String, String), i64>,
    /// SegmentBase indexes read, by (file, range).
    sidx: HashMap<(String, (u64, u64)), Arc<Index>>,
    clock_source: String,
    errors: u64,
}

/// An open DASH manifest: the MPD and its clock, and the lists the session reads made from it.
pub struct Manifest {
    pub url: String,
    st: Mutex<State>,
}

/// Reads a manifest: (octets, where it ended after redirects, the Date header when it came from the web, when it
/// was asked and answered (seconds since 1970, this machine's clock)).
fn fetch_doc(url: &str, cancel: Option<&AtomicBool>) -> Result<(Vec<u8>, String, Option<f64>, f64)> {
    let t0 = wall_now();
    if crate::net::url_of(Path::new(url)).is_some() {
        let f = crate::net::fetch(url, None, MAX_MPD, cancel)?;
        let mid = t0 + f.seconds / 2.0;
        return Ok((f.data, f.url, f.date.as_deref().and_then(http_date), mid));
    }
    let data = std::fs::read(url).map_err(|e| format!("can't open {}: {e}", Path::new(url).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()))?;
    if data.len() > MAX_MPD {
        return Err(format!("the DASH manifest is more than {MAX_MPD} octets"));
    }
    Ok((data, url.to_string(), None, t0))
}

/// The server's clock less this machine's, from the MPD's UTCTiming (the first scheme that answers), else the Date
/// its answer carried, else 0; and what it came from.
fn sync_clock(mpd: &Mpd, base: &str, date: Option<f64>, asked_mid: f64, cancel: Option<&AtomicBool>) -> (f64, String) {
    for (scheme, value) in &mpd.utc {
        let s = scheme.to_ascii_lowercase();
        let got: Option<(f64, f64)> = if s.starts_with("urn:mpeg:dash:utc:direct:") {
            date_time(value).ok().map(|t| (t, asked_mid))
        } else if s.starts_with("urn:mpeg:dash:utc:http-iso:") || s.starts_with("urn:mpeg:dash:utc:http-xsdate:") || s.starts_with("urn:mpeg:dash:utc:http-head:") {
            value.split_whitespace().find_map(|u| {
                let u = resolve(base, u).ok()?;
                crate::net::url_of(Path::new(&u))?;
                let t0 = wall_now();
                let head = s.starts_with("urn:mpeg:dash:utc:http-head:");
                let f = crate::net::fetch(&u, head.then_some((0, 1)), 4096, cancel).ok()?;
                let mid = t0 + f.seconds / 2.0;
                let t = if head { f.date.as_deref().and_then(http_date)? } else { date_time(String::from_utf8_lossy(&f.data).trim()).ok()? };
                Some((t, mid))
            })
        } else {
            None // NTP and the like: not read
        };
        if let Some((t, mid)) = got {
            return (t - mid, format!("UTCTiming {}", scheme.rsplit(':').nth(1).unwrap_or("")));
        }
    }
    match date {
        Some(d) => (d - asked_mid, "the Date header".into()),
        None => (0.0, "this computer's clock".into()),
    }
}

impl Manifest {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Reads the MPD at `url` and sets its clock: the manifest and (the master: video representations as variants,
    /// sound and text sets as renditions).
    pub fn open(url: &str) -> Result<(Manifest, Master)> {
        let (data, at, date, mid) = fetch_doc(url, None)?;
        let mpd = parse(&String::from_utf8_lossy(&data), &at)?;
        let (offset, clock_source) = if mpd.dynamic { sync_clock(&mpd, &at, date, mid, None) } else { (0.0, String::new()) };
        let man = Manifest {
            url: url.to_string(),
            st: Mutex::new(State {
                mpd: Arc::new(mpd),
                fetched: Instant::now(),
                at,
                offset,
                origin: None,
                discs: HashMap::new(),
                numbering: HashMap::new(),
                sidx: HashMap::new(),
                clock_source,
                errors: 0,
            }),
        };
        let master = man.master()?;
        Ok((man, master))
    }

    /// The variants (the first Period's video representations, in their order) and renditions (its sound and text
    /// sets) as an HLS master would give them, with list keys for addresses.
    fn master(&self) -> Result<Master> {
        let mpd = self.lock().mpd.clone();
        let first = &mpd.periods[0];
        let video = sets_of(first, SetKind::Video);
        let audio = sets_of(first, SetKind::Audio);
        let text = sets_of(first, SetKind::Text);
        let mut m = Master::default();
        let audio_group = (!audio.is_empty()).then(|| "dash-audio".to_string());
        let text_group = (!text.is_empty()).then(|| "dash-text".to_string());
        if let Some(v) = video.first() {
            for (i, r) in v.reps.iter().enumerate() {
                m.variants.push(Variant {
                    uri: key(&self.url, Pick::Video(i)),
                    bandwidth: r.bandwidth.max(1),
                    average: None,
                    resolution: r.width.zip(r.height),
                    frame_rate: r.frame_rate,
                    codecs: r.codecs.clone(),
                    audio: audio_group.clone(),
                    subtitles: text_group.clone(),
                });
            }
        } else if let Some(e) = refused_drm(&mpd, SetKind::Video) {
            return Err(e);
        }
        let main_audio = audio.iter().position(|s| s.main).unwrap_or(0);
        for (i, s) in audio.iter().enumerate() {
            let r = s.reps.iter().max_by_key(|r| r.bandwidth).ok_or("a DASH sound set without representations")?;
            m.renditions.push(Rendition {
                kind: Kind::Audio,
                group: "dash-audio".into(),
                name: if s.label.is_empty() { s.lang.clone() } else { s.label.clone() },
                language: s.lang.clone(),
                default: i == main_audio,
                autoselect: true,
                forced: false,
                uri: Some(key(&self.url, Pick::Audio(i))),
                channels: String::new(),
                codecs: r.codecs.clone(),
            });
        }
        if m.variants.is_empty() {
            // sound only: the sound sets' first representations are the variants (as an HLS audio-only variant)
            if let Some(e) = refused_drm(&mpd, SetKind::Audio) {
                return Err(e);
            }
            let s = audio.first().ok_or("the DASH manifest has no video or sound representation reelport plays")?;
            let r = s.reps.iter().max_by_key(|r| r.bandwidth).ok_or("a DASH sound set without representations")?;
            let codecs = if r.codecs.is_empty() { "mp4a".to_string() } else { r.codecs.clone() };
            m.variants.push(Variant { uri: key(&self.url, Pick::Audio(0)), bandwidth: r.bandwidth.max(1), codecs, ..Default::default() });
            m.renditions.clear();
        }
        for (i, s) in text.iter().enumerate() {
            m.renditions.push(Rendition {
                kind: Kind::Subtitles,
                group: "dash-text".into(),
                name: if s.label.is_empty() { s.lang.clone() } else { s.label.clone() },
                language: s.lang.clone(),
                default: false,
                autoselect: false,
                forced: false,
                uri: Some(key(&self.url, Pick::Text(i))),
                channels: String::new(),
                codecs: s.reps[0].codecs.clone(),
            });
        }
        Ok(m)
    }

    /// The server's time now on the presentation's clock (seconds since availabilityStartTime).
    fn now(st: &State) -> Option<f64> {
        let ast = st.mpd.ast?;
        st.mpd.dynamic.then(|| wall_now() + st.offset - ast)
    }

    /// Reads the MPD again when a live one's minimumUpdatePeriod has passed (an error keeps the one there).
    fn refresh(&self, cancel: Option<&AtomicBool>) {
        let (due, at) = {
            let st = self.lock();
            let mup = st.mpd.min_update.map(|m| m.max(MIN_UPDATE));
            (st.mpd.dynamic && mup.is_some_and(|m| st.fetched.elapsed().as_secs_f64() >= m), st.mpd.location.clone().unwrap_or_else(|| st.at.clone()))
        };
        if !due {
            return;
        }
        let got = fetch_doc(&at, cancel).and_then(|(data, at2, _, _)| parse(&String::from_utf8_lossy(&data), &at2).map(|m| (m, at2)));
        let mut st = self.lock();
        st.fetched = Instant::now();
        match got {
            Ok((m, at2)) => {
                st.mpd = Arc::new(m);
                st.at = at2;
            }
            Err(_) => st.errors += 1,
        }
    }

    /// The media list of a list key, as the session uses an HLS media playlist: every segment of every Period (live:
    /// those available now), each Period a discontinuity, times on the time line.
    pub fn media(&self, list: &str, cancel: Option<&AtomicBool>) -> Result<Media> {
        let pick = pick_of(list).ok_or("not a list of this DASH manifest")?;
        self.refresh(cancel);
        let (mpd, now) = {
            let st = self.lock();
            (st.mpd.clone(), Self::now(&st))
        };
        let first = mpd.periods.first().ok_or("the DASH manifest has no Period")?;
        // each Period's representation and segments (a SegmentBase's index read first)
        let mut per: Vec<(usize, Option<Map>, Vec<SegInfo>)> = Vec::new();
        for (pi, p) in mpd.periods.iter().enumerate() {
            if now.is_some_and(|n| p.start > n) {
                break; // a Period still to come
            }
            let Some(r) = rep_in(first, p, pick) else { continue };
            let sidx = if r.addressing.how == How::Base {
                Some(self.index(&r, cancel)?)
            } else {
                None
            };
            let (map, segs) = segments(&mpd, p, &r, now, sidx.as_deref())?;
            per.push((pi, map, segs));
        }
        let mut st = self.lock();
        // the time line's zero: 0 on demand; live, where the first window starts (kept)
        if mpd.dynamic && st.origin.is_none() {
            let first_start = per.iter().find_map(|(_, _, s)| s.first()).map(|s| s.start);
            if let (Some(s), Some(ast)) = (first_start, mpd.ast) {
                st.origin = Some(ast + s);
            }
        }
        let zero = match (mpd.dynamic, st.origin, mpd.ast) {
            (true, Some(o), Some(ast)) => o - ast,
            _ => 0.0,
        };
        let mut media = Media { target: 0.0, ended: !mpd.dynamic, vod: !mpd.dynamic, delay: mpd.delay.filter(|d| d.is_finite() && *d > 0.0), ..Default::default() };
        // sequence numbers: each Period's first segment continues the one before's (kept per Period, so they stay
        // as Periods scroll out of a live window)
        let mut next: Option<i64> = None;
        for (pi, map, segs) in &per {
            let p = &mpd.periods[*pi];
            let n_disc = st.discs.len() as u64;
            let disc = *st.discs.entry(p.id.clone()).or_insert(n_disc);
            let Some(f) = segs.first() else { continue };
            let k = (list.to_string(), p.id.clone());
            let shift = match st.numbering.get(&k) {
                Some(&s) => s,
                None => {
                    let s = match next {
                        Some(nx) => nx - f.number as i64,
                        None => 0,
                    };
                    st.numbering.insert(k, s);
                    s
                }
            };
            for s in segs {
                let msn = u64::try_from(s.number as i64 + shift).map_err(|_| "the DASH segment numbers run below 0")?;
                if let Some(last) = media.segments.last() {
                    if msn != last.msn + 1 {
                        return Err("the DASH segment numbers don't follow on from Period to Period".into());
                    }
                }
                media.target = media.target.max(s.duration);
                media.segments.push(Segment { msn, uri: s.uri.clone(), duration: s.duration.max(0.0), range: s.range, key: None, map: map.clone(), disc, gap: false, at: Some(s.start - zero) });
            }
            next = media.segments.last().map(|s| s.msn as i64 + 1);
        }
        drop(st);
        media.first_msn = media.segments.first().map_or(0, |s| s.msn);
        if media.target <= 0.0 {
            media.target = 2.0;
        }
        if mpd.dynamic {
            // read again when this list's next segment comes due (the MPD itself when its update period has passed)
            let st = self.lock();
            let now = Self::now(&st).unwrap_or(0.0);
            let next_end = media.segments.last().and_then(|s| s.at).map(|a| a + zero + media.target).unwrap_or(now + media.target / 2.0);
            let mut wait = (next_end - now).clamp(0.05, media.target.max(0.5));
            if let Some(m) = st.mpd.min_update {
                wait = wait.min((m.max(MIN_UPDATE) - st.fetched.elapsed().as_secs_f64()).max(0.05));
            }
            media.refresh = Some(wait);
        }
        Ok(media)
    }

    /// A SegmentBase file's index (its sidx, read by indexRange), read once.
    fn index(&self, r: &Rep, cancel: Option<&AtomicBool>) -> Result<Arc<Index>> {
        let ir = r.addressing.index_range.ok_or("a DASH SegmentBase has no indexRange")?;
        if ir.1 > MAX_INDEX {
            return Err(format!("the DASH index (sidx) is more than {MAX_INDEX} octets"));
        }
        let k = (r.base.clone(), ir);
        if let Some(x) = self.lock().sidx.get(&k) {
            return Ok(x.clone());
        }
        let (data, _, _) = hls::load(&r.base, Some(ir), MAX_INDEX as usize, cancel)?;
        let x = Arc::new(read_sidx(&data, ir.0)?);
        self.lock().sidx.insert(k, x.clone());
        Ok(x)
    }

    pub fn dynamic(&self) -> bool {
        self.lock().mpd.dynamic
    }

    /// Where the clock came from (live), for the stats.
    pub fn clock_source(&self) -> String {
        self.lock().clock_source.clone()
    }

    /// The server's clock less this machine's (seconds).
    pub fn clock_offset(&self) -> f64 {
        self.lock().offset
    }

    /// Live: the presentation time (seconds since availabilityStartTime) of the time line's zero.
    pub fn zero(&self) -> Option<f64> {
        let st = self.lock();
        Some(st.origin? - st.mpd.ast?)
    }

    /// A subtitle list's cue shift: text files carry the Period's times from its start (seconds on the time line).
    pub fn text_list(list: &str) -> bool {
        matches!(pick_of(list), Some(Pick::Text(_)))
    }

    /// What the manifest holds, for the probe's note.
    pub fn periods(&self) -> usize {
        self.lock().mpd.periods.len()
    }
}
