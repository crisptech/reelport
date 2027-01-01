//! AVI reader: RIFF 'AVI ' files, classic (AVI 1.0, the 'idx1' index) and OpenDML AVI 2.0 (RIFF 'AVIX'
//! continuation lists after the first, 'indx' super indexes pointing at standard and field index chunks, files
//! over 1 GB and 4 GB). Gives the main header, every stream's header ('strh'), format ('strf') and name ('strn'),
//! and each stream's chunks in stream order (file offset of the data, size, keyframe flag). Without an index, or
//! with one that stops before the 'movi' data does, the chunks are found by walking the 'movi' lists, and
//! `note` says so.
//!
//! Written from Microsoft's AVI RIFF File Reference and the aviriff.h structure pages (AVIMAINHEADER,
//! AVISTREAMHEADER, AVIOLDINDEX, AVIMETAINDEX, AVISUPERINDEX, AVISTDINDEX). Portable: no Windows types. Every
//! value read from the file is bounds-checked, and no count read from the file sizes an allocation unless the
//! bytes behind it are there: a damaged or hostile file gives an error or fewer chunks, never a panic or a huge
//! allocation.

use std::io::{Read, Seek, SeekFrom};

pub type Result<T> = std::result::Result<T, String>;

/// The header list read into memory at most.
const MAX_HDRL: u64 = 16 << 20;
/// Streams beyond this many are refused.
const MAX_STREAMS: usize = 64;
/// The most chunks a file may have, all streams together (about 39 hours of video at 30 frames a second).
pub const MAX_CHUNKS: usize = 1 << 22;
/// A stream format ('strf') or name longer than this is refused.
const MAX_FORMAT: usize = 1 << 20;
/// Bytes of index read at most (idx1, or all standard index chunks together).
const MAX_INDEX: u64 = 256 << 20;
/// RIFF lists after the first (AVIX) walked at most.
const MAX_RIFFS: usize = 4096;

/// idx1 flags (AVIOLDINDEX).
pub const AVIIF_LIST: u32 = 0x0000_0001;
pub const AVIIF_KEYFRAME: u32 = 0x0000_0010;
pub const AVIIF_NO_TIME: u32 = 0x0000_0100;
/// AVIMAINHEADER flags.
pub const AVIF_HASINDEX: u32 = 0x0000_0010;
/// AVISTREAMHEADER flags.
pub const AVISF_DISABLED: u32 = 0x0000_0001;
/// AVIMETAINDEX index types and the field index subtype.
const AVI_INDEX_OF_INDEXES: u8 = 0x00;
const AVI_INDEX_OF_CHUNKS: u8 = 0x01;
const AVI_INDEX_SUB_2FIELD: u8 = 0x01;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chunk {
    /// File offset of the chunk's data (after its 8-octet header).
    pub offset: u64,
    pub size: u32,
    pub key: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Video,
    Audio,
    /// DivX XSUB pictures: a `vids` stream whose handler is DXSB (or DXSA, with alpha).
    Subtitle,
    Other,
}

#[derive(Clone, Debug)]
pub struct Stream {
    /// The stream's number (its 'strl' list's place in 'hdrl'), as chunk IDs carry it ('01wb': 1).
    pub number: u32,
    pub kind: Kind,
    pub fcc_type: [u8; 4],
    pub handler: [u8; 4],
    pub flags: u32,
    pub priority: u16,
    pub language: u16,
    pub initial_frames: u32,
    pub scale: u32,
    pub rate: u32,
    pub start: u32,
    pub length: u32,
    pub sample_size: u32,
    /// The 'strf' chunk: BITMAPINFOHEADER (and extra data) for video, WAVEFORMATEX(TENSIBLE) for audio.
    pub format: Vec<u8>,
    /// The 'strn' chunk's text (empty without one).
    pub name: String,
    pub chunks: Vec<Chunk>,
    /// The OpenDML super index: (file offset of a standard index chunk, its size).
    super_index: Vec<(u64, u32)>,
    /// A standard index given in 'strl' itself (rare): read like one pointed to.
    inline_index: Option<(u64, u32)>,
}

impl Stream {
    pub fn disabled(&self) -> bool {
        self.flags & AVISF_DISABLED != 0
    }

    /// Seconds per unit of the stream's time scale (dwScale over dwRate), None when either is 0.
    pub fn unit(&self) -> Option<f64> {
        (self.scale > 0 && self.rate > 0).then(|| self.scale as f64 / self.rate as f64)
    }

    /// The BITMAPINFOHEADER's compression code (video), or the handler when the format is short.
    pub fn compression(&self) -> [u8; 4] {
        match self.format.get(16..20) {
            Some(c) => [c[0], c[1], c[2], c[3]],
            None => self.handler,
        }
    }

    /// The BITMAPINFOHEADER's width and height (height as a positive number).
    pub fn picture_size(&self) -> (u32, u32) {
        if self.format.len() < 12 {
            return (0, 0);
        }
        let w = i32::from_le_bytes(self.format[4..8].try_into().unwrap());
        let h = i32::from_le_bytes(self.format[8..12].try_into().unwrap());
        (w.unsigned_abs(), h.unsigned_abs())
    }

    /// The video format's extra data (after the BITMAPINFOHEADER, biSize octets).
    pub fn video_extra(&self) -> &[u8] {
        let bi = self.format.get(0..4).map_or(40, |b| u32::from_le_bytes(b.try_into().unwrap()) as usize);
        self.format.get(bi.clamp(40, self.format.len().max(40))..).unwrap_or(&[])
    }

    /// A video stream's biBitCount (BITMAPINFOHEADER), 0 when the format is short.
    pub fn bit_count(&self) -> u16 {
        self.format.get(14..16).map_or(0, |b| u16::from_le_bytes([b[0], b[1]]))
    }

    /// The audio format's tag (WAVEFORMATEX wFormatTag), 0 when the format is short.
    pub fn format_tag(&self) -> u16 {
        self.format.get(0..2).map_or(0, |b| u16::from_le_bytes([b[0], b[1]]))
    }

    /// The WAVEFORMATEX extra data (cbSize octets after the 18-octet structure).
    pub fn audio_extra(&self) -> &[u8] {
        if self.format.len() < 18 {
            return &[];
        }
        let cb = u16::from_le_bytes([self.format[16], self.format[17]]) as usize;
        &self.format[18..(18 + cb).min(self.format.len())]
    }

    /// Total octets of all chunks.
    pub fn bytes(&self) -> u64 {
        self.chunks.iter().map(|c| c.size as u64).sum()
    }

    /// The stream's length by its header (dwLength units of dwScale/dwRate), seconds; 0 when unknown.
    pub fn header_seconds(&self) -> f64 {
        self.unit().map_or(0.0, |u| self.length as f64 * u)
    }

    /// Time scale units between pictures: the commonest step between the first chunks that hold data. A file
    /// whose time scale is finer than its pictures (one written with a 1/600 s scale, say) fills the steps
    /// between with empty chunks; 1 when there are fewer than two pictures.
    pub fn picture_units(&self) -> u64 {
        let mut steps: Vec<u64> = Vec::new();
        let mut last = None;
        for (k, _) in self.chunks.iter().enumerate().filter(|(_, c)| c.size > 0).take(301) {
            if let Some(l) = last {
                steps.push((k - l) as u64);
            }
            last = Some(k);
        }
        steps.sort_unstable();
        // the commonest step, the smaller one on a tie
        let mut best = (0usize, 1u64);
        let mut i = 0;
        while i < steps.len() {
            let n = steps[i..].iter().take_while(|&&s| s == steps[i]).count();
            if n > best.0 {
                best = (n, steps[i]);
            }
            i += n;
        }
        best.1
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Main {
    pub usec_per_frame: u32,
    pub max_bytes_per_sec: u32,
    pub flags: u32,
    pub total_frames: u32,
    pub initial_frames: u32,
    pub streams: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Index {
    /// The AVI 1.0 'idx1' chunk.
    Idx1,
    /// OpenDML super and standard indexes.
    OpenDml,
    /// None usable: the 'movi' lists walked.
    Rebuilt,
}

#[derive(Clone, Debug)]
pub struct Avi {
    pub main: Main,
    pub streams: Vec<Stream>,
    /// RIFF lists in the file (1 for a classic AVI; more for OpenDML, the 'AVIX' ones).
    pub riffs: u32,
    /// The OpenDML 'dmlh' total frame count (0 without one).
    pub dml_frames: u32,
    /// The file has OpenDML indexes or 'AVIX' lists.
    pub opendml: bool,
    pub index: Index,
    /// How the chunks were found when not all by an index (empty when the index covered them).
    pub note: String,
    pub len: u64,
}

impl Avi {
    pub fn video(&self) -> impl Iterator<Item = &Stream> {
        self.streams.iter().filter(|s| s.kind == Kind::Video)
    }
    pub fn audio(&self) -> impl Iterator<Item = &Stream> {
        self.streams.iter().filter(|s| s.kind == Kind::Audio)
    }
    pub fn stream(&self, number: u32) -> Option<&Stream> {
        self.streams.iter().find(|s| s.number == number)
    }
    /// How the file is indexed, in words (for the decoder label and the media info).
    pub fn describe(&self) -> String {
        let form = if self.opendml { "AVI (OpenDML)" } else { "AVI" };
        let how = match self.index {
            Index::Idx1 => "its idx1 index",
            Index::OpenDml => "its OpenDML indexes",
            Index::Rebuilt => "an index rebuilt by scanning",
        };
        if self.note.is_empty() {
            format!("{form}, seeking by {how}")
        } else {
            format!("{form}, seeking by {how}; {}", self.note)
        }
    }
}

fn io<T>(r: std::io::Result<T>) -> Result<T> {
    r.map_err(|e| format!("can't read the file: {e}"))
}

fn le16(d: &[u8], p: usize) -> u16 {
    u16::from_le_bytes([d[p], d[p + 1]])
}
fn le32(d: &[u8], p: usize) -> u32 {
    u32::from_le_bytes(d[p..p + 4].try_into().unwrap())
}
fn le64(d: &[u8], p: usize) -> u64 {
    u64::from_le_bytes(d[p..p + 8].try_into().unwrap())
}
fn cc(d: &[u8], p: usize) -> [u8; 4] {
    [d[p], d[p + 1], d[p + 2], d[p + 3]]
}

pub fn fourcc(k: &[u8; 4]) -> String {
    k.iter().map(|&c| if c.is_ascii_graphic() || c == b' ' { c as char } else { '?' }).collect::<String>().trim_end().to_string()
}

/// Reads up to `buf.len()` octets at `pos`; the number read (short at the end of the file).
fn read_at<R: Read + Seek>(r: &mut R, pos: u64, buf: &mut [u8]) -> Result<usize> {
    io(r.seek(SeekFrom::Start(pos)))?;
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("can't read the file: {e}")),
        }
    }
    Ok(n)
}

/// The stream number of a chunk ID ('01wb' is stream 1), None for IDs that are not stream data.
pub fn stream_of(id: &[u8; 4]) -> Option<u32> {
    let d = |c: u8| (c as char).to_digit(10);
    match (d(id[0]), d(id[1])) {
        (Some(a), Some(b)) if id[2].is_ascii_alphanumeric() && id[3].is_ascii_alphanumeric() => Some(a * 10 + b),
        _ => None,
    }
}

/// Whether a chunk carries a stream's timed data (not a palette change or an index segment).
fn is_data(id: &[u8; 4]) -> bool {
    stream_of(id).is_some() && &id[2..4] != b"pc" && &id[0..2] != b"ix"
}

/// A 'movi' list: the file offset of its 'movi' code (idx1 offsets count from there) and the end of its data.
#[derive(Clone, Copy, Debug)]
struct Movi {
    code: u64,
    end: u64,
}

fn parse_strl(d: &[u8], at: u64, number: u32) -> Option<Stream> {
    let mut s = Stream {
        number,
        kind: Kind::Other,
        fcc_type: *b"    ",
        handler: [0; 4],
        flags: 0,
        priority: 0,
        language: 0,
        initial_frames: 0,
        scale: 0,
        rate: 0,
        start: 0,
        length: 0,
        sample_size: 0,
        format: Vec::new(),
        name: String::new(),
        chunks: Vec::new(),
        super_index: Vec::new(),
        inline_index: None,
    };
    let mut have_strh = false;
    let mut p = 0usize;
    while p + 8 <= d.len() {
        let id = cc(d, p);
        let size = le32(d, p + 4) as usize;
        let body = p + 8;
        let end = body.saturating_add(size).min(d.len());
        let b = &d[body..end];
        match &id {
            b"strh" if b.len() >= 48 => {
                have_strh = true;
                s.fcc_type = cc(b, 0);
                s.handler = cc(b, 4);
                s.flags = le32(b, 8);
                s.priority = le16(b, 12);
                s.language = le16(b, 14);
                s.initial_frames = le32(b, 16);
                s.scale = le32(b, 20);
                s.rate = le32(b, 24);
                s.start = le32(b, 28);
                s.length = le32(b, 32);
                s.sample_size = le32(b, 44);
                s.kind = match &s.fcc_type {
                    b"vids" if matches!(&s.handler, b"DXSB" | b"DXSA" | b"dxsb" | b"dxsa") => Kind::Subtitle,
                    b"txts" => Kind::Subtitle,
                    b"vids" => Kind::Video,
                    b"auds" => Kind::Audio,
                    _ => Kind::Other,
                };
            }
            b"strf" if b.len() <= MAX_FORMAT => s.format = b.to_vec(),
            b"strn" if b.len() <= MAX_FORMAT => {
                let z = b.iter().position(|&c| c == 0).unwrap_or(b.len());
                s.name = String::from_utf8_lossy(&b[..z]).trim().chars().take(256).collect();
            }
            b"indx" if b.len() >= 24 => {
                let longs = le16(b, 0);
                let (sub, kind) = (b[2], b[3]);
                let used = le32(b, 4) as usize;
                if kind == AVI_INDEX_OF_INDEXES && longs == 4 && sub <= AVI_INDEX_SUB_2FIELD {
                    // AVISUPERINDEX entries: qwOffset, dwSize, dwDuration
                    let n = used.min((b.len() - 24) / 16);
                    for k in 0..n {
                        let e = 24 + 16 * k;
                        let (off, sz) = (le64(b, e), le32(b, e + 8));
                        if off > 0 && sz > 0 {
                            s.super_index.push((off, sz));
                        }
                    }
                } else if kind == AVI_INDEX_OF_CHUNKS {
                    // a standard index in place of the super index: read from here like one pointed to
                    s.inline_index = Some((at + p as u64, (size + 8).min(u32::MAX as usize) as u32));
                }
            }
            _ => {}
        }
        p = body.saturating_add(size).saturating_add(size & 1);
    }
    have_strh.then_some(s)
}

/// The main header and the streams from the 'hdrl' list's body (`at`: its file offset).
fn parse_hdrl(d: &[u8], at: u64, avi: &mut Avi) -> Result<()> {
    let mut p = 0usize;
    let mut seen_avih = false;
    while p + 8 <= d.len() {
        let id = cc(d, p);
        let size = le32(d, p + 4) as usize;
        let body = p + 8;
        let end = body.saturating_add(size).min(d.len());
        match &id {
            b"avih" if end - body >= 40 => {
                let b = &d[body..end];
                avi.main = Main {
                    usec_per_frame: le32(b, 0),
                    max_bytes_per_sec: le32(b, 4),
                    flags: le32(b, 12),
                    total_frames: le32(b, 16),
                    initial_frames: le32(b, 20),
                    streams: le32(b, 24),
                    width: le32(b, 32),
                    height: le32(b, 36),
                };
                seen_avih = true;
            }
            b"LIST" if end - body >= 4 => match &cc(d, body) {
                b"strl" => {
                    if avi.streams.len() >= MAX_STREAMS {
                        return Err(format!("damaged file: more than {MAX_STREAMS} streams"));
                    }
                    let number = avi.streams.len() as u32;
                    // a stream list without a stream header still takes its number
                    avi.streams.push(parse_strl(&d[body + 4..end], at + body as u64 + 4, number).unwrap_or_else(|| empty(number)));
                }
                b"odml" => {
                    // the OpenDML extended header: 'dmlh', its first field the real frame count
                    let o = &d[body + 4..end];
                    if o.len() >= 12 && &o[0..4] == b"dmlh" {
                        avi.dml_frames = le32(o, 8);
                        avi.opendml = true;
                    }
                }
                _ => {}
            },
            _ => {}
        }
        p = body.saturating_add(size).saturating_add(size & 1);
    }
    if !seen_avih {
        return Err("damaged AVI file: no main header (avih)".into());
    }
    Ok(())
}

fn empty(number: u32) -> Stream {
    Stream {
        number,
        kind: Kind::Other,
        fcc_type: *b"    ",
        handler: [0; 4],
        flags: 0,
        priority: 0,
        language: 0,
        initial_frames: 0,
        scale: 0,
        rate: 0,
        start: 0,
        length: 0,
        sample_size: 0,
        format: Vec::new(),
        name: String::new(),
        chunks: Vec::new(),
        super_index: Vec::new(),
        inline_index: None,
    }
}

/// Reads the headers and builds every stream's chunk list.
pub fn read<R: Read + Seek>(r: &mut R) -> Result<Avi> {
    let len = io(r.seek(SeekFrom::End(0)))?;
    let mut head = [0u8; 12];
    if read_at(r, 0, &mut head)? < 12 || &head[0..4] != b"RIFF" || &head[8..12] != b"AVI " {
        return Err("not an AVI file".into());
    }
    let mut avi = Avi { main: Main::default(), streams: Vec::new(), riffs: 1, dml_frames: 0, opendml: false, index: Index::Rebuilt, note: String::new(), len };
    let riff_size = le32(&head, 4) as u64;
    // a RIFF size of 0, or one past the file (a recording cut short): the file's end
    let mut riff_end = if riff_size < 4 { len } else { (8 + riff_size).min(len) };
    let mut movis: Vec<Movi> = Vec::new();
    let mut idx1: Option<(u64, u64)> = None;
    let mut hdrl_seen = false;
    let mut pos = 12u64;
    let mut riffs = 0usize;
    loop {
        // the chunks and lists of this RIFF list
        while pos + 8 <= riff_end {
            let mut h = [0u8; 12];
            let n = read_at(r, pos, &mut h)?;
            if n < 8 {
                break;
            }
            let id = cc(&h, 0);
            let size = le32(&h, 4) as u64;
            if !id.iter().all(|c| c.is_ascii_graphic() || *c == b' ') {
                // not a chunk header: the rest of this RIFF list is not readable as chunks
                break;
            }
            let body = pos + 8;
            let end = (body + size).min(riff_end);
            if &id == b"LIST" && n == 12 {
                match &cc(&h, 8) {
                    b"hdrl" if !hdrl_seen => {
                        let blen = end.saturating_sub(body + 4);
                        if blen > MAX_HDRL {
                            return Err(format!("damaged AVI file: the header list claims {blen} octets"));
                        }
                        let mut d = vec![0u8; blen as usize];
                        let got = read_at(r, body + 4, &mut d)?;
                        d.truncate(got);
                        parse_hdrl(&d, body + 4, &mut avi)?;
                        hdrl_seen = true;
                    }
                    b"movi" => movis.push(Movi { code: body, end }),
                    _ => {}
                }
            } else if &id == b"idx1" && idx1.is_none() {
                idx1 = Some((body, end - body));
            }
            pos = body + size + (size & 1);
        }
        // the next RIFF list: an OpenDML 'AVIX'
        pos = riff_end + (riff_end & 1);
        if pos + 12 > len || riffs >= MAX_RIFFS {
            break;
        }
        let mut h = [0u8; 12];
        read_at(r, pos, &mut h)?;
        if &h[0..4] != b"RIFF" || &h[8..12] != b"AVIX" {
            break;
        }
        riffs += 1;
        avi.riffs += 1;
        avi.opendml = true;
        let size = le32(&h, 4) as u64;
        riff_end = if size < 4 { len } else { (pos + 8 + size).min(len) };
        pos += 12;
    }
    if !hdrl_seen {
        return Err("damaged AVI file: no header list (hdrl)".into());
    }
    if movis.is_empty() {
        return Err("damaged AVI file: no movi list".into());
    }
    if avi.streams.is_empty() {
        return Err("damaged AVI file: no streams".into());
    }
    let mut budget = MAX_CHUNKS;
    // OpenDML indexes first (they cover every RIFF list), then idx1 (the first list only in an OpenDML file), then
    // walking the lists
    if avi.streams.iter().any(|s| !s.super_index.is_empty() || s.inline_index.is_some()) {
        avi.opendml = true;
        match opendml_index(r, &mut avi, &mut budget) {
            Ok(()) => avi.index = Index::OpenDml,
            Err(e) => {
                for s in &mut avi.streams {
                    s.chunks.clear();
                }
                budget = MAX_CHUNKS;
                avi.note = format!("the OpenDML index is damaged ({e})");
            }
        }
    }
    if avi.index != Index::OpenDml {
        let from_idx1 = match idx1 {
            Some((at, size)) if size >= 16 => old_index(r, &mut avi, at, size, &movis, &mut budget)?,
            _ => None,
        };
        match from_idx1 {
            Some(covered_to) => {
                avi.index = Index::Idx1;
                // the index stops before the data does (cut short): the rest of the lists are walked
                let mut extra = 0usize;
                for (i, m) in movis.iter().enumerate() {
                    let from = if i == 0 { covered_to } else { m.code + 4 };
                    if i > 0 || from + 8 <= m.end {
                        extra += scan(r, &mut avi, from.max(m.code + 4), m.end, &mut budget)?;
                    }
                }
                if extra > 0 {
                    let indexed: usize = avi.streams.iter().map(|s| s.chunks.len()).sum::<usize>() - extra;
                    let more = format!("the index stops early ({indexed} chunks): {extra} more found by scanning the movi list");
                    avi.note = if avi.note.is_empty() { more } else { format!("{}; {more}", avi.note) };
                }
            }
            None => {
                for m in &movis {
                    scan(r, &mut avi, m.code + 4, m.end, &mut budget)?;
                }
                let total: usize = avi.streams.iter().map(|s| s.chunks.len()).sum();
                let why = if !avi.note.is_empty() {
                    avi.note.clone()
                } else if idx1.is_some() {
                    "the idx1 index is damaged".to_string()
                } else {
                    "no index".to_string()
                };
                avi.note = format!("{why}: rebuilt by scanning the movi list ({total} chunks)");
                avi.index = Index::Rebuilt;
            }
        }
    }
    Ok(avi)
}

/// The OpenDML indexes: each stream's super index, every standard (or field) index chunk it points to.
fn opendml_index<R: Read + Seek>(r: &mut R, avi: &mut Avi, budget: &mut usize) -> Result<()> {
    let len = avi.len;
    let mut read_total = 0u64;
    for si in 0..avi.streams.len() {
        let mut segs = avi.streams[si].super_index.clone();
        if let Some(inl) = avi.streams[si].inline_index {
            segs.insert(0, inl);
        }
        let number = avi.streams[si].number;
        for (off, size) in segs {
            if off.saturating_add(32) > len {
                return Err("an index chunk lies past the end of the file".into());
            }
            // the size given counts the chunk's header in some files and not in others: 8 more are read, and the
            // chunk's own size field says where its entries end
            let size = (size as u64 + 8).min(len - off);
            read_total += size;
            if read_total > MAX_INDEX {
                return Err("the index chunks are too large".into());
            }
            let mut d = vec![0u8; size as usize];
            let got = read_at(r, off, &mut d)?;
            d.truncate(got);
            if d.len() < 32 {
                return Err("an index chunk is cut short".into());
            }
            let id = cc(&d, 0);
            let cb = le32(&d, 4) as usize;
            let longs = le16(&d, 8) as usize;
            let (sub, kind) = (d[10], d[11]);
            let used = le32(&d, 12) as usize;
            let chunk_id = cc(&d, 16);
            let base = le64(&d, 20);
            if !(&id[0..2] == b"ix" || &id == b"indx") || kind != AVI_INDEX_OF_CHUNKS || !(longs == 2 || (longs == 3 && sub == AVI_INDEX_SUB_2FIELD)) {
                return Err(format!("an index chunk ({}) is not a standard index", fourcc(&id)));
            }
            if stream_of(&chunk_id).is_some_and(|n| n != number) {
                return Err("an index chunk belongs to another stream".into());
            }
            let body = &d[32..(8 + cb).min(d.len()).max(32)];
            let n = used.min(body.len() / (4 * longs));
            if n > *budget {
                return Err(format!("more than {MAX_CHUNKS} chunks"));
            }
            *budget -= n;
            let s = &mut avi.streams[si];
            s.chunks.reserve(n);
            for k in 0..n {
                let e = 4 * longs * k;
                let at = base.checked_add(le32(body, e) as u64).ok_or("an index entry's offset overflows")?;
                let raw = le32(body, e + 4);
                let sz = raw & 0x7FFF_FFFF;
                if at.saturating_add(sz as u64) > len {
                    // the file is cut short: what is there
                    break;
                }
                s.chunks.push(Chunk { offset: at, size: sz, key: raw & 0x8000_0000 == 0 });
            }
        }
    }
    if avi.streams.iter().all(|s| s.chunks.is_empty()) {
        return Err("the indexes list no chunks".into());
    }
    Ok(())
}

/// The idx1 index: every entry's chunk (offsets from the 'movi' code or, in some files, from the file's start,
/// told apart by the chunk ID found there). Returns where the indexed data ends in the first 'movi' list, or
/// None when the index is unusable.
fn old_index<R: Read + Seek>(r: &mut R, avi: &mut Avi, at: u64, size: u64, movis: &[Movi], budget: &mut usize) -> Result<Option<u64>> {
    let size = size.min(MAX_INDEX).min(avi.len.saturating_sub(at));
    let n = (size / 16) as usize;
    if n == 0 || n > *budget {
        return Ok(None);
    }
    let mut d = vec![0u8; n * 16];
    let got = read_at(r, at, &mut d)?;
    let n = got / 16;
    let movi = movis[0];
    // the base: the first data entry's chunk ID must be found at base + offset
    let mut base = None;
    for k in 0..n.min(16) {
        let e = 16 * k;
        let id = cc(&d, e);
        if le32(&d, e + 4) & AVIIF_LIST != 0 || !is_data(&id) {
            continue;
        }
        let off = le32(&d, e + 8) as u64;
        for b in [movi.code, 0] {
            let mut h = [0u8; 4];
            if read_at(r, b + off, &mut h)? == 4 && h == id {
                base = Some(b);
                break;
            }
        }
        break;
    }
    let Some(base) = base else { return Ok(None) };
    let len = avi.len;
    let mut count = 0usize;
    let mut covered = movi.code + 4;
    let numbers: Vec<u32> = avi.streams.iter().map(|s| s.number).collect();
    for k in 0..n {
        let e = 16 * k;
        let id = cc(&d, e);
        let flags = le32(&d, e + 4);
        if flags & AVIIF_LIST != 0 || !is_data(&id) {
            continue;
        }
        let Some(num) = stream_of(&id) else { continue };
        let Some(si) = numbers.iter().position(|&x| x == num) else { continue };
        let data = base + le32(&d, e + 8) as u64 + 8;
        let sz = le32(&d, e + 12);
        if data.saturating_add(sz as u64) > len {
            // past the end of a file cut short
            continue;
        }
        let key = avi.streams[si].kind != Kind::Video || flags & AVIIF_KEYFRAME != 0;
        avi.streams[si].chunks.push(Chunk { offset: data, size: sz, key });
        count += 1;
        if data <= movi.end {
            covered = covered.max(data + sz as u64 + (sz & 1) as u64);
        }
    }
    if count == 0 {
        return Ok(None);
    }
    *budget -= count;
    // chunks of one stream lie in the file in their order: an index that lists them otherwise (entries swapped)
    // is put back in file order, and said so
    let mut moved = 0usize;
    for s in &mut avi.streams {
        let out_of_order = s.chunks.windows(2).filter(|w| w[1].offset <= w[0].offset).count();
        if out_of_order > 0 {
            moved += out_of_order;
            s.chunks.sort_by_key(|c| c.offset);
            s.chunks.dedup_by_key(|c| c.offset);
        }
    }
    if moved > 0 {
        let what = if moved == 1 { "chunk" } else { "chunks" };
        avi.note = format!("the idx1 index lists {moved} {what} out of file order: put back in order");
    }
    // a sample of the entries checked against the chunk headers they point to (ID and size)
    let mut bad = 0usize;
    let mut checked = 0usize;
    for s in &avi.streams {
        let n = s.chunks.len();
        let step = (n / 16).max(1);
        for c in s.chunks.iter().step_by(step).chain(s.chunks.last()) {
            let mut h = [0u8; 8];
            checked += 1;
            if read_at(r, c.offset - 8, &mut h)? < 8 || stream_of(&cc(&h, 0)) != Some(s.number) || le32(&h, 4) != c.size {
                bad += 1;
            }
        }
    }
    if bad * 4 > checked {
        // most entries point at the wrong places: not this file's index
        for s in &mut avi.streams {
            s.chunks.clear();
        }
        *budget += count;
        avi.note = format!("the idx1 index points at the wrong places ({bad} of {checked} entries checked)");
        return Ok(None);
    }
    Ok(Some(covered))
}

/// Walks the chunks of a 'movi' list from `from` to `end` (into 'rec ' lists, past index segments and JUNK),
/// adding each stream's chunks; a damaged header is stepped over by looking for the next plausible one (up to
/// 1 MB on). Returns the chunks added.
fn scan<R: Read + Seek>(r: &mut R, avi: &mut Avi, from: u64, end: u64, budget: &mut usize) -> Result<usize> {
    let numbers: Vec<u32> = avi.streams.iter().map(|s| s.number).collect();
    let mut pos = from;
    let mut added = 0usize;
    let mut probe = vec![0u8; 1 << 16];
    while pos + 8 <= end {
        let mut h = [0u8; 12];
        if read_at(r, pos, &mut h)? < 8 {
            break;
        }
        let id = cc(&h, 0);
        let size = le32(&h, 4) as u64;
        let body = pos + 8;
        if &id == b"LIST" {
            // a 'rec ' list (or another): its chunks are read in place
            pos = body + 4;
            continue;
        }
        let num = stream_of(&id);
        let plausible = id.iter().all(|c| c.is_ascii_graphic() || *c == b' ') && body + size <= end + 1;
        if !plausible {
            // damage: the next header that names a stream of the file, within 1 MB
            match resync(r, pos + 2, end.min(pos + (1 << 20)), &numbers)? {
                Some(p) => {
                    pos = p;
                    continue;
                }
                None => break,
            }
        }
        if let (true, Some(n)) = (is_data(&id), num) {
            if let Some(si) = numbers.iter().position(|&x| x == n) {
                if *budget == 0 {
                    return Err(format!("more than {MAX_CHUNKS} chunks"));
                }
                *budget -= 1;
                let sz = size.min(end - body) as u32;
                let key = if avi.streams[si].kind == Kind::Video {
                    let k = (sz as usize).min(probe.len());
                    let got = read_at(r, body, &mut probe[..k])?;
                    key_by_content(&avi.streams[si], &probe[..got])
                } else {
                    true
                };
                avi.streams[si].chunks.push(Chunk { offset: body, size: sz, key });
                added += 1;
            }
        }
        pos = body + size + (size & 1);
    }
    Ok(added)
}

fn resync<R: Read + Seek>(r: &mut R, from: u64, to: u64, numbers: &[u32]) -> Result<Option<u64>> {
    let mut buf = vec![0u8; (to.saturating_sub(from) as usize).min(1 << 20) + 8];
    let got = read_at(r, from, &mut buf)?;
    let mut i = 0;
    while i + 8 <= got {
        let id = cc(&buf, i);
        if stream_of(&id).is_some_and(|n| numbers.contains(&n)) && matches!(&id[2..4], b"dc" | b"db" | b"wb" | b"pc" | b"tx") {
            return Ok(Some(from + i as u64));
        }
        i += 1;
    }
    Ok(None)
}

/// Whether a video chunk found by scanning is a keyframe, from its data: H.264 with an IDR slice; MPEG-4 Part 2
/// with an intra VOP; other codecs: every chunk.
pub fn key_by_content(s: &Stream, d: &[u8]) -> bool {
    if is_h264(&s.compression()) || is_h264(&s.handler) {
        let mut i = 0;
        while i + 3 < d.len() {
            if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 {
                let t = d[i + 3] & 0x1F;
                if t == 5 {
                    return true;
                }
                if t == 1 {
                    return false;
                }
                i += 3;
            } else {
                i += 1;
            }
        }
        // length-prefixed (avc1): the NAL types in turn
        let mut p = 0usize;
        while p + 5 <= d.len() {
            let n = u32::from_be_bytes(d[p..p + 4].try_into().unwrap()) as usize;
            let t = d[p + 4] & 0x1F;
            if t == 5 {
                return true;
            }
            if t == 1 || n == 0 {
                return false;
            }
            p = p.saturating_add(4 + n);
        }
        return false;
    }
    if mpeg4_part2(&s.compression()).is_some() {
        // a VOP start code (00 00 01 B6), then vop_coding_type in the top two bits: 0 is intra
        return d.windows(5).find(|w| w[..4] == [0, 0, 1, 0xB6]).is_none_or(|w| w[4] >> 6 == 0);
    }
    true
}

/// H.264 by its compression code (as AVI writers name it).
pub fn is_h264(c: &[u8; 4]) -> bool {
    matches!(&upper(c), b"H264" | b"X264" | b"AVC1" | b"DAVC" | b"VSSH" | b"AVC ")
}

/// Motion JPEG by its compression code: Microsoft's, and those of the capture cards that wrote the same pictures
/// (Avid, Matrox, Paradigm and others).
pub fn is_mjpeg(c: &[u8; 4]) -> bool {
    matches!(&upper(c), b"MJPG" | b"JPEG" | b"AVRN" | b"AVDJ" | b"DMB1" | b"MJPA" | b"ACDV" | b"QIVG" | b"SLMJ" | b"CJPG" | b"IJPG" | b"MVJP")
}

fn upper(c: &[u8; 4]) -> [u8; 4] {
    c.map(|b| b.to_ascii_uppercase())
}

/// MPEG-4 Part 2 (DivX 4 and later, Xvid and kin) by its compression code: the name to give it.
pub fn mpeg4_part2(c: &[u8; 4]) -> Option<&'static str> {
    Some(match &upper(c) {
        b"XVID" => "Xvid",
        b"DIVX" | b"DX50" | b"DX40" => "DivX",
        b"FMP4" | b"MP4V" | b"M4S2" | b"MP4S" | b"3IV2" | b"RMP4" | b"SEDG" | b"UMP4" | b"BLZ0" | b"DXGM" => "MPEG-4 Part 2",
        _ => return None,
    })
}

/// A stream's chunks as one contiguous stream of octets (a sound stream whose frames may cross chunk
/// boundaries: MP3, AC-3, DTS, ADTS AAC, PCM), readable and seekable like a file.
pub struct Chunks<R> {
    file: R,
    /// (file offset, octets, position in the joined stream), in order.
    parts: Vec<(u64, u32, u64)>,
    total: u64,
    pos: u64,
    /// The part last read and its data.
    cached: Option<usize>,
    data: Vec<u8>,
}

/// Parts read into memory whole at most this large (bigger ones are read in place).
const CACHE_PART: u32 = 4 << 20;

impl<R: Read + Seek> Chunks<R> {
    pub fn new(file: R, chunks: &[Chunk]) -> Chunks<R> {
        let mut parts = Vec::with_capacity(chunks.len());
        let mut at = 0u64;
        for c in chunks.iter().filter(|c| c.size > 0) {
            parts.push((c.offset, c.size, at));
            at += c.size as u64;
        }
        Chunks { file, parts, total: at, pos: 0, cached: None, data: Vec::new() }
    }

    pub fn len(&self) -> u64 {
        self.total
    }

    pub fn is_empty(&self) -> bool {
        self.total == 0
    }

    /// The position in the joined stream where chunk `k` (of those with data) starts.
    pub fn part_start(&self, k: usize) -> Option<u64> {
        self.parts.get(k).map(|p| p.2)
    }
}

impl<R: Read + Seek> Read for Chunks<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.pos >= self.total || buf.is_empty() {
            return Ok(0);
        }
        let k = match self.cached {
            Some(k) if self.parts[k].2 <= self.pos && self.pos < self.parts[k].2 + self.parts[k].1 as u64 => k,
            _ => self.parts.partition_point(|p| p.2 <= self.pos) - 1,
        };
        let (off, size, start) = self.parts[k];
        let within = (self.pos - start) as usize;
        let n = buf.len().min(size as usize - within);
        if size <= CACHE_PART {
            if self.cached != Some(k) {
                self.data.resize(size as usize, 0);
                self.file.seek(SeekFrom::Start(off))?;
                self.file.read_exact(&mut self.data)?;
                self.cached = Some(k);
            }
            buf[..n].copy_from_slice(&self.data[within..within + n]);
        } else {
            self.file.seek(SeekFrom::Start(off + within as u64))?;
            self.file.read_exact(&mut buf[..n])?;
        }
        self.pos += n as u64;
        Ok(n)
    }
}

impl<R: Read + Seek> Seek for Chunks<R> {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let p = match to {
            SeekFrom::Start(p) => p as i128,
            SeekFrom::End(d) => self.total as i128 + d as i128,
            SeekFrom::Current(d) => self.pos as i128 + d as i128,
        };
        if p < 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "seek before the start"));
        }
        self.pos = p as u64;
        Ok(self.pos)
    }
}

/// Annex B H.264 (start codes) to 4-octet length prefixes, appended to `out`; trailing zero octets of each NAL
/// unit are dropped. Data already length-prefixed is not passed here.
pub fn annexb_to_lengths(d: &[u8], out: &mut Vec<u8>) {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= d.len() {
        if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    for (k, &s) in starts.iter().enumerate() {
        let mut e = starts.get(k + 1).map_or(d.len(), |&n| n - 3);
        while e > s && d[e - 1] == 0 {
            e -= 1;
        }
        if e > s {
            out.extend_from_slice(&((e - s) as u32).to_be_bytes());
            out.extend_from_slice(&d[s..e]);
        }
    }
}

/// The NAL units of Annex B data (start codes taken off, trailing zeros dropped).
pub fn annexb_units(d: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut v = Vec::new();
    annexb_to_lengths(d, &mut v);
    let mut p = 0usize;
    let mut offs = Vec::new();
    while p + 4 <= v.len() {
        let n = u32::from_be_bytes(v[p..p + 4].try_into().unwrap()) as usize;
        offs.push(n);
        p += 4 + n;
    }
    // map back into `d`: the units in order, each found after the previous
    let mut at = 0usize;
    for n in offs {
        while at + 3 <= d.len() && !(d[at] == 0 && d[at + 1] == 0 && d[at + 2] == 1) {
            at += 1;
        }
        at += 3;
        if at + n <= d.len() {
            out.push(&d[at..at + n]);
            at += n;
        }
    }
    out
}

/// An AVCDecoderConfigurationRecord (4-octet lengths) from SPS and PPS NAL units.
pub fn make_avcc(sps: &[&[u8]], pps: &[&[u8]]) -> Option<Vec<u8>> {
    let first = sps.first()?;
    if first.len() < 4 || pps.is_empty() {
        return None;
    }
    let mut c = vec![1, first[1], first[2], first[3], 0xFF, 0xE0 | (sps.len().min(31) as u8)];
    for s in sps.iter().take(31) {
        c.extend_from_slice(&(s.len().min(0xFFFF) as u16).to_be_bytes());
        c.extend_from_slice(&s[..s.len().min(0xFFFF)]);
    }
    c.push(pps.len().min(255) as u8);
    for p in pps.iter().take(255) {
        c.extend_from_slice(&(p.len().min(0xFFFF) as u16).to_be_bytes());
        c.extend_from_slice(&p[..p.len().min(0xFFFF)]);
    }
    Some(c)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Cursor;

    fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = id.to_vec();
        v.extend((body.len() as u32).to_le_bytes());
        v.extend(body);
        if body.len() % 2 == 1 {
            v.push(0);
        }
        v
    }

    fn list(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut b = kind.to_vec();
        b.extend(body);
        chunk(b"LIST", &b)
    }

    fn strh(kind: &[u8; 4], handler: &[u8; 4], scale: u32, rate: u32, length: u32, sample: u32) -> Vec<u8> {
        let mut h = kind.to_vec();
        h.extend(handler);
        h.extend([0u8; 12]);
        for v in [scale, rate, 0, length, 0, 0, sample] {
            h.extend(v.to_le_bytes());
        }
        h.extend([0u8; 8]);
        chunk(b"strh", &h)
    }

    /// A small AVI: stream 0 video ('H264', 25 fps, chunks of `video`), stream 1 PCM (16-bit mono 8 kHz, `audio`
    /// chunks), interleaved, with or without idx1 (`index`: 0 none, 1 full, 2 the first half).
    pub fn file(video: &[&[u8]], audio: &[&[u8]], index: u8, name: &str) -> Vec<u8> {
        let mut avih = vec![0u8; 56];
        avih[0..4].copy_from_slice(&40000u32.to_le_bytes());
        avih[12..16].copy_from_slice(&AVIF_HASINDEX.to_le_bytes());
        avih[24..28].copy_from_slice(&2u32.to_le_bytes());
        let mut bih = vec![0u8; 40];
        bih[0..4].copy_from_slice(&40u32.to_le_bytes());
        bih[4..8].copy_from_slice(&64u32.to_le_bytes());
        bih[8..12].copy_from_slice(&48u32.to_le_bytes());
        bih[16..20].copy_from_slice(b"H264");
        let mut wf = vec![0u8; 18];
        wf[0..2].copy_from_slice(&1u16.to_le_bytes());
        wf[2..4].copy_from_slice(&1u16.to_le_bytes());
        wf[4..8].copy_from_slice(&8000u32.to_le_bytes());
        wf[8..12].copy_from_slice(&16000u32.to_le_bytes());
        wf[12..14].copy_from_slice(&2u16.to_le_bytes());
        wf[14..16].copy_from_slice(&16u16.to_le_bytes());
        let mut s0 = strh(b"vids", b"H264", 1, 25, video.len() as u32, 0);
        s0.extend(chunk(b"strf", &bih));
        let mut s1 = strh(b"auds", &[0; 4], 2, 16000, audio.iter().map(|a| a.len() as u32 / 2).sum(), 2);
        s1.extend(chunk(b"strf", &wf));
        if !name.is_empty() {
            let mut n = name.as_bytes().to_vec();
            n.push(0);
            s1.extend(chunk(b"strn", &n));
        }
        let mut hdrl = chunk(b"avih", &avih);
        hdrl.extend(list(b"strl", &s0));
        hdrl.extend(list(b"strl", &s1));
        let hdrl = list(b"hdrl", &hdrl);
        let movi_at = 12 + hdrl.len() + 8; // the 'movi' code
        let mut movi = Vec::new();
        let mut idx = Vec::new();
        let n = video.len().max(audio.len());
        for k in 0..n {
            for (id, data, key) in [(b"00dc", video.get(k), k % 3 == 0), (b"01wb", audio.get(k), true)] {
                if let Some(d) = data {
                    let off = 4 + movi.len();
                    idx.push((*id, if key { AVIIF_KEYFRAME } else { 0 }, off as u32, d.len() as u32));
                    movi.extend(chunk(id, d));
                }
            }
        }
        let movi = list(b"movi", &movi);
        let mut body = b"AVI ".to_vec();
        body.extend(&hdrl);
        body.extend(&movi);
        let keep = match index {
            0 => 0,
            1 => idx.len(),
            _ => idx.len() / 2,
        };
        if keep > 0 {
            let mut ix = Vec::new();
            for (id, f, o, s) in &idx[..keep] {
                ix.extend(id);
                ix.extend(f.to_le_bytes());
                ix.extend(o.to_le_bytes());
                ix.extend(s.to_le_bytes());
            }
            body.extend(chunk(b"idx1", &ix));
        }
        let _ = movi_at;
        chunk(b"RIFF", &body)
    }

    fn frames() -> (Vec<Vec<u8>>, Vec<Vec<u8>>) {
        let v: Vec<Vec<u8>> = (0..9u8).map(|k| vec![0, 0, 0, 1, if k % 3 == 0 { 0x65 } else { 0x41 }, k, k, k + 1]).collect();
        let a: Vec<Vec<u8>> = (0..9u8).map(|k| vec![k; 6 + 2 * k as usize]).collect();
        (v, a)
    }

    #[test]
    fn classic_avi_reads_by_its_index_and_without_one() {
        let (v, a) = frames();
        let vr: Vec<&[u8]> = v.iter().map(|x| x.as_slice()).collect();
        let ar: Vec<&[u8]> = a.iter().map(|x| x.as_slice()).collect();
        for index in [1u8, 0, 2] {
            let d = file(&vr, &ar, index, "Commentary");
            let avi = read(&mut Cursor::new(&d)).unwrap();
            assert_eq!(avi.streams.len(), 2);
            let (sv, sa) = (&avi.streams[0], &avi.streams[1]);
            assert_eq!((sv.kind, sa.kind, sa.name.as_str()), (Kind::Video, Kind::Audio, "Commentary"));
            assert_eq!(sv.chunks.len(), 9, "index {index}");
            assert_eq!(sa.chunks.len(), 9, "index {index}");
            let keys: Vec<bool> = sv.chunks.iter().map(|c| c.key).collect();
            assert_eq!(keys, (0..9).map(|k| k % 3 == 0).collect::<Vec<_>>(), "index {index}");
            for (c, want) in sv.chunks.iter().zip(&v) {
                assert_eq!(&d[c.offset as usize..c.offset as usize + c.size as usize], want.as_slice());
            }
            match index {
                1 => assert_eq!((avi.index, avi.note.as_str()), (Index::Idx1, "")),
                0 => assert!(avi.index == Index::Rebuilt && avi.note.starts_with("no index"), "{}", avi.note),
                _ => assert!(avi.index == Index::Idx1 && avi.note.contains("stops early"), "{}", avi.note),
            }
            let mut j = Chunks::new(Cursor::new(&d), &sa.chunks);
            let mut all = Vec::new();
            j.read_to_end(&mut all).unwrap();
            assert_eq!(all, a.concat());
            j.seek(SeekFrom::Start(7)).unwrap();
            let mut b = [0u8; 10];
            j.read_exact(&mut b).unwrap();
            assert_eq!(&b, &a.concat()[7..17]);
        }
    }

    #[test]
    fn pictures_are_timed_by_the_chunks_that_hold_data() {
        let c = |size| Chunk { offset: 8, size, key: false };
        let mut s = empty(0);
        // a 1/600 s scale at 30 pictures a second: 19 empty chunks after each picture, one gap longer (a picture
        // left out)
        for k in 0..40 {
            s.chunks.push(c(100));
            let gap = if k == 7 { 39 } else { 19 };
            s.chunks.extend(std::iter::repeat_n(c(0), gap));
        }
        assert_eq!(s.picture_units(), 20);
        // control: one picture a unit
        s.chunks = vec![c(100); 30];
        assert_eq!(s.picture_units(), 1);
        // leading empty chunks (initial frames) do not count, nor does a single picture
        s.chunks = [vec![c(0); 5], vec![c(100)]].concat();
        assert_eq!(s.picture_units(), 1);
        s.chunks = [vec![c(0); 3], vec![c(100), c(0), c(100), c(0), c(100)]].concat();
        assert_eq!(s.picture_units(), 2);
    }

    #[test]
    fn swapped_index_entries_are_caught_and_put_back() {
        let (v, a) = frames();
        let vr: Vec<&[u8]> = v.iter().map(|x| x.as_slice()).collect();
        let ar: Vec<&[u8]> = a.iter().map(|x| x.as_slice()).collect();
        let mut d = file(&vr, &ar, 1, "");
        // control: the file as written has nothing to say
        let avi = read(&mut Cursor::new(&d)).unwrap();
        assert_eq!(avi.note, "");
        // idx1 entries 4 and 6 (video frames 2 and 3) exchanged
        let at = d.windows(4).rposition(|w| w == b"idx1").unwrap() + 8;
        let (e4, e6) = (at + 4 * 16, at + 6 * 16);
        let t: Vec<u8> = d[e4..e4 + 16].to_vec();
        d.copy_within(e6..e6 + 16, e4);
        d[e6..e6 + 16].copy_from_slice(&t);
        let avi = read(&mut Cursor::new(&d)).unwrap();
        assert!(avi.note.contains("out of file order"), "{}", avi.note);
        let sv = &avi.streams[0];
        assert!(sv.chunks.windows(2).all(|w| w[0].offset < w[1].offset));
        for (c, want) in sv.chunks.iter().zip(&v) {
            assert_eq!(&d[c.offset as usize..c.offset as usize + c.size as usize], want.as_slice());
        }
        assert_eq!(sv.chunks.iter().map(|c| c.key).collect::<Vec<_>>(), (0..9).map(|k| k % 3 == 0).collect::<Vec<_>>());
    }

    #[test]
    fn damaged_headers_are_refused_or_skipped() {
        let (v, a) = frames();
        let vr: Vec<&[u8]> = v.iter().map(|x| x.as_slice()).collect();
        let ar: Vec<&[u8]> = a.iter().map(|x| x.as_slice()).collect();
        let d = file(&vr, &ar, 1, "");
        assert!(read(&mut Cursor::new(b"RIFF\0\0\0\0WAVE".to_vec())).is_err());
        // every cut of the file opens or fails, never panics
        for cut in (0..d.len()).step_by(7) {
            let _ = read(&mut Cursor::new(&d[..cut]));
        }
        // a header list claiming 2 GB is refused without reading it
        let mut big = d.clone();
        let at = big.windows(4).position(|w| w == b"hdrl").unwrap() - 4;
        big[at..at + 4].copy_from_slice(&0x7FFF_0000u32.to_le_bytes());
        assert!(read(&mut Cursor::new(&big)).is_err());
    }

    #[test]
    fn annex_b_becomes_length_prefixed() {
        let d = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 9, 9, 0];
        let mut out = Vec::new();
        annexb_to_lengths(&d, &mut out);
        assert_eq!(out, vec![0, 0, 0, 3, 0x67, 1, 2, 0, 0, 0, 2, 0x68, 3, 0, 0, 0, 3, 0x65, 9, 9]);
        let u = annexb_units(&d);
        assert_eq!(u, vec![&[0x67u8, 1, 2][..], &[0x68, 3][..], &[0x65, 9, 9][..]]);
        let c = make_avcc(&[u[0]], &[u[1]]);
        assert!(c.is_none(), "an SPS of 3 octets has no profile and level");
        let c = make_avcc(&[&[0x67, 100, 0, 30]], &[&[0x68, 1]]).unwrap();
        assert_eq!(c, vec![1, 100, 0, 30, 0xFF, 0xE1, 0, 4, 0x67, 100, 0, 30, 1, 0, 2, 0x68, 1]);
    }
}
