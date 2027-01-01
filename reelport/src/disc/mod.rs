//! Discs: DVD and Blu-ray images, folders and drives, read as a tree of files.
//!
//! A disc is read only through a block source (block.rs): numbered sectors of 2,048 octets and how many there are.
//! reelport has one for an image file, one for a drive or volume read as raw sectors, and takes one from the host
//! (rp_disc_open_source). On those sectors it reads UDF (udf.rs: 1.02 to 2.60) or ISO 9660 with Joliet names
//! (iso9660.rs), UDF first when a disc has both. A folder (VIDEO_TS or BDMV laid out as files) needs no file system:
//! its files are read as they are. A DVD's titles are read from its information files (ifo.rs) and played as one
//! stream each (dvd.rs). Opened as a whole, a DVD is played by its navigation (nav.rs: the first-play chain, menus,
//! titles; vm.rs: the commands and registers; pci.rs: the NAV packs' buttons).

pub mod bd;
pub mod block;
pub mod dvd;
pub mod ffi;
pub mod ifo;
pub mod iso9660;
pub mod nav;
pub mod pci;
pub mod udf;
pub mod vm;
#[cfg(test)]
mod bd_tests;
#[cfg(test)]
mod dvd_tests;
#[cfg(test)]
mod nav_tests;
#[cfg(test)]
mod tests;

use block::{fetch, BlockSource, SECTOR};
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use crate::elsewhere::ReadAt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Whether `path` names a disc the player plays as one: a DVD (dvd::is_disc) or a Blu-ray or AVCHD disc
/// (bd::is_bluray), or one of their titles or playlists.
pub fn is_disc(path: &Path) -> bool {
    dvd::is_disc(path) || bd::is_bluray(path)
}

/// Whether `path` is a disc's title, part or playlist (the forms a session plays, by their marks alone, no reading):
/// reelport plays them itself and never hands them to FFmpeg (player::open_or_ffmpeg), so nothing asks FFmpeg about
/// them either.
pub fn is_title_or_playlist(path: &Path) -> bool {
    dvd::is_title(path) || bd::is_playlist(path)
}

/// (tests) How many times each disc was read whole (dvd_of's and bluray_of's reads, by the disc's path).
#[cfg(test)]
static READS: Mutex<Vec<(std::path::PathBuf, usize)>> = Mutex::new(Vec::new());

#[cfg(test)]
pub(crate) fn count_read(disc: &Path) {
    let mut r = READS.lock().unwrap_or_else(|e| e.into_inner());
    match r.iter_mut().find(|(p, _)| p == disc) {
        Some((_, n)) => *n += 1,
        None => r.push((disc.to_path_buf(), 1)),
    }
}

#[cfg(test)]
pub(crate) fn reads(disc: &Path) -> usize {
    READS.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(p, _)| p == disc).map_or(0, |(_, n)| *n)
}

/// A disc title's or playlist's name for a window's title and errors.
pub fn display_name(path: &Path) -> Option<String> {
    dvd::display_name(path).or_else(|| bd::display_name(path))
}

/// A run of a file's octets on the disc: `len` octets from the start of `sector`, at `pos` in the file; `zero`: not
/// recorded (reads as zeros).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Extent {
    pub pos: u64,
    pub sector: u64,
    pub len: u64,
    pub zero: bool,
}

/// Where a file's octets are.
#[derive(Clone, Debug)]
pub enum Data {
    None,
    /// On the disc, in order.
    Extents(Vec<Extent>),
    /// Recorded in its file entry (a small UDF file).
    Inline(Vec<u8>),
    /// A file of a folder source.
    File(PathBuf),
}

/// A file or folder, its path from the disc's root with "/" between names.
#[derive(Clone, Debug)]
pub struct Entry {
    pub path: String,
    pub dir: bool,
    pub size: u64,
    pub data: Data,
}

/// What a file system reader gives.
pub struct Volume {
    pub file_system: String,
    pub label: String,
    pub entries: Vec<Entry>,
    pub notes: Vec<String>,
}

/// Caps that keep a damaged disc from costing much time or memory.
#[derive(Clone, Debug)]
pub struct Limits {
    /// Files and folders in all.
    pub entries: usize,
    /// Folders inside folders.
    pub depth: usize,
    /// Octets of one folder's names.
    pub folder_size: u64,
    /// Octets of all folders' names.
    pub folder_bytes: u64,
    /// Extents of one file.
    pub extents: usize,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits { entries: 1_000_000, depth: 256, folder_size: 64 << 20, folder_bytes: 512 << 20, extents: 1 << 20 }
    }
}

/// How to open a disc (rp_disc_open's flags).
#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Read the ISO 9660 side even when there is UDF.
    pub iso9660: bool,
    /// ISO 9660's primary names even when there are Joliet names.
    pub no_joliet: bool,
    /// Test aid: the largest file's first extent one sector off (the equality checks' control).
    pub wrong_extent: bool,
    pub limits: Limits,
}

pub const FLAG_ISO9660: u32 = 1;
pub const FLAG_NO_JOLIET: u32 = 2;
pub const FLAG_TEST_WRONG_EXTENT: u32 = 1 << 31;

impl Options {
    pub fn from_flags(flags: u32) -> Options {
        Options {
            iso9660: flags & FLAG_ISO9660 != 0,
            no_joliet: flags & FLAG_NO_JOLIET != 0,
            wrong_extent: flags & FLAG_TEST_WRONG_EXTENT != 0,
            limits: Limits::default(),
        }
    }
}

enum Device {
    Blocks(Box<dyn BlockSource>),
    /// A folder; the file last read kept open.
    Folder(Option<(usize, File)>),
}

/// A disc opened: its files and where they are. Reads are safe from any thread (one at a time on the source).
pub struct Disc {
    /// "image", "folder", "drive", "host" (or "memory" in tests).
    pub source: &'static str,
    pub name: String,
    /// Sectors on the medium (none for a folder).
    pub sectors: Option<u64>,
    pub file_system: String,
    pub label: String,
    /// Damage found and left out, what could not be read.
    pub notes: Vec<String>,
    /// Files and folders, sorted by path.
    pub entries: Vec<Entry>,
    index: HashMap<String, usize>,
    dev: Mutex<Device>,
}

fn key(path: &str) -> String {
    path.replace('\\', "/").trim_matches('/').to_lowercase()
}

impl Disc {
    /// Opens an image file, a folder, or a drive or volume (`\\.\X:`, `\\?\Volume{...}` with no trailing backslash).
    pub fn open(path: &str, o: &Options) -> Result<Disc, String> {
        if block::is_device(path) {
            return Disc::from_source(Box::new(block::Drive::open(path)?), o);
        }
        let meta = std::fs::metadata(path).map_err(|e| format!("can't open {path}: {e}"))?;
        if meta.is_dir() {
            Disc::folder(Path::new(path), o)
        } else {
            Disc::from_source(Box::new(block::ImageFile::open(Path::new(path))?), o)
        }
    }

    /// Reads the file system on a block source: UDF when there is one (unless `o.iso9660`), else ISO 9660; ISO 9660
    /// too when the UDF side can't be read.
    pub fn from_source(mut src: Box<dyn BlockSource>, o: &Options) -> Result<Disc, String> {
        let n = src.sectors();
        if n < 17 {
            return Err(format!("{} is too small to hold a file system ({n} sectors)", src.name()));
        }
        let has_iso = iso9660::recognised(&mut *src);
        let udf_marked = udf::recognised(&mut *src);
        let has_udf = !o.iso9660 && (udf_marked || !has_iso);
        let mut notes = Vec::new();
        let vol = if has_udf {
            match udf::read(&mut *src, &o.limits) {
                Ok(v) => v,
                Err(e) if has_iso => {
                    notes.push(format!("UDF can't be read ({e}): the ISO 9660 side was read instead"));
                    iso9660::read(&mut *src, !o.no_joliet, &o.limits)?
                }
                Err(e) if udf_marked => return Err(format!("{}: {e}", src.name())),
                Err(e) => return Err(format!("{}: no ISO 9660 or UDF file system ({e})", src.name())),
            }
        } else if has_iso {
            iso9660::read(&mut *src, !o.no_joliet, &o.limits).map_err(|e| format!("{}: {e}", src.name()))?
        } else {
            return Err(format!("{}: no ISO 9660 or UDF file system", src.name()));
        };
        notes.extend(vol.notes);
        let mut d = Disc {
            source: src.kind(),
            name: src.name().to_string(),
            sectors: Some(n),
            file_system: vol.file_system,
            label: vol.label,
            notes,
            entries: vol.entries,
            index: HashMap::new(),
            dev: Mutex::new(Device::Blocks(src)),
        };
        d.finish(o);
        Ok(d)
    }

    /// A folder laid out as a disc's files. A folder named VIDEO_TS or BDMV is read as that folder of a disc.
    fn folder(path: &Path, o: &Options) -> Result<Disc, String> {
        let base = path.file_name().map(|n| n.to_string_lossy().to_uppercase()).unwrap_or_default();
        let (root, prefix) = if base == "VIDEO_TS" || base == "BDMV" { (path.to_path_buf(), base.clone()) } else { (path.to_path_buf(), String::new()) };
        let mut entries = Vec::new();
        let mut notes = Vec::new();
        let mut stack = vec![(root.clone(), prefix.clone(), 0usize)];
        if !prefix.is_empty() {
            entries.push(Entry { path: prefix.clone(), dir: true, size: 0, data: Data::None });
        }
        while let Some((dir, rel, depth)) = stack.pop() {
            let list = std::fs::read_dir(&dir).map_err(|e| format!("can't read the folder {}: {e}", dir.display()))?;
            for item in list {
                let item = item.map_err(|e| format!("can't read the folder {}: {e}", dir.display()))?;
                let ty = item.file_type().map_err(|e| e.to_string())?;
                if ty.is_symlink() {
                    continue;
                }
                let name = item.file_name().to_string_lossy().into_owned();
                let full = if rel.is_empty() { name } else { format!("{rel}/{name}") };
                if entries.len() >= o.limits.entries {
                    return Err(format!("{} holds more than {} files and folders", path.display(), o.limits.entries));
                }
                if ty.is_dir() {
                    if depth + 1 > 32 {
                        notes.push(format!("/{full}: folders deeper than 32 are left out"));
                        continue;
                    }
                    entries.push(Entry { path: full.clone(), dir: true, size: 0, data: Data::None });
                    stack.push((item.path(), full, depth + 1));
                } else {
                    let size = item.metadata().map_err(|e| e.to_string())?.len();
                    entries.push(Entry { path: full, dir: false, size, data: Data::File(item.path()) });
                }
            }
        }
        let mut d = Disc {
            source: "folder",
            name: path.display().to_string(),
            sectors: None,
            file_system: "folder".into(),
            label: path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
            notes,
            entries,
            index: HashMap::new(),
            dev: Mutex::new(Device::Folder(None)),
        };
        d.finish(o);
        Ok(d)
    }

    fn finish(&mut self, o: &Options) {
        self.entries.sort_by(|a, b| a.path.cmp(&b.path));
        for (i, e) in self.entries.iter().enumerate() {
            self.index.entry(key(&e.path)).or_insert(i);
        }
        if o.wrong_extent {
            let big = self.entries.iter_mut().filter(|e| matches!(&e.data, Data::Extents(x) if !x.is_empty())).max_by_key(|e| e.size);
            if let Some(Entry { data: Data::Extents(x), .. }) = big {
                x[0].sector += 1;
            }
        }
    }

    /// The entry at `path` ("/" or "\" between names, any case).
    pub fn find(&self, path: &str) -> Option<&Entry> {
        self.index.get(&key(path)).map(|&i| &self.entries[i])
    }

    /// "dvd" (VIDEO_TS/VIDEO_TS.IFO), "bluray" (BDMV/index.bdmv, or AVCHD's INDEX.BDM) or "other".
    pub fn layout(&self) -> &'static str {
        if self.find("VIDEO_TS/VIDEO_TS.IFO").is_some() {
            "dvd"
        } else if bd::root_of(self).is_some() {
            "bluray"
        } else {
            "other"
        }
    }

    /// Reads from `offset` of the file at `path` into `buf`; returns the octets read (fewer only at the end).
    pub fn read(&self, path: &str, offset: u64, buf: &mut [u8]) -> Result<usize, String> {
        let i = *self.index.get(&key(path)).ok_or_else(|| format!("no file {path} on the disc"))?;
        self.read_entry(i, offset, buf)
    }

    fn read_entry(&self, i: usize, offset: u64, buf: &mut [u8]) -> Result<usize, String> {
        let e = &self.entries[i];
        if e.dir {
            return Err(format!("{} is a folder", e.path));
        }
        if offset >= e.size {
            return Ok(0);
        }
        let n = ((e.size - offset).min(buf.len() as u64)) as usize;
        let out = &mut buf[..n];
        let mut dev = self.dev.lock().unwrap_or_else(|p| p.into_inner());
        match (&e.data, &mut *dev) {
            (Data::Inline(v), _) => {
                let a = offset as usize;
                let have = v.len().saturating_sub(a).min(n);
                out[..have].copy_from_slice(&v[a.min(v.len())..a.min(v.len()) + have]);
                if have < n {
                    return Err(format!("{}: its recorded data ends at {} of {} octets", e.path, v.len(), e.size));
                }
            }
            (Data::Extents(ext), Device::Blocks(src)) => {
                let mut done = 0;
                let mut k = ext.partition_point(|x| x.pos + x.len <= offset);
                while done < n {
                    let at = offset + done as u64;
                    let Some(x) = ext.get(k).filter(|x| x.pos <= at) else {
                        return Err(format!("{}: its extents end at {at} of {} octets", e.path, e.size));
                    };
                    let skip = at - x.pos;
                    let take = ((x.len - skip) as usize).min(n - done);
                    let part = &mut out[done..done + take];
                    if x.zero {
                        part.fill(0);
                    } else {
                        disc_bytes(&mut **src, x.sector * SECTOR as u64 + skip, part)?;
                    }
                    done += take;
                    k += 1;
                }
            }
            (Data::File(p), Device::Folder(open)) => {
                if open.as_ref().is_none_or(|o| o.0 != i) {
                    *open = Some((i, File::open(p).map_err(|err| format!("can't open {}: {err}", p.display()))?));
                }
                let f = &open.as_ref().unwrap().1;
                let mut done = 0;
                while done < n {
                    match f.read_there(&mut out[done..], offset + done as u64) {
                        Ok(0) => return Err(format!("{} ended at {} octets", e.path, offset + done as u64)),
                        Ok(k) => done += k,
                        Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(err) => return Err(format!("can't read {}: {err}", e.path)),
                    }
                }
            }
            (Data::None, _) => {}
            _ => return Err(format!("{}: nowhere to read it from", e.path)),
        }
        Ok(n)
    }

    /// Sectors straight from the block source (not for a folder).
    pub fn sectors(&self, sector: u64, buf: &mut [u8]) -> Result<(), String> {
        let mut dev = self.dev.lock().unwrap_or_else(|p| p.into_inner());
        match &mut *dev {
            Device::Blocks(src) => fetch(&mut **src, sector, buf),
            Device::Folder(_) => Err("a folder has no sectors".into()),
        }
    }

    /// A reader over one file (Read + Seek), for the readers of what is on the disc.
    pub fn open_file(self: &Arc<Disc>, path: &str) -> Result<DiscFile, String> {
        let i = *self.index.get(&key(path)).ok_or_else(|| format!("no file {path} on the disc"))?;
        if self.entries[i].dir {
            return Err(format!("{path} is a folder"));
        }
        Ok(DiscFile { disc: self.clone(), index: i, pos: 0 })
    }

    /// {"source", "name", "sectors", "file_system", "label", "layout", "notes", "files": [{"path", "size",
    /// "sector"}], "folders": [paths]}; "sector": a file's first sector on the disc (null when it has none).
    pub fn json(&self) -> String {
        use crate::json_str as q;
        let mut s = format!(
            "{{\"source\":{},\"name\":{},\"sectors\":{},\"file_system\":{},\"label\":{},\"layout\":{},\"notes\":[",
            q(self.source),
            q(&self.name),
            self.sectors.map_or("null".into(), |n| n.to_string()),
            q(&self.file_system),
            q(&self.label),
            q(self.layout())
        );
        for (i, n) in self.notes.iter().enumerate() {
            s.push_str(if i > 0 { "," } else { "" });
            s.push_str(&q(n));
        }
        s.push_str("],\"files\":[");
        let mut first = true;
        for e in self.entries.iter().filter(|e| !e.dir) {
            let sector = match &e.data {
                Data::Extents(x) => x.iter().find(|x| !x.zero).map_or("null".into(), |x| x.sector.to_string()),
                _ => "null".into(),
            };
            s.push_str(if first { "" } else { "," });
            first = false;
            s.push_str(&format!("{{\"path\":{},\"size\":{},\"sector\":{}}}", q(&e.path), e.size, sector));
        }
        s.push_str("],\"folders\":[");
        let mut first = true;
        for e in self.entries.iter().filter(|e| e.dir) {
            s.push_str(if first { "" } else { "," });
            first = false;
            s.push_str(&q(&e.path));
        }
        s.push_str("]}");
        s
    }
}

/// Reads `out.len()` octets from octet `at` of the disc.
fn disc_bytes(src: &mut dyn BlockSource, at: u64, out: &mut [u8]) -> Result<(), String> {
    let mut done = 0;
    let mut one: Vec<u8> = Vec::new();
    while done < out.len() {
        let pos = at + done as u64;
        let (sector, skip) = (pos / SECTOR as u64, (pos % SECTOR as u64) as usize);
        let left = out.len() - done;
        if skip == 0 && left >= SECTOR {
            let n = (left / SECTOR).min(block::MOST);
            fetch(src, sector, &mut out[done..done + n * SECTOR])?;
            done += n * SECTOR;
        } else {
            one.resize(SECTOR, 0);
            fetch(src, sector, &mut one)?;
            let k = (SECTOR - skip).min(left);
            out[done..done + k].copy_from_slice(&one[skip..skip + k]);
            done += k;
        }
    }
    Ok(())
}

/// One file of a disc as Read + Seek.
pub struct DiscFile {
    disc: Arc<Disc>,
    index: usize,
    pos: u64,
}

impl DiscFile {
    pub fn len(&self) -> u64 {
        self.disc.entries[self.index].size
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Read for DiscFile {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.disc.read_entry(self.index, self.pos, buf).map_err(std::io::Error::other)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for DiscFile {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let p = match to {
            SeekFrom::Start(p) => Some(p),
            SeekFrom::End(d) => self.len().checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        };
        self.pos = p.ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "a seek before the start"))?;
        Ok(self.pos)
    }
}
