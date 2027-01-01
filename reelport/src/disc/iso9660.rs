//! ISO 9660 (ECMA-119): the volume descriptor set from sector 16, the primary volume descriptor's directory hierarchy,
//! or the Joliet one (a supplementary volume descriptor whose escape sequences name UCS-2, ECMA-119 annex C) when
//! there is one; directory records, files in several extents (the multi-extent flag), extended attribute records and
//! interleaved file sections. Folders already seen are not entered again; sizes are capped.

use super::block::{fetch, BlockSource, SECTOR};
use super::{Data, Entry, Extent, Limits, Volume};
use std::collections::HashSet;

/// Whether sector 16 starts a volume descriptor set ("CD001").
pub fn recognised(src: &mut dyn BlockSource) -> bool {
    let mut b = vec![0u8; SECTOR];
    fetch(src, 16, &mut b).is_ok() && &b[1..6] == b"CD001"
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    b.get(at..at + 4).map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// A file identifier as a name: Joliet's UCS-2 (most significant octet first), else the octets as they are; the
/// version (";1") taken off, and a trailing "." of a name without an extension.
fn name(id: &[u8], joliet: bool) -> String {
    let mut s = text(id, joliet);
    if let Some(at) = s.rfind(';') {
        if s[at + 1..].chars().all(|c| c.is_ascii_digit()) {
            s.truncate(at);
        }
    }
    if !joliet && s.ends_with('.') && s.len() > 1 {
        s.pop();
    }
    s.replace(['/', '\\', '\0'], "_")
}

/// Octets as text: Joliet's UCS-2 (most significant octet first), else one character an octet.
fn text(id: &[u8], joliet: bool) -> String {
    if joliet {
        let units: Vec<u16> = id.as_chunks::<2>().0.iter().map(|p| u16::from_be_bytes(*p)).collect();
        String::from_utf16_lossy(&units)
    } else {
        id.iter().map(|&c| c as char).collect()
    }
}

fn note(notes: &mut Vec<String>, n: String) {
    if notes.len() < 100 {
        notes.push(n);
    }
}

/// The volume's file tree; `joliet` false reads the primary hierarchy even when a Joliet one is there.
pub fn read(src: &mut dyn BlockSource, joliet: bool, limits: &Limits) -> Result<Volume, String> {
    let total = src.sectors();
    let mut b = vec![0u8; SECTOR];
    let (mut pvd, mut svd) = (None, None);
    for s in 16..16 + 64u64 {
        fetch(src, s, &mut b)?;
        if &b[1..6] != b"CD001" {
            break;
        }
        match b[0] {
            1 if pvd.is_none() => pvd = Some(b.clone()),
            2 if svd.is_none() && joliet => {
                let esc = &b[88..120];
                if esc.windows(3).any(|w| w == b"%/@" || w == b"%/C" || w == b"%/E") {
                    svd = Some(b.clone());
                }
            }
            255 => break,
            _ => {}
        }
    }
    let is_joliet = svd.is_some();
    let vd = svd.or(pvd).ok_or("no ISO 9660 primary volume descriptor")?;
    let block = u16::from_le_bytes([vd[128], vd[129]]);
    if block != SECTOR as u16 {
        return Err(format!("logical blocks of {block} octets (only 2,048 are read)"));
    }
    let label = text(&vd[40..72], is_joliet).trim_end_matches(['\0', ' ']).to_string();
    let root = &vd[156..190];
    let (root_at, root_len) = (u32_at(root, 2) as u64 + root[1] as u64, u32_at(root, 10) as u64);
    let mut notes = Vec::new();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    seen.insert(root_at);
    let mut stack = vec![(root_at, root_len, String::new(), 0usize)];
    let mut dir_bytes = 0u64;
    'dirs: while let Some((at, len, path, depth)) = stack.pop() {
        if len > limits.folder_size || dir_bytes + len > limits.folder_bytes {
            note(&mut notes, format!("the folder /{path} is too big to read ({len} octets)"));
            continue;
        }
        let sectors = len.div_ceil(SECTOR as u64) as usize;
        if at.saturating_add(sectors as u64) > total {
            note(&mut notes, format!("the folder /{path} runs past the end of the disc"));
            continue;
        }
        let mut raw = vec![0u8; sectors * SECTOR];
        if let Err(e) = fetch(src, at, &mut raw) {
            note(&mut notes, format!("the folder /{path} can't be read: {e}"));
            continue;
        }
        dir_bytes += len;
        raw.truncate(len as usize);
        let mut i = 0;
        // a file in several extents: its name and the extents so far
        let mut pending: Option<(String, Vec<Extent>, u64)> = None;
        while i < raw.len() {
            let n = raw[i] as usize;
            if n == 0 {
                i = (i / SECTOR + 1) * SECTOR; // the rest of the sector is padding
                continue;
            }
            let end = ((i / SECTOR) + 1) * SECTOR;
            if n < 34 || i + n > end.min(raw.len()) || 33 + raw[i + 32] as usize > n {
                note(&mut notes, format!("the folder /{path}: a damaged directory record"));
                continue 'dirs;
            }
            let r = &raw[i..i + n];
            i += n;
            let (xar, loc, size, flags, unit, gap, lfi) = (r[1] as u64, u32_at(r, 2) as u64, u32_at(r, 10) as u64, r[25], r[26] as u64, r[27] as u64, r[32] as usize);
            let id = &r[33..33 + lfi];
            if id == [0] || id == [1] || flags & 0x04 != 0 {
                continue; // this folder, its parent, an associated file
            }
            let nm = name(id, is_joliet);
            if nm.is_empty() {
                continue;
            }
            let full = if path.is_empty() { nm.clone() } else { format!("{path}/{nm}") };
            if out.len() >= limits.entries {
                note(&mut notes, format!("more than {} files and folders: the rest are left out", limits.entries));
                break 'dirs;
            }
            if flags & 0x02 != 0 {
                let start = loc + xar;
                if start >= total {
                    note(&mut notes, format!("/{full} is past the end of the disc"));
                } else if !seen.insert(start) {
                    note(&mut notes, format!("/{full} is a folder already listed (a loop): left out"));
                } else if depth + 1 > limits.depth {
                    note(&mut notes, format!("/{full}: folders deeper than {} are left out", limits.depth));
                } else {
                    out.push(Entry { path: full.clone(), dir: true, size: 0, data: Data::None });
                    stack.push((start, size, full, depth + 1));
                }
                continue;
            }
            // this record's part of the file
            let (mut name_now, mut ext, mut pos) = match pending.take() {
                Some((p, e, at)) if p == full => (p, e, at),
                Some((p, e, at)) => {
                    note(&mut notes, format!("/{p}: its last extent is missing"));
                    out.push(Entry { path: p, dir: false, size: at, data: Data::Extents(e) });
                    (full.clone(), Vec::new(), 0)
                }
                None => (full.clone(), Vec::new(), 0),
            };
            if ext.len() >= limits.extents {
                note(&mut notes, format!("/{full}: more than {} extents", limits.extents));
                continue;
            }
            if unit == 0 {
                if size > 0 {
                    ext.push(Extent { pos, sector: loc + xar, len: size, zero: false });
                }
            } else {
                // interleaved: file units of `unit` blocks, `gap` blocks apart, the first holding the extended
                // attribute record when there is one (ECMA-119 7.4.3)
                let per = unit * SECTOR as u64;
                let mut k = (xar > 0) as u64;
                let mut left = size;
                while left > 0 && ext.len() < limits.extents {
                    let take = left.min(per);
                    ext.push(Extent { pos: pos + size - left, sector: loc + k * (unit + gap), len: take, zero: false });
                    left -= take;
                    k += 1;
                }
            }
            pos += size;
            if flags & 0x80 != 0 {
                pending = Some((name_now, ext, pos));
            } else {
                name_now.shrink_to_fit();
                out.push(Entry { path: name_now, dir: false, size: pos, data: Data::Extents(ext) });
            }
        }
        if let Some((p, e, at)) = pending.take() {
            note(&mut notes, format!("/{p}: its last extent is missing"));
            out.push(Entry { path: p, dir: false, size: at, data: Data::Extents(e) });
        }
    }
    let file_system = if is_joliet { "ISO 9660 (Joliet)" } else { "ISO 9660" };
    Ok(Volume { file_system: file_system.to_string(), label, entries: out, notes })
}
