//! UDF, as DVDs (1.02) and Blu-ray discs (2.50, 2.60) record it: ECMA-167 3rd edition (volume recognition, the anchor,
//! the volume descriptor sequence, partitions, file sets, ICBs, File and Extended File Entries, File Identifier
//! Descriptors, allocation descriptors) and the OSTA parts: the "*OSTA UDF Compliant" domain and its revision, OSTA CS0
//! names (compression 8 and 16) and the metadata partition of UDF 2.50 (a type 2 partition map "*UDF Metadata
//! Partition" whose blocks are the contents of a metadata file, with a mirror file read when the main one is damaged).
//!
//! Damage ends in an error or a note, never a panic or a hang: every descriptor's tag is checked (checksum, CRC, its
//! own location), folders already seen are not entered again, allocation extent chains and indirect entries are
//! followed a bounded number of times, and sizes are capped.

use super::block::{fetch, BlockSource, SECTOR};
use super::{Extent, Volume, Entry, Data, Limits};
use std::collections::HashSet;

pub const TAG_PVD: u16 = 1;
pub const TAG_AVDP: u16 = 2;
pub const TAG_VDP: u16 = 3;
pub const TAG_PD: u16 = 5;
pub const TAG_LVD: u16 = 6;
pub const TAG_TD: u16 = 8;
pub const TAG_FSD: u16 = 256;
pub const TAG_FID: u16 = 257;
pub const TAG_AED: u16 = 258;
pub const TAG_IE: u16 = 259;
pub const TAG_FE: u16 = 261;
pub const TAG_EFE: u16 = 266;

/// File types (ECMA-167 4/14.6.6, OSTA's 250 and 251).
const FT_DIRECTORY: u8 = 4;
const FT_METADATA: u8 = 250;
const FT_METADATA_MIRROR: u8 = 251;

/// Indirect entries followed for one ICB, allocation extent descriptors for one file, descriptor pointers for one
/// sequence: at most these many.
const MOST_INDIRECT: usize = 32;
const MOST_AEDS: usize = 4096;
const MOST_VDPS: usize = 16;

/// CRC-ITU-T (x^16 + x^12 + x^5 + 1), as the Descriptor CRC (ECMA-167 3/7.2.6).
pub fn crc(data: &[u8]) -> u16 {
    let mut c: u16 = 0;
    for &b in data {
        c ^= (b as u16) << 8;
        for _ in 0..8 {
            c = if c & 0x8000 != 0 { (c << 1) ^ 0x1021 } else { c << 1 };
        }
    }
    c
}

fn u16_at(b: &[u8], at: usize) -> u16 {
    b.get(at..at + 2).map_or(0, |s| u16::from_le_bytes([s[0], s[1]]))
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4).map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    b.get(at..at + 8).map_or(0, |s| u64::from_le_bytes(s.try_into().unwrap()))
}

/// The tag at the start of `b` if it is whole: its checksum, its CRC over the octets it covers (those present) and,
/// when `location` is given, its own location. Returns the tag identifier.
pub fn tag(b: &[u8], location: Option<u32>) -> Result<u16, String> {
    if b.len() < 16 {
        return Err("a descriptor tag cut short".into());
    }
    let sum = b[..16].iter().enumerate().filter(|&(i, _)| i != 4).fold(0u8, |s, (_, &v)| s.wrapping_add(v));
    if sum != b[4] {
        return Err(format!("a descriptor tag's checksum is wrong (tag {})", u16_at(b, 0)));
    }
    let ident = u16_at(b, 0);
    let crc_len = u16_at(b, 10) as usize;
    if crc_len > 0 {
        let body = b.get(16..16 + crc_len).ok_or_else(|| format!("descriptor {ident} says its CRC covers more than it has"))?;
        if crc(body) != u16_at(b, 8) {
            return Err(format!("descriptor {ident}'s CRC is wrong"));
        }
    }
    if let Some(l) = location {
        if u32_at(b, 12) != l {
            return Err(format!("descriptor {ident} is at {l} but says it is at {}", u32_at(b, 12)));
        }
    }
    Ok(ident)
}

/// A name in OSTA CS0: compression 8 (one octet a character, Latin-1) or 16 (UTF-16, most significant octet first).
pub fn cs0(b: &[u8]) -> Result<String, String> {
    match b.split_first() {
        None => Ok(String::new()),
        Some((8, rest)) => Ok(rest.iter().map(|&c| c as char).collect()),
        Some((16, rest)) if rest.len() % 2 == 0 => {
            let units: Vec<u16> = rest.chunks(2).map(|p| u16::from_be_bytes([p[0], p[1]])).collect();
            Ok(String::from_utf16_lossy(&units))
        }
        Some((16, _)) => Err("a 16-bit OSTA CS0 name of an odd length".into()),
        Some((c, _)) => Err(format!("a name in an unknown OSTA CS0 compression ({c})")),
    }
}

/// A dstring (ECMA-167 1/7.2.12): CS0 in a fixed field whose last octet is the length used.
pub fn dstring(b: &[u8]) -> String {
    let Some((&n, body)) = b.split_last() else { return String::new() };
    cs0(&body[..(n as usize).min(body.len())]).unwrap_or_default().trim_end_matches('\0').to_string()
}

/// Whether the volume recognition sequence (sectors 16 on) holds an NSR descriptor (NSR02: UDF before 2.00, NSR03:
/// 2.00 and on).
pub fn recognised(src: &mut dyn BlockSource) -> bool {
    let mut b = vec![0u8; SECTOR];
    for s in 16..16 + 64u64 {
        if fetch(src, s, &mut b).is_err() {
            return false;
        }
        match &b[1..6] {
            b"NSR02" | b"NSR03" => return true,
            b"CD001" | b"BEA01" | b"TEA01" | b"BOOT2" | b"CDW02" => {}
            _ => return false,
        }
    }
    false
}

#[derive(Clone, Debug)]
enum Map {
    /// A partition on the volume: its first sector and length in sectors.
    Physical { start: u64, len: u64 },
    /// UDF 2.50's metadata partition: its blocks are the metadata file's contents (extents on the disc).
    Metadata { file: Vec<Extent> },
}

struct Udf<'a> {
    src: &'a mut dyn BlockSource,
    maps: Vec<Map>,
    notes: Vec<String>,
    limits: &'a Limits,
}

/// An ICB read: its file type, length and where its data is.
struct Node {
    file_type: u8,
    size: u64,
    data: Data,
}

fn note(notes: &mut Vec<String>, n: String) {
    if notes.len() < 100 {
        notes.push(n);
    }
}

/// The volume's file tree. `limits` caps folders, files, depth and memory.
pub fn read(src: &mut dyn BlockSource, limits: &Limits) -> Result<Volume, String> {
    let total = src.sectors();
    // the anchor: sector 256, else N - 256, N - 1, 512 (ECMA-167 3/8.4.2.1)
    let mut b = vec![0u8; SECTOR];
    let mut anchor = None;
    let mut why = String::new();
    for s in [256, total.saturating_sub(256), total.saturating_sub(1), 512] {
        if s < 32 || s >= total {
            continue;
        }
        fetch(src, s, &mut b)?;
        match tag(&b, Some(s as u32)) {
            Ok(TAG_AVDP) => {
                anchor = Some(((u32_at(&b, 16), u32_at(&b, 20)), (u32_at(&b, 24), u32_at(&b, 28))));
                break;
            }
            Ok(t) => why = format!("sector {s} holds descriptor {t}, not an anchor"),
            Err(e) => why = format!("sector {s}: {e}"),
        }
    }
    let Some((main, reserve)) = anchor else {
        return Err(format!("no UDF anchor found ({})", if why.is_empty() { "the disc is too small".to_string() } else { why }));
    };
    let mut notes = Vec::new();
    let seq = match sequence(src, main) {
        Ok(s) => s,
        Err(e) => {
            note(&mut notes, format!("the main volume descriptor sequence: {e}; the reserve was read"));
            sequence(src, reserve).map_err(|e2| format!("the volume descriptor sequences can't be read: {e}; reserve: {e2}"))?
        }
    };
    let lvd = &seq.lvd;
    let block = u32_at(lvd, 212);
    if block != SECTOR as u32 {
        return Err(format!("logical blocks of {block} octets (only 2,048 are read)"));
    }
    let revision = if &lvd[217..236] == b"*OSTA UDF Compliant" { u16_at(lvd, 240) } else { 0 };
    let label = dstring(&lvd[84..212]);
    let n_maps = u32_at(lvd, 268) as usize;
    let table = (u32_at(lvd, 264) as usize).min(SECTOR - 440);
    let mut maps_raw = Vec::new();
    let mut p = 440;
    for _ in 0..n_maps.min(64) {
        let (ty, len) = (lvd[p], lvd[p + 1] as usize);
        if len < 6 || p + len > 440 + table {
            return Err(format!("partition map {} is damaged", maps_raw.len()));
        }
        maps_raw.push((ty, lvd[p..p + len].to_vec()));
        p += len;
    }
    if maps_raw.is_empty() {
        return Err("the logical volume has no partition maps".into());
    }
    let part = |num: u16| seq.partitions.iter().find(|x| x.0 == num).map(|x| (x.1, x.2));
    let mut udf = Udf { src, maps: Vec::new(), notes, limits };
    // physical maps first: a metadata map's files are found through them
    // the partition number each map names (type 1 at 4, type 2 at 38), and which maps are physical
    let mut pending = Vec::new();
    let mut physical: Vec<(u16, usize)> = Vec::new();
    for (i, (ty, m)) in maps_raw.iter().enumerate() {
        match (ty, m.get(5..28)) {
            (1, _) => {
                let num = u16_at(m, 4);
                let (start, len) = part(num).ok_or_else(|| format!("partition {num} has no partition descriptor"))?;
                udf.maps.push(Map::Physical { start, len });
                physical.push((num, i));
            }
            (2, Some(id)) if id.starts_with(b"*UDF Metadata Partition") && m.len() >= 52 => {
                udf.maps.push(Map::Physical { start: 0, len: 0 });
                pending.push(i);
            }
            (2, Some(id)) if id.starts_with(b"*UDF Sparable Partition") && m.len() >= 40 => {
                // a rewritable disc's spared packets are not remapped: as pressed or freshly written media read
                let num = u16_at(m, 38);
                let (start, len) = part(num).ok_or_else(|| format!("partition {num} has no partition descriptor"))?;
                note(&mut udf.notes, "a sparable partition: its sparing table is not read".into());
                udf.maps.push(Map::Physical { start, len });
                physical.push((num, i));
            }
            (2, Some(id)) if id.starts_with(b"*UDF Virtual Partition") => {
                return Err("a virtual partition (a VAT, written a packet at a time) is not read".into());
            }
            _ => return Err(format!("partition map {i} is of a kind not read")),
        }
    }
    for i in pending {
        let m = &maps_raw[i].1;
        let num = u16_at(m, 38);
        let phys = physical.iter().find(|p| p.0 == num).map(|p| p.1 as u16);
        let phys = phys.ok_or_else(|| format!("the metadata partition's partition {num} has no map"))?;
        let (main_at, mirror_at) = (u32_at(m, 40), u32_at(m, 44));
        let file = match udf.icb(phys, main_at).and_then(|n| udf.metadata_file(n, FT_METADATA)) {
            Ok(f) => f,
            Err(e) => {
                let f = udf.icb(phys, mirror_at).and_then(|n| udf.metadata_file(n, FT_METADATA_MIRROR)).map_err(|e2| format!("the metadata file: {e}; its mirror: {e2}"))?;
                note(&mut udf.notes, format!("the metadata file: {e}; its mirror was read"));
                f
            }
        };
        udf.maps[i] = Map::Metadata { file };
    }
    // the file set
    let (fsd_part, fsd_lbn) = (u16_at(lvd, 248 + 8), u32_at(lvd, 248 + 4));
    let fsd = udf.block(fsd_part, fsd_lbn)?;
    match tag(&fsd, Some(fsd_lbn)) {
        Ok(TAG_FSD) => {}
        Ok(t) => return Err(format!("the file set descriptor is descriptor {t}")),
        Err(e) => return Err(format!("the file set descriptor: {e}")),
    }
    let root = (u16_at(&fsd, 400 + 8), u32_at(&fsd, 400 + 4));
    let entries = udf.tree(root)?;
    let file_system = if revision == 0 { "UDF".to_string() } else { format!("UDF {:x}.{:02x}", revision >> 8, revision & 0xff) };
    Ok(Volume { file_system, label, entries, notes: udf.notes })
}

struct Sequence {
    lvd: Vec<u8>,
    /// (partition number, start sector, length in sectors)
    partitions: Vec<(u16, u64, u64)>,
}

/// The volume descriptor sequence in `extent` (length in octets, first sector): the logical volume descriptor and
/// the partitions, the highest sequence number winning; descriptor pointers followed.
fn sequence(src: &mut dyn BlockSource, extent: (u32, u32)) -> Result<Sequence, String> {
    let mut lvd: Option<(u32, Vec<u8>)> = None;
    let mut parts: Vec<(u32, u16, u64, u64)> = Vec::new();
    let (mut len, mut at) = extent;
    let mut seen = HashSet::new();
    let mut b = vec![0u8; SECTOR];
    'extents: for _ in 0..MOST_VDPS {
        if !seen.insert(at) {
            return Err("its descriptor pointers go round in a loop".into());
        }
        let count = (len as usize / SECTOR).min(256);
        for k in 0..count as u32 {
            let s = at.checked_add(k).ok_or("a descriptor past the end of the disc")?;
            fetch(src, s as u64, &mut b)?;
            match tag(&b, Some(s))? {
                TAG_TD | 0 => break 'extents,
                TAG_LVD => {
                    let n = u32_at(&b, 16);
                    if lvd.as_ref().is_none_or(|(m, _)| n >= *m) {
                        lvd = Some((n, b.clone()));
                    }
                }
                TAG_PD => {
                    let (n, num) = (u32_at(&b, 16), u16_at(&b, 22));
                    let (start, plen) = (u32_at(&b, 188) as u64, u32_at(&b, 192) as u64);
                    match parts.iter_mut().find(|p| p.1 == num) {
                        Some(p) if n >= p.0 => *p = (n, num, start, plen),
                        Some(_) => {}
                        None => parts.push((n, num, start, plen)),
                    }
                }
                TAG_VDP => {
                    (len, at) = (u32_at(&b, 20), u32_at(&b, 24));
                    continue 'extents;
                }
                _ => {}
            }
        }
        break;
    }
    let (_, lvd) = lvd.ok_or("no logical volume descriptor")?;
    if parts.is_empty() {
        return Err("no partition descriptor".into());
    }
    let total = src.sectors();
    for p in &parts {
        if p.2 >= total {
            return Err(format!("partition {} starts at sector {}, past the end of the disc ({total} sectors)", p.1, p.2));
        }
    }
    Ok(Sequence { lvd, partitions: parts.into_iter().map(|p| (p.1, p.2, p.3)).collect() })
}

impl Udf<'_> {
    /// The disc extents for `len` octets at logical block `lbn` of partition `part` (a metadata partition's block
    /// may lie in several).
    fn map(&self, part: u16, lbn: u32, len: u64) -> Result<Vec<Extent>, String> {
        let blocks = len.div_ceil(SECTOR as u64);
        match self.maps.get(part as usize) {
            Some(Map::Physical { start, len: plen }) => {
                if lbn as u64 + blocks > *plen {
                    return Err(format!("an extent at block {lbn} of partition {part} runs past its end ({plen} blocks)"));
                }
                Ok(vec![Extent { pos: 0, sector: start + lbn as u64, len, zero: false }])
            }
            Some(Map::Metadata { file }) => {
                let mut out = Vec::new();
                let mut want = lbn as u64 * SECTOR as u64;
                let mut left = len;
                let i = file.partition_point(|e| e.pos + e.len <= want);
                for e in &file[i..] {
                    if left == 0 {
                        break;
                    }
                    let skip = want - e.pos;
                    let take = (e.len - skip).min(left);
                    out.push(Extent { pos: 0, sector: e.sector + skip / SECTOR as u64, len: take, zero: e.zero });
                    want += take;
                    left -= take;
                }
                if left > 0 {
                    return Err(format!("block {lbn} of the metadata partition is past the end of the metadata file"));
                }
                Ok(out)
            }
            None => Err(format!("partition reference {part} has no map")),
        }
    }

    /// One logical block.
    fn block(&mut self, part: u16, lbn: u32) -> Result<Vec<u8>, String> {
        let e = self.map(part, lbn, SECTOR as u64)?;
        let mut b = vec![0u8; SECTOR];
        if e[0].zero {
            return Ok(b);
        }
        fetch(self.src, e[0].sector, &mut b)?;
        Ok(b)
    }

    /// The bytes of `data` (a folder's, a metadata file's), at most `cap`.
    fn bytes(&mut self, node: &Node, cap: u64) -> Result<Vec<u8>, String> {
        if node.size > cap {
            return Err(format!("{} octets, more than the {cap} read", node.size));
        }
        match &node.data {
            Data::Inline(v) => Ok(v.clone()),
            Data::Extents(ext) => {
                // every extent on the disc before any memory is taken for them
                let total = self.src.sectors();
                for e in ext.iter().filter(|e| !e.zero && e.pos < node.size) {
                    if e.sector.saturating_add(e.len.div_ceil(SECTOR as u64)) > total {
                        return Err(format!("sector {} is past the end of the disc ({total} sectors)", e.sector.max(total)));
                    }
                }
                let mut out = vec![0u8; node.size as usize];
                for e in ext {
                    let a = e.pos as usize;
                    let Some(n) = (node.size as usize).checked_sub(a).map(|r| r.min(e.len as usize)) else { break };
                    if e.zero || n == 0 {
                        continue;
                    }
                    let whole = n / SECTOR * SECTOR;
                    fetch(self.src, e.sector, &mut out[a..a + whole])?;
                    if n > whole {
                        let mut b = vec![0u8; SECTOR];
                        fetch(self.src, e.sector + (whole / SECTOR) as u64, &mut b)?;
                        out[a + whole..a + n].copy_from_slice(&b[..n - whole]);
                    }
                }
                Ok(out)
            }
            _ => Ok(Vec::new()),
        }
    }

    fn metadata_file(&mut self, n: Node, want: u8) -> Result<Vec<Extent>, String> {
        if n.file_type != want {
            return Err(format!("file type {} where {want} was looked for", n.file_type));
        }
        match n.data {
            Data::Extents(e) => Ok(e),
            _ => Err("the metadata file has no extents".into()),
        }
    }

    /// The File Entry or Extended File Entry at (part, lbn), following indirect entries.
    fn icb(&mut self, mut part: u16, mut lbn: u32) -> Result<Node, String> {
        for _ in 0..MOST_INDIRECT {
            let b = self.block(part, lbn)?;
            let base = match tag(&b, Some(lbn))? {
                TAG_FE => 176,
                TAG_EFE => 216,
                TAG_IE => {
                    (lbn, part) = (u32_at(&b, 36 + 4), u16_at(&b, 36 + 8));
                    continue;
                }
                t => return Err(format!("descriptor {t} where a file entry was looked for")),
            };
            let file_type = b[16 + 11];
            let ad_type = u16_at(&b, 16 + 18) & 7;
            let size = u64_at(&b, 56);
            let (l_ea, l_ad) = (u32_at(&b, base - 8) as usize, u32_at(&b, base - 4) as usize);
            let area = base.checked_add(l_ea).and_then(|a| Some((a, a.checked_add(l_ad)?))).filter(|&(_, e)| e <= SECTOR);
            let Some((a, e)) = area else {
                return Err(format!("a file entry's descriptors run past its block ({l_ea} + {l_ad})"));
            };
            let data = self.allocations(part, ad_type, &b[a..e], size)?;
            return Ok(Node { file_type, size, data });
        }
        Err("its indirect entries go on and on".into())
    }

    /// A file's allocation descriptors (`area`, of the kind `ad_type`) as disc extents, with each extent's place in
    /// the file; extents past `size` are left out. Allocation extent descriptors are followed.
    fn allocations(&mut self, part: u16, ad_type: u16, area: &[u8], size: u64) -> Result<Data, String> {
        let step = match ad_type {
            0 => 8,
            1 => 16,
            2 => 20,
            3 => {
                let n = (size as usize).min(area.len());
                return Ok(Data::Inline(area[..n].to_vec()));
            }
            t => return Err(format!("allocation descriptors of an unknown kind ({t})")),
        };
        let mut out: Vec<Extent> = Vec::new();
        let mut pos = 0u64;
        let mut area = area.to_vec();
        let mut seen = HashSet::new();
        let mut i = 0;
        loop {
            if i + step > area.len() || pos >= size {
                break;
            }
            let raw = u32_at(&area, i);
            let (kind, len) = (raw >> 30, (raw & 0x3fff_ffff) as u64);
            if len == 0 {
                break;
            }
            let (lbn, p) = match step {
                8 => (u32_at(&area, i + 4), part),
                16 => (u32_at(&area, i + 4), u16_at(&area, i + 8)),
                _ => (u32_at(&area, i + 12), u16_at(&area, i + 16)),
            };
            i += step;
            if kind == 3 {
                // the next allocation descriptors are in an allocation extent descriptor
                if seen.len() >= MOST_AEDS || !seen.insert((p, lbn)) {
                    return Err("its allocation extent descriptors go round in a loop".into());
                }
                let b = self.block(p, lbn)?;
                match tag(&b, Some(lbn))? {
                    TAG_AED => {}
                    t => return Err(format!("descriptor {t} where allocation descriptors were looked for")),
                }
                let l_ad = (u32_at(&b, 20) as usize).min(SECTOR - 24);
                area = b[24..24 + l_ad].to_vec();
                i = 0;
                continue;
            }
            if out.len() >= self.limits.extents {
                return Err(format!("more than {} extents", self.limits.extents));
            }
            let len = len.min(size - pos);
            if kind == 0 {
                for mut e in self.map(p, lbn, len)? {
                    e.pos = pos;
                    pos += e.len;
                    out.push(e);
                }
            } else {
                // allocated or not, but not recorded: zeros
                out.push(Extent { pos, sector: 0, len, zero: true });
                pos += len;
            }
        }
        Ok(Data::Extents(out))
    }

    /// Every file and folder under the root, as paths from it.
    fn tree(&mut self, root: (u16, u32)) -> Result<Vec<Entry>, String> {
        let node = self.icb(root.0, root.1).map_err(|e| format!("the root folder: {e}"))?;
        if node.file_type != FT_DIRECTORY {
            return Err(format!("the root is of file type {}, not a folder", node.file_type));
        }
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        seen.insert(root);
        let mut stack = vec![(node, String::new(), 0usize)];
        let mut dir_bytes = 0u64;
        while let Some((dir, path, depth)) = stack.pop() {
            let left = self.limits.folder_bytes.saturating_sub(dir_bytes);
            let raw = match self.bytes(&dir, left.min(self.limits.folder_size)) {
                Ok(r) => r,
                Err(e) => {
                    note(&mut self.notes, format!("the folder /{path} can't be read: {e}"));
                    continue;
                }
            };
            dir_bytes += raw.len() as u64;
            let mut at = 0;
            while at + 38 <= raw.len() {
                let d = &raw[at..];
                match tag(d, None) {
                    Ok(TAG_FID) => {}
                    Ok(t) => {
                        note(&mut self.notes, format!("the folder /{path}: descriptor {t} among its names"));
                        break;
                    }
                    Err(e) => {
                        note(&mut self.notes, format!("the folder /{path}: {e}"));
                        break;
                    }
                }
                let chars = d[18];
                let l_fi = d[19] as usize;
                let l_iu = u16_at(d, 36) as usize;
                let len = (38 + l_iu + l_fi).div_ceil(4) * 4;
                if 38 + l_iu + l_fi > d.len() {
                    note(&mut self.notes, format!("the folder /{path}: a name runs past its end"));
                    break;
                }
                at += len;
                if chars & 0x0c != 0 {
                    continue; // the parent, or deleted
                }
                let name = match cs0(&d[38 + l_iu..38 + l_iu + l_fi]) {
                    Ok(n) if !n.is_empty() && n != "." && n != ".." => n.replace(['/', '\\', '\0'], "_"),
                    Ok(_) => {
                        note(&mut self.notes, format!("the folder /{path}: an entry without a name"));
                        continue;
                    }
                    Err(e) => {
                        note(&mut self.notes, format!("the folder /{path}: {e}"));
                        continue;
                    }
                };
                let full = if path.is_empty() { name } else { format!("{path}/{name}") };
                if out.len() >= self.limits.entries {
                    note(&mut self.notes, format!("more than {} files and folders: the rest are left out", self.limits.entries));
                    return Ok(out);
                }
                let icb = (u16_at(d, 20 + 8), u32_at(d, 20 + 4));
                let node = match self.icb(icb.0, icb.1) {
                    Ok(n) => n,
                    Err(e) => {
                        note(&mut self.notes, format!("/{full}: {e}"));
                        continue;
                    }
                };
                if chars & 0x02 != 0 || node.file_type == FT_DIRECTORY {
                    if !seen.insert(icb) {
                        note(&mut self.notes, format!("/{full} is a folder already listed (a loop): left out"));
                        continue;
                    }
                    if depth + 1 > self.limits.depth {
                        note(&mut self.notes, format!("/{full}: folders deeper than {} are left out", self.limits.depth));
                        continue;
                    }
                    out.push(Entry { path: full.clone(), dir: true, size: 0, data: Data::None });
                    stack.push((node, full, depth + 1));
                } else {
                    out.push(Entry { path: full, dir: false, size: node.size, data: node.data });
                }
            }
        }
        Ok(out)
    }
}
