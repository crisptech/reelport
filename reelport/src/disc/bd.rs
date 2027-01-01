//! Blu-ray (BDMV) and AVCHD discs: the index table (index.bdmv), the movie objects and their navigation commands
//! (MovieObject.bdmv), playlists (PLAYLIST/*.mpls: play items, sub-paths, marks, the stream number tables) and clip
//! information (CLPI/*.clpi: stream types and languages, STC sequences, the entry-point map). AVCHD names the same
//! files INDEX.BDM, MOVIEOBJ.BDM, PLAYLIST/*.MPL, CLIPINF/*.CPI and STREAM/*.MTS (also under PRIVATE/AVCHD).
//!
//! A playlist is played as one stream (`PlaylistReader`): its play items' runs of source packets (192 octets each,
//! a 4-octet arrival header and a transport packet), clip after clip. Where an item's times don't run on from the
//! item before, its time stamps (PTS, DTS, PCR) are moved so the playlist's clock runs on; continuity counters are
//! carried on across the join, so the transport stream reader sees one stream. Seeks start from the clips'
//! entry-point maps.
//!
//! A playlist is named by a path: the disc's own path (a folder holding BDMV, the BDMV folder, its index.bdmv, an
//! image file, a drive), then "|playlist=" and the playlist's number (00003.mpls: 3). The disc's path alone names the
//! playlist the disc's first-play commands play (HDMV); a disc whose first play or titles are BD-J (Java, never run)
//! gets its main feature from the title list instead: playlists by length, duplicates and short ones folded away.
//!
//! Written from public descriptions of the formats (listed in the README); a disc carrying the protection files is
//! refused with dvd::PROTECTED.

use super::{Disc, Options};
use std::collections::{BTreeMap, HashMap};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

pub type Result<T> = std::result::Result<T, String>;

const MARK: &str = "|playlist=";
/// A source packet: the arrival header and a transport packet.
pub const PACKET: u64 = 192;
/// Packets read at a time (an aligned unit is 32).
const CHUNK_PACKETS: u64 = 32 * 16;
/// Octets looked at either side of a join for the continuity counters.
const JOIN_SCAN: u64 = 2 << 20;
/// A playlist shorter than this is folded away in the title list (menus' backgrounds, logos, warnings).
pub const SHORT: f64 = 20.0;
/// Files larger than this are not information files.
const MAX_INFO: u64 = 16 << 20;
/// Commands run between two playlists at most (a loop of commands ends as an error).
pub const MAX_COMMANDS: usize = 10_000;

/// The test switch REELPORT_TEST_BD_LEAVE_OUT_ITEM=N leaves play item N (1-based) out of every playlist opened: the
/// control for the gates that check a playlist plays on with no gap.
fn left_out_item() -> Option<usize> {
    std::env::var("REELPORT_TEST_BD_LEAVE_OUT_ITEM").ok().and_then(|v| v.parse().ok()).filter(|&n| n > 0)
}

/// The test switch REELPORT_TEST_BD_NO_EP_MAP=1: seeks bisect the playlist instead of starting from the entry points.
pub fn ep_map_off() -> bool {
    std::env::var("REELPORT_TEST_BD_NO_EP_MAP").is_ok_and(|v| v == "1")
}

// ---- reading big-endian fields, every one bounds-checked ----------------------------------------------------------

struct B<'a>(&'a [u8], &'a str);

impl B<'_> {
    fn u8(&self, at: usize) -> Result<u8> {
        self.0.get(at).copied().ok_or_else(|| format!("{} ends at {} octets (a field at {at})", self.1, self.0.len()))
    }
    fn u16(&self, at: usize) -> Result<u16> {
        Ok(u16::from_be_bytes([self.u8(at)?, self.u8(at + 1)?]))
    }
    fn u32(&self, at: usize) -> Result<u32> {
        Ok(u32::from_be_bytes([self.u8(at)?, self.u8(at + 1)?, self.u8(at + 2)?, self.u8(at + 3)?]))
    }
    fn bytes(&self, at: usize, n: usize) -> Result<&[u8]> {
        self.0.get(at..at.saturating_add(n)).ok_or_else(|| format!("{} ends at {} octets (a field at {at})", self.1, self.0.len()))
    }
    fn text(&self, at: usize, n: usize) -> Result<String> {
        Ok(self.bytes(at, n)?.iter().map(|&c| if c.is_ascii_graphic() { c as char } else { '?' }).collect())
    }
    /// An ISO 639-2 code: three letters, else empty (not given).
    fn lang(&self, at: usize) -> Result<String> {
        let b = self.bytes(at, 3)?;
        Ok(if b.iter().all(|c| c.is_ascii_alphabetic()) { b.iter().map(|&c| (c as char).to_ascii_lowercase()).collect() } else { String::new() })
    }
    fn magic(&self, want: &[u8]) -> Result<()> {
        if self.bytes(0, 4)? != want {
            return Err(format!("{} does not start with {}", self.1, String::from_utf8_lossy(want)));
        }
        Ok(())
    }
}

// ---- index.bdmv ----------------------------------------------------------------------------------------------------

/// What a title of the index runs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Object {
    /// An HDMV movie object (its number in MovieObject.bdmv); interactive: the title's playback type says menus.
    Hdmv { id: u16, interactive: bool },
    /// A BD-J object (its five-character name); never run.
    Bdj { name: String, interactive: bool },
}

impl Object {
    fn parse(b: &B, at: usize) -> Result<Object> {
        let kind = b.u8(at)? >> 6;
        let playback = b.u8(at + 4)? >> 6;
        match kind {
            1 => Ok(Object::Hdmv { id: b.u16(at + 6)?, interactive: playback == 1 }),
            2 => Ok(Object::Bdj { name: b.text(at + 6, 5)?, interactive: playback == 3 }),
            k => Err(format!("{}: a title's object type {k} is neither HDMV nor BD-J", b.1)),
        }
    }

    pub fn is_bdj(&self) -> bool {
        matches!(self, Object::Bdj { .. })
    }
}

#[derive(Clone, Debug)]
pub struct Index {
    pub version: String,
    pub first_play: Option<Object>,
    pub top_menu: Option<Object>,
    pub titles: Vec<Object>,
}

/// An index table (index.bdmv, INDEX.BDM).
pub fn index(d: &[u8]) -> Result<Index> {
    let b = B(d, "the index");
    b.magic(b"INDX")?;
    let version = b.text(4, 4)?;
    let at = b.u32(8)? as usize;
    let len = b.u32(at)? as usize;
    b.bytes(at + 4, len)?;
    // an object type 0 means none there (some discs leave the first play or the top menu out)
    let opt = |o: usize| -> Result<Option<Object>> { if b.u8(o)? >> 6 == 0 { Ok(None) } else { Object::parse(&b, o).map(Some) } };
    let first_play = opt(at + 4)?;
    let top_menu = opt(at + 16)?;
    let n = b.u16(at + 28)? as usize;
    if 30 + n * 12 > len + 4 {
        return Err(format!("the index names {n} titles in {len} octets"));
    }
    let mut titles = Vec::with_capacity(n);
    for k in 0..n {
        titles.push(Object::parse(&b, at + 30 + k * 12)?);
    }
    Ok(Index { version, first_play, top_menu, titles })
}

// ---- MovieObject.bdmv -----------------------------------------------------------------------------------------------

/// One navigation command (12 octets: the operation, then the destination and source operands).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cmd(pub [u8; 12]);

impl Cmd {
    pub fn operands(&self) -> u8 {
        self.0[0] >> 5
    }
    pub fn group(&self) -> u8 {
        (self.0[0] >> 3) & 3
    }
    pub fn sub_group(&self) -> u8 {
        self.0[0] & 7
    }
    pub fn imm_dst(&self) -> bool {
        self.0[1] & 0x80 != 0
    }
    pub fn imm_src(&self) -> bool {
        self.0[1] & 0x40 != 0
    }
    pub fn branch(&self) -> u8 {
        self.0[1] & 15
    }
    pub fn compare(&self) -> u8 {
        self.0[2] & 15
    }
    pub fn set(&self) -> u8 {
        self.0[3] & 31
    }
    pub fn dst(&self) -> u32 {
        u32::from_be_bytes(self.0[4..8].try_into().unwrap())
    }
    pub fn src(&self) -> u32 {
        u32::from_be_bytes(self.0[8..12].try_into().unwrap())
    }

    /// The command by name, as the public tables call it ("PlayPL 0", "Move GPR10, 0", ...).
    pub fn describe(&self) -> String {
        let op = |v: u32, imm: bool| if imm { format!("{v}") } else if v & 0x8000_0000 != 0 { format!("PSR{}", v & 0x7F) } else { format!("GPR{}", v & 0xFFF) };
        let (d, s) = (op(self.dst(), self.imm_dst()), op(self.src(), self.imm_src()));
        let name = match (self.group(), self.sub_group()) {
            (0, 0) => ["Nop", "GoTo", "Break"].get(self.branch() as usize).copied(),
            (0, 1) => ["JumpObject", "JumpTitle", "CallObject", "CallTitle", "Resume"].get(self.branch() as usize).copied(),
            (0, 2) => ["PlayPL", "PlayPLatPI", "PlayPLatMK", "TerminatePL", "LinkPI", "LinkMK"].get(self.branch() as usize).copied(),
            (1, _) => ["?", "BC", "EQ", "NE", "GE", "GT", "LE", "LT"].get(self.compare() as usize).copied(),
            (2, 0) => ["?", "Move", "Swap", "Add", "Sub", "Mul", "Div", "Mod", "Rnd", "And", "Or", "Xor", "BitSet", "BitClr", "ShiftL", "ShiftR"].get(self.set() as usize).copied(),
            (2, 1) => ["?", "SetStream", "SetNVTimer", "ButtonPage", "EnableButton", "DisableButton", "SetSecondaryStream", "PopupOff", "StillOn", "StillOff"].get(self.set() as usize).copied(),
            _ => None,
        }
        .unwrap_or("?");
        match self.operands() {
            0 => name.to_string(),
            1 => format!("{name} {d}"),
            _ => format!("{name} {d}, {s}"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct MovieObject {
    pub resume: bool,
    pub menu_call_mask: bool,
    pub title_search_mask: bool,
    pub cmds: Vec<Cmd>,
}

/// The movie objects (MovieObject.bdmv, MOVIEOBJ.BDM).
pub fn movie_objects(d: &[u8]) -> Result<Vec<MovieObject>> {
    let b = B(d, "MovieObject.bdmv");
    b.magic(b"MOBJ")?;
    let n = b.u16(0x30)? as usize;
    let mut at = 0x32;
    let mut out = Vec::new();
    for k in 0..n {
        let flags = b.u16(at)?;
        let count = b.u16(at + 2)? as usize;
        let raw = b.bytes(at + 4, count * 12).map_err(|e| format!("movie object {k}: {e}"))?;
        let cmds = raw.as_chunks::<12>().0.iter().map(|c| Cmd(*c)).collect();
        out.push(MovieObject { resume: flags & 0x8000 != 0, menu_call_mask: flags & 0x4000 != 0, title_search_mask: flags & 0x2000 != 0, cmds });
        at += 4 + count * 12;
    }
    Ok(out)
}

// ---- playlists -------------------------------------------------------------------------------------------------------

/// A stream of a play item's stream number table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamRef {
    pub pid: u16,
    /// The stream coding type (0x1B H.264, 0x24 HEVC, 0x02 MPEG-2, 0xEA VC-1, 0x80 LPCM, 0x81 AC-3, 0x82 DTS, 0x83
    /// TrueHD, 0x84 E-AC-3, 0x85/0x86 DTS-HD, 0x90 PG, 0x91 IG, 0x92 text subtitles).
    pub coding: u8,
    /// Video: format and frame rate; audio: format (1 mono, 3 stereo, 6 multichannel) and sample rate.
    pub format: u8,
    pub rate: u8,
    /// ISO 639-2 (empty for video).
    pub lang: String,
    /// In a sub-path's clip (its number) rather than the play item's own.
    pub sub_path: Option<u8>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stn {
    pub video: Vec<StreamRef>,
    pub audio: Vec<StreamRef>,
    pub pg: Vec<StreamRef>,
    pub ig: Vec<StreamRef>,
    /// Secondary audio and video, picture-in-picture subtitles, Dolby Vision: counted, not played.
    pub other: usize,
}

#[derive(Clone, Debug)]
pub struct PlayItem {
    /// The clip's five-digit name.
    pub clip: String,
    pub codec: String,
    pub connection: u8,
    pub stc_id: u8,
    /// 45 kHz, on the clip's STC sequence `stc_id`.
    pub in_time: u32,
    pub out_time: u32,
    pub still_mode: u8,
    pub still_time: u16,
    /// Further angles' clips (an item with one angle has none).
    pub angles: Vec<String>,
    pub stn: Stn,
}

impl PlayItem {
    pub fn seconds(&self) -> f64 {
        self.out_time.saturating_sub(self.in_time) as f64 / 45_000.0
    }
}

#[derive(Clone, Debug)]
pub struct SubPath {
    /// 2 slideshow audio, 3 interactive graphics menu, 4 text subtitles, 5 out-of-mux streams, 6/7 picture in
    /// picture, 8 stereoscopic video, 9 stereoscopic menu, 10 Dolby Vision.
    pub kind: u8,
    pub clips: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mark {
    /// 1: an entry mark (a chapter); 2: a link point.
    pub kind: u8,
    pub item: u16,
    /// 45 kHz, on the item's clock.
    pub time: u32,
}

#[derive(Clone, Debug)]
pub struct Playlist {
    pub number: u32,
    pub version: String,
    pub playback_type: u8,
    pub items: Vec<PlayItem>,
    pub sub_paths: Vec<SubPath>,
    pub marks: Vec<Mark>,
}

impl Playlist {
    pub fn seconds(&self) -> f64 {
        self.items.iter().map(|i| i.seconds()).sum()
    }

    /// The entry marks (chapters).
    pub fn chapters(&self) -> Vec<Mark> {
        self.marks.iter().copied().filter(|m| m.kind == 1 && (m.item as usize) < self.items.len()).collect()
    }

    /// Each chapter's start in seconds from the playlist's start (by the items' times).
    pub fn chapter_seconds(&self) -> Vec<f64> {
        let mut at = vec![0.0];
        for i in &self.items {
            at.push(at.last().unwrap() + i.seconds());
        }
        let mut v: Vec<f64> = self.chapters().iter().map(|m| {
            let it = &self.items[m.item as usize];
            at[m.item as usize] + (m.time as f64 - it.in_time as f64).max(0.0) / 45_000.0
        }).collect();
        v.sort_by(f64::total_cmp);
        v.dedup_by(|a, b| (*a - *b).abs() < 1e-6);
        v
    }

    /// Whether it plays the same runs of the same clips as `o`.
    pub fn same_content(&self, o: &Playlist) -> bool {
        self.items.len() == o.items.len() && self.items.iter().zip(&o.items).all(|(a, b)| a.clip == b.clip && a.in_time == b.in_time && a.out_time == b.out_time)
    }

    /// Whether it has an interactive graphics stream (an HDMV menu) in a play item or a menu sub-path.
    pub fn has_menu(&self) -> bool {
        self.items.iter().any(|i| !i.stn.ig.is_empty()) || self.sub_paths.iter().any(|s| s.kind == 3)
    }
}

fn stream_ref(b: &B, at: usize, sub_ok: bool) -> Result<(StreamRef, usize)> {
    let elen = b.u8(at)? as usize;
    let etype = b.u8(at + 1)?;
    let (pid, sub_path) = match etype {
        1 => (b.u16(at + 2)?, None),
        2 => (b.u16(at + 4)?, Some(b.u8(at + 2)?)),
        3 | 4 => (b.u16(at + 3)?, Some(b.u8(at + 2)?)),
        t => return Err(format!("{}: a stream entry of type {t}", b.1)),
    };
    if sub_path.is_some() && !sub_ok {
        return Err(format!("{}: a stream entry names a sub-path", b.1));
    }
    let a = at + 1 + elen;
    let alen = b.u8(a)? as usize;
    let coding = b.u8(a + 1)?;
    let (mut format, mut rate, mut lang) = (0, 0, String::new());
    match coding {
        0x01 | 0x02 | 0x1B | 0x20 | 0xEA | 0x24 => {
            let v = b.u8(a + 2)?;
            (format, rate) = (v >> 4, v & 15);
        }
        0x03 | 0x04 | 0x80..=0x86 | 0xA1 | 0xA2 => {
            let v = b.u8(a + 2)?;
            (format, rate) = (v >> 4, v & 15);
            lang = b.lang(a + 3)?;
        }
        0x90 | 0x91 => lang = b.lang(a + 2)?,
        0x92 => lang = b.lang(a + 3)?,
        _ => {}
    }
    b.bytes(a + 1, alen)?;
    Ok((StreamRef { pid, coding, format, rate, lang, sub_path }, a + 1 + alen))
}

fn stn(b: &B, at: usize) -> Result<Stn> {
    let len = b.u16(at)? as usize;
    b.bytes(at + 2, len)?;
    let counts: Vec<usize> = (0..8).map(|k| b.u8(at + 4 + k).map(|v| v as usize)).collect::<Result<_>>()?;
    let mut p = at + 16;
    let mut s = Stn::default();
    // video, audio, PG, IG, then secondary audio, secondary video, PiP PG and Dolby Vision (read past, not kept)
    for (k, &n) in counts.iter().enumerate() {
        for _ in 0..n {
            let (r, next) = stream_ref(b, p, true)?;
            if next > at + 2 + len {
                return Err(format!("{}: the stream number table runs past its {len} octets", b.1));
            }
            p = next;
            match k {
                0 => s.video.push(r),
                1 => s.audio.push(r),
                2 => s.pg.push(r),
                3 => s.ig.push(r),
                _ => s.other += 1,
            }
        }
    }
    Ok(s)
}

/// A movie playlist file (*.mpls, *.MPL); `number` from its name.
pub fn playlist(d: &[u8], number: u32) -> Result<Playlist> {
    let name = format!("playlist {number:05}");
    let b = B(d, &name);
    b.magic(b"MPLS")?;
    let version = b.text(4, 4)?;
    let pl = b.u32(8)? as usize;
    let marks_at = b.u32(12)? as usize;
    let playback_type = b.u8(0x28 + 5).unwrap_or(1);
    let len = b.u32(pl)? as usize;
    b.bytes(pl + 4, len)?;
    let n_items = b.u16(pl + 6)? as usize;
    let n_subs = b.u16(pl + 8)? as usize;
    let mut at = pl + 10;
    let mut items = Vec::with_capacity(n_items.min(1024));
    for k in 0..n_items {
        let ilen = b.u16(at)? as usize;
        let s = at;
        let clip = b.text(s + 2, 5)?;
        let codec = b.text(s + 7, 4)?;
        let flags = b.u16(s + 11)?;
        let multi = flags & 0x10 != 0;
        let connection = (flags & 15) as u8;
        let stc_id = b.u8(s + 13)?;
        let in_time = b.u32(s + 14)?;
        let out_time = b.u32(s + 18)?;
        let still_mode = b.u8(s + 31)?;
        let still_time = b.u16(s + 32)?;
        let mut p = s + 34;
        let mut angles = Vec::new();
        if multi {
            let n = b.u8(p)? as usize;
            p += 2;
            for _ in 1..n {
                angles.push(b.text(p, 5)?);
                p += 10;
            }
        }
        let stn = stn(&b, p).map_err(|e| format!("{name}, play item {k}: {e}"))?;
        if out_time < in_time {
            return Err(format!("{name}, play item {k}: it ends ({out_time}) before it starts ({in_time})"));
        }
        items.push(PlayItem { clip, codec, connection, stc_id, in_time, out_time, still_mode, still_time, angles, stn });
        at = s + 2 + ilen;
    }
    let mut sub_paths = Vec::new();
    for _ in 0..n_subs {
        let slen = b.u32(at)? as usize;
        let kind = b.u8(at + 5)?;
        let n = b.u8(at + 9)? as usize;
        let mut p = at + 10;
        let mut clips = Vec::new();
        for _ in 0..n {
            let l = b.u16(p)? as usize;
            clips.push(b.text(p + 2, 5)?);
            p += 2 + l;
        }
        sub_paths.push(SubPath { kind, clips });
        at = at.saturating_add(4 + slen);
    }
    let mut marks = Vec::new();
    if marks_at != 0 {
        let n = b.u16(marks_at + 4)? as usize;
        for k in 0..n {
            let m = marks_at + 6 + k * 14;
            marks.push(Mark { kind: b.u8(m + 1)?, item: b.u16(m + 2)?, time: b.u32(m + 4)? });
        }
    }
    if items.is_empty() {
        return Err(format!("{name} has no play items"));
    }
    Ok(Playlist { number, version, playback_type, items, sub_paths, marks })
}

// ---- clip information -----------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stc {
    pub pcr_pid: u16,
    pub spn_start: u32,
    /// 45 kHz.
    pub start: u32,
    pub end: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipStream {
    pub pid: u16,
    pub coding: u8,
    pub format: u8,
    pub rate: u8,
    pub lang: String,
}

/// An entry point: a PTS (90 kHz, 33 bits) where decoding can start and its source packet number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntryPoint {
    pub pts: u64,
    pub spn: u32,
}

#[derive(Clone, Debug)]
pub struct Clip {
    pub name: String,
    /// 1 main movie, 2 time-based slideshow, 3 browsable slideshow, 4 browsable sub-path, 5 interactive graphics,
    /// 6 text subtitles.
    pub application: u8,
    pub packets: u32,
    pub stc: Vec<Stc>,
    pub streams: Vec<ClipStream>,
    /// The entry-point map of each stream that has one (by PID), in source-packet order.
    pub ep: Vec<(u16, Vec<EntryPoint>)>,
}

impl Clip {
    /// The video stream's entry points (the first stream with any when there is no video).
    pub fn video_ep(&self) -> &[EntryPoint] {
        let video = self.streams.iter().find(|s| matches!(s.coding, 0x01 | 0x02 | 0x1B | 0x20 | 0xEA | 0x24)).map(|s| s.pid);
        let pick = self.ep.iter().find(|(p, _)| Some(*p) == video).or(self.ep.first());
        pick.map_or(&[], |(_, v)| v.as_slice())
    }
}

/// A clip information file (*.clpi, *.CPI).
pub fn clip(d: &[u8], name: &str) -> Result<Clip> {
    let label = format!("clip {name}");
    let b = B(d, &label);
    b.magic(b"HDMV")?;
    let seq = b.u32(8)? as usize;
    let prog = b.u32(12)? as usize;
    let cpi = b.u32(16)? as usize;
    let application = b.u8(0x28 + 7)?;
    let packets = b.u32(0x28 + 16)?;
    // STC sequences of each ATC sequence
    let mut stc = Vec::new();
    let n_atc = b.u8(seq + 5)? as usize;
    let mut at = seq + 6;
    for _ in 0..n_atc {
        let n_stc = b.u8(at + 4)? as usize;
        at += 6;
        for _ in 0..n_stc {
            stc.push(Stc { pcr_pid: b.u16(at)?, spn_start: b.u32(at + 2)?, start: b.u32(at + 6)?, end: b.u32(at + 10)? });
            at += 14;
        }
    }
    // the streams of each program sequence (the first program's kept: the clips here have one)
    let mut streams = Vec::new();
    let n_prog = b.u8(prog + 5)? as usize;
    let mut at = prog + 6;
    for k in 0..n_prog {
        let n = b.u8(at + 6)? as usize;
        at += 8;
        for _ in 0..n {
            let pid = b.u16(at)?;
            let len = b.u8(at + 2)? as usize;
            let c = at + 3;
            let coding = b.u8(c)?;
            let (mut format, mut rate, mut lang) = (0, 0, String::new());
            match coding {
                0x01 | 0x02 | 0x1B | 0x20 | 0xEA | 0x24 => {
                    let v = b.u8(c + 1)?;
                    (format, rate) = (v >> 4, v & 15);
                }
                0x03 | 0x04 | 0x80..=0x86 | 0xA1 | 0xA2 => {
                    let v = b.u8(c + 1)?;
                    (format, rate) = (v >> 4, v & 15);
                    lang = b.lang(c + 2)?;
                }
                0x90 | 0x91 => lang = b.lang(c + 1)?,
                0x92 => lang = b.lang(c + 2)?,
                _ => {}
            }
            b.bytes(at + 3, len)?;
            if k == 0 {
                streams.push(ClipStream { pid, coding, format, rate, lang });
            }
            at += 3 + len;
        }
    }
    // the entry-point map
    let mut ep = Vec::new();
    let cpi_len = b.u32(cpi)? as usize;
    if cpi_len != 0 {
        let map = cpi + 6;
        let n = b.u8(map + 1)? as usize;
        for k in 0..n {
            let e = map + 2 + k * 12;
            let pid = b.u16(e)?;
            let v = b.u32(e + 2)?;
            let n_coarse = ((v >> 2) & 0xFFFF) as usize;
            let w = b.u32(e + 4)?;
            let n_fine = (w & 0x3FFFF) as usize;
            let start = map + b.u32(e + 8)? as usize;
            let fine_at = start + b.u32(start)? as usize;
            b.bytes(start + 4, n_coarse * 8)?;
            b.bytes(fine_at, n_fine * 4)?;
            let mut coarse = Vec::with_capacity(n_coarse);
            for c in 0..n_coarse {
                let x = b.u32(start + 4 + c * 8)?;
                coarse.push(((x >> 14) as usize, (x & 0x3FFF) as u64, b.u32(start + 8 + c * 8)?));
            }
            let mut v = Vec::with_capacity(n_fine);
            let mut ci = 0;
            for f in 0..n_fine {
                while ci + 1 < coarse.len() && coarse[ci + 1].0 <= f {
                    ci += 1;
                }
                let Some(&(_, pc, sc)) = coarse.get(ci) else { break };
                let x = b.u32(fine_at + f * 4)?;
                let pf = ((x >> 17) & 0x7FF) as u64;
                let sf = x & 0x1FFFF;
                // the coarse part gives the PTS's top 14 bits (32 to 19) and the fine part bits 19 to 9, the fine
                // part's bit 19 standing; the SPN's low 17 bits are the fine part's
                let pts = ((pc << 19) & !(1 << 19)) | (pf << 9);
                let spn = (sc & !0x1FFFF) | sf;
                v.push(EntryPoint { pts, spn });
            }
            ep.push((pid, v));
        }
    }
    Ok(Clip { name: name.to_string(), application, packets, stc, streams, ep })
}

// ---- the disc --------------------------------------------------------------------------------------------------------

/// The file names of a disc: Blu-ray's or AVCHD's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Names {
    Bdmv,
    Avchd,
}

impl Names {
    fn index(self) -> &'static str {
        match self {
            Names::Bdmv => "index.bdmv",
            Names::Avchd => "INDEX.BDM",
        }
    }
    fn objects(self) -> &'static str {
        match self {
            Names::Bdmv => "MovieObject.bdmv",
            Names::Avchd => "MOVIEOBJ.BDM",
        }
    }
    fn playlist(self) -> &'static str {
        match self {
            Names::Bdmv => "mpls",
            Names::Avchd => "mpl",
        }
    }
    fn clip_info(self) -> &'static str {
        match self {
            Names::Bdmv => "clpi",
            Names::Avchd => "cpi",
        }
    }
    fn stream(self) -> &'static str {
        match self {
            Names::Bdmv => "m2ts",
            Names::Avchd => "mts",
        }
    }
}

/// Where a disc's BDMV folder is and which names it uses (None: not a Blu-ray or AVCHD disc).
pub fn root_of(disc: &Disc) -> Option<(String, Names)> {
    for root in ["BDMV", "PRIVATE/AVCHD/BDMV", "AVCHD/BDMV"] {
        for names in [Names::Bdmv, Names::Avchd] {
            if disc.find(&format!("{root}/{}", names.index())).is_some() {
                return Some((root.to_string(), names));
            }
        }
    }
    None
}

/// Whether the disc is a protected one: files in its AACS or BDSVM folder (refused with dvd::PROTECTED).
pub fn protected(disc: &Disc) -> bool {
    disc.entries.iter().any(|e| {
        let p = e.path.to_ascii_uppercase();
        !e.dir && (p.starts_with("AACS/") || p.starts_with("BDSVM/"))
    })
}

/// Whether a disc opened as its BDMV folder (or that folder's index.bdmv) has protection files beside that folder: the
/// AACS and BDSVM folders sit next to BDMV, outside the folder read as the disc.
fn protected_beside(path: &Path) -> bool {
    let mut p = split(path).0;
    if is_named(&p, "index.bdmv") || is_named(&p, "INDEX.BDM") {
        p = match p.parent() {
            Some(q) => q.to_path_buf(),
            None => return false,
        };
    }
    if !p.is_dir() || !is_named(&p, "BDMV") {
        return false;
    }
    let Some(Ok(list)) = p.parent().map(std::fs::read_dir) else { return false };
    list.flatten().any(|e| {
        let n = e.file_name().to_string_lossy().to_ascii_uppercase();
        (n == "AACS" || n == "BDSVM") && holds_file(&e.path(), 4)
    })
}

/// Whether `dir` or a folder in it (at most `depth` deep) holds a file.
fn holds_file(dir: &Path, depth: u32) -> bool {
    let Ok(list) = std::fs::read_dir(dir) else { return false };
    list.flatten().any(|e| match e.file_type() {
        Ok(t) if t.is_file() => true,
        Ok(t) if t.is_dir() && depth > 0 => holds_file(&e.path(), depth - 1),
        _ => false,
    })
}

/// One line of the title list: a playlist, its length and whether the list folds it away (and why).
#[derive(Clone, Debug)]
pub struct Entry {
    pub number: u32,
    pub seconds: f64,
    pub chapters: usize,
    /// None: listed; else "short" or "same as N".
    pub folded: Option<String>,
}

pub struct Bluray {
    pub disc: Arc<Disc>,
    pub path: PathBuf,
    pub root: String,
    pub names: Names,
    pub index: Index,
    pub objects: Vec<MovieObject>,
    pub playlists: BTreeMap<u32, Playlist>,
    pub notes: Vec<String>,
    clips: Mutex<HashMap<String, Arc<Clip>>>,
    /// The main feature and the first-play playlist, worked out once.
    first: std::sync::OnceLock<(u32, Option<u16>)>,
}

/// A small file's octets (an information file), from the BACKUP copy when the file can't be read or parsed.
fn info<T>(disc: &Disc, root: &str, rel: &str, parse: impl Fn(&[u8]) -> Result<T>) -> Result<(T, bool)> {
    let read = |path: &str| -> Result<T> {
        let e = disc.find(path).ok_or_else(|| format!("no {path} on the disc"))?;
        if e.size > MAX_INFO {
            return Err(format!("{path} is {} octets, too large for an information file", e.size));
        }
        let mut d = vec![0u8; e.size as usize];
        let n = disc.read(path, 0, &mut d)?;
        d.truncate(n);
        parse(&d)
    };
    match read(&format!("{root}/{rel}")) {
        Ok(v) => Ok((v, false)),
        Err(e) => match read(&format!("{root}/BACKUP/{rel}")) {
            Ok(v) => Ok((v, true)),
            Err(_) => Err(e),
        },
    }
}

/// The five-digit number of a file name like "00003.mpls".
fn number_of(name: &str, ext: &str) -> Option<u32> {
    let (stem, e) = name.rsplit_once('.')?;
    (e.eq_ignore_ascii_case(ext) && stem.len() == 5 && stem.bytes().all(|c| c.is_ascii_digit())).then(|| stem.parse().ok())?
}

impl Bluray {
    /// Opens the disc at `path` (any form `is_bluray` takes, without a playlist) and reads its index, objects and
    /// playlists. A disc carrying the protection files: dvd::PROTECTED.
    pub fn open(path: &Path) -> Result<Bluray> {
        let s = path.to_string_lossy().into_owned();
        // index.bdmv (or INDEX.BDM) given: the disc above its BDMV folder
        let at = if is_named(path, "index.bdmv") || is_named(path, "INDEX.BDM") {
            path.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or(s.clone())
        } else {
            s.clone()
        };
        let disc = Disc::open(&at, &Options::default())?;
        Bluray::from_disc(Arc::new(disc), &split(path).0)
    }

    pub fn from_disc(disc: Arc<Disc>, path: &Path) -> Result<Bluray> {
        if protected(&disc) || protected_beside(path) {
            return Err(super::dvd::PROTECTED.into());
        }
        let (root, names) = root_of(&disc).ok_or_else(|| format!("{} holds no Blu-ray (no BDMV/index.bdmv)", path.display()))?;
        let mut notes = Vec::new();
        let (index, b) = info(&disc, &root, names.index(), index)?;
        if b {
            notes.push(format!("{} can't be read: its BACKUP copy was read instead", names.index()));
        }
        let objects = match info(&disc, &root, names.objects(), movie_objects) {
            Ok((o, b)) => {
                if b {
                    notes.push(format!("{} can't be read: its BACKUP copy was read instead", names.objects()));
                }
                o
            }
            Err(e) => {
                notes.push(format!("the movie objects can't be read: {e}"));
                Vec::new()
            }
        };
        let mut playlists = BTreeMap::new();
        let prefix = format!("{}/playlist/", root.to_lowercase());
        let files: Vec<String> = disc.entries.iter().filter(|e| !e.dir && e.path.to_lowercase().starts_with(&prefix) && e.path[prefix.len()..].find('/').is_none()).map(|e| e.path[prefix.len()..].to_string()).collect();
        for name in files {
            let Some(n) = number_of(&name, names.playlist()) else { continue };
            match info(&disc, &root, &format!("PLAYLIST/{name}"), |d| playlist(d, n)) {
                Ok((p, b)) => {
                    if b {
                        notes.push(format!("{name} can't be read: its BACKUP copy was read instead"));
                    }
                    playlists.insert(n, p);
                }
                Err(e) => notes.push(format!("{name} can't be read: {e}")),
            }
        }
        if playlists.is_empty() {
            return Err(format!("{} holds no playlist that can be read", path.display()));
        }
        Ok(Bluray { disc, path: path.to_path_buf(), root, names, index, objects, playlists, notes, clips: Mutex::new(HashMap::new()), first: std::sync::OnceLock::new() })
    }

    /// A clip's information (read once).
    pub fn clip(&self, name: &str) -> Result<Arc<Clip>> {
        if let Some(c) = self.clips.lock().unwrap_or_else(|e| e.into_inner()).get(name) {
            return Ok(c.clone());
        }
        let rel = format!("CLIPINF/{name}.{}", self.names.clip_info());
        let (c, _) = info(&self.disc, &self.root, &rel, |d| clip(d, name))?;
        let c = Arc::new(c);
        self.clips.lock().unwrap_or_else(|e| e.into_inner()).insert(name.to_string(), c.clone());
        Ok(c)
    }

    /// A clip's stream file on the disc (its path and size).
    pub fn stream_file(&self, name: &str) -> Result<(String, u64)> {
        let p = format!("{}/STREAM/{name}.{}", self.root, self.names.stream());
        let e = self.disc.find(&p).ok_or_else(|| format!("the disc has no {p}"))?;
        Ok((p, e.size))
    }

    pub fn playlist(&self, n: u32) -> Result<&Playlist> {
        self.playlists.get(&n).ok_or_else(|| format!("the disc has no playlist {n} ({} playlists)", self.playlists.len()))
    }

    /// Whether the disc's navigation is Java (BD-J): its first play, top menu or any title is a BD-J object.
    pub fn is_bdj(&self) -> bool {
        self.index.first_play.as_ref().is_some_and(|o| o.is_bdj()) || self.index.top_menu.as_ref().is_some_and(|o| o.is_bdj()) || self.index.titles.iter().any(|t| t.is_bdj())
    }

    /// Whether the disc has HDMV menus: interactive graphics in a playlist an HDMV object plays.
    pub fn has_menus(&self) -> bool {
        !self.is_bdj() && self.playlists.values().any(|p| p.has_menu())
    }

    /// The title list: every playlist, longest first; a playlist under SHORT seconds or with the same content as a
    /// longer one (or an equal one with a lower number) folded away.
    pub fn title_list(&self) -> Vec<Entry> {
        let mut v: Vec<&Playlist> = self.playlists.values().collect();
        v.sort_by(|a, b| b.seconds().total_cmp(&a.seconds()).then(a.number.cmp(&b.number)));
        let mut out: Vec<Entry> = Vec::new();
        for (k, p) in v.iter().enumerate() {
            let folded = if let Some(o) = v[..k].iter().find(|o| o.same_content(p)) {
                Some(format!("same as {}", o.number))
            } else if p.seconds() < SHORT {
                Some("short".to_string())
            } else {
                None
            };
            out.push(Entry { number: p.number, seconds: p.seconds(), chapters: p.chapters().len(), folded });
        }
        out
    }

    /// The main feature: the title list's first unfolded playlist (else the longest).
    pub fn main_feature(&self) -> u32 {
        let l = self.title_list();
        l.iter().find(|e| e.folded.is_none()).or(l.first()).map_or(0, |e| e.number)
    }

    /// What the disc's path alone plays: the playlist (and mark) its HDMV first play reaches, else (BD-J, or commands
    /// that play nothing) the main feature.
    pub fn first_playlist(&self) -> (u32, Option<u16>) {
        *self.first.get_or_init(|| {
            if !self.is_bdj() {
                let mut vm = Hdmv::new(self);
                if let Ok(Next::Play { playlist, mark, .. }) = vm.start() {
                    if self.playlists.contains_key(&playlist) {
                        return (playlist, mark);
                    }
                }
            }
            (self.main_feature(), None)
        })
    }

    /// The disc's playlists as JSON: {"layout":"bluray", "names", "label", "source", "file_system", "navigation"
    /// ("hdmv" or "bd-j"), "menus", "first_play", "main", "titles": [{number, object, bdj, interactive}],
    /// "playlists": [{number, seconds, chapters: [s], items, clips, audio: [{pid, codec, language, name}], subtitles,
    /// folded}], "list": [numbers, title-list order, folded left out], "notes"}.
    pub fn json(&self) -> String {
        use crate::json_str as q;
        let mut s = format!(
            "{{\"layout\":\"bluray\",\"names\":{},\"source\":{},\"file_system\":{},\"label\":{},\"navigation\":{},\"menus\":{},\"first_play\":{},\"main\":{},\"titles\":[",
            q(if self.names == Names::Avchd { "avchd" } else { "bdmv" }),
            q(self.disc.source),
            q(&self.disc.file_system),
            q(&self.disc.label),
            q(if self.is_bdj() { "bd-j" } else { "hdmv" }),
            self.has_menus(),
            self.first_playlist().0,
            self.main_feature()
        );
        for (k, t) in self.index.titles.iter().enumerate() {
            let (obj, bdj, inter) = match t {
                Object::Hdmv { id, interactive } => (id.to_string(), false, *interactive),
                Object::Bdj { name, interactive } => (q(name), true, *interactive),
            };
            s.push_str(&format!("{}{{\"number\":{},\"object\":{obj},\"bdj\":{bdj},\"interactive\":{inter}}}", if k > 0 { "," } else { "" }, k + 1));
        }
        s.push_str("],\"playlists\":[");
        let list = self.title_list();
        for (k, p) in self.playlists.values().enumerate() {
            let folded = list.iter().find(|e| e.number == p.number).and_then(|e| e.folded.clone());
            let chapters: Vec<String> = p.chapter_seconds().iter().map(|c| format!("{c:.3}")).collect();
            let clips: Vec<String> = p.items.iter().map(|i| q(&i.clip)).collect();
            let first = &p.items[0].stn;
            let track = |r: &StreamRef, sound: bool| {
                let name = if sound { sound_name(r) } else { super::dvd::language_name(&short_language(&r.lang)) };
                format!("{{\"pid\":{},\"codec\":{},\"language\":{},\"name\":{}}}", r.pid, q(coding_name(r.coding)), q(&r.lang), q(&name))
            };
            let audio: Vec<String> = first.audio.iter().map(|r| track(r, true)).collect();
            let subs: Vec<String> = first.pg.iter().map(|r| track(r, false)).collect();
            s.push_str(&format!(
                "{}{{\"number\":{},\"seconds\":{:.3},\"chapters\":[{}],\"items\":{},\"clips\":[{}],\"audio\":[{}],\"subtitles\":[{}],\"menu\":{},\"folded\":{}}}",
                if k > 0 { "," } else { "" },
                p.number,
                p.seconds(),
                chapters.join(","),
                p.items.len(),
                clips.join(","),
                audio.join(","),
                subs.join(","),
                p.has_menu(),
                folded.as_deref().map_or("null".to_string(), q)
            ));
        }
        let shown: Vec<String> = list.iter().filter(|e| e.folded.is_none()).map(|e| e.number.to_string()).collect();
        s.push_str(&format!("],\"list\":[{}],\"notes\":[", shown.join(",")));
        let notes: Vec<String> = self.notes.iter().chain(&self.disc.notes).map(|n| q(n)).collect();
        s.push_str(&notes.join(","));
        s.push_str("]}");
        s
    }

    /// A reader over playlist `n` as one stream.
    pub fn reader(self: &Arc<Bluray>, n: u32) -> Result<PlaylistReader> {
        PlaylistReader::new(self.clone(), n)
    }
}

/// ISO 639-1 for the ISO 639-2 codes discs most often carry (both the bibliographic and terminology forms).
pub fn short_language(code: &str) -> String {
    const MAP: &[(&str, &str)] = &[
        ("ara", "ar"), ("bul", "bg"), ("cat", "ca"), ("ces", "cs"), ("cze", "cs"), ("dan", "da"), ("deu", "de"), ("ger", "de"),
        ("ell", "el"), ("gre", "el"), ("eng", "en"), ("spa", "es"), ("est", "et"), ("fin", "fi"), ("fra", "fr"), ("fre", "fr"),
        ("heb", "he"), ("hin", "hi"), ("hrv", "hr"), ("hun", "hu"), ("isl", "is"), ("ice", "is"), ("ita", "it"), ("jpn", "ja"),
        ("kor", "ko"), ("lit", "lt"), ("lav", "lv"), ("nld", "nl"), ("dut", "nl"), ("nor", "no"), ("pol", "pl"), ("por", "pt"),
        ("ron", "ro"), ("rum", "ro"), ("rus", "ru"), ("slk", "sk"), ("slo", "sk"), ("slv", "sl"), ("srp", "sr"), ("swe", "sv"),
        ("tha", "th"), ("tur", "tr"), ("ukr", "uk"), ("zho", "zh"), ("chi", "zh"),
    ];
    let c = code.to_ascii_lowercase();
    MAP.iter().find(|(l, _)| *l == c).map_or(c.clone(), |(_, s)| s.to_string())
}

/// A stream coding type by name.
pub fn coding_name(c: u8) -> &'static str {
    match c {
        0x01 => "MPEG-1 video",
        0x02 => "MPEG-2 video",
        0x1B => "H.264",
        0x20 => "H.264 MVC",
        0x24 => "HEVC",
        0xEA => "VC-1",
        0x03 | 0x04 => "MPEG audio",
        0x80 => "LPCM",
        0x81 => "AC-3",
        0x82 => "DTS",
        0x83 => "TrueHD",
        0x84 | 0xA1 => "E-AC-3",
        0x85 => "DTS-HD HRA",
        0x86 => "DTS-HD MA",
        0xA2 => "DTS-HD",
        0x90 => "PGS",
        0x91 => "IG",
        0x92 => "Text subtitles",
        _ => "other",
    }
}

/// A sound stream's name as a player lists it: "English (AC-3, stereo)".
pub fn sound_name(r: &StreamRef) -> String {
    let ch = match r.format {
        1 => ", mono",
        3 => ", stereo",
        6 => ", multichannel",
        12 => ", stereo and multichannel",
        _ => "",
    };
    format!("{} ({}{ch})", super::dvd::language_name(&short_language(&r.lang)), coding_name(r.coding))
}

// ---- the HDMV navigation commands -------------------------------------------------------------------------------------

/// Where the commands went.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Next {
    /// Play a playlist (from a play item or a mark).
    Play { playlist: u32, item: Option<u16>, mark: Option<u16> },
    /// The commands ended without playing anything (Break, the object's end, a title of BD-J).
    Stop(String),
}

/// The HDMV machine: 4,096 general and 128 player status registers, the object running and where it is.
pub struct Hdmv<'a> {
    bd: &'a Bluray,
    pub gpr: Vec<u32>,
    pub psr: [u32; 128],
    /// The object running and the next command in it.
    pub at: Option<(u16, usize)>,
    /// A call's return point (CallObject, CallTitle).
    pub resume: Option<(u16, usize)>,
    pub run: usize,
    seed: u32,
}

impl<'a> Hdmv<'a> {
    pub fn new(bd: &'a Bluray) -> Hdmv<'a> {
        let mut psr = [0u32; 128];
        // no stream chosen yet (0xFFF: none), title 0, playlist and item unset
        psr[1] = 1;
        psr[2] = 0x0FFF;
        psr[6] = 0xFFFF;
        Hdmv { bd, gpr: vec![0; 4096], psr, at: None, resume: None, run: 0, seed: 0x2545_F491 }
    }

    /// Runs the first play (else title 1) to its first playlist.
    pub fn start(&mut self) -> Result<Next> {
        match self.bd.index.first_play.clone() {
            Some(Object::Hdmv { id, .. }) => {
                self.at = Some((id, 0));
                self.go()
            }
            Some(Object::Bdj { .. }) => Ok(Next::Stop("the first play is BD-J".into())),
            None => self.title(1),
        }
    }

    /// Runs title `n` (1-based; 0: the top menu).
    pub fn title(&mut self, n: u32) -> Result<Next> {
        let o = if n == 0 { self.bd.index.top_menu.clone() } else { self.bd.index.titles.get(n as usize - 1).cloned() };
        match o {
            Some(Object::Hdmv { id, .. }) => {
                self.psr[4] = n;
                self.at = Some((id, 0));
                self.go()
            }
            Some(Object::Bdj { .. }) => Ok(Next::Stop(format!("title {n} is BD-J"))),
            None => Ok(Next::Stop(format!("the disc has no title {n}"))),
        }
    }

    /// Goes on after the playlist the last Play started has ended.
    pub fn resume_after_play(&mut self) -> Result<Next> {
        self.go()
    }

    fn value(&self, v: u32, imm: bool) -> u32 {
        if imm {
            v
        } else if v & 0x8000_0000 != 0 {
            self.psr[(v & 0x7F) as usize]
        } else {
            self.gpr[(v & 0xFFF) as usize]
        }
    }

    fn store(&mut self, reg: u32, v: u32) {
        if reg & 0x8000_0000 != 0 {
            // player status registers are the player's: set only through the commands that set them
        } else {
            self.gpr[(reg & 0xFFF) as usize] = v;
        }
    }

    fn rnd(&mut self, top: u32) -> u32 {
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 17;
        self.seed ^= self.seed << 5;
        if top == 0 { 0 } else { self.seed % top + 1 }
    }

    /// Runs commands from `at` until one plays or the object ends; MAX_COMMANDS in a row is an error.
    fn go(&mut self) -> Result<Next> {
        let mut since = 0usize;
        loop {
            let Some((obj, pc)) = self.at else { return Ok(Next::Stop("no object is running".into())) };
            since += 1;
            self.run += 1;
            if since > MAX_COMMANDS {
                self.at = None;
                return Err(format!("the disc's commands ran {MAX_COMMANDS} times without playing anything (a loop)"));
            }
            let Some(o) = self.bd.objects.get(obj as usize) else {
                self.at = None;
                return Err(format!("the commands go to movie object {obj}, which the disc doesn't have"));
            };
            let Some(&c) = o.cmds.get(pc) else {
                self.at = None;
                return Ok(Next::Stop(format!("movie object {obj} ended")));
            };
            self.at = Some((obj, pc + 1));
            let d = self.value(c.dst(), c.imm_dst());
            let s = self.value(c.src(), c.imm_src());
            match (c.group(), c.sub_group()) {
                (0, 0) => match c.branch() {
                    0 => {}
                    1 => self.at = Some((obj, d as usize)),
                    2 => {
                        self.at = None;
                        return Ok(Next::Stop("Break".into()));
                    }
                    b => return Err(format!("movie object {obj}, command {pc}: branch option {b}")),
                },
                (0, 1) => match c.branch() {
                    0 => self.at = Some((d as u16, 0)),
                    1 => return self.title(d),
                    2 => {
                        self.resume = Some((obj, pc + 1));
                        self.at = Some((d as u16, 0));
                    }
                    3 => {
                        self.resume = Some((obj, pc + 1));
                        return self.title(d);
                    }
                    4 => match self.resume.take() {
                        Some(r) => self.at = Some(r),
                        None => return Ok(Next::Stop("Resume with nothing to resume".into())),
                    },
                    b => return Err(format!("movie object {obj}, command {pc}: jump option {b}")),
                },
                (0, 2) => {
                    let cur = self.psr[6];
                    let (playlist, item, mark) = match c.branch() {
                        0 => (d, None, None),
                        1 => (d, Some(s as u16), None),
                        2 => (d, None, Some(s as u16)),
                        3 => return Ok(Next::Stop("TerminatePL".into())),
                        4 => (cur, Some(d as u16), None),
                        5 => (cur, None, Some(d as u16)),
                        b => return Err(format!("movie object {obj}, command {pc}: play option {b}")),
                    };
                    self.psr[6] = playlist;
                    self.psr[7] = item.unwrap_or(0) as u32;
                    return Ok(Next::Play { playlist, item, mark });
                }
                (1, _) => {
                    let ok = match c.compare() {
                        1 => d & s == s,
                        2 => d == s,
                        3 => d != s,
                        4 => d >= s,
                        5 => d > s,
                        6 => d <= s,
                        7 => d < s,
                        k => return Err(format!("movie object {obj}, command {pc}: compare option {k}")),
                    };
                    if !ok {
                        // a false comparison skips the command after it
                        self.at = Some((obj, pc + 2));
                    }
                }
                (2, 0) => {
                    let reg = c.dst();
                    let v = match c.set() {
                        1 => s,
                        2 => {
                            if !c.imm_src() {
                                self.store(c.src(), d);
                            }
                            s
                        }
                        3 => d.saturating_add(s),
                        4 => d.saturating_sub(s),
                        5 => d.wrapping_mul(s),
                        6 => d.checked_div(s).unwrap_or(d),
                        7 => d.checked_rem(s).unwrap_or(d),
                        8 => self.rnd(s),
                        9 => d & s,
                        10 => d | s,
                        11 => d ^ s,
                        12 => d | 1u32.checked_shl(s).unwrap_or(0),
                        13 => d & !1u32.checked_shl(s).unwrap_or(0),
                        14 => d.checked_shl(s).unwrap_or(0),
                        15 => d.checked_shr(s).unwrap_or(0),
                        k => return Err(format!("movie object {obj}, command {pc}: set option {k}")),
                    };
                    self.store(reg, v);
                }
                (2, 1) => {
                    // the system set commands (streams, timers, buttons, stills) act on a playlist playing: kept as
                    // far as the registers go
                    if c.set() == 1 {
                        // SetStream: the destination's flag bits say which numbers are given
                        if d & 0x8000_0000 != 0 {
                            self.psr[1] = (d >> 16) & 0xFF;
                        }
                        if d & 0x8000 != 0 {
                            self.psr[2] = d & 0xFFF;
                        }
                    }
                }
                (g, sg) => return Err(format!("movie object {obj}, command {pc}: command group {g}.{sg}")),
            }
        }
    }
}

// ---- paths ---------------------------------------------------------------------------------------------------------------

fn is_named(p: &Path, name: &str) -> bool {
    p.file_name().is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(name))
}

/// A disc path and the playlist it names (None: the disc's own).
pub fn split(path: &Path) -> (PathBuf, Option<u32>) {
    let s = path.to_string_lossy();
    match s.rfind(MARK) {
        Some(i) => (PathBuf::from(&s[..i]), Some(s[i + MARK.len()..].trim().parse().unwrap_or(u32::MAX))),
        None => (path.to_path_buf(), None),
    }
}

/// The path naming playlist `n` of the disc at `disc`.
pub fn playlist_path(disc: &Path, n: u32) -> PathBuf {
    PathBuf::from(format!("{}{MARK}{n}", split(disc).0.display()))
}

/// Whether `path` names a playlist ("|playlist=").
pub fn is_playlist(path: &Path) -> bool {
    path.to_string_lossy().contains(MARK)
}

fn has_bdmv(dir: &Path) -> bool {
    ["BDMV", "PRIVATE/AVCHD/BDMV", "AVCHD/BDMV"].iter().any(|r| {
        let b = dir.join(r);
        b.join("index.bdmv").is_file() || b.join("INDEX.BDM").is_file()
    })
}

/// Whether `path` names a Blu-ray or AVCHD disc or one of its playlists: the "|playlist=" form, a folder holding BDMV,
/// a BDMV folder, its index.bdmv (INDEX.BDM), or an image file or drive whose file system holds one.
pub fn is_bluray(path: &Path) -> bool {
    let s = path.to_string_lossy();
    if s.contains(MARK) {
        return true;
    }
    if super::block::is_device(&s) {
        return Disc::open(&s, &Options::default()).is_ok_and(|d| root_of(&d).is_some());
    }
    if path.is_dir() {
        return has_bdmv(path) || is_named(path, "BDMV") && (path.join("index.bdmv").is_file() || path.join("INDEX.BDM").is_file());
    }
    if is_named(path, "index.bdmv") || is_named(path, "INDEX.BDM") {
        return path.is_file() && path.parent().is_some_and(|p| is_named(p, "BDMV"));
    }
    let iso = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("iso"));
    iso && path.is_file() && Disc::open(&s, &Options::default()).is_ok_and(|d| root_of(&d).is_some())
}

/// Discs open somewhere, by path.
type OpenDiscs = Mutex<Vec<(PathBuf, Weak<Bluray>)>>;

fn open_discs() -> &'static OpenDiscs {
    static D: std::sync::OnceLock<OpenDiscs> = std::sync::OnceLock::new();
    D.get_or_init(|| Mutex::new(Vec::new()))
}

/// The disc at `path` (a playlist's path or the disc's), shared with the readers playing it.
pub fn bluray_of(path: &Path) -> Result<Arc<Bluray>> {
    let disc = split(path).0;
    let mut open = open_discs().lock().unwrap_or_else(|e| e.into_inner());
    open.retain(|(_, w)| w.strong_count() > 0);
    if let Some(d) = open.iter().find(|(p, _)| *p == disc).and_then(|(_, w)| w.upgrade()) {
        return Ok(d);
    }
    #[cfg(test)]
    super::count_read(&disc);
    let d = Arc::new(Bluray::open(&disc)?);
    open.push((disc, Arc::downgrade(&d)));
    Ok(d)
}

/// The playlist-path form of a disc's path: the playlist its first play plays (unchanged when it names one).
pub fn resolve(path: &Path) -> Result<PathBuf> {
    if is_playlist(path) {
        return Ok(path.to_path_buf());
    }
    let disc = split(path).0;
    let d = bluray_of(&disc)?;
    Ok(playlist_path(&disc, d.first_playlist().0))
}

/// The reader a playlist's path opens (net::open).
pub fn open_reader(path: &Path) -> Result<PlaylistReader> {
    let d = bluray_of(path)?;
    let n = match split(path).1 {
        Some(n) => n,
        None => d.first_playlist().0,
    };
    d.reader(n)
}

/// A playlist's name for a window's title and errors: "bd-h264, playlist 3".
pub fn display_name(path: &Path) -> Option<String> {
    let (disc, n) = split(path);
    let n = n?;
    let base = disc.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| disc.display().to_string());
    // a BDMV folder or its index file is named by the folder above it
    let base = if base.eq_ignore_ascii_case("BDMV") || base.eq_ignore_ascii_case("index.bdmv") || base.eq_ignore_ascii_case("INDEX.BDM") {
        disc.ancestors().find(|a| !is_named(a, "BDMV") && !is_named(a, "index.bdmv") && !is_named(a, "INDEX.BDM")).and_then(|a| a.file_name()).map(|s| s.to_string_lossy().into_owned()).unwrap_or(base)
    } else {
        base
    };
    Some(format!("{base}, playlist {n}"))
}

/// What rp_stats adds for a playlist being played: ,"disc":{layout, playlist, playlists, item, items, clip, chapter,
/// chapters, main, navigation, source, file_system, label}.
pub fn stats_json(path: &Path, position: f64, chapters: &[crate::media::Chapter]) -> String {
    use crate::json_str as q;
    let (Ok(d), (_, Some(n))) = (bluray_of(path), split(path)) else { return String::new() };
    let Ok(p) = d.playlist(n) else { return String::new() };
    let chapter = chapters.iter().rposition(|c| c.start <= position + 1e-3).map_or(1, |i| i + 1);
    let mut at = 0.0;
    let mut item = 0;
    for (k, i) in p.items.iter().enumerate() {
        if position + 1e-3 >= at {
            item = k;
        }
        at += i.seconds();
    }
    format!(
        ",\"disc\":{{\"layout\":\"bluray\",\"playlist\":{n},\"playlists\":{},\"item\":{},\"items\":{},\"clip\":{},\"chapter\":{chapter},\"chapters\":{},\"main\":{},\"navigation\":{},\"source\":{},\"file_system\":{},\"label\":{}}}",
        d.playlists.len(),
        item + 1,
        p.items.len(),
        q(&p.items[item].clip),
        chapters.len(),
        d.main_feature(),
        q(if d.is_bdj() { "bd-j" } else { "hdmv" }),
        q(d.disc.source),
        q(&d.disc.file_system),
        q(&d.disc.label)
    )
}

// ---- a playlist as one stream ----------------------------------------------------------------------------------------

/// One play item's run of a clip's source packets and where it sits in the playlist's stream.
#[derive(Clone, Debug)]
pub struct Segment {
    pub item: usize,
    pub file: String,
    /// Octets of the clip file: [from, to).
    pub from: u64,
    pub to: u64,
    /// Where it starts in the playlist stream.
    pub at: u64,
    /// Added to its time stamps (90 kHz) so the playlist's clock runs on.
    pub shift: i64,
    /// Added to each PID's continuity counter (carried on from the segment before).
    pub cc: Vec<(u16, u8)>,
    /// The playlist's time (90 kHz, on the stream's clock) at the item's IN time.
    pub start: i64,
}

impl Segment {
    fn len(&self) -> u64 {
        self.to - self.from
    }
}

pub struct PlaylistReader {
    pub bd: Arc<Bluray>,
    pub number: u32,
    pub segments: Vec<Segment>,
    len: u64,
    pos: u64,
    buf: Vec<u8>,
    buf_at: u64,
}

/// A PTS or DTS field (5 octets) moved by `shift` (90 kHz, modulo 2^33), its marker bits kept.
fn shift_stamp(f: &mut [u8], shift: i64) {
    let v = (((f[0] >> 1) & 7) as i64) << 30 | (f[1] as i64) << 22 | (((f[2] >> 1) as i64) << 15) | (f[3] as i64) << 7 | (f[4] >> 1) as i64;
    let n = (v + shift).rem_euclid(1 << 33);
    f[0] = (f[0] & 0xF1) | (((n >> 30) & 7) as u8) << 1;
    f[1] = (n >> 22) as u8;
    f[2] = (((n >> 15) & 0x7F) as u8) << 1 | (f[2] & 1);
    f[3] = (n >> 7) as u8;
    f[4] = ((n & 0x7F) as u8) << 1 | (f[4] & 1);
}

/// A source packet's time stamps moved and its continuity counter carried on (a packet that isn't one is left).
pub fn fix_packet(pk: &mut [u8], shift: i64, cc: &[(u16, u8)]) {
    if pk.len() < 192 || pk[4] != 0x47 {
        return;
    }
    let t = &mut pk[4..192];
    let pid = (((t[1] & 0x1F) as u16) << 8) | t[2] as u16;
    if let Some(&(_, d)) = cc.iter().find(|(p, _)| *p == pid) {
        t[3] = (t[3] & 0xF0) | ((t[3] & 15) + d) & 15;
    }
    if shift == 0 {
        return;
    }
    let afc = (t[3] >> 4) & 3;
    let mut at = 4;
    if afc & 2 != 0 {
        let alen = t[4] as usize;
        if alen >= 7 && t[5] & 0x10 != 0 && 5 + alen <= 188 {
            // the PCR base: 33 bits at the adaptation field's third octet
            let b = &mut t[6..12];
            let base = (b[0] as i64) << 25 | (b[1] as i64) << 17 | (b[2] as i64) << 9 | (b[3] as i64) << 1 | (b[4] >> 7) as i64;
            let n = (base + shift).rem_euclid(1 << 33);
            b[0] = (n >> 25) as u8;
            b[1] = (n >> 17) as u8;
            b[2] = (n >> 9) as u8;
            b[3] = (n >> 1) as u8;
            b[4] = (b[4] & 0x7F) | (((n & 1) as u8) << 7);
        }
        at = 5 + alen;
    }
    let pusi = t[1] & 0x40 != 0;
    if afc & 1 == 0 || !pusi || at + 19 > 188 {
        return;
    }
    let p = &mut t[at..];
    let sid = p[3];
    let has_header = p[..3] == [0, 0, 1] && sid >= 0xBD && !matches!(sid, 0xBE | 0xBF | 0xF0 | 0xF1 | 0xF2 | 0xF8 | 0xFF) && p[6] >> 6 == 2;
    if !has_header {
        return;
    }
    let flags = p[7] >> 6;
    if flags & 2 != 0 {
        shift_stamp(&mut p[9..14], shift);
    }
    if flags == 3 {
        shift_stamp(&mut p[14..19], shift);
    }
}

impl PlaylistReader {
    fn new(bd: Arc<Bluray>, number: u32) -> Result<PlaylistReader> {
        let pl = bd.playlist(number)?.clone();
        let leave = left_out_item();
        let mut segments: Vec<Segment> = Vec::new();
        let mut at = 0u64;
        // the playlist's clock: the first item's IN time, each later item following on
        let mut clock = pl.items[0].in_time as i64 * 2;
        for (k, it) in pl.items.iter().enumerate() {
            if leave == Some(k + 1) {
                continue;
            }
            let (file, size) = bd.stream_file(&it.clip)?;
            let size = size - size % PACKET;
            let info = bd.clip(&it.clip).ok();
            let (from, to) = match &info {
                Some(c) => item_span(c, it, size),
                None => (0, size),
            };
            if to <= from {
                return Err(format!("playlist {number}, play item {k}: no packets of {} between its IN and OUT times", it.clip));
            }
            let start = clock;
            let shift = start - it.in_time as i64 * 2;
            segments.push(Segment { item: k, file, from, to, at, shift, cc: Vec::new(), start });
            at += to - from;
            clock += (it.out_time - it.in_time) as i64 * 2;
        }
        if segments.is_empty() {
            return Err(format!("playlist {number} has nothing to play"));
        }
        let mut r = PlaylistReader { bd, number, segments, len: at, pos: 0, buf: Vec::new(), buf_at: u64::MAX };
        r.carry_counters()?;
        Ok(r)
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Each join's continuity counters carried on: a PID's counter in a segment starts one after where the segment
    /// before left it (as far as the octets either side of the join show).
    fn carry_counters(&mut self) -> Result<()> {
        for k in 1..self.segments.len() {
            let prev = self.segments[k - 1].clone();
            let tail_from = prev.to - prev.len().min(JOIN_SCAN) / PACKET * PACKET;
            let mut d = vec![0u8; (prev.to - tail_from) as usize];
            read_at(&self.bd.disc, &prev.file, tail_from, &mut d)?;
            let mut last: HashMap<u16, u8> = HashMap::new();
            for pk in d.as_chunks::<192>().0 {
                let mut pk = pk.to_vec();
                fix_packet(&mut pk, 0, &prev.cc);
                if let Some((pid, cc)) = counter(&pk) {
                    last.insert(pid, cc);
                }
            }
            let cur = &self.segments[k];
            let head = cur.len().min(JOIN_SCAN) / PACKET * PACKET;
            let mut d = vec![0u8; head as usize];
            read_at(&self.bd.disc, &cur.file, cur.from, &mut d)?;
            let mut first: HashMap<u16, u8> = HashMap::new();
            for pk in d.as_chunks::<192>().0 {
                if let Some((pid, cc)) = counter(pk) {
                    first.entry(pid).or_insert(cc);
                }
            }
            let mut v: Vec<(u16, u8)> = first.iter().filter_map(|(pid, &f)| last.get(pid).map(|&l| (*pid, (l + 1).wrapping_sub(f) & 15))).filter(|&(_, d)| d != 0).collect();
            v.sort();
            self.segments[k].cc = v;
        }
        Ok(())
    }

    /// The segment holding playlist-stream octet `at`.
    fn segment_at(&self, at: u64) -> usize {
        self.segments.partition_point(|s| s.at + s.len() <= at).min(self.segments.len() - 1)
    }

    fn fill(&mut self, at: u64) -> Result<()> {
        let k = self.segment_at(at);
        let s = self.segments[k].clone();
        let inside = (at - s.at) / PACKET * PACKET;
        let n = (s.len() - inside).min(CHUNK_PACKETS * PACKET);
        self.buf.resize(n as usize, 0);
        let mut buf = std::mem::take(&mut self.buf);
        let r = read_at(&self.bd.disc, &s.file, s.from + inside, &mut buf);
        self.buf = buf;
        r?;
        for pk in self.buf.as_chunks_mut::<192>().0 {
            fix_packet(pk, s.shift, &s.cc);
        }
        self.buf_at = s.at + inside;
        Ok(())
    }

    /// The entry points as (90 kHz time on the stream's clock, playlist-stream octet): where a seek starts looking.
    /// Empty with REELPORT_TEST_BD_NO_EP_MAP=1 or when no clip has a map.
    pub fn time_index(&self) -> Vec<(i64, u64)> {
        if ep_map_off() {
            return Vec::new();
        }
        let Ok(pl) = self.bd.playlist(self.number) else { return Vec::new() };
        let mut out = Vec::new();
        for s in &self.segments {
            let it = &pl.items[s.item];
            let Ok(c) = self.bd.clip(&it.clip) else { continue };
            let (lo, hi) = stc_span(&c, it);
            for e in c.video_ep() {
                let byte = e.spn as u64 * PACKET;
                if e.spn < lo || e.spn >= hi || byte < s.from || byte >= s.to {
                    continue;
                }
                out.push((e.pts as i64 + s.shift, s.at + byte - s.from));
            }
        }
        out.sort_by_key(|e| e.0);
        out
    }

    /// Each chapter's start (90 kHz, on the stream's clock).
    pub fn chapter_times(&self) -> Vec<i64> {
        let Ok(pl) = self.bd.playlist(self.number) else { return Vec::new() };
        let mut v: Vec<i64> = pl
            .chapters()
            .iter()
            .filter_map(|m| {
                let s = self.segments.iter().find(|s| s.item == m.item as usize)?;
                let it = &pl.items[m.item as usize];
                Some(s.start + (m.time as i64 - it.in_time as i64).max(0) * 2)
            })
            .collect();
        v.sort();
        v.dedup();
        v
    }

    /// Each segment's start (90 kHz, on the stream's clock).
    pub fn item_times(&self) -> Vec<i64> {
        self.segments.iter().map(|s| s.start).collect()
    }
}

/// A transport packet's PID and continuity counter, when it carries a payload.
fn counter(pk: &[u8]) -> Option<(u16, u8)> {
    let t = pk.get(4..192)?;
    if t[0] != 0x47 || (t[3] >> 4) & 1 == 0 {
        return None;
    }
    Some(((((t[1] & 0x1F) as u16) << 8) | t[2] as u16, t[3] & 15))
}

fn read_at(disc: &Disc, file: &str, at: u64, out: &mut [u8]) -> Result<()> {
    let n = disc.read(file, at, out)?;
    if n < out.len() {
        return Err(format!("{file} ends at {} octets", at + n as u64));
    }
    Ok(())
}

/// The source packets of a clip's STC sequence `it.stc_id`: [first, end).
fn stc_span(c: &Clip, it: &PlayItem) -> (u32, u32) {
    let k = it.stc_id as usize;
    let lo = c.stc.get(k).map_or(0, |s| s.spn_start);
    let hi = c.stc.get(k + 1).map_or(u32::MAX, |s| s.spn_start);
    (lo, hi)
}

/// The octets of a clip file an item plays: from the entry point at or before its IN time (the STC sequence's start
/// when the IN time is at or before its first entry point) to the first entry point after its OUT time (the clip's end
/// when there is none).
fn item_span(c: &Clip, it: &PlayItem, size: u64) -> (u64, u64) {
    let (lo, hi) = stc_span(c, it);
    let ep: Vec<&EntryPoint> = c.video_ep().iter().filter(|e| e.spn >= lo && e.spn < hi).collect();
    let (tin, tout) = (it.in_time as u64 * 2, it.out_time as u64 * 2);
    let seq = c.stc.get(it.stc_id as usize);
    let from = if seq.is_none_or(|s| it.in_time <= s.start) || ep.first().is_none_or(|e| tin <= e.pts) {
        lo as u64 * PACKET
    } else {
        ep.iter().rev().find(|e| e.pts <= tin).map_or(lo as u64, |e| e.spn as u64) * PACKET
    };
    let to = if seq.is_none_or(|s| it.out_time >= s.end) {
        (hi as u64).saturating_mul(PACKET).min(size)
    } else {
        ep.iter().find(|e| e.pts > tout).map_or(size, |e| e.spn as u64 * PACKET).min(size)
    };
    (from.min(size), to)
}

impl Read for PlaylistReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.len || out.is_empty() {
            return Ok(0);
        }
        let inside = self.buf_at != u64::MAX && self.pos >= self.buf_at && self.pos < self.buf_at + self.buf.len() as u64;
        if !inside {
            self.fill(self.pos).map_err(std::io::Error::other)?;
        }
        let off = (self.pos - self.buf_at) as usize;
        let n = (self.buf.len() - off).min(out.len());
        out[..n].copy_from_slice(&self.buf[off..off + n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for PlaylistReader {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let p = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::End(d) => self.len.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        };
        self.pos = p.ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "a seek before the start"))?;
        Ok(self.pos)
    }
}
