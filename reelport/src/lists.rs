//! Lists of addresses that stations and sites hand out instead of the stream: PLS (`[playlist]`, FileN/TitleN/LengthN),
//! ASX (Windows Media's XML: `<entry>` with `<title>`, `<author>` and one or more `<ref href>`, any letter case; the
//! `[Reference]` form with RefN= lines; and the ".asx" that is only addresses, one a line), XSPF (`<track>` with
//! `<location>`, `<title>`, `<creator>`, `<duration>`), and M3U of radio addresses (#EXTINF titles). Read from a
//! file or from an address (net.rs, WinHTTP); an entry that is itself a list (by its name) is read in its place, at
//! most MAX_DEPTH lists deep, so a list that names itself stops there. XML goes through xml.rs (no DOCTYPE, no
//! entities but the predefined ones, limits on everything), so an XML bomb is refused at once. Relative entries are
//! joined to the list's own address or folder. Addresses other than http, https, udp, rtsp and local files (mms://,
//! ...) are left out and counted.
//!
//! IPTV lists (extended M3U, `m3u_plus`): each #EXTINF's attributes (`tvg-id`, `tvg-name`, `tvg-logo`, `tvg-chno`,
//! `group-title`; values in double or single quotes or bare) and the title after the first comma outside a quoted
//! value; `#EXTGRP:` names the group of the entries after it (an entry's own group-title wins); the `#EXTM3U` line's
//! attributes (`x-tvg-url`, `url-tvg`, `tvg-shift`, ...) are the list's. Logos and guides are kept as text and never
//! fetched (they are on hosts the list names, not the stream's). Player option lines (`#EXTVLCOPT`, `#KODIPROP`,
//! `#EXTHTTP`: user agents, referrers, proxies, DRM keys) are ignored and counted; catch-up and time-shift
//! attributes are ignored. A list read from the web keeps network entries only: file, drive and share entries are
//! left out and counted (a share would have Windows connect to that host with the user's sign-in).

pub type Result<T> = std::result::Result<T, String>;

/// The largest list read: a 100,000-channel IPTV list with logos and groups is about 30 MB.
const MAX_LIST: usize = 64 << 20;
/// The most entries kept (Latheport's playlist holds as many): twice the 50,000 channels of the largest provider lists
/// measured, at about 300 octets an entry in memory (30 MB).
pub const MAX_ENTRIES: usize = 100_000;
/// Lists inside lists, this deep at most (as Latheport's playlists).
pub const MAX_DEPTH: usize = 8;
/// The names a list goes by (an address or a file ending so is read as a list).
pub const EXTENSIONS: [&str; 6] = [".pls", ".asx", ".wax", ".wvx", ".xspf", ".m3u"];

/// One entry: where it is, its title and creator (empty when the list gives none), its length in seconds (-1: not
/// given; a station's is -1).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Entry {
    pub url: String,
    pub title: String,
    pub creator: String,
    pub length: f64,
    /// IPTV (M3U #EXTINF attributes; empty when not given): tvg-id, tvg-name, tvg-logo (an address kept as text,
    /// never fetched), tvg-chno, and the group (group-title, else the #EXTGRP before it).
    pub tvg_id: String,
    pub tvg_name: String,
    pub logo: String,
    pub chno: String,
    pub group: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct List {
    /// "PLS", "ASX", "XSPF" or "M3U".
    pub kind: &'static str,
    pub title: String,
    pub entries: Vec<Entry>,
    /// Entries left out: addresses reelport doesn't read, empty ones.
    pub skipped: usize,
    /// A list inside was not read: MAX_DEPTH lists deep already.
    pub depth_limited: bool,
    /// The #EXTM3U line's attributes as written (x-tvg-url, url-tvg, tvg-shift, ...): kept, never fetched.
    pub attributes: Vec<(String, String)>,
    /// Player option lines ignored (#EXTVLCOPT, #KODIPROP, #EXTHTTP).
    pub options_ignored: usize,
    /// Entries of a list from the web that name a local file, a drive or a share: left out (also in `skipped`).
    pub local_left_out: usize,
}

/// Whether a Content-Type is one lists come as (video/x-ms-asf is also ASF media: its octets decide).
pub fn is_list_type(ty: &str) -> bool {
    // HLS's types too: IPTV lists come as those (their first octets tell an HLS playlist from a list)
    kind_of_type(ty).is_some() || matches!(ty, "video/x-ms-asf" | "application/x-mpegurl" | "application/vnd.apple.mpegurl")
}

/// The list a Content-Type names for certain.
pub fn kind_of_type(ty: &str) -> Option<&'static str> {
    Some(match ty {
        "audio/x-scpls" | "audio/scpls" | "application/pls+xml" | "application/pls" => "PLS",
        "video/x-ms-asx" | "audio/x-ms-wax" | "video/x-ms-wvx" | "video/x-ms-wmx" => "ASX",
        "application/xspf+xml" => "XSPF",
        "audio/x-mpegurl" | "audio/mpegurl" => "M3U",
        _ => return None,
    })
}

/// Whether a path or address is named as a list.
pub fn is_list_name(path: &str) -> bool {
    let main = path.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
    EXTENSIONS.iter().any(|e| main.ends_with(e))
}

/// The text of a list: UTF-16 with its BOM, UTF-8 (a BOM taken off), else Latin-1.
fn text_of(data: &[u8]) -> String {
    for (bom, le) in [(b"\xFF\xFE", true), (b"\xFE\xFF", false)] {
        if let Some(d) = data.strip_prefix(bom) {
            let units = d.as_chunks::<2>().0.iter().map(|&c| if le { u16::from_le_bytes(c) } else { u16::from_be_bytes(c) });
            return char::decode_utf16(units).map(|c| c.unwrap_or('\u{FFFD}')).collect();
        }
    }
    let d = data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(data);
    match std::str::from_utf8(d) {
        Ok(s) => s.to_string(),
        Err(_) => d.iter().map(|&b| b as char).collect(),
    }
}

/// Whether an HLS tag (#EXT-X-...) comes before the first entry: an HLS playlist (its target duration, or a
/// variant's #EXT-X-STREAM-INF, always comes first). One further down an IPTV list is a comment there.
fn hls_tags_first(text: &str) -> bool {
    for line in text.split(['\n', '\r']) {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        if !l.starts_with('#') {
            return false;
        }
        if l.get(..7).is_some_and(|t| t.eq_ignore_ascii_case("#EXT-X-")) {
            return true;
        }
    }
    false
}

fn is_address(s: &str) -> bool {
    let l = s.trim().to_ascii_lowercase();
    l.starts_with("http://") || l.starts_with("https://")
}

/// What kind of list the first octets are (None: not one reelport reads; an HLS playlist is not a list of these).
pub fn sniff(data: &[u8]) -> Option<&'static str> {
    let text = text_of(&data[..data.len().min(4096)]);
    let t = text.trim_start();
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("[playlist]") {
        return Some("PLS");
    }
    if lower.starts_with("[reference]") {
        return Some("ASX");
    }
    if lower.starts_with('<') {
        if lower.contains("<asx") {
            return Some("ASX");
        }
        if lower.contains("<playlist") && lower.contains("xspf.org/ns") {
            return Some("XSPF");
        }
        return None;
    }
    if lower.starts_with("#extm3u") {
        return (!hls_tags_first(t)).then_some("M3U");
    }
    // only addresses, one a line (comments allowed): a plain list
    let lines: Vec<&str> = t.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).collect();
    (!lines.is_empty() && lines.len() < 10_000 && lines.iter().all(|l| is_address(l))).then_some("M3U")
}

/// Where an entry points from a list at `base` (an address or a local file's path).
fn join(base: &str, uri: &str) -> Result<String> {
    let web = |s: &str| crate::net::is_url(std::path::Path::new(s));
    if !web(base) && !web(uri) && (uri.contains('#') || uri.starts_with("\\\\?\\")) {
        // a file's own name: "#" is part of it ("Track #1.mp3"), and so is the "\\?\" of a long path. Only an address
        // has a query and a fragment to leave out.
        let folder = std::path::Path::new(base).parent().unwrap_or(std::path::Path::new(""));
        let mut out = std::path::PathBuf::new();
        for c in folder.join(crate::elsewhere::slashes(uri)).components() {
            match c {
                std::path::Component::ParentDir => {
                    out.pop();
                }
                std::path::Component::CurDir => {}
                c => out.push(c),
            }
        }
        return Ok(out.to_string_lossy().into_owned());
    }
    crate::hls::join(base, uri).map_err(|e| e.replace("the HLS playlist", "the list"))
}

/// Whether an entry names a local file, a drive or a share (file:, "C:\...", "C:/...", "\\server\share").
fn is_local_form(u: &str) -> bool {
    let b = u.as_bytes();
    u.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("file:")) || u.starts_with("\\\\") || (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'))
}

fn entry(base: &str, url: &str, title: &str, creator: &str, length: f64, out: &mut List) {
    push(base, url, Entry { title: title.trim().to_string(), creator: creator.trim().to_string(), length, ..Default::default() }, out);
}

/// Puts an entry's address (joined to the list's) and its data in the list, or counts it left out.
fn push(base: &str, url: &str, mut e: Entry, out: &mut List) {
    let u = url.trim();
    let lower = u.to_ascii_lowercase();
    if crate::net::is_url(std::path::Path::new(base)) && is_local_form(u) {
        // a list from the web names network entries only
        out.skipped += 1;
        out.local_left_out += 1;
        return;
    }
    if lower.starts_with("udp://") || lower.starts_with("rtsp://") || lower.starts_with("rtsps://") {
        // udp: played by reelport's MPEG-TS reader (multicast groups are refused when opened, by name); rtsp: a
        // camera's stream (rtsps is refused when opened, by name)
        if out.entries.len() < MAX_ENTRIES {
            e.url = u.to_string();
            out.entries.push(e);
        }
        return;
    }
    if u.is_empty() || (lower.contains("://") && !lower.starts_with("http://") && !lower.starts_with("https://") && !lower.starts_with("file://")) {
        out.skipped += 1;
        return;
    }
    let u = if let Some(rest) = lower.strip_prefix("file:///").map(|_| &u[8..]) {
        // (the path's own first / counts, but on Windows, where a drive follows it)
        let rest = if cfg!(windows) || is_local_form(rest) { rest } else { &u[7..] };
        crate::elsewhere::slashes(&percent_decode(rest))
    } else if lower.starts_with("file://") {
        // file://server/share/...: the share \\server\share\...
        crate::elsewhere::slashes(&format!("//{}", percent_decode(&u[7..])))
    } else if out.kind == "XSPF"
        && !is_address(base)
        && !is_address(u)
        && !is_local_form(u)
        && !u.starts_with("//")
        && u.contains('%')
    {
        // XSPF locations are URIs; a relative one beside a local playlist names a local file
        let decoded = percent_decode(u);
        if decoded.contains("://") || decoded.contains('\0') {
            out.skipped += 1;
            return;
        }
        decoded
    } else {
        u.to_string()
    };
    match join(base, &u) {
        Ok(url) if out.entries.len() < MAX_ENTRIES => {
            e.url = url;
            out.entries.push(e);
        }
        _ => out.skipped += 1,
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

/// Reads one list's text (no list inside it read): `base` is where it is (relative entries are joined to it).
pub fn parse(data: &[u8], base: &str) -> Result<List> {
    #[cfg(test)]
    if data.starts_with(b"[playlist]\nPLANTED PANIC") {
        panic!("planted panic (the list mutation loop's control)");
    }
    let text = text_of(data);
    let kind = sniff(data).or_else(|| {
        let l = base.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
        if l.ends_with(".pls") {
            Some("PLS")
        } else if l.ends_with(".asx") || l.ends_with(".wax") || l.ends_with(".wvx") {
            Some("ASX")
        } else if l.ends_with(".xspf") {
            Some("XSPF")
        } else if l.ends_with(".m3u") {
            Some("M3U")
        } else {
            None
        }
    });
    let list = match kind {
        Some("PLS") => pls(&text, base)?,
        Some("ASX") => asx(&text, base)?,
        Some("XSPF") => xspf(&text, base)?,
        Some("M3U") => m3u(&text, base)?,
        _ => return Err("not a playlist reelport reads (PLS, ASX, XSPF or M3U)".into()),
    };
    if list.entries.is_empty() {
        return Err(format!("the {} playlist has no entries reelport plays{}", list.kind, if list.skipped > 0 { format!(" ({} left out)", list.skipped) } else { String::new() }));
    }
    Ok(list)
}

fn pls(text: &str, base: &str) -> Result<List> {
    let mut out = List { kind: "PLS", ..Default::default() };
    let mut in_section = false;
    let mut seen_section = false;
    // FileN, TitleN, LengthN by N
    let mut rows: std::collections::BTreeMap<u32, (String, String, f64)> = Default::default();
    for line in text.lines() {
        let l = line.trim();
        if l.starts_with('[') {
            in_section = l.eq_ignore_ascii_case("[playlist]");
            seen_section |= in_section;
            continue;
        }
        if !in_section {
            continue;
        }
        let Some((k, v)) = l.split_once('=') else { continue };
        let k = k.trim().to_ascii_lowercase();
        let num = |p: &str| k.strip_prefix(p).and_then(|n| n.parse::<u32>().ok());
        if let Some(n) = num("file") {
            rows.entry(n).or_insert_with(|| (String::new(), String::new(), -1.0)).0 = v.trim().to_string();
        } else if let Some(n) = num("title") {
            rows.entry(n).or_insert_with(|| (String::new(), String::new(), -1.0)).1 = v.trim().to_string();
        } else if let Some(n) = num("length") {
            rows.entry(n).or_insert_with(|| (String::new(), String::new(), -1.0)).2 = v.trim().parse().unwrap_or(-1.0);
        }
        if rows.len() > MAX_ENTRIES * 2 {
            break;
        }
    }
    if !seen_section {
        return Err("not a PLS playlist: it has no [playlist] section".into());
    }
    for (_, (url, title, length)) in rows {
        entry(base, &url, &title, "", length, &mut out);
    }
    Ok(out)
}

/// An attribute by its name in any letter case.
fn attr_ci<'a>(e: &'a crate::xml::Element, name: &str) -> Option<&'a str> {
    e.attrs.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
}

fn child_ci<'a>(e: &'a crate::xml::Element, name: &'a str) -> impl Iterator<Item = &'a crate::xml::Element> + 'a {
    e.children.iter().filter(move |c| c.name().eq_ignore_ascii_case(name))
}

fn text_ci(e: &crate::xml::Element, name: &str) -> String {
    child_ci(e, name).next().map(|c| c.text.trim().to_string()).unwrap_or_default()
}

fn xml_of(text: &str, what: &str) -> Result<crate::xml::Element> {
    crate::xml::parse(text).map_err(|e| format!("not a well-formed {what} playlist: {}", e.replace("the DASH manifest", &format!("the {what} playlist"))))
}

fn asx(text: &str, base: &str) -> Result<List> {
    let mut out = List { kind: "ASX", ..Default::default() };
    let t = text.trim_start();
    if t.to_ascii_lowercase().starts_with("[reference]") {
        // the reference form: RefN=address lines
        let mut rows: std::collections::BTreeMap<u32, String> = Default::default();
        for line in t.lines() {
            let Some((k, v)) = line.trim().split_once('=') else { continue };
            if let Some(n) = k.trim().to_ascii_lowercase().strip_prefix("ref").and_then(|n| n.parse::<u32>().ok()) {
                rows.insert(n, v.trim().to_string());
            }
        }
        for (_, u) in rows {
            entry(base, &u, "", "", -1.0, &mut out);
        }
        return Ok(out);
    }
    if !t.starts_with('<') {
        // an .asx that is only addresses
        for l in t.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
            entry(base, l, "", "", -1.0, &mut out);
        }
        return Ok(out);
    }
    let root = xml_of(t, "ASX")?;
    if !root.name().eq_ignore_ascii_case("asx") {
        return Err(format!("not an ASX playlist: its root is <{}>", root.qname));
    }
    out.title = text_ci(&root, "title");
    for e in root.children.iter() {
        let name = e.name().to_ascii_lowercase();
        if name == "entry" {
            let (title, author) = (text_ci(e, "title"), text_ci(e, "author"));
            let length = child_ci(e, "duration").next().and_then(|d| attr_ci(d, "value")).and_then(clock_seconds).unwrap_or(-1.0);
            let mut refs = 0;
            for r in child_ci(e, "ref") {
                if let Some(h) = attr_ci(r, "href") {
                    entry(base, h, &title, &author, length, &mut out);
                    refs += 1;
                }
            }
            if refs == 0 {
                out.skipped += 1;
            }
        } else if name == "entryref" || name == "ref" {
            if let Some(h) = attr_ci(e, "href") {
                entry(base, h, "", "", -1.0, &mut out);
            }
        }
    }
    Ok(out)
}

/// "hh:mm:ss.fff", "mm:ss" or seconds.
fn clock_seconds(v: &str) -> Option<f64> {
    v.trim().split(':').try_fold(0.0, |acc, p| p.trim().parse::<f64>().ok().map(|x| acc * 60.0 + x))
}

fn xspf(text: &str, base: &str) -> Result<List> {
    let mut out = List { kind: "XSPF", ..Default::default() };
    let root = xml_of(text.trim_start(), "XSPF")?;
    if root.name() != "playlist" {
        return Err(format!("not an XSPF playlist: its root is <{}>", root.qname));
    }
    out.title = text_ci(&root, "title");
    for tl in child_ci(&root, "trackList") {
        for tr in child_ci(tl, "track") {
            let loc = text_ci(tr, "location");
            let length = child_ci(tr, "duration").next().and_then(|d| d.text.trim().parse::<f64>().ok()).map_or(-1.0, |ms| ms / 1000.0);
            entry(base, &loc, &text_ci(tr, "title"), &text_ci(tr, "creator"), length, &mut out);
        }
    }
    Ok(out)
}

fn m3u(text: &str, base: &str) -> Result<List> {
    #[cfg(test)]
    if text.starts_with("#EXTM3U PLANTED PANIC") {
        panic!("planted panic (the IPTV mutation loop's control)");
    }
    let mut out = List { kind: "M3U", ..Default::default() };
    if hls_tags_first(text) {
        return Err("an HLS playlist is one stream, not a list of addresses: it is opened as a stream".into());
    }
    let mut pending: Option<Entry> = None;
    // #EXTGRP: the group of the entries after it (until the next one)
    let mut extgrp = String::new();
    let mut first = true;
    // lines end in LF, CRLF or a lone CR
    for line in text.split(['\n', '\r']) {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        if std::mem::take(&mut first) && l.get(..7).is_some_and(|h| h.eq_ignore_ascii_case("#EXTM3U")) {
            out.attributes = m3u_attributes(&l[7..]).0;
            continue;
        }
        let upper = l.get(..10).unwrap_or(l).to_ascii_uppercase();
        if upper.starts_with("#EXTINF:") {
            pending = Some(extinf(&l[8..]));
            continue;
        }
        if upper.starts_with("#EXTGRP:") {
            extgrp = l[8..].trim().to_string();
            continue;
        }
        if upper.starts_with("#EXTVLCOPT") || upper.starts_with("#KODIPROP") || upper.starts_with("#EXTHTTP") {
            out.options_ignored += 1;
            continue;
        }
        if l.starts_with('#') {
            continue;
        }
        let mut e = pending.take().unwrap_or(Entry { length: -1.0, ..Default::default() });
        if e.group.is_empty() {
            e.group.clone_from(&extgrp);
        }
        push(base, l, e, &mut out);
        if out.entries.len() >= MAX_ENTRIES {
            break;
        }
    }
    Ok(out)
}

/// An #EXTINF line after its colon: the length, the attributes (the IPTV ones kept) and the title, which follows the
/// first comma outside a quoted value (a value may hold commas).
fn extinf(info: &str) -> Entry {
    let (attrs, rest) = m3u_attributes(info);
    let title = rest.map_or("", |r| r.trim());
    // the length: the number before the attributes
    let lead = info.trim_start();
    let num_end = lead.find(|c: char| !(c.is_ascii_digit() || matches!(c, '-' | '+' | '.'))).unwrap_or(lead.len());
    let length = lead[..num_end].parse::<f64>().ok().filter(|v| v.is_finite()).unwrap_or(-1.0);
    let mut e = Entry { title: title.to_string(), length, ..Default::default() };
    for (k, v) in attrs {
        let slot = match k.as_str() {
            "tvg-id" => &mut e.tvg_id,
            "tvg-name" => &mut e.tvg_name,
            "tvg-logo" => &mut e.logo,
            "tvg-chno" => &mut e.chno,
            "group-title" => &mut e.group,
            // catchup, catchup-days, catchup-source, timeshift, user-agent, http-referrer, ...: ignored
            _ => continue,
        };
        if slot.is_empty() {
            *slot = v.trim().to_string();
        }
    }
    e
}

/// key=value attributes up to the first comma outside a quoted value: [(key in lower case, value)], and what follows
/// that comma (None: no such comma). A value is "double quoted", 'single quoted' or bare (to a space or a comma); a
/// quote opens a value only right after its "=", so an apostrophe elsewhere is a letter. A value whose quote never
/// closes runs to the end of the line.
fn m3u_attributes(s: &str) -> (Vec<(String, String)>, Option<&str>) {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    // a token's start: where a key may begin
    let mut tok = 0;
    while i < b.len() {
        match b[i] {
            b',' => return (out, Some(&s[i + 1..])),
            b' ' | b'\t' => {
                i += 1;
                tok = i;
            }
            b'=' => {
                let key = s[tok..i].trim().to_ascii_lowercase();
                i += 1;
                let (val, next) = match b.get(i) {
                    Some(&q) if q == b'"' || q == b'\'' => match b[i + 1..].iter().position(|&c| c == q) {
                        Some(n) => (&s[i + 1..i + 1 + n], i + 2 + n),
                        None => (&s[i + 1..], b.len()),
                    },
                    _ => {
                        let n = b[i..].iter().position(|&c| matches!(c, b' ' | b'\t' | b',')).unwrap_or(b.len() - i);
                        (&s[i..i + n], i + n)
                    }
                };
                if !key.is_empty() && out.len() < 64 {
                    out.push((key, val.to_string()));
                }
                i = next;
                tok = i;
            }
            _ => i += 1,
        }
    }
    (out, None)
}

/// Reads the list at `path` (a file or an address) and the lists named in it, in place, MAX_DEPTH deep at most.
pub fn read(path: &str) -> Result<List> {
    let mut list = read_at(path, 0)?;
    if list.entries.is_empty() {
        return Err(if list.depth_limited {
            format!("the {} playlist holds only lists inside lists {MAX_DEPTH} deep (or itself)", list.kind)
        } else {
            format!("the {} playlist has no entries reelport plays", list.kind)
        });
    }
    list.entries.truncate(MAX_ENTRIES);
    Ok(list)
}

fn read_at(path: &str, depth: usize) -> Result<List> {
    if let Some((data, at)) = crate::hls::take_list(path) {
        return read_from(&data, &at, depth);
    }
    let main = path.split(['?', '#']).next().unwrap_or("").to_ascii_lowercase();
    // a .m3u8 is a playlist (an HLS one is refused below): never an endless stream, so read whole at once
    if crate::net::is_url(std::path::Path::new(path)) && !is_list_name(path) && !main.ends_with(".m3u8") {
        // an address not named as a list: its first octets first (a radio stream never ends, so it is never read
        // whole); a list longer than those is read whole below
        if let Ok(f) = crate::net::fetch(path, Some((0, 4096)), 4096, None) {
            if sniff(&f.data).is_none() {
                return Err("not a playlist reelport reads (PLS, ASX, XSPF or M3U)".into());
            }
            if f.data.len() < 4096 {
                // shorter than the octets asked for: that was the whole list (not asked for twice)
                return read_from(&f.data, &f.url, depth);
            }
        }
    }
    let (data, at, _) = crate::hls::load(path, None, MAX_LIST, None).map_err(|e| if e.contains("more than") { format!("the list is larger than {MAX_LIST} octets") } else { e })?;
    read_from(&data, &at, depth)
}

/// The list in `data` (from `at`), with the lists named in it read in place.
fn read_from(data: &[u8], at: &str, depth: usize) -> Result<List> {
    let mut list = parse(data, at)?;
    let mut entries = Vec::new();
    for e in std::mem::take(&mut list.entries) {
        if !is_list_name(&e.url) {
            entries.push(e);
            continue;
        }
        if depth + 1 >= MAX_DEPTH {
            list.depth_limited = true;
            continue;
        }
        match read_at(&e.url, depth + 1) {
            Ok(inner) => {
                list.depth_limited |= inner.depth_limited;
                list.skipped += inner.skipped;
                list.options_ignored += inner.options_ignored;
                list.local_left_out += inner.local_left_out;
                entries.extend(inner.entries);
            }
            // a list inside that can't be read: kept as an entry (opening it says why)
            Err(_) => entries.push(e),
        }
        if entries.len() >= MAX_ENTRIES {
            break;
        }
    }
    list.entries = entries;
    Ok(list)
}

impl List {
    /// rp_read_list's JSON. The IPTV members (an entry's tvg_id, tvg_name, logo, chno, group; the list's attributes,
    /// options_ignored, local_left_out) are there only when given.
    pub fn json(&self) -> String {
        use crate::json_str as s;
        use std::fmt::Write;
        let mut out = String::with_capacity(64 + self.entries.len() * 160);
        let _ = write!(out, "{{\"kind\":{},\"title\":{},\"entries\":[", s(self.kind), s(&self.title));
        for (i, e) in self.entries.iter().enumerate() {
            let _ = write!(
                out,
                "{}{{\"url\":{},\"title\":{},\"creator\":{},\"length\":{}",
                if i > 0 { "," } else { "" },
                s(&e.url),
                s(&e.title),
                s(&e.creator),
                if e.length.is_finite() { format!("{}", e.length) } else { "-1".into() }
            );
            for (k, v) in [("tvg_id", &e.tvg_id), ("tvg_name", &e.tvg_name), ("logo", &e.logo), ("chno", &e.chno), ("group", &e.group)] {
                if !v.is_empty() {
                    let _ = write!(out, ",\"{k}\":{}", s(v));
                }
            }
            out.push('}');
        }
        let _ = write!(out, "],\"skipped\":{},\"depth_limited\":{}", self.skipped, self.depth_limited);
        if !self.attributes.is_empty() {
            let a: Vec<String> = self.attributes.iter().map(|(k, v)| format!("[{},{}]", s(k), s(v))).collect();
            let _ = write!(out, ",\"attributes\":[{}]", a.join(","));
        }
        if self.options_ignored > 0 {
            let _ = write!(out, ",\"options_ignored\":{}", self.options_ignored);
        }
        if self.local_left_out > 0 {
            let _ = write!(out, ",\"local_left_out\":{}", self.local_left_out);
        }
        out.push('}');
        out
    }
}

#[cfg(test)]
mod tests;
