//! Disc tests: images made here (UDF 1.02 and 2.50 with its metadata partition, ISO 9660 with Joliet, a bridge of
//! both) read back file for file; files over 4 GB, files in many extents, deep folders, OSTA CS0 names; loops in
//! folders, allocation extents, indirect entries and descriptor pointers; and a mutation loop with a planted panic
//! as its control.

use super::block::{BlockSource, Memory, SECTOR};
use super::udf::crc;
use super::{Disc, Options};
use std::collections::{BTreeMap, HashMap};
use std::sync::mpsc;
use std::time::{Duration, Instant};

// ---- the image builder ------------------------------------------------------------------------------------------
/// The octet at `o` of a patterned file: depends on the offset (so a shifted extent shows) and the seed.
pub fn pat(seed: u64, o: u64) -> u8 {
    let x = (o >> 3).wrapping_add(seed << 40).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    (x >> ((o & 7) * 8)) as u8
}

#[derive(Clone)]
pub enum Content {
    /// Shared: an image of one-sector extents names it once a sector.
    Bytes(std::sync::Arc<[u8]>),
    /// `len` octets of pat(seed, offset).
    Pattern(u64, u64),
}

impl Content {
    fn len(&self) -> u64 {
        match self {
            Content::Bytes(b) => b.len() as u64,
            Content::Pattern(n, _) => *n,
        }
    }
    fn at(&self, o: u64) -> u8 {
        match self {
            Content::Bytes(b) => b[o as usize],
            Content::Pattern(_, s) => pat(*s, o),
        }
    }
}

#[derive(Clone)]
pub struct FileSpec {
    pub path: String,
    pub content: Content,
    /// One extent a sector, in reverse order on the disc (allocation extent descriptors needed).
    pub scatter: bool,
    /// Recorded in the file entry itself.
    pub inline: bool,
}

pub fn file(path: &str, content: Content) -> FileSpec {
    FileSpec { path: path.into(), content, scatter: false, inline: false }
}

/// Sectors kept as written, and patterned runs made on the fly (so a 5 GB file costs no memory).
#[derive(Clone, Default)]
pub struct Synth {
    pub meta: BTreeMap<u64, Vec<u8>>,
    /// (first sector, sectors, content, the file offset at the first sector)
    pub runs: Vec<(u64, u64, Content, u64)>,
    pub total: u64,
}

impl Synth {
    pub fn put(&mut self, sector: u64, bytes: &[u8]) {
        assert!(bytes.len() <= SECTOR);
        let mut s = vec![0u8; SECTOR];
        s[..bytes.len()].copy_from_slice(bytes);
        self.meta.insert(sector, s);
        self.total = self.total.max(sector + 1);
    }

    pub fn get(&self, sector: u64) -> Vec<u8> {
        let mut b = vec![0u8; SECTOR];
        self.fill(sector, &mut b);
        b
    }

    fn fill(&self, sector: u64, out: &mut [u8]) {
        if let Some(m) = self.meta.get(&sector) {
            out.copy_from_slice(m);
            return;
        }
        for (start, n, c, off) in &self.runs {
            if (*start..start + n).contains(&sector) {
                let base = off + (sector - start) * SECTOR as u64;
                for (i, v) in out.iter_mut().enumerate() {
                    let o = base + i as u64;
                    *v = if o < c.len() { c.at(o) } else { 0 };
                }
                return;
            }
        }
        out.fill(0);
    }

    /// Every sector in memory (small images only).
    pub fn flat(&self) -> Vec<u8> {
        let mut v = vec![0u8; self.total as usize * SECTOR];
        for (s, chunk) in v.chunks_mut(SECTOR).enumerate() {
            self.fill(s as u64, chunk);
        }
        v
    }
}

impl BlockSource for Synth {
    fn sectors(&self) -> u64 {
        self.total
    }
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), String> {
        for (k, chunk) in buf.chunks_mut(SECTOR).enumerate() {
            self.fill(sector + k as u64, chunk);
        }
        Ok(())
    }
    fn kind(&self) -> &'static str {
        "memory"
    }
    fn name(&self) -> &str {
        "a made image"
    }
}

/// Fills in a descriptor tag (ECMA-167 3/7.2) over `d`: CRC over the rest, then the checksum.
pub fn set_tag(d: &mut [u8], ident: u16, version: u16, location: u32) {
    d[0..2].copy_from_slice(&ident.to_le_bytes());
    d[2..4].copy_from_slice(&version.to_le_bytes());
    let n = (d.len() - 16) as u16;
    d[10..12].copy_from_slice(&n.to_le_bytes());
    d[12..16].copy_from_slice(&location.to_le_bytes());
    let c = crc(&d[16..]);
    d[8..10].copy_from_slice(&c.to_le_bytes());
    retag(d);
}

/// The checksum again after a change to the tag (or a CRC set by hand).
pub fn retag(d: &mut [u8]) {
    let sum = d[..16].iter().enumerate().filter(|&(i, _)| i != 4).fold(0u8, |s, (_, &v)| s.wrapping_add(v));
    d[4] = sum;
}

/// The tag over a whole sector again after bytes in it changed (its CRC length kept).
pub fn redo(sec: &mut [u8]) {
    let n = u16::from_le_bytes([sec[10], sec[11]]) as usize;
    if 16 + n <= sec.len() {
        let c = crc(&sec[16..16 + n]);
        sec[8..10].copy_from_slice(&c.to_le_bytes());
    }
    retag(sec);
}

fn cs0_bytes(name: &str) -> Vec<u8> {
    if name.chars().all(|c| (c as u32) < 256) {
        let mut v = vec![8u8];
        v.extend(name.chars().map(|c| c as u8));
        v
    } else {
        let mut v = vec![16u8];
        for u in name.encode_utf16() {
            v.extend(u.to_be_bytes());
        }
        v
    }
}

fn dstring(name: &str, size: usize) -> Vec<u8> {
    let mut v = vec![0u8; size];
    let b = cs0_bytes(name);
    v[..b.len()].copy_from_slice(&b);
    v[size - 1] = b.len() as u8;
    v
}

fn regid(id: &[u8], suffix: &[u8]) -> Vec<u8> {
    let mut v = vec![0u8; 32];
    v[1..1 + id.len()].copy_from_slice(id);
    v[24..24 + suffix.len()].copy_from_slice(suffix);
    v
}

fn put16(b: &mut [u8], at: usize, v: u16) {
    b[at..at + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], at: usize, v: u64) {
    b[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

#[derive(Clone)]
pub struct UdfSpec {
    /// 0x0102 or 0x0250 (0x0250 and up: a metadata partition, extended file entries, long_ad for files).
    pub revision: u16,
    pub files: Vec<FileSpec>,
    pub folders: Vec<String>,
    pub label: String,
    /// Metadata blocks room (folders, file entries, allocation extents).
    pub meta_cap: u32,
    /// An ISO 9660 side too (root files only, names upper-cased), sharing the data.
    pub iso_bridge: bool,
}

impl UdfSpec {
    pub fn new(revision: u16, files: Vec<FileSpec>) -> UdfSpec {
        UdfSpec { revision, files, folders: Vec::new(), label: "REELPORT_TEST".into(), meta_cap: 64, iso_bridge: false }
    }
}

/// Where the builder put things (for the tests that damage them).
#[derive(Default, Debug)]
pub struct Layout {
    /// Metadata lbn -> sector.
    pub meta_sectors: Vec<u64>,
    /// Path -> the file entry's metadata lbn.
    pub fe: HashMap<String, u32>,
    pub root_fe: u32,
    pub aeds: Vec<u32>,
    /// Sectors of the main and mirror metadata file entries (2.50).
    pub metadata_fe: Option<(u64, u64)>,
}

const PART_START: u64 = 300;

/// A UDF image of `spec`.
pub fn udf_image(spec: &UdfSpec) -> (Synth, Layout) {
    let meta = spec.revision >= 0x0250;
    let mut img = Synth::default();
    let mut lay = Layout::default();
    // metadata lbn -> physical block of the partition
    let meta_phys = |l: u32| -> u32 {
        if !meta {
            l
        } else if l < 16 {
            4 + l
        } else {
            24 + (l - 16)
        }
    };
    let cap = spec.meta_cap.max(20);
    let data0 = if meta { 24 + cap + 4 } else { cap + 8 };
    let next_meta = std::cell::Cell::new(0u32);
    let mut next_data = data0;
    let meta_ref: u16 = if meta { 1 } else { 0 };
    let meta_alloc = || {
        let l = next_meta.get();
        next_meta.set(l + 1);
        assert!(l < cap, "meta_cap too small");
        l
    };
    let fsd_lbn = meta_alloc();
    // folders (from the file paths and the asked ones), parents first
    let mut dirs: Vec<String> = vec![String::new()];
    let add_dir = |d: &str, dirs: &mut Vec<String>| {
        let mut acc = String::new();
        for part in d.split('/') {
            acc = if acc.is_empty() { part.to_string() } else { format!("{acc}/{part}") };
            if !dirs.contains(&acc) {
                dirs.push(acc.clone());
            }
        }
    };
    for f in &spec.folders {
        add_dir(f, &mut dirs);
    }
    for f in &spec.files {
        if let Some((d, _)) = f.path.rsplit_once('/') {
            add_dir(d, &mut dirs);
        }
    }
    let mut fe_of: HashMap<String, u32> = HashMap::new();
    for d in &dirs {
        fe_of.insert(d.clone(), meta_alloc());
    }
    for f in &spec.files {
        fe_of.insert(f.path.clone(), meta_alloc());
    }
    let parent = |p: &str| p.rsplit_once('/').map_or(String::new(), |x| x.0.to_string());
    let put_meta = |img: &mut Synth, l: u32, d: &[u8]| img.put(PART_START + meta_phys(l) as u64, d);
    let long_ad = |len: u64, lbn: u32, pref: u16| {
        let mut v = vec![0u8; 16];
        put32(&mut v, 0, len as u32);
        put32(&mut v, 4, lbn);
        put16(&mut v, 8, pref);
        v
    };
    let short_ad = |len: u64, lbn: u32| {
        let mut v = vec![0u8; 8];
        put32(&mut v, 0, len as u32);
        put32(&mut v, 4, lbn);
        v
    };
    // a file entry: ADs placed inline when they fit, else in a chain of allocation extent descriptors
    let ext_fe = meta;
    let base = if ext_fe { 216 } else { 176 };
    let write_fe = |img: &mut Synth, lay: &mut Layout, lbn: u32, file_type: u8, size: u64, ad_type: u16, ads: Vec<Vec<u8>>, inline: Option<&[u8]>, alloc: &dyn Fn() -> u32| {
        let mut d = vec![0u8; SECTOR];
        put32(&mut d, 16, 0);
        put16(&mut d, 16 + 4, 4);
        put16(&mut d, 16 + 8, 1);
        d[16 + 11] = file_type;
        put16(&mut d, 16 + 18, if inline.is_some() { 3 } else { ad_type });
        put32(&mut d, 36, 0xffff_ffff);
        put32(&mut d, 40, 0xffff_ffff);
        put32(&mut d, 44, 0x14a5);
        put16(&mut d, 48, 1);
        put64(&mut d, 56, size);
        let mut area: Vec<u8> = Vec::new();
        if let Some(b) = inline {
            area = b.to_vec();
        } else {
            let room = SECTOR - base;
            let step = ads.first().map_or(8, |a| a.len());
            let fits = room / step;
            if ads.len() <= fits {
                area = ads.concat();
            } else {
                // first fits - 1 here, the rest in AEDs of (2048 - 24) / step - 1 each
                let mut rest: &[Vec<u8>] = &ads;
                let here = fits - 1;
                area.extend(rest[..here].concat());
                rest = &rest[here..];
                let mut aed = alloc();
                let cont = |l: u32| if step == 8 { let mut v = short_ad(SECTOR as u64, l); v[3] |= 0xc0; v } else { let mut v = long_ad(SECTOR as u64, l, meta_ref); v[3] |= 0xc0; v };
                area.extend(cont(aed));
                loop {
                    let per = (SECTOR - 24) / step;
                    let mut a = vec![0u8; 24];
                    let last = rest.len() <= per;
                    let take = if last { rest.len() } else { per - 1 };
                    let mut body = rest[..take].concat();
                    rest = &rest[take..];
                    let next = if last { 0 } else { alloc() };
                    if !last {
                        body.extend(cont(next));
                    }
                    put32(&mut a, 20, body.len() as u32);
                    a.extend(body);
                    set_tag(&mut a, 258, if meta { 3 } else { 2 }, aed);
                    put_meta(img, aed, &a);
                    lay.aeds.push(aed);
                    if last {
                        break;
                    }
                    aed = next;
                }
            }
        }
        put32(&mut d, base - 4, area.len() as u32);
        d[base..base + area.len()].copy_from_slice(&area);
        let len = base + area.len();
        if ext_fe {
            // extended file entry: object size, and the fields after 56 moved on
            let mut e = vec![0u8; SECTOR];
            e[..56 + 8].copy_from_slice(&d[..64]);
            put64(&mut e, 64, size);
            e[216..216 + area.len()].copy_from_slice(&area);
            put32(&mut e, 212, area.len() as u32);
            let mut e = e[..len].to_vec();
            set_tag(&mut e, 266, 3, lbn);
            e
        } else {
            let mut d = d[..len].to_vec();
            set_tag(&mut d, 261, 2, lbn);
            d
        }
    };
    // files
    let mut runs_data: Vec<(u64, u64)> = Vec::new(); // for the ISO bridge: (sector, len) of root files
    for f in &spec.files {
        let size = f.content.len();
        let lbn = fe_of[&f.path];
        let d = if f.inline {
            let bytes: Vec<u8> = (0..size).map(|o| f.content.at(o)).collect();
            write_fe(&mut img, &mut lay, lbn, 5, size, 0, Vec::new(), Some(&bytes), &meta_alloc)
        } else {
            let blocks = size.div_ceil(SECTOR as u64);
            let mut ads = Vec::new();
            if f.scatter {
                // one block an extent, the last block first on the disc
                for k in 0..blocks {
                    let phys = next_data + (blocks - 1 - k) as u32;
                    img.runs.push((PART_START + phys as u64, 1, f.content.clone(), k * SECTOR as u64));
                    let len = (size - k * SECTOR as u64).min(SECTOR as u64);
                    ads.push(if meta { long_ad(len, phys, 0) } else { short_ad(len, phys) });
                }
            } else {
                let most = (1u64 << 30) - SECTOR as u64;
                let mut off = 0;
                img.runs.push((PART_START + next_data as u64, blocks, f.content.clone(), 0));
                if !f.path.contains('/') {
                    runs_data.push((PART_START + next_data as u64, size));
                }
                while off < size {
                    let len = (size - off).min(most);
                    let phys = next_data + (off / SECTOR as u64) as u32;
                    ads.push(if meta { long_ad(len, phys, 0) } else { short_ad(len, phys) });
                    off += len;
                }
            }
            next_data += blocks as u32;
            write_fe(&mut img, &mut lay, lbn, 5, size, if meta { 1 } else { 0 }, ads, None, &meta_alloc)
        };
        put_meta(&mut img, lbn, &d);
        lay.fe.insert(f.path.clone(), lbn);
    }
    // folders: their names, then their entries
    for dpath in &dirs {
        let mut fids = Vec::new();
        let fid = |chars: u8, name: &str, icb: u32| {
            let id = if name.is_empty() { Vec::new() } else { cs0_bytes(name) };
            let len = (38 + id.len()).div_ceil(4) * 4;
            let mut v = vec![0u8; len];
            put16(&mut v, 16, 1);
            v[18] = chars;
            v[19] = id.len() as u8;
            v[20..36].copy_from_slice(&long_ad(SECTOR as u64, icb, meta_ref));
            v[38..38 + id.len()].copy_from_slice(&id);
            set_tag(&mut v, 257, if meta { 3 } else { 2 }, 0);
            v
        };
        let par = if dpath.is_empty() { fe_of[""] } else { fe_of[&parent(dpath)] };
        fids.extend(fid(0x0a, "", par));
        let mut kids: Vec<(String, bool)> = dirs.iter().filter(|x| !x.is_empty() && parent(x) == *dpath).map(|x| (x.clone(), true)).collect();
        kids.extend(spec.files.iter().filter(|f| parent(&f.path) == *dpath).map(|f| (f.path.clone(), false)));
        for (k, is_dir) in kids {
            let name = k.rsplit('/').next().unwrap();
            fids.extend(fid(if is_dir { 2 } else { 0 }, name, fe_of[&k]));
        }
        let blocks = fids.len().div_ceil(SECTOR);
        let mut ads = Vec::new();
        let first = next_meta.get();
        for b in 0..blocks {
            let l = meta_alloc();
            let chunk = &fids[b * SECTOR..((b + 1) * SECTOR).min(fids.len())];
            put_meta(&mut img, l, chunk);
        }
        // one short_ad per block (contiguous in metadata lbns only)
        for b in 0..blocks {
            let len = (fids.len() - b * SECTOR).min(SECTOR) as u64;
            ads.push(short_ad(len, first + b as u32));
        }
        let lbn = fe_of[dpath];
        let d = write_fe(&mut img, &mut lay, lbn, 4, fids.len() as u64, 0, ads, None, &meta_alloc);
        put_meta(&mut img, lbn, &d);
    }
    lay.root_fe = fe_of[""];
    lay.fe.extend(fe_of.iter().map(|(k, v)| (k.clone(), *v)));
    // the file set
    let mut fsd = vec![0u8; 512];
    put16(&mut fsd, 28, 3);
    put16(&mut fsd, 30, 3);
    fsd[112..240].copy_from_slice(&dstring(&spec.label, 128));
    fsd[400..416].copy_from_slice(&long_ad(SECTOR as u64, fe_of[""], meta_ref));
    fsd[416..448].copy_from_slice(&regid(b"*OSTA UDF Compliant", &spec.revision.to_le_bytes()));
    set_tag(&mut fsd, 256, if meta { 3 } else { 2 }, fsd_lbn);
    put_meta(&mut img, fsd_lbn, &fsd);
    let part_len = next_data as u64 + 16;
    // the metadata file and its mirror (2.50)
    if meta {
        let used = next_meta.get().max(1) as u64;
        let a = used.min(16);
        let mut ads = vec![short_ad(a * SECTOR as u64, 4)];
        if used > 16 {
            ads.push(short_ad((used - 16) * SECTOR as u64, 24));
        }
        for (blk, ty) in [(0u32, 250u8), (1, 251)] {
            let mut d = vec![0u8; SECTOR];
            put16(&mut d, 16 + 4, 4);
            put16(&mut d, 16 + 8, 1);
            d[16 + 11] = ty;
            put64(&mut d, 56, used * SECTOR as u64);
            put64(&mut d, 64, used * SECTOR as u64);
            let area = ads.concat();
            put32(&mut d, 212, area.len() as u32);
            d[216..216 + area.len()].copy_from_slice(&area);
            let mut d = d[..216 + area.len()].to_vec();
            set_tag(&mut d, 266, 3, blk);
            img.put(PART_START + blk as u64, &d);
        }
        lay.metadata_fe = Some((PART_START, PART_START + 1));
    }
    lay.meta_sectors = (0..next_meta.get()).map(|l| PART_START + meta_phys(l) as u64).collect();
    // volume recognition (after the ISO 9660 set when there is one)
    let vrs = if spec.iso_bridge { 18 } else { 16 };
    for (k, id) in [b"BEA01", if meta { b"NSR03" } else { b"NSR02" }, b"TEA01"].iter().enumerate() {
        let mut d = vec![0u8; 7];
        d[1..6].copy_from_slice(*id);
        d[6] = 1;
        img.put(vrs + k as u64, &d);
    }
    // the volume descriptor sequence at 32 (main) and 48 (reserve)
    let total = PART_START + part_len + 1;
    for at in [32u32, 48] {
        let mut pvd = vec![0u8; 512];
        pvd[24..56].copy_from_slice(&dstring(&spec.label, 32));
        set_tag(&mut pvd, 1, 2, at);
        img.put(at as u64, &pvd);
        let mut pd = vec![0u8; 512];
        put32(&mut pd, 16, 1);
        put16(&mut pd, 20, 1);
        put16(&mut pd, 22, 0);
        pd[24..56].copy_from_slice(&regid(if meta { b"+NSR03" } else { b"+NSR02" }, &[]));
        put32(&mut pd, 184, 1);
        put32(&mut pd, 188, PART_START as u32);
        put32(&mut pd, 192, part_len as u32);
        set_tag(&mut pd, 5, 2, at + 1);
        img.put(at as u64 + 1, &pd);
        let mut lvd = vec![0u8; 440];
        put32(&mut lvd, 16, 2);
        lvd[84..212].copy_from_slice(&dstring(&spec.label, 128));
        put32(&mut lvd, 212, SECTOR as u32);
        lvd[216..248].copy_from_slice(&regid(b"*OSTA UDF Compliant", &spec.revision.to_le_bytes()));
        lvd[248..264].copy_from_slice(&long_ad(SECTOR as u64, fsd_lbn, meta_ref));
        let mut maps = vec![1u8, 6, 1, 0, 0, 0];
        if meta {
            let mut m = vec![0u8; 64];
            m[0] = 2;
            m[1] = 64;
            m[4..36].copy_from_slice(&regid(b"*UDF Metadata Partition", &spec.revision.to_le_bytes()));
            put16(&mut m, 36, 1);
            put16(&mut m, 38, 0);
            put32(&mut m, 40, 0);
            put32(&mut m, 44, 1);
            put32(&mut m, 48, 0xffff_ffff);
            put32(&mut m, 52, 32);
            put16(&mut m, 56, 32);
            maps.extend(m);
        }
        put32(&mut lvd, 264, maps.len() as u32);
        put32(&mut lvd, 268, if meta { 2 } else { 1 });
        lvd.extend(maps);
        set_tag(&mut lvd, 6, 2, at + 2);
        img.put(at as u64 + 2, &lvd);
        let mut td = vec![0u8; 512];
        set_tag(&mut td, 8, 2, at + 3);
        img.put(at as u64 + 3, &td);
    }
    for at in [256u32, total as u32 - 1] {
        let mut a = vec![0u8; 512];
        put32(&mut a, 16, 4 * SECTOR as u32);
        put32(&mut a, 20, 32);
        put32(&mut a, 24, 4 * SECTOR as u32);
        put32(&mut a, 28, 48);
        set_tag(&mut a, 2, 2, at);
        img.put(at as u64, &a);
    }
    img.total = total;
    if spec.iso_bridge {
        // ISO 9660: PVD at 16, terminator at 17, the root folder at 20 holding the root files in upper case
        let mut recs = Vec::new();
        recs.extend(iso_record(&[0], 22, SECTOR as u64, 2));
        recs.extend(iso_record(&[1], 22, SECTOR as u64, 2));
        let roots: Vec<&FileSpec> = spec.files.iter().filter(|f| !f.path.contains('/') && !f.inline && !f.scatter).collect();
        for (f, (sector, size)) in roots.iter().zip(&runs_data) {
            recs.extend(iso_record(format!("{};1", f.path.to_uppercase()).as_bytes(), *sector, *size, 0));
        }
        img.put(22, &recs);
        img.put(16, &iso_vd(1, b"BRIDGE", 22, SECTOR as u64, total, None));
        let mut t = vec![255u8, b'C', b'D', b'0', b'0', b'1', 1];
        t.resize(SECTOR, 0);
        img.put(17, &t);
    }
    (img, lay)
}

/// An ISO 9660 directory record.
pub fn iso_record(id: &[u8], sector: u64, size: u64, flags: u8) -> Vec<u8> {
    let mut n = 33 + id.len();
    n += n % 2;
    let mut r = vec![0u8; n];
    r[0] = n as u8;
    r[2..6].copy_from_slice(&(sector as u32).to_le_bytes());
    r[6..10].copy_from_slice(&(sector as u32).to_be_bytes());
    r[10..14].copy_from_slice(&(size as u32).to_le_bytes());
    r[14..18].copy_from_slice(&(size as u32).to_be_bytes());
    r[25] = flags;
    r[28..30].copy_from_slice(&1u16.to_le_bytes());
    r[30..32].copy_from_slice(&1u16.to_be_bytes());
    r[32] = id.len() as u8;
    r[33..33 + id.len()].copy_from_slice(id);
    r
}

/// A primary (1) or supplementary (2) volume descriptor; `escape`: Joliet's escape sequence.
fn iso_vd(ty: u8, label: &[u8], root: u64, root_len: u64, total: u64, escape: Option<&[u8]>) -> Vec<u8> {
    let mut d = vec![0u8; SECTOR];
    d[0] = ty;
    d[1..6].copy_from_slice(b"CD001");
    d[6] = 1;
    d[40..72].fill(if ty == 2 { 0 } else { b' ' });
    d[40..40 + label.len()].copy_from_slice(label);
    d[80..84].copy_from_slice(&(total as u32).to_le_bytes());
    d[84..88].copy_from_slice(&(total as u32).to_be_bytes());
    if let Some(e) = escape {
        d[88..88 + e.len()].copy_from_slice(e);
    }
    d[128..130].copy_from_slice(&(SECTOR as u16).to_le_bytes());
    d[130..132].copy_from_slice(&(SECTOR as u16).to_be_bytes());
    let r = iso_record(&[0], root, root_len, 2);
    d[156..156 + 34].copy_from_slice(&r);
    d[881] = 1;
    d
}

/// An ISO 9660 image: primary names upper-cased 8.3-ish as given by `short` (or the name upper-cased), Joliet names
/// as written when `joliet`; files larger than `most` octets recorded in several extents.
pub fn iso_image(files: &[FileSpec], folders: &[String], joliet: bool, most: u64) -> Synth {
    let mut img = Synth::default();
    let mut dirs: Vec<String> = vec![String::new()];
    for p in folders.iter().cloned().chain(files.iter().filter_map(|f| f.path.rsplit_once('/').map(|x| x.0.to_string()))) {
        let mut acc = String::new();
        for part in p.split('/') {
            acc = if acc.is_empty() { part.to_string() } else { format!("{acc}/{part}") };
            if !dirs.contains(&acc) {
                dirs.push(acc.clone());
            }
        }
    }
    let parent = |p: &str| p.rsplit_once('/').map_or(String::new(), |x| x.0.to_string());
    // file data from sector 40 + room for the folders
    let hier = if joliet { 2 } else { 1 };
    let dir_sectors = 4u64; // each folder gets 4 sectors
    let first_dir = 20u64;
    let mut next = first_dir + dirs.len() as u64 * dir_sectors * hier as u64 + 4;
    let mut place: HashMap<String, Vec<(u64, u64)>> = HashMap::new();
    for f in files {
        let size = f.content.len();
        let blocks = size.div_ceil(SECTOR as u64);
        img.runs.push((next, blocks.max(1), f.content.clone(), 0));
        let mut parts = Vec::new();
        let mut off = 0;
        loop {
            let len = (size - off).min(most);
            parts.push((next + off / SECTOR as u64, len));
            off += len;
            if off >= size {
                break;
            }
        }
        place.insert(f.path.clone(), parts);
        next += blocks.max(1);
    }
    let total = next + 1;
    for h in 0..hier {
        let j = h == 1;
        let dir_at = |i: usize| first_dir + (h as u64 * dirs.len() as u64 + i as u64) * dir_sectors;
        let enc = |name: &str| -> Vec<u8> {
            if j {
                name.encode_utf16().flat_map(|u| u.to_be_bytes()).collect()
            } else {
                name.to_uppercase().into_bytes()
            }
        };
        for (i, d) in dirs.iter().enumerate() {
            let mut recs: Vec<Vec<u8>> = Vec::new();
            let pi = dirs.iter().position(|x| *x == parent(d)).unwrap_or(0);
            recs.push(iso_record(&[0], dir_at(i), dir_sectors * SECTOR as u64, 2));
            recs.push(iso_record(&[1], dir_at(if d.is_empty() { 0 } else { pi }), dir_sectors * SECTOR as u64, 2));
            for (k, sub) in dirs.iter().enumerate() {
                if !sub.is_empty() && parent(sub) == *d {
                    recs.push(iso_record(&enc(sub.rsplit('/').next().unwrap()), dir_at(k), dir_sectors * SECTOR as u64, 2));
                }
            }
            for f in files.iter().filter(|f| parent(&f.path) == *d) {
                let mut id = enc(f.path.rsplit('/').next().unwrap());
                id.extend(enc(";1"));
                let parts = &place[&f.path];
                for (k, (s, len)) in parts.iter().enumerate() {
                    recs.push(iso_record(&id, *s, *len, if k + 1 < parts.len() { 0x80 } else { 0 }));
                }
            }
            // records never cross a sector
            let mut out = Vec::new();
            for r in recs {
                if out.len() / SECTOR != (out.len() + r.len() - 1) / SECTOR {
                    out.resize((out.len() / SECTOR + 1) * SECTOR, 0);
                }
                out.extend(r);
            }
            assert!(out.len() <= (dir_sectors as usize) * SECTOR, "a folder too big for the builder");
            for (k, chunk) in out.chunks(SECTOR).enumerate() {
                img.put(dir_at(i) + k as u64, chunk);
            }
        }
        let vd = if j { iso_vd(2, &[0, b'J'], dir_at(0), dir_sectors * SECTOR as u64, total, Some(b"%/E")) } else { iso_vd(1, b"ISO_TEST", dir_at(0), dir_sectors * SECTOR as u64, total, None) };
        img.put(16 + h as u64, &vd);
    }
    let mut t = vec![255u8, b'C', b'D', b'0', b'0', b'1', 1];
    t.resize(SECTOR, 0);
    img.put(16 + hier as u64, &t);
    img.total = total;
    img
}

fn bytes(n: usize, seed: u64) -> Content {
    Content::Bytes((0..n as u64).map(|o| pat(seed, o)).collect::<Vec<u8>>().into())
}

/// Every file of `d` read whole and compared with `files`.
fn check_files(d: &Disc, files: &[FileSpec]) {
    let listed: Vec<&str> = d.entries.iter().filter(|e| !e.dir).map(|e| e.path.as_str()).collect();
    assert_eq!(listed.len(), files.len(), "files listed: {listed:?}; notes {:?}", d.notes);
    for f in files {
        let e = d.find(&f.path).unwrap_or_else(|| panic!("{} missing: {listed:?}", f.path));
        assert_eq!(e.size, f.content.len(), "{}", f.path);
        let mut buf = vec![0u8; f.content.len() as usize];
        assert_eq!(d.read(&f.path, 0, &mut buf).unwrap(), buf.len());
        for (o, &v) in buf.iter().enumerate() {
            assert_eq!(v, f.content.at(o as u64), "{} at {o}", f.path);
        }
    }
}

fn open_synth(img: Synth, o: &Options) -> Result<Disc, String> {
    Disc::from_source(Box::new(img), o)
}

fn small_files() -> Vec<FileSpec> {
    vec![
        file("VIDEO_TS/VIDEO_TS.IFO", bytes(12_288, 1)),
        file("VIDEO_TS/VTS_01_1.VOB", bytes(300_001, 2)),
        file("VIDEO_TS/VTS_01_0.BUP", bytes(0, 3)),
        FileSpec { inline: true, ..file("small.txt", bytes(90, 4)) },
        FileSpec { scatter: true, ..file("many/extents.bin", bytes(400 * SECTOR + 77, 5)) },
        file("Mūsik ♪ and a long name past eight characters.txt", bytes(5000, 6)),
        file("Ünïcode/naïve café.dat", bytes(2048, 7)),
    ]
}

// ---- the tests ---------------------------------------------------------------------------------------------------
#[test]
fn the_descriptor_crc_is_ecma_167s() {
    // ECMA-167 3/7.2.6 note 4: the CRC of #70 #6A #77 is #3299
    assert_eq!(crc(&[0x70, 0x6a, 0x77]), 0x3299);
    // the control: one bit off gives another CRC
    assert_ne!(crc(&[0x70, 0x6a, 0x76]), 0x3299);
}

#[test]
fn osta_cs0_names_read_in_both_compressions() {
    use super::udf::cs0;
    assert_eq!(cs0(&[8, b'A', 0xe9]).unwrap(), "A\u{e9}");
    assert_eq!(cs0(&[16, 0x26, 0x6a, 0, b'x']).unwrap(), "\u{266a}x");
    assert!(cs0(&[16, 0, b'x', 0]).is_err());
    assert!(cs0(&[9, b'x']).is_err());
    assert_eq!(cs0(&[]).unwrap(), "");
}

#[test]
fn a_udf_102_image_reads_file_for_file() {
    let mut spec = UdfSpec::new(0x0102, small_files());
    spec.folders.push("AUDIO_TS".into());
    let (img, lay) = udf_image(&spec);
    assert!(!lay.aeds.is_empty(), "the scattered file needs allocation extent descriptors");
    let d = open_synth(img, &Options::default()).unwrap();
    assert_eq!(d.file_system, "UDF 1.02");
    assert_eq!(d.label, "REELPORT_TEST");
    assert!(d.notes.is_empty(), "{:?}", d.notes);
    check_files(&d, &spec.files);
    assert!(d.find("AUDIO_TS").is_some_and(|e| e.dir));
    assert!(d.find("video_ts\\vts_01_1.vob").is_some(), "any case, either separator");
    assert_eq!(d.layout(), "dvd");
    // the extents of the scattered file: 401, each a sector, last first on the disc
    let Some(super::Entry { data: super::Data::Extents(x), .. }) = d.find("many/extents.bin") else { panic!() };
    assert_eq!(x.len(), 401);
    assert!(x[0].sector > x[400].sector);
}

#[test]
fn a_udf_250_image_reads_through_its_metadata_partition() {
    let (img, lay) = udf_image(&UdfSpec { meta_cap: 40, ..UdfSpec::new(0x0250, small_files()) });
    // the metadata file is in two extents with a gap: some entries lie in the second
    assert!(lay.meta_sectors.iter().any(|&s| s >= PART_START + 24));
    let d = open_synth(img, &Options::default()).unwrap();
    assert_eq!(d.file_system, "UDF 2.50");
    assert!(d.notes.is_empty(), "{:?}", d.notes);
    check_files(&d, &small_files());
}

#[test]
fn a_damaged_metadata_file_is_read_from_its_mirror() {
    let (mut img, lay) = udf_image(&UdfSpec::new(0x0250, small_files()));
    let (main, _) = lay.metadata_fe.unwrap();
    img.meta.get_mut(&main).unwrap()[4] ^= 0xff; // its tag's checksum
    let d = open_synth(img.clone(), &Options::default()).unwrap();
    assert!(d.notes.iter().any(|n| n.contains("mirror")), "{:?}", d.notes);
    check_files(&d, &small_files());
    // the control: with the mirror damaged too, the disc can't be read
    let (_, mirror) = lay.metadata_fe.unwrap();
    img.meta.get_mut(&mirror).unwrap()[4] ^= 0xff;
    assert!(open_synth(img, &Options::default()).is_err());
}

#[test]
fn a_file_over_4_gb_reads_at_every_extent_edge() {
    let size = 5 * (1u64 << 30) + 123;
    let files = vec![file("BDMV/STREAM/00000.m2ts", Content::Pattern(size, 9)), file("BDMV/index.bdmv", bytes(300, 10))];
    for rev in [0x0102, 0x0250] {
        let (img, _) = udf_image(&UdfSpec::new(rev, files.clone()));
        let d = open_synth(img, &Options::default()).unwrap();
        let e = d.find("BDMV/STREAM/00000.m2ts").unwrap();
        assert_eq!(e.size, size);
        let Some(super::Entry { data: super::Data::Extents(x), .. }) = d.find("BDMV/STREAM/00000.m2ts") else { panic!() };
        assert_eq!(x.len(), 6, "extents of at most 2^30 - 2048 octets");
        let most = (1u64 << 30) - SECTOR as u64;
        let mut places = vec![0, 4 << 30, size - 4096];
        places.extend((1..6).map(|k| k * most - 3000));
        for at in places {
            let mut buf = vec![0u8; 1 << 16];
            let n = d.read("BDMV/STREAM/00000.m2ts", at, &mut buf).unwrap();
            assert_eq!(n as u64, (size - at).min(1 << 16));
            for (i, &v) in buf[..n].iter().enumerate() {
                assert_eq!(v, pat(9, at + i as u64), "UDF {rev:x} at {}", at + i as u64);
            }
        }
        assert_eq!(d.layout(), "bluray");
    }
}

#[test]
fn deep_folders_read_and_too_deep_ones_are_left_out() {
    let deep: Vec<String> = (0..60).map(|i| format!("d{i}")).collect();
    let path = format!("{}/bottom.bin", deep.join("/"));
    let files = vec![file(&path, bytes(4000, 11))];
    let (img, _) = udf_image(&UdfSpec { meta_cap: 200, ..UdfSpec::new(0x0250, files.clone()) });
    let d = open_synth(img.clone(), &Options::default()).unwrap();
    check_files(&d, &files);
    // the control: with a depth limit of 20 the file is not reached, and a note says why
    let mut o = Options::default();
    o.limits.depth = 20;
    let d = open_synth(img, &o).unwrap();
    assert!(d.find(&path).is_none());
    assert!(d.notes.iter().any(|n| n.contains("deeper")), "{:?}", d.notes);
    // ISO 9660 too
    let iso = iso_image(&files, &[], true, u32::MAX as u64);
    let d = open_synth(iso, &Options::default()).unwrap();
    check_files(&d, &files);
}

#[test]
fn iso_9660_reads_joliet_names_and_files_in_several_extents() {
    let size = 5 * (1u64 << 30) + 7;
    let files = vec![
        file("Ünïcode folder/a long Joliet name ♪.dat", bytes(3000, 12)),
        file("VIDEO_TS/VIDEO_TS.IFO", bytes(10_000, 13)),
        file("big.bin", Content::Pattern(size, 14)),
    ];
    let img = iso_image(&files, &[], true, u32::MAX as u64 - (u32::MAX as u64 % SECTOR as u64));
    let d = open_synth(img.clone(), &Options::default()).unwrap();
    assert_eq!(d.file_system, "ISO 9660 (Joliet)");
    assert!(d.notes.is_empty(), "{:?}", d.notes);
    assert_eq!(d.find("big.bin").unwrap().size, size);
    for at in [0u64, (u32::MAX as u64) - 5000, 4 << 30, size - 100] {
        let mut buf = vec![0u8; 1 << 14];
        let n = d.read("big.bin", at, &mut buf).unwrap();
        for (i, &v) in buf[..n].iter().enumerate() {
            assert_eq!(v, pat(14, at + i as u64));
        }
    }
    let small = &files[..2];
    for f in small {
        let e = d.find(&f.path).unwrap();
        let mut buf = vec![0u8; e.size as usize];
        d.read(&f.path, 0, &mut buf).unwrap();
        assert!(buf.iter().enumerate().all(|(o, &v)| v == f.content.at(o as u64)));
    }
    // the primary names, as asked
    let d = open_synth(img, &Options { no_joliet: true, ..Options::default() }).unwrap();
    assert_eq!(d.file_system, "ISO 9660");
    assert_eq!(d.entries.iter().filter(|e| !e.dir).count(), 3);
    assert!(d.find("VIDEO_TS/VIDEO_TS.IFO").is_some());
}

#[test]
fn udf_is_read_before_iso_9660_unless_asked() {
    let files = vec![file("readme.txt", bytes(5000, 15)), file("data.bin", bytes(70_000, 16))];
    let (img, _) = udf_image(&UdfSpec { iso_bridge: true, ..UdfSpec::new(0x0102, files.clone()) });
    let d = open_synth(img.clone(), &Options::default()).unwrap();
    assert_eq!(d.file_system, "UDF 1.02");
    assert!(d.find("readme.txt").is_some_and(|e| e.path == "readme.txt"));
    check_files(&d, &files);
    let d = open_synth(img.clone(), &Options { iso9660: true, ..Options::default() }).unwrap();
    assert_eq!(d.file_system, "ISO 9660");
    assert_eq!(d.entries.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(), ["DATA.BIN", "README.TXT"]);
    check_files(&d, &files);
    // UDF damaged beyond reading (both anchors gone): the ISO 9660 side is read, and a note says so
    let mut img2 = img.clone();
    let last = img2.total - 1;
    img2.meta.remove(&256);
    img2.meta.remove(&last);
    let d = open_synth(img2, &Options::default()).unwrap();
    assert_eq!(d.file_system, "ISO 9660");
    assert!(d.notes.iter().any(|n| n.contains("UDF can't be read")), "{:?}", d.notes);
}

/// Runs `f` on a thread of its own with a time limit; None: it hung.
fn within<T: Send + 'static>(limit: Duration, f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(f());
    });
    rx.recv_timeout(limit).ok()
}

#[test]
fn loops_in_folders_and_chains_end_with_an_error_or_a_note() {
    let files = small_files();
    let (img, lay) = udf_image(&UdfSpec::new(0x0102, files.clone()));
    let sector_of = |l: u32| lay.meta_sectors[l as usize];
    let mut cases: Vec<(&str, Synth)> = Vec::new();
    // a folder holding its own parent: every name of folder "many" pointed at the root's entry
    {
        let mut m = img.clone();
        let many = lay.fe["many"];
        // the folder's names are in the block its entry's first short_ad names
        let fe = m.get(sector_of(many));
        let blk = u32::from_le_bytes(fe[176 + 4..176 + 8].try_into().unwrap());
        let s = sector_of(blk);
        let mut sec = m.get(s);
        let mut at = 0;
        while at + 38 <= SECTOR && sec[at] == 1 && sec[at + 1] == 1 {
            let l = (38 + sec[at + 19] as usize + u16::from_le_bytes([sec[at + 36], sec[at + 37]]) as usize).div_ceil(4) * 4;
            sec[at + 18] = 2; // a folder
            sec[at + 24..at + 28].copy_from_slice(&lay.root_fe.to_le_bytes());
            redo(&mut sec[at..at + l]);
            at += l;
        }
        m.put(s, &sec);
        cases.push(("folder loop", m));
    }
    // an allocation extent descriptor that names itself as the next
    {
        let mut m = img.clone();
        let aed = lay.aeds[0];
        let s = sector_of(aed);
        let mut sec = m.get(s);
        let l_ad = u32::from_le_bytes(sec[20..24].try_into().unwrap()) as usize;
        let last = 24 + l_ad - 8;
        sec[last..last + 4].copy_from_slice(&((SECTOR as u32) | 0xc000_0000).to_le_bytes());
        sec[last + 4..last + 8].copy_from_slice(&aed.to_le_bytes());
        redo(&mut sec);
        m.put(s, &sec);
        cases.push(("allocation extent loop", m));
    }
    // an indirect entry that points at itself, in place of a file's entry
    {
        let mut m = img.clone();
        let fe = lay.fe["small.txt"];
        let mut d = vec![0u8; 52];
        d[16 + 11] = 3;
        d[36..40].copy_from_slice(&(SECTOR as u32).to_le_bytes());
        d[40..44].copy_from_slice(&fe.to_le_bytes());
        set_tag(&mut d, 259, 2, fe);
        m.put(sector_of(fe), &d);
        cases.push(("indirect entry loop", m));
    }
    // a volume descriptor pointer to its own sequence, both sequences
    {
        let mut m = img.clone();
        for at in [32u32, 48] {
            let mut d = vec![0u8; 512];
            d[20..24].copy_from_slice(&(4 * SECTOR as u32).to_le_bytes());
            d[24..28].copy_from_slice(&at.to_le_bytes());
            set_tag(&mut d, 3, 2, at);
            m.put(at as u64, &d);
        }
        cases.push(("descriptor pointer loop", m));
    }
    // ISO 9660: a subfolder whose record points at the root
    {
        let mut m = iso_image(&files, &[], false, u32::MAX as u64);
        let mut root = m.get(20);
        let mut i = 0;
        while root[i] != 0 {
            let n = root[i] as usize;
            if root[i + 25] & 2 != 0 && root[i + 32] > 1 {
                root[i + 2..i + 6].copy_from_slice(&20u32.to_le_bytes());
            }
            i += n;
        }
        m.put(20, &root);
        cases.push(("ISO 9660 folder loop", m));
    }
    for (what, m) in cases {
        let t0 = Instant::now();
        let r = within(Duration::from_secs(10), move || open_synth(m, &Options::default()).map(|d| d.notes.clone()));
        let r = r.unwrap_or_else(|| panic!("{what}: hung"));
        match &r {
            Ok(notes) => assert!(notes.iter().any(|n| n.contains("loop") || n.contains("indirect")), "{what}: {notes:?}"),
            Err(e) => assert!(e.contains("loop") || e.contains("on and on"), "{what}: {e}"),
        }
        assert!(t0.elapsed() < Duration::from_secs(2), "{what}: {:?}", t0.elapsed());
        println!("{what}: {r:?}");
    }
}

#[test]
fn a_planted_wrong_extent_shows_and_reads_differ() {
    let (img, _) = udf_image(&UdfSpec::new(0x0102, small_files()));
    let d = open_synth(img.clone(), &Options { wrong_extent: true, ..Options::default() }).unwrap();
    // the largest file is the scattered one: its first sector now comes from elsewhere
    let mut buf = vec![0u8; 400 * SECTOR + 77];
    d.read("many/extents.bin", 0, &mut buf).unwrap();
    assert!(buf[..SECTOR].iter().enumerate().any(|(o, &v)| v != pat(5, o as u64)));
    assert!(buf[SECTOR..].iter().enumerate().all(|(o, &v)| v == pat(5, (o + SECTOR) as u64)));
    // the control: without the flag the same file reads right
    let d = open_synth(img, &Options::default()).unwrap();
    d.read("many/extents.bin", 0, &mut buf).unwrap();
    assert!(buf.iter().enumerate().all(|(o, &v)| v == pat(5, o as u64)));
}

#[test]
fn reads_past_the_end_of_a_source_name_the_sector() {
    let mut m = Memory { data: vec![0u8; 20 * SECTOR], name: "m".into() };
    let mut buf = vec![0u8; 2 * SECTOR];
    let e = super::block::fetch(&mut m, 19, &mut buf).unwrap_err();
    assert!(e.contains("sector 20"), "{e}");
    assert!(super::block::fetch(&mut m, 18, &mut buf).is_ok());
    if cfg!(not(windows)) {
        assert!(super::block::is_device("/dev/sr0") && !super::block::is_device("/home/a/x.iso"));
        return;
    }
    assert!(super::block::is_device(r"\\.\D:") && super::block::is_device(r"\\?\Volume{0b1c}"));
    assert!(!super::block::is_device(r"\\?\Volume{0b1c}\") && !super::block::is_device(r"\\?\C:\x.iso") && !super::block::is_device(r"C:\x.iso"));
}

// ---- the fixture -------------------------------------------------------------------------------------------------
/// The image in fixtures/disc-udf250.iso: UDF 2.50 (metadata partition) with three patterned files, for the Python
/// host-source test.
pub fn fixture() -> Vec<u8> {
    let files = vec![
        file("BDMV/index.bdmv", bytes(1234, 21)),
        file("BDMV/STREAM/00000.m2ts", bytes(96 * 1024 + 5, 22)),
        file("readme ♪.txt", bytes(10, 23)),
    ];
    udf_image(&UdfSpec { meta_cap: 24, ..UdfSpec::new(0x0250, files) }).0.flat()
}

fn fnv(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
}

#[test]
fn the_disc_fixture_is_the_builders() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/disc-udf250.iso");
    let have = std::fs::read(path).expect("fixtures/disc-udf250.iso (made by write_disc_fixture)");
    assert_eq!(fnv(&have), fnv(&fixture()));
    let d = Disc::open(path, &Options::default()).unwrap();
    assert_eq!(d.entries.iter().filter(|e| !e.dir).count(), 3);
}

#[test]
#[ignore]
fn write_disc_fixture() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/disc-udf250.iso");
    std::fs::write(path, fixture()).unwrap();
}

// ---- the mutation loop -------------------------------------------------------------------------------------------
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// A damaged copy: changes in the sectors that hold descriptors (and now and then anywhere, or a shorter disc).
fn damage(img: &Synth, rng: &mut Rng) -> Synth {
    let mut m = img.clone();
    let keys: Vec<u64> = m.meta.keys().copied().collect();
    for _ in 0..1 + rng.below(4) {
        let s = keys[rng.below(keys.len() as u64) as usize];
        let sec = m.meta.get_mut(&s).unwrap();
        match rng.below(8) {
            0 => {
                for _ in 0..1 + rng.below(8) {
                    let i = rng.below(SECTOR as u64) as usize;
                    sec[i] ^= 1 << rng.below(8);
                }
            }
            1 => {
                // a 32-bit field set to an edge value, the tag made whole again (so the reader trusts it)
                let i = (rng.below(SECTOR as u64 / 4) * 4) as usize;
                let v = [0u32, 1, 0x7fff_ffff, 0xffff_ffff, 0x3fff_f800, 0xc000_0800, 0x8000_0000][rng.below(7) as usize];
                sec[i..i + 4].copy_from_slice(&v.to_le_bytes());
                redo(sec);
            }
            2 => {
                let i = (rng.below(SECTOR as u64 / 2) * 2) as usize;
                let v = [0u16, 0xffff, 0x8000, 1][rng.below(4) as usize];
                sec[i..i + 2].copy_from_slice(&v.to_le_bytes());
                redo(sec);
            }
            3 => {
                for _ in 0..1 + rng.below(16) {
                    let i = rng.below(SECTOR as u64) as usize;
                    sec[i] = rng.next() as u8;
                }
                redo(sec);
            }
            4 => sec.fill(0),
            5 => {
                let other = m.meta.get(&keys[rng.below(keys.len() as u64) as usize]).cloned().unwrap();
                *m.meta.get_mut(&s).unwrap() = other;
            }
            6 => {
                // one byte, retagged
                let i = rng.below(SECTOR as u64) as usize;
                sec[i] = rng.next() as u8;
                redo(sec);
            }
            _ => m.total = 17 + rng.below(m.total),
        }
    }
    m
}

/// A source that panics on its first read: the loop's control (a panic inside the readers' path).
struct Planted(Synth);

impl BlockSource for Planted {
    fn sectors(&self) -> u64 {
        self.0.sectors()
    }
    fn read(&mut self, _: u64, _: &mut [u8]) -> Result<(), String> {
        panic!("planted");
    }
    fn kind(&self) -> &'static str {
        "memory"
    }
    fn name(&self) -> &str {
        "planted"
    }
}

/// Opens a (damaged) image and reads up to 2 MB of every file; Ok(files listed, octets read).
fn run_case(img: Synth, plant: bool) -> Result<(usize, u64), String> {
    let src: Box<dyn BlockSource> = if plant { Box::new(Planted(img)) } else { Box::new(img) };
    let d = Disc::from_source(src, &Options::default())?;
    let mut read = 0u64;
    let mut buf = vec![0u8; 1 << 16];
    for e in d.entries.iter().filter(|e| !e.dir) {
        let mut at = 0;
        while at < e.size.min(2 << 20) {
            match d.read(&e.path, at, &mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    at += n as u64;
                    read += n as u64;
                }
                Err(_) => break,
            }
        }
    }
    Ok((d.entries.len(), read))
}

#[derive(Default, Debug)]
struct Loop {
    listed: usize,
    errors: usize,
    panics: Vec<usize>,
    hangs: Vec<usize>,
    slowest: Duration,
}

fn disc_loop(images: &[Synth], cases: usize, plant: bool, seed: u64) -> Loop {
    let limit = Duration::from_secs(10);
    type Job = (usize, Synth);
    type Outcome = std::thread::Result<Result<(usize, u64), String>>;
    let spawn = |plant: bool| {
        let (jobs_tx, jobs_rx) = mpsc::channel::<Job>();
        let (done_tx, done_rx) = mpsc::channel::<Outcome>();
        std::thread::spawn(move || {
            for (_, img) in jobs_rx {
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_case(img, plant)));
                if done_tx.send(r).is_err() {
                    break;
                }
            }
        });
        (jobs_tx, done_rx)
    };
    let (mut jobs, mut results) = spawn(plant);
    let mut rng = Rng(seed);
    let mut out = Loop::default();
    for case in 0..cases {
        let img = &images[case % images.len()];
        let m = if plant { img.clone() } else { damage(img, &mut rng) };
        let t0 = Instant::now();
        jobs.send((case, m)).unwrap();
        match results.recv_timeout(limit) {
            Ok(Ok(Ok(_))) => out.listed += 1,
            Ok(Ok(Err(_))) => out.errors += 1,
            Ok(Err(_)) => out.panics.push(case),
            Err(_) => {
                out.hangs.push(case);
                (jobs, results) = spawn(plant);
            }
        }
        out.slowest = out.slowest.max(t0.elapsed());
    }
    out
}

fn private_mb() -> f64 {
    crate::mutate::peak_private_mb()
}

/// Damaged copies of every kind of image the readers take, none of which may panic or hang; the control first:
/// the same loop with a source that panics must count every case as a panic.
#[test]
fn disc_mutation_loop_never_panics_or_hangs() {
    let at_start = private_mb();
    let files = small_files();
    let images = vec![
        udf_image(&UdfSpec::new(0x0102, files.clone())).0,
        udf_image(&UdfSpec::new(0x0250, files.clone())).0,
        udf_image(&UdfSpec { iso_bridge: true, ..UdfSpec::new(0x0102, vec![file("a.bin", bytes(9000, 30)), file("b.bin", bytes(100, 31))]) }).0,
        iso_image(&files, &["empty".to_string()], true, 48 * SECTOR as u64),
    ];
    let built = private_mb();
    // every image undamaged reads whole
    for img in &images {
        assert!(run_case(img.clone(), false).is_ok());
    }
    let read = private_mb();
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let planted = disc_loop(&images, 8, true, 7);
    println!("disc mutation loop memory: {at_start:.0} MB at the start, {built:.0} with the images made, {read:.0} after reading them, {:.0} after the control", private_mb());
    let before = private_mb();
    let t0 = Instant::now();
    let cases = 6000;
    let r = disc_loop(&images, cases, false, 0xd15c_0000_0001);
    let secs = t0.elapsed().as_secs_f64();
    std::panic::set_hook(hook);
    let after = private_mb();
    println!(
        "disc mutation loop: {cases} cases in {secs:.1} s (slowest {:.0} ms): {} listed, {} errors, {} panics, {} hangs; peak private memory {at_start:.0} MB at the start, {before:.0} MB before the loop, {after:.0} MB after; control: {} of 8 planted panics caught",
        r.slowest.as_secs_f64() * 1000.0,
        r.listed,
        r.errors,
        r.panics.len(),
        r.hangs.len(),
        planted.panics.len()
    );
    assert_eq!(planted.panics.len(), 8, "the control: {planted:?}");
    assert!(r.panics.is_empty(), "panics in cases {:?}", r.panics);
    assert!(r.hangs.is_empty(), "hangs in cases {:?}", r.hangs);
    assert!(r.errors > cases / 20, "the damage should stop some images ({} errors)", r.errors);
    assert!(after - before < 1000.0, "memory grew by {:.0} MB", after - before);
}
