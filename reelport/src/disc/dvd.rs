//! DVD-Video titles: a disc's information files read (ifo.rs), and a title played as one stream. A title is its program
//! chains' cells in order, each a run of sectors of its title set's title VOBs (VTS_nn_1.VOB to VTS_nn_9.VOB read as one
//! run of sectors), joined into a single Read + Seek (`TitleReader`) that the MPEG program stream reader, the sound
//! reader, the probe and the strip read as they read a file (net::Input::Title).
//!
//! A title is named by a path: the disc's own path (a folder holding VIDEO_TS, the VIDEO_TS folder, its VIDEO_TS.IFO,
//! an image file, a drive), then "|title=" and its number (`|` can't be part of a Windows file name). The disc's path
//! alone names its default title: the one the first-play chain jumps to when it jumps to a title, else title 1 (menus
//! come later).
//!
//! Every sector a title reader hands out is checked for PES packets marked scrambled; a disc with any is refused with
//! PROTECTED.

use super::ifo::{self, Pgc, Vmg, Vts};
use super::{Disc, Options};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

pub type Result<T> = std::result::Result<T, String>;

/// The one sentence a disc whose sectors are marked scrambled gets.
pub const PROTECTED: &str = "This disc is copy-protected, and Latheport doesn't play protected discs.";

/// An error's text as the host sees it: the sentence alone when the disc was refused, whatever the steps above it
/// put in front ("can't open ...: ").
pub fn plain(text: &str) -> &str {
    if text.contains(PROTECTED) { PROTECTED } else { text }
}

const SECTOR: u64 = 2048;
/// Sectors a title reader reads at a time.
const CHUNK: u64 = 32;
/// Sectors at a title's start looked at when it is opened.
const OPEN_CHECK: u64 = 64;
/// Sectors at each other title's start looked at when the titles are listed.
const LIST_CHECK: u64 = 8;
const MARK: &str = "|title=";
/// A run of a PGC's cells the navigation plays (nav.rs): "|pgc=", then the domain (fp, vmgm, vtsm, title), the title
/// set, the PGC and the first and last cell, comma-separated.
const PART_MARK: &str = "|pgc=";

/// A part's path fields (see PART_MARK).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PartSpec {
    pub dom: super::nav::Domain,
    pub pgcn: u16,
    pub first: u16,
    pub last: u16,
}

/// Which VOBs a title or part reads: a title set's title VOBs, or the menu VOBs of a title set (0: the VMG's).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Vobs {
    Title(u8),
    Menu(u8),
}

/// The part a path names, if it is a part's.
pub fn part_of(path: &Path) -> Option<PartSpec> {
    use super::nav::Domain;
    let s = path.to_string_lossy();
    let i = s.rfind(PART_MARK)?;
    let f: Vec<&str> = s[i + PART_MARK.len()..].split(',').map(|x| x.trim()).collect();
    let [dom, vts, pgcn, first, last] = f.as_slice() else { return None };
    let vts: u8 = vts.parse().ok()?;
    let dom = match *dom {
        "fp" => Domain::FirstPlay,
        "vmgm" => Domain::Vmgm,
        "vtsm" => Domain::Vtsm(vts),
        "title" => Domain::Title(vts),
        _ => return None,
    };
    Some(PartSpec { dom, pgcn: pgcn.parse().ok()?, first: first.parse().ok()?, last: last.parse().ok()? })
}

/// The path naming a part of the disc at `disc`.
pub fn part_path(disc: &Path, p: &PartSpec) -> PathBuf {
    use super::nav::Domain;
    let dom = match p.dom {
        Domain::FirstPlay => "fp",
        Domain::Vmgm => "vmgm",
        Domain::Vtsm(_) => "vtsm",
        Domain::Title(_) => "title",
    };
    PathBuf::from(format!("{}{PART_MARK}{dom},{},{},{},{}", split(disc).0.display(), p.dom.vts(), p.pgcn, p.first, p.last))
}

/// The test switch REELPORT_TEST_DVD_LEAVE_OUT_CELL=N leaves cell N (1-based, in play order) out of every title opened:
/// the control for the gates that check a title plays on with no gap.
fn left_out_cell() -> Option<usize> {
    std::env::var("REELPORT_TEST_DVD_LEAVE_OUT_CELL").ok().and_then(|v| v.parse().ok()).filter(|&n| n > 0)
}

/// The test switch REELPORT_TEST_DVD_NO_TIME_MAP=1: seeks bisect the title instead of starting from its time map.
pub fn time_map_off() -> bool {
    std::env::var("REELPORT_TEST_DVD_NO_TIME_MAP").is_ok_and(|v| v == "1")
}

/// A disc path and the title it names (None: the default title).
pub fn split(path: &Path) -> (PathBuf, Option<u32>) {
    let s = path.to_string_lossy();
    if let Some(i) = s.rfind(PART_MARK) {
        // a part: the disc, no title
        return (PathBuf::from(&s[..i]), None);
    }
    match s.rfind(MARK) {
        Some(i) => (PathBuf::from(&s[..i]), s[i + MARK.len()..].trim().parse().ok().or(Some(0))),
        None => (path.to_path_buf(), None),
    }
}

/// The path naming title `n` of the disc at `disc`.
pub fn title_path(disc: &Path, n: u32) -> PathBuf {
    PathBuf::from(format!("{}{MARK}{n}", split(disc).0.display()))
}

/// Whether `path` names a DVD title: the "|title=" form, a folder holding VIDEO_TS/VIDEO_TS.IFO, a VIDEO_TS folder,
/// a VIDEO_TS.IFO file, or an image file or drive whose file system holds VIDEO_TS/VIDEO_TS.IFO.
pub fn is_disc(path: &Path) -> bool {
    let s = path.to_string_lossy();
    if s.contains(MARK) || s.contains(PART_MARK) {
        return true;
    }
    if super::block::is_device(&s) {
        return Disc::open(&s, &Options::default()).is_ok_and(|d| d.layout() == "dvd");
    }
    if path.is_dir() {
        return path.join("VIDEO_TS").join("VIDEO_TS.IFO").is_file() || path.join("VIDEO_TS.IFO").is_file() && is_named(path, "VIDEO_TS");
    }
    if is_named(path, "VIDEO_TS.IFO") {
        return path.is_file();
    }
    let iso = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("iso"));
    iso && path.is_file() && Disc::open(&s, &Options::default()).is_ok_and(|d| d.layout() == "dvd")
}

fn is_named(p: &Path, name: &str) -> bool {
    p.file_name().is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case(name))
}

/// One VOB file of a title set's title VOBs: its path on the disc and how many sectors it holds.
#[derive(Clone, Debug)]
struct VobFile {
    path: String,
    first: u64,
    sectors: u64,
}

/// A title set: its information file and its title VOBs.
#[derive(Debug)]
pub struct TitleSet {
    pub ifo: Vts,
    vobs: Vec<VobFile>,
    /// The menu VOBs (VTS_nn_0.VOB).
    menu_vobs: Vec<VobFile>,
    pub sectors: u64,
    /// Read from the .BUP copy (the .IFO could not be read).
    pub backup: bool,
}

/// One cell in play order: its PGC (0-based) and cell (0-based) in that chain, and where its octets start in the title
/// stream.
#[derive(Clone, Debug)]
pub struct PlayCell {
    pub pgc: usize,
    pub cell: usize,
    pub first: u64,
    pub sectors: u64,
    pub start: u64,
    /// Seconds from the title's start by the cells' playback times.
    pub at: f64,
    pub secs: f64,
}

/// A title's cells in play order and its chapters.
#[derive(Clone, Debug)]
pub struct Title {
    pub number: u32,
    pub vts: u8,
    pub ttn: u8,
    pub angles: u8,
    pub cells: Vec<PlayCell>,
    /// Each chapter's first cell (an index into `cells`).
    pub chapters: Vec<usize>,
    /// The PGCs played (1-based numbers in the title set).
    pub pgcs: Vec<u16>,
    /// Seconds by the PGCs' playback times.
    pub length: f64,
    /// Octets in the title stream.
    pub len: u64,
    /// The VOBs it reads (a title's own; a part's: its domain's).
    pub vobs: Vobs,
    /// A part (the navigation's run of a PGC's cells) rather than a title.
    pub part: Option<PartSpec>,
}

/// A disc's DVD-Video structure.
pub struct Dvd {
    pub disc: Arc<Disc>,
    /// The disc's path as given (without a title).
    pub path: PathBuf,
    pub vmg: Vmg,
    /// Read from VIDEO_TS.BUP.
    pub vmg_backup: bool,
    /// Title set n at n - 1; an error for one that can't be read.
    pub sets: Vec<std::result::Result<TitleSet, String>>,
    pub notes: Vec<String>,
    /// Whether any title's first sectors are marked scrambled (looked at once, on the first open of a title).
    marked: std::sync::OnceLock<bool>,
    /// The VMG's menu VOBs (VIDEO_TS.VOB).
    vmg_vobs: Vec<VobFile>,
}

/// A VOB file of the disc as a run of sectors (none when the disc doesn't have it).
fn vob_file(disc: &Disc, path: &str) -> Vec<VobFile> {
    disc.find(path).map(|e| VobFile { path: path.into(), first: 0, sectors: e.size.div_ceil(SECTOR) }).into_iter().collect()
}

/// An information file's octets, at most MAX_IFO.
fn whole(disc: &Disc, path: &str) -> Result<Vec<u8>> {
    let e = disc.find(path).ok_or_else(|| format!("no {path} on the disc"))?;
    if e.size > ifo::MAX_IFO {
        return Err(format!("{path} is {} octets (an information file is at most {})", e.size, ifo::MAX_IFO));
    }
    let mut d = vec![0u8; e.size as usize];
    let n = disc.read(path, 0, &mut d)?;
    d.truncate(n);
    Ok(d)
}

/// An information file parsed, from its .BUP copy when the .IFO can't be read or parsed: (it, from the backup).
fn with_backup<T>(disc: &Disc, ifo_path: &str, parse: impl Fn(&[u8]) -> Result<T>) -> Result<(T, bool)> {
    let first = whole(disc, ifo_path).and_then(|d| parse(&d));
    match first {
        Ok(v) => Ok((v, false)),
        Err(e) => {
            let bup = format!("{}.BUP", ifo_path.trim_end_matches(".IFO"));
            match whole(disc, &bup).and_then(|d| parse(&d)) {
                Ok(v) => Ok((v, true)),
                Err(e2) => Err(format!("{e}; the backup {} can't be read either: {e2}", bup.rsplit('/').next().unwrap_or(&bup))),
            }
        }
    }
}

impl Dvd {
    /// Opens the disc at `path` (any form `is_disc` takes, without a title) and reads its information files.
    pub fn open(path: &Path) -> Result<Dvd> {
        let s = path.to_string_lossy().into_owned();
        // VIDEO_TS.IFO given: its folder
        let at = if is_named(path, "VIDEO_TS.IFO") { path.parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or(s.clone()) } else { s.clone() };
        let disc = Disc::open(&at, &Options::default())?;
        if disc.layout() != "dvd" {
            return Err(format!("{} holds no DVD-Video (no VIDEO_TS/VIDEO_TS.IFO)", path.display()));
        }
        Dvd::from_disc(Arc::new(disc), path)
    }

    pub fn from_disc(disc: Arc<Disc>, path: &Path) -> Result<Dvd> {
        let mut notes = Vec::new();
        let (vmg, vmg_backup) = with_backup(&disc, "VIDEO_TS/VIDEO_TS.IFO", ifo::vmg)?;
        if vmg_backup {
            notes.push("VIDEO_TS.IFO can't be read: VIDEO_TS.BUP was read instead".into());
        }
        let count = vmg.titles.iter().map(|t| t.vts).max().unwrap_or(0).max(vmg.title_sets.min(99) as u8);
        let mut sets = Vec::new();
        for n in 1..=count {
            let name = format!("VIDEO_TS/VTS_{n:02}_0.IFO");
            let set = with_backup(&disc, &name, |d| ifo::vts(d, &name[9..])).map(|(ifo, backup)| {
                let mut vobs = Vec::new();
                let mut first = 0;
                for k in 1..=9 {
                    let p = format!("VIDEO_TS/VTS_{n:02}_{k}.VOB");
                    let Some(e) = disc.find(&p) else { break };
                    let sectors = e.size.div_ceil(SECTOR);
                    vobs.push(VobFile { path: p, first, sectors });
                    first += sectors;
                }
                TitleSet { ifo, vobs, menu_vobs: vob_file(&disc, &format!("VIDEO_TS/VTS_{n:02}_0.VOB")), sectors: first, backup }
            });
            match &set {
                Ok(t) if t.backup => notes.push(format!("VTS_{n:02}_0.IFO can't be read: its .BUP was read instead")),
                Err(e) => notes.push(format!("title set {n} can't be read: {e}")),
                _ => {}
            }
            sets.push(set);
        }
        let vmg_vobs = vob_file(&disc, "VIDEO_TS/VIDEO_TS.VOB");
        if let Some(e) = &vmg.menu_error {
            notes.push(format!("the disc's menus can't be read: {e}"));
        }
        for (k, s) in sets.iter().enumerate() {
            if let Some(e) = s.as_ref().ok().and_then(|s| s.ifo.menu_error.as_ref()) {
                notes.push(format!("title set {}'s menus can't be read: {e}", k + 1));
            }
        }
        Ok(Dvd { disc, path: split(path).0, vmg, vmg_backup, sets, notes, marked: std::sync::OnceLock::new(), vmg_vobs })
    }

    pub fn title_count(&self) -> u32 {
        self.vmg.titles.len() as u32
    }

    /// The title the first-play chain jumps to (an unconditional JumpTT before any other jump), if any.
    pub fn first_play_title(&self) -> Option<u32> {
        let fp = self.vmg.first_play.as_ref()?;
        for c in &fp.pre {
            let kind = c[0] >> 5;
            if kind == 1 {
                // a jump: JumpTT with no comparison names the title in octet 5
                let jump_tt = c[0] & 0x10 != 0 && (c[1] >> 4) & 7 == 0 && c[1] & 15 == 2;
                return (jump_tt && c[5] >= 1 && (c[5] as u32) <= self.title_count()).then_some(c[5] as u32);
            }
        }
        None
    }

    /// The title a disc's path alone plays: the first-play title, else title 1.
    pub fn default_title(&self) -> u32 {
        self.first_play_title().unwrap_or(1)
    }

    /// Title `n` (1-based): its cells in play order, chapters and length.
    pub fn title(&self, n: u32) -> Result<Title> {
        let count = self.title_count();
        let e = n.checked_sub(1).and_then(|i| self.vmg.titles.get(i as usize)).ok_or_else(|| format!("the disc has no title {n} (it has {count})"))?;
        let set = self.sets.get((e.vts as usize).wrapping_sub(1)).ok_or_else(|| format!("title {n} is in title set {}, which the disc doesn't have", e.vts))?;
        let set = set.as_ref().map_err(|err| format!("title {n}: {err}"))?;
        let ptt = set.ifo.ptt.get((e.ttn as usize).wrapping_sub(1)).ok_or_else(|| format!("title {n}: title set {} has no title {}", e.vts, e.ttn))?;
        if ptt.is_empty() {
            return Err(format!("title {n} has no chapters"));
        }
        // the PGCs the chapters are in, in order of their first chapter
        let mut pgcs: Vec<u16> = Vec::new();
        for &(pgcn, _) in ptt {
            if !pgcs.contains(&pgcn) {
                pgcs.push(pgcn);
            }
        }
        let leave_out = left_out_cell();
        let mut cells: Vec<PlayCell> = Vec::new();
        let mut index: Vec<(u16, usize, usize)> = Vec::new();
        let (mut start, mut at, mut length) = (0u64, 0.0, 0.0);
        for &pgcn in &pgcs {
            let p = set.ifo.pgcs.get((pgcn as usize).wrapping_sub(1)).ok_or_else(|| format!("title {n}: chapter in program chain {pgcn}, which title set {} doesn't have", e.vts))?;
            length += p.time.secs();
            for (ci, c) in p.cells.iter().enumerate() {
                // an angle block: its first angle (the others are its middle and last cells)
                if c.block == 1 && matches!(c.kind, 2 | 3) {
                    continue;
                }
                let end = c.last_sector as u64 + 1;
                if end > set.sectors {
                    return Err(format!("title {n}: cell {} ends at sector {} of the title VOBs, which hold {}", ci + 1, c.last_sector, set.sectors));
                }
                index.push((pgcn, ci, cells.len()));
                let secs = c.time.secs();
                // cell 1 always plays (the title's start is read from it)
                if leave_out == Some(index.len()) && index.len() > 1 {
                    // the gate's control: this cell is not played (its chapter starts at the next one)
                    index.last_mut().unwrap().2 = usize::MAX;
                    at += secs;
                    continue;
                }
                cells.push(PlayCell { pgc: pgcn as usize - 1, cell: ci, first: c.first_sector as u64, sectors: c.sectors(), start, at, secs });
                start += c.sectors() * SECTOR;
                at += secs;
            }
        }
        if cells.is_empty() {
            return Err(format!("title {n} has no cells"));
        }
        let mut chapters = Vec::new();
        for (k, &(pgcn, pgn)) in ptt.iter().enumerate() {
            let p = &set.ifo.pgcs[pgcn as usize - 1];
            let first = *p.programs.get((pgn as usize).wrapping_sub(1)).ok_or_else(|| format!("title {n}: chapter {} is program {pgn} of a chain with {}", k + 1, p.programs.len()))?;
            let ci = first as usize - 1;
            // the cell itself, or (an angle cell or one left out) the next one played
            let pos = index.iter().position(|&(g, c, _)| g == pgcn && c >= ci).map(|i| index[i..].iter().find(|x| x.2 != usize::MAX).map_or(cells.len() - 1, |x| x.2));
            chapters.push(pos.unwrap_or(0));
        }
        Ok(Title { number: n, vts: e.vts, ttn: e.ttn, angles: e.angles, len: start, cells, chapters, pgcs, length, vobs: Vobs::Title(e.vts), part: None })
    }

    /// A part: cells `first`..=`last` of a PGC of a domain (the first-play chain's and the VMG menus' cells are in
    /// VIDEO_TS.VOB, a title set menu's in VTS_nn_0.VOB, a title's in its title VOBs). Its programs are its chapters.
    pub fn part(&self, p: &PartSpec) -> Result<Title> {
        use super::nav::Domain;
        let pgc = self.pgc_in(p.dom, p.pgcn)?;
        let vobs = match p.dom {
            Domain::FirstPlay | Domain::Vmgm => Vobs::Menu(0),
            Domain::Vtsm(v) => Vobs::Menu(v),
            Domain::Title(v) => Vobs::Title(v),
        };
        let files = self.vob_files(vobs)?;
        let total: u64 = files.iter().map(|f| f.sectors).sum();
        let n = pgc.cells.len() as u16;
        if p.first == 0 || p.first > p.last || p.last > n {
            return Err(format!("cells {} to {} of a PGC with {n}", p.first, p.last));
        }
        let (mut cells, mut chapters) = (Vec::new(), Vec::new());
        let (mut start, mut at) = (0u64, 0.0);
        for ci in (p.first - 1) as usize..p.last as usize {
            let c = &pgc.cells[ci];
            if c.block == 1 && matches!(c.kind, 2 | 3) {
                continue;
            }
            if c.last_sector as u64 + 1 > total {
                return Err(format!("cell {} ends at sector {} of VOBs that hold {total}", ci + 1, c.last_sector));
            }
            if pgc.programs.contains(&(ci as u8 + 1)) || cells.is_empty() {
                chapters.push(cells.len());
            }
            let secs = c.time.secs();
            cells.push(PlayCell { pgc: (p.pgcn as usize).saturating_sub(1), cell: ci, first: c.first_sector as u64, sectors: c.sectors(), start, at, secs });
            start += c.sectors() * SECTOR;
            at += secs;
        }
        if cells.is_empty() {
            return Err("the part has no cells".into());
        }
        let vts = p.dom.vts();
        Ok(Title { number: 0, vts, ttn: 0, angles: 1, len: start, cells, chapters, pgcs: vec![p.pgcn], length: at, vobs, part: Some(*p) })
    }

    /// PGC `pgcn` of a domain (the first unit of a menu table).
    pub fn pgc_in(&self, dom: super::nav::Domain, pgcn: u16) -> Result<&Pgc> {
        use super::nav::Domain;
        let i = (pgcn as usize).wrapping_sub(1);
        let none = || format!("no PGC {pgcn} in the {}", dom.name());
        match dom {
            Domain::FirstPlay => self.vmg.first_play.as_ref().ok_or_else(|| "no first-play chain".to_string()),
            Domain::Vmgm => self.vmg.menus.first().and_then(|lu| lu.pgcs.get(i)).ok_or_else(none),
            Domain::Vtsm(v) | Domain::Title(v) => {
                let set = self.sets.get((v as usize).wrapping_sub(1)).ok_or_else(|| format!("no title set {v}"))?.as_ref().map_err(|e| e.clone())?;
                let list = if dom.is_menu() { set.ifo.menus.first().map(|lu| &lu.pgcs[..]).unwrap_or(&[]) } else { &set.ifo.pgcs[..] };
                list.get(i).ok_or_else(none)
            }
        }
    }

    /// The VOB files of a kind (as one run of sectors).
    fn vob_files(&self, v: Vobs) -> Result<&[VobFile]> {
        let set = |n: u8| self.sets.get((n as usize).wrapping_sub(1)).and_then(|s| s.as_ref().ok()).ok_or_else(|| format!("title set {n} can't be read"));
        Ok(match v {
            Vobs::Menu(0) => &self.vmg_vobs,
            Vobs::Menu(n) => &set(n)?.menu_vobs,
            Vobs::Title(n) => &set(n)?.vobs,
        })
    }

    fn set_of(&self, t: &Title) -> &TitleSet {
        self.sets[t.vts as usize - 1].as_ref().expect("title() checked it")
    }

    /// The PGC a title's first chapter (a part's PGC) is in.
    pub fn first_pgc(&self, t: &Title) -> &Pgc {
        match &t.part {
            Some(p) => self.pgc_in(p.dom, p.pgcn).expect("part() checked it"),
            None => &self.set_of(t).ifo.pgcs[t.pgcs[0] as usize - 1],
        }
    }

    /// A title's (or part's) video, sound and subpicture attributes: a menu's are its VOBs'.
    pub fn attrs(&self, t: &Title) -> (ifo::VideoAttr, &[ifo::AudioAttr], &[ifo::SubAttr]) {
        match t.vobs {
            Vobs::Menu(0) => (self.vmg.menu_video, &self.vmg.menu_audio, &self.vmg.menu_subs),
            Vobs::Menu(_) => {
                let s = &self.set_of(t).ifo;
                (s.menu_video, &s.menu_audio, &s.menu_subs)
            }
            Vobs::Title(_) => {
                let s = &self.set_of(t).ifo;
                (s.video, &s.audio, &s.subs)
            }
        }
    }

    /// Sector `s` of a run of VOB files into `buf` (whole sectors).
    fn vobs_read(&self, files: &[VobFile], s: u64, buf: &mut [u8]) -> Result<()> {
        let mut done = 0;
        let mut sector = s;
        while done < buf.len() {
            let f = files.iter().find(|f| sector >= f.first && sector < f.first + f.sectors).ok_or_else(|| format!("sector {sector} is past the end of the VOBs"))?;
            let take = (((f.first + f.sectors - sector) * SECTOR) as usize).min(buf.len() - done);
            let got = self.disc.read(&f.path, (sector - f.first) * SECTOR, &mut buf[done..done + take])?;
            if got < take {
                // a VOB that isn't a whole number of sectors: the rest reads as zeros
                buf[done + got..done + take].fill(0);
            }
            done += take;
            sector += (take as u64).div_ceil(SECTOR);
        }
        Ok(())
    }

    /// Whether the first `n` sectors of title `t` hold a PES packet marked scrambled.
    fn title_marked(&self, t: &Title, n: u64) -> Result<bool> {
        let files = self.vob_files(t.vobs)?;
        let c = &t.cells[0];
        let k = n.min(c.sectors);
        let mut buf = vec![0u8; (k * SECTOR) as usize];
        self.vobs_read(files, c.first, &mut buf)?;
        Ok(buf.chunks(SECTOR as usize).any(marked))
    }

    /// Whether the first sectors of any title are marked scrambled: a disc with such a title is refused whichever
    /// title is asked for (a title that can't be read counts as unmarked).
    fn any_title_marked(&self) -> bool {
        *self.marked.get_or_init(|| {
            (1..=self.title_count()).any(|n| self.title(n).is_ok_and(|t| self.title_marked(&t, LIST_CHECK).unwrap_or(false)))
        })
    }

    /// The titles as JSON (see reelport.h, rp_disc_titles_json); a disc whose titles are marked scrambled gives
    /// PROTECTED instead.
    pub fn json(&self) -> Result<String> {
        use crate::json_str as q;
        let mut titles = Vec::new();
        for n in 1..=self.title_count() {
            match self.title(n) {
                Ok(t) => {
                    if self.title_marked(&t, LIST_CHECK)? {
                        return Err(PROTECTED.into());
                    }
                    titles.push(self.title_json(&t));
                }
                Err(e) => titles.push(format!("{{\"title\":{n},\"error\":{}}}", q(&e))),
            }
        }
        let notes: Vec<String> = self.disc.notes.iter().chain(&self.notes).map(|n| q(n)).collect();
        Ok(format!(
            "{{\"layout\":\"dvd\",\"source\":{},\"name\":{},\"file_system\":{},\"label\":{},\"provider\":{},\"region_mask\":{},\"first_play_title\":{},\"default_title\":{},\"notes\":[{}],\"titles\":[{}]}}",
            q(self.disc.source),
            q(&self.disc.name),
            q(&self.disc.file_system),
            q(&self.disc.label),
            q(&self.vmg.provider),
            self.vmg.region_mask,
            self.first_play_title().map_or("null".into(), |t| t.to_string()),
            self.default_title(),
            notes.join(","),
            titles.join(",")
        ))
    }

    /// One title as JSON: its number, title set, length, chapters (start and length by the cells' playback times),
    /// angles, cells, video, and the sound and subpicture streams its first chain has.
    pub fn title_json(&self, t: &Title) -> String {
        use crate::media::json_num as f;
        use crate::json_str as q;
        let set = self.set_of(t);
        let v = &set.ifo.video;
        let p = self.first_pgc(t);
        let starts: Vec<f64> = t.chapters.iter().map(|&c| t.cells[c].at).collect();
        let chapters: Vec<String> = starts.iter().enumerate().map(|(i, &s)| {
            let end = starts.get(i + 1).copied().unwrap_or(t.length);
            format!("{{\"start\":{},\"length\":{}}}", f(s), f((end - s).max(0.0)))
        }).collect();
        let audio: Vec<String> = set.ifo.audio.iter().enumerate().filter(|(i, _)| p.audio[*i].is_some()).map(|(i, a)| {
            let (sid, sub) = a.stream_id(p.audio[i].unwrap_or(i as u8));
            format!(
                "{{\"stream\":{i},\"format\":{},\"language\":{},\"channels\":{},\"rate\":{},\"bits\":{},\"extension\":{},\"stream_id\":{},\"name\":{}}}",
                q(a.format()), q(&a.lang), a.channels, a.rate, a.bits, a.extension, track_id(sid, sub), q(&sound_name(a))
            )
        }).collect();
        let subs: Vec<String> = set.ifo.subs.iter().enumerate().filter_map(|(i, s)| {
            let ids = p.subs.get(i).copied().flatten()?;
            let id = ids[if v.wide { 1 } else { 0 }];
            Some(format!("{{\"stream\":{i},\"language\":{},\"extension\":{},\"stream_id\":{},\"name\":{}}}", q(&s.lang), s.extension, track_id(0xBD, Some(0x20 + id)), q(&language_name(&s.lang))))
        }).collect();
        format!(
            "{{\"title\":{},\"titleset\":{},\"title_in_set\":{},\"length\":{},\"chapters\":[{}],\"angles\":{},\"cells\":{},\"sectors\":{},\"video\":{{\"format\":{},\"aspect\":{},\"width\":{},\"height\":{},\"mpeg2\":{},\"letterboxed\":{},\"pan_scan\":{},\"letterbox\":{},\"film\":{}}},\"audio\":[{}],\"subpictures\":[{}]}}",
            t.number, t.vts, t.ttn, f(t.length), chapters.join(","), t.angles, t.cells.len(), t.len / SECTOR,
            q(if v.pal { "PAL" } else { "NTSC" }), q(v.aspect()), v.width, v.height, v.mpeg2, v.letterboxed,
            v.wide && !v.no_pan_scan, v.wide && !v.no_letterbox, v.film, audio.join(","), subs.join(",")
        )
    }

    /// A reader over title `n`'s cells (n 0: the default title); refused with PROTECTED when its first sectors are
    /// marked scrambled.
    pub fn reader(self: &Arc<Dvd>, n: u32) -> Result<TitleReader> {
        let n = if n == 0 { self.default_title() } else { n };
        let t = Arc::new(self.title(n)?);
        if self.title_marked(&t, OPEN_CHECK)? || self.any_title_marked() {
            return Err(PROTECTED.into());
        }
        let mut r = TitleReader { dvd: self.clone(), title: t, pos: 0, buf: Vec::new(), buf_at: u64::MAX };
        r.first_ptm();
        Ok(r)
    }

    /// A reader over a part; refused as a title is.
    pub fn part_reader(self: &Arc<Dvd>, p: &PartSpec) -> Result<TitleReader> {
        let t = Arc::new(self.part(p)?);
        if self.title_marked(&t, OPEN_CHECK)? || self.any_title_marked() {
            return Err(PROTECTED.into());
        }
        Ok(TitleReader { dvd: self.clone(), title: t, pos: 0, buf: Vec::new(), buf_at: u64::MAX })
    }

    /// The NAV packs of a part, in play order: (title-stream octet of the pack, its PCI). The VOBU address map gives
    /// where they are (else every sector of the part is looked at); at most `cap` sectors are read.
    pub fn nav_packs(&self, t: &Title, cap: usize) -> Result<Vec<(u64, super::pci::Pci)>> {
        let mut reads = 0;
        let files = self.vob_files(t.vobs)?;
        let map: &[u32] = match t.vobs {
            Vobs::Menu(0) => &self.vmg.menu_vobus,
            Vobs::Menu(_) => &self.set_of(t).ifo.menu_vobus,
            Vobs::Title(_) => &self.set_of(t).ifo.vobus,
        };
        let mut out = Vec::new();
        let mut s = vec![0u8; SECTOR as usize];
        for c in &t.cells {
            let inside = |x: u64| x >= c.first && x < c.first + c.sectors;
            let starts: Vec<u64> = if map.is_empty() {
                (c.first..c.first + c.sectors).collect()
            } else {
                let v: Vec<u64> = map.iter().map(|&x| x as u64).filter(|&x| inside(x)).collect();
                if v.is_empty() { vec![c.first] } else { v }
            };
            for x in starts {
                if reads >= cap {
                    return Ok(out);
                }
                reads += 1;
                self.vobs_read(files, x, &mut s)?;
                if let Some(p) = super::pci::parse(&s) {
                    out.push((c.start + (x - c.first) * SECTOR, p));
                }
            }
        }
        Ok(out)
    }
}

/// The track number the media info gives a stream of a DVD program stream (mpeg::Stream::number).
pub fn track_id(sid: u8, sub: Option<u8>) -> u64 {
    match sub {
        Some(s) => ((sid as u64) << 8) | s as u64,
        None => sid as u64,
    }
}

/// English names of the languages DVDs most often carry (ISO 639-1); others by their code.
pub fn language_name(code: &str) -> String {
    const NAMES: &[(&str, &str)] = &[
        ("ar", "Arabic"), ("bg", "Bulgarian"), ("ca", "Catalan"), ("cs", "Czech"), ("da", "Danish"), ("de", "German"),
        ("el", "Greek"), ("en", "English"), ("es", "Spanish"), ("et", "Estonian"), ("fi", "Finnish"), ("fr", "French"),
        ("he", "Hebrew"), ("hi", "Hindi"), ("hr", "Croatian"), ("hu", "Hungarian"), ("is", "Icelandic"), ("it", "Italian"),
        ("ja", "Japanese"), ("ko", "Korean"), ("lt", "Lithuanian"), ("lv", "Latvian"), ("nl", "Dutch"), ("no", "Norwegian"),
        ("pl", "Polish"), ("pt", "Portuguese"), ("ro", "Romanian"), ("ru", "Russian"), ("sk", "Slovak"), ("sl", "Slovenian"),
        ("sr", "Serbian"), ("sv", "Swedish"), ("th", "Thai"), ("tr", "Turkish"), ("uk", "Ukrainian"), ("zh", "Chinese"),
    ];
    match NAMES.iter().find(|(c, _)| *c == code) {
        Some((_, n)) => n.to_string(),
        None if code.is_empty() => "Unknown language".into(),
        None => code.to_string(),
    }
}

/// A sound stream's name as a player lists it: "English (AC-3, 2 channels)".
pub fn sound_name(a: &ifo::AudioAttr) -> String {
    let ch = if a.channels == 1 { "1 channel".to_string() } else { format!("{} channels", a.channels) };
    let what = match a.extension {
        2 => ", for the visually impaired",
        3 | 4 => ", director's comments",
        _ => "",
    };
    format!("{} ({}, {ch}){what}", language_name(&a.lang), a.format())
}

/// Whether a sector (a pack) holds a PES packet marked scrambled (PES_scrambling_control not 00, H.222.0 2.4.3.7).
pub fn marked(s: &[u8]) -> bool {
    if s.len() < 14 || s[..4] != [0, 0, 1, 0xBA] || s[4] >> 6 != 1 {
        return false;
    }
    let mut i = 14 + (s[13] & 7) as usize;
    while i + 7 <= s.len() {
        if s[i..i + 3] != [0, 0, 1] {
            return false;
        }
        let sid = s[i + 3];
        let len = u16::from_be_bytes([s[i + 4], s[i + 5]]) as usize;
        let has_header = !matches!(sid, 0xBB | 0xBC | 0xBE | 0xBF | 0xF0 | 0xF1 | 0xF2 | 0xF8 | 0xFF) && sid >= 0xBD;
        if has_header && s[i + 6] >> 6 == 2 && (s[i + 6] >> 4) & 3 != 0 {
            return true;
        }
        i += 6 + len;
    }
    false
}

/// The VOBU start time (90 kHz) of the NAV pack in a sector (PCI's VOBU_S_PTM), if it is one.
fn nav_ptm(s: &[u8]) -> Option<u32> {
    // pack header (14), system header (24), then private stream 2 with the PCI (sub-stream 0) at 0x26
    if s.len() < 0x41 || s[..4] != [0, 0, 1, 0xBA] || s[0x26..0x2A] != [0, 0, 1, 0xBF] || s[0x2C] != 0 {
        return None;
    }
    Some(u32::from_be_bytes(s[0x39..0x3D].try_into().unwrap()))
}

/// A PGC's palette (Y, Cr, Cb, as ITU-R BT.601 with video levels) as RGB.
pub fn rgb_palette(p: &[[u8; 3]; 16]) -> [[u8; 3]; 16] {
    p.map(|[y, cr, cb]| {
        let (y, cr, cb) = (1.164 * (y as f64 - 16.0), cr as f64 - 128.0, cb as f64 - 128.0);
        let c = |v: f64| v.round().clamp(0.0, 255.0) as u8;
        [c(y + 1.596 * cr), c(y - 0.813 * cr - 0.391 * cb), c(y + 2.018 * cb)]
    })
}

/// Discs open somewhere, by path.
type OpenDvds = Mutex<Vec<(PathBuf, Weak<Dvd>)>>;

/// The open titles, so a stats call doesn't read the information files again while a title plays.
fn open_dvds() -> &'static OpenDvds {
    static D: std::sync::OnceLock<OpenDvds> = std::sync::OnceLock::new();
    D.get_or_init(|| Mutex::new(Vec::new()))
}

/// The disc at `path` (a title's path or the disc's), shared with the readers playing it.
pub fn dvd_of(path: &Path) -> Result<Arc<Dvd>> {
    let disc = split(path).0;
    let mut open = open_dvds().lock().unwrap_or_else(|e| e.into_inner());
    open.retain(|(_, w)| w.strong_count() > 0);
    if let Some(d) = open.iter().find(|(p, _)| *p == disc).and_then(|(_, w)| w.upgrade()) {
        return Ok(d);
    }
    #[cfg(test)]
    super::count_read(&disc);
    let d = Arc::new(Dvd::open(&disc)?);
    open.push((disc, Arc::downgrade(&d)));
    Ok(d)
}

/// The reader a title's path opens (net::open).
pub fn open_reader(path: &Path) -> Result<TitleReader> {
    if let Some(p) = part_of(path) {
        return dvd_of(path)?.part_reader(&p);
    }
    let (_, n) = split(path);
    dvd_of(path)?.reader(n.unwrap_or(0))
}

/// The title-path form of a disc's path: the default title's (unchanged when it names one or a part, or isn't a
/// disc).
pub fn resolve(path: &Path) -> Result<PathBuf> {
    if is_title(path) {
        return Ok(path.to_path_buf());
    }
    let disc = split(path).0;
    let d = dvd_of(&disc)?;
    Ok(title_path(&disc, d.default_title()))
}

/// A title's name for a window's title and errors: "dvd-ntsc.iso, title 2" (a part: "dvd-ntsc.iso, menu", or its
/// title's).
pub fn display_name(path: &Path) -> Option<String> {
    let (disc, n) = split(path);
    let what = match (part_of(path), n) {
        (Some(p), _) if p.dom.is_menu() => "menu".to_string(),
        (Some(_), _) => "title".to_string(),
        (None, Some(n)) => format!("title {n}"),
        (None, None) => return None,
    };
    let base = disc.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| disc.display().to_string());
    // a VIDEO_TS folder or file is named by the folder above it
    let base = if base.eq_ignore_ascii_case("VIDEO_TS") || base.eq_ignore_ascii_case("VIDEO_TS.IFO") {
        disc.ancestors().find(|a| !is_named(a, "VIDEO_TS") && !is_named(a, "VIDEO_TS.IFO")).and_then(|a| a.file_name()).map(|s| s.to_string_lossy().into_owned()).unwrap_or(base)
    } else {
        base
    };
    Some(format!("{base}, {what}"))
}

/// What rp_stats adds for a title being played: ,"disc":{title, titles, titleset, chapter (1-based, at `position`),
/// chapters, format, aspect, letterboxed, pan_scan, letterbox, source, file_system, angles}.
/// With the navigation playing the disc, `nav` is its state (nav.rs json: domain, registers, buttons) and the title
/// and chapter are its registers'.
pub fn stats_json(path: &Path, position: f64, chapters: &[crate::media::Chapter], nav: Option<(String, u32, u32)>) -> String {
    use crate::json_str as q;
    let Ok(d) = dvd_of(path) else { return String::new() };
    let t = match (part_of(path), split(path).1) {
        (Some(p), _) => d.part(&p),
        (None, Some(n)) => d.title(if n == 0 { d.default_title() } else { n }),
        (None, None) => return String::new(),
    };
    let Ok(t) = t else { return String::new() };
    let (v, _, _) = d.attrs(&t);
    let chapter = chapters.iter().rposition(|c| c.start <= position + 1e-3).map_or(1, |i| i + 1);
    let (title, chapter, nav) = match nav {
        Some((j, title, ch)) => (title, ch as usize, format!(",\"nav\":{j}")),
        None => (t.number, chapter, String::new()),
    };
    format!(
        ",\"disc\":{{\"layout\":\"dvd\",\"title\":{},\"titles\":{},\"titleset\":{},\"chapter\":{},\"chapters\":{},\"angles\":{},\"format\":{},\"aspect\":{},\"letterboxed\":{},\"pan_scan\":{},\"letterbox\":{},\"source\":{},\"file_system\":{},\"label\":{}{nav}}}",
        title, d.title_count(), t.vts, chapter, t.chapters.len(), t.angles, q(if v.pal { "PAL" } else { "NTSC" }), q(v.aspect()),
        v.letterboxed, v.wide && !v.no_pan_scan, v.wide && !v.no_letterbox, q(d.disc.source), q(&d.disc.file_system), q(&d.disc.label)
    )
}

/// One title as a single stream: its cells' sectors in play order. Reads whole sectors, CHUNK at a time, each checked
/// for scrambled marks.
pub struct TitleReader {
    pub dvd: Arc<Dvd>,
    pub title: Arc<Title>,
    pos: u64,
    buf: Vec<u8>,
    /// The title-stream octet `buf` starts at (u64::MAX: empty).
    buf_at: u64,
}

impl TitleReader {
    pub fn len(&self) -> u64 {
        self.title.len
    }

    pub fn is_empty(&self) -> bool {
        self.title.len == 0
    }

    /// The cell (index into the title's cells) holding title-stream octet `at`.
    fn cell_at(&self, at: u64) -> usize {
        self.title.cells.partition_point(|c| c.start + c.sectors * SECTOR <= at).min(self.title.cells.len() - 1)
    }

    /// Fills `buf` with the chunk holding octet `at`.
    fn fill(&mut self, at: u64) -> Result<()> {
        let ci = self.cell_at(at);
        let c = self.title.cells[ci].clone();
        let sector_in = (at - c.start) / SECTOR;
        let n = (c.sectors - sector_in).min(CHUNK);
        self.buf.resize((n * SECTOR) as usize, 0);
        let files = self.dvd.vob_files(self.title.vobs)?;
        let mut buf = std::mem::take(&mut self.buf);
        let r = self.dvd.vobs_read(files, c.first + sector_in, &mut buf);
        self.buf = buf;
        r?;
        if self.buf.chunks(SECTOR as usize).any(marked) {
            self.buf_at = u64::MAX;
            return Err(PROTECTED.into());
        }
        self.buf_at = c.start + sector_in * SECTOR;
        Ok(())
    }

    /// The 16 colours (RGB) its first PGC gives subpictures and highlights.
    pub fn palette(&self) -> [[u8; 3]; 16] {
        rgb_palette(&self.dvd.first_pgc(&self.title).palette)
    }

    /// The title's first VOBU start time (90 kHz), from its first NAV pack.
    fn first_ptm(&mut self) -> Option<u32> {
        self.ptm_of(0)
    }

    /// The start time of cell `ci`'s first VOBU (its NAV pack's VOBU_S_PTM).
    pub fn ptm_of(&mut self, ci: usize) -> Option<u32> {
        let c = self.title.cells.get(ci)?.clone();
        let files = self.dvd.vob_files(self.title.vobs).ok()?;
        let mut s = vec![0u8; SECTOR as usize];
        self.dvd.vobs_read(files, c.first, &mut s).ok()?;
        nav_ptm(&s)
    }

    /// Each cell's start in seconds from `t0`, as chapter_starts counts a chapter's (a chapter's start is its first
    /// cell's).
    pub fn cell_starts(&mut self, t0: i64) -> Vec<f64> {
        let first = self.ptm_of(0);
        let n = self.title.cells.len();
        let by_ptm: Vec<Option<u32>> = (0..n).map(|c| self.ptm_of(c)).collect();
        let rising = by_ptm.iter().all(|p| p.is_some()) && by_ptm.windows(2).all(|w| w[0] <= w[1]);
        let base = first.map_or(0.0, |f| (f as i64 - t0) as f64 / 90_000.0).max(0.0);
        (0..n)
            .map(|c| match by_ptm[c] {
                _ if c == 0 => 0.0,
                Some(p) if rising => ((p as i64 - t0) as f64 / 90_000.0).max(0.0),
                _ => base + self.title.cells[c].at,
            })
            .collect()
    }

    /// Each chapter's start in seconds from `t0` (90 kHz, the stream's start as the readers count it): by its first
    /// cell's NAV pack while those times run on, else by the cells' playback times.
    pub fn chapter_starts(&mut self, t0: i64) -> Vec<f64> {
        let cells: Vec<usize> = self.title.chapters.clone();
        let first = self.ptm_of(0);
        let by_ptm: Vec<Option<u32>> = cells.iter().map(|&c| self.ptm_of(c)).collect();
        let rising = by_ptm.iter().all(|p| p.is_some()) && by_ptm.windows(2).all(|w| w[0] <= w[1]);
        let base = first.map_or(0.0, |f| (f as i64 - t0) as f64 / 90_000.0).max(0.0);
        cells
            .iter()
            .zip(&by_ptm)
            .map(|(&c, p)| match p {
                // the title's own start is its start, whichever stream begins it
                _ if c == 0 => 0.0,
                Some(p) if rising => ((*p as i64 - t0) as f64 / 90_000.0).max(0.0),
                _ => base + self.title.cells[c].at,
            })
            .collect()
    }

    /// The time map as (90 kHz time, title-stream octet) pairs from the title's first VOBU's time on: where a seek
    /// starts looking. Empty when the title has none (or REELPORT_TEST_DVD_NO_TIME_MAP=1).
    pub fn time_index(&mut self) -> Vec<(i64, u64)> {
        // a part (it may start inside its PGC, whose time map counts from the PGC's start): sought by bisection
        if time_map_off() || self.title.part.is_some() {
            return Vec::new();
        }
        let Some(first) = self.first_ptm() else { return Vec::new() };
        let set = self.dvd.set_of(&self.title);
        let mut out = vec![(first as i64, 0)];
        let mut base = first as i64;
        for &pgcn in &self.title.pgcs {
            let Some(m) = set.ifo.time_maps.get(pgcn as usize - 1) else { return Vec::new() };
            if m.unit == 0 {
                return Vec::new();
            }
            for (k, &e) in m.entries.iter().enumerate() {
                let sector = (e & 0x7FFF_FFFF) as u64;
                // the octet of that sector in the title stream (sectors of a cell left out map nowhere)
                if let Some(c) = self.title.cells.iter().find(|c| c.pgc == pgcn as usize - 1 && sector >= c.first && sector < c.first + c.sectors) {
                    out.push((base + (k as i64 + 1) * m.unit as i64 * 90_000, c.start + (sector - c.first) * SECTOR));
                }
            }
            base += (set.ifo.pgcs[pgcn as usize - 1].time.secs() * 90_000.0) as i64;
        }
        out.sort_by_key(|e| e.0);
        out
    }
}

impl Read for TitleReader {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.title.len || out.is_empty() {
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

impl Seek for TitleReader {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let p = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::End(d) => self.title.len.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        };
        self.pos = p.ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "a seek before the start"))?;
        Ok(self.pos)
    }
}

/// Whether `path` is a title's path (the "|title=" form the session plays).
pub fn is_title(path: &Path) -> bool {
    let s = path.to_string_lossy();
    s.contains(MARK) || s.contains(PART_MARK)
}
