//! Files that are a run of self-framed sound frames: MPEG audio layer 3 (`.mp3`), layers I and II (`.mp2`,
//! `.mp1`, `.mpa`) and ADTS AAC (`.aac`).
//!
//! The documents (ISO/IEC 11172-3, 13818-3 and 13818-7, the LAME tag and Fraunhofer's VBRI header) are not
//! at hand: the layouts here were inferred black-box from files FFmpeg writes (libmp3lame, libshine, its aac
//! encoder and its MP3 muxer's Xing/Info tag) and FFmpeg's own reading of them (`ffprobe -show_packets`,
//! `-show_frames`, the decoded lengths), and are checked against those in the tests and in the accuracy tool.
//!
//! What is read:
//! - MP3: ID3v2 tags at the start are skipped (and further ones before the first frame), an ID3v1 tag (and an
//!   APEv2 tag before it) at the end is left out. The first frame is found where two frames in a row agree
//!   (version, layer, rate), after any junk; damage later on is skipped the same way. A first frame holding a
//!   Xing or Info tag (or a VBRI header) is not audio: its frame count gives the duration, its table of
//!   contents a seek point for long jumps, and a LAME-style extension (its CRC checked) the encoder delay and
//!   padding, which are taken off as FFmpeg does (the start loses delay + 529 decoder samples, the end
//!   padding - 529). Layer 3 of MPEG-1, MPEG-2 and MPEG-2.5.
//! - MP2 and MP1: the same framing for layers II and I of MPEG-1 and MPEG-2 (MPEG-2.5 has no such layers), with
//!   no tag frame and no delay taken off; the sizes and bit rates were checked against ffprobe's packets.
//! - ADTS: the 7-octet header (9 with its CRC), one raw_data_block per frame. Every frame is played (ADTS has
//!   no place for an encoder delay; FFmpeg plays them all too).
//!
//! Seeking is exact: the frame offsets are indexed as the file is read (or scanned on a forward seek, up to
//! `SCAN_LIMIT` octets past the indexed part; further jumps use the Xing/VBRI table or the average frame size,
//! and positions then count from where they land). A file with no frame count (every ADTS file, MP3 without a
//! Xing, Info or VBRI header) is indexed at open, up to `OPEN_SCAN` octets, which gives its duration (the
//! frames' sizes differ, so the first frame's size says little); a longer one is estimated from the average
//! frame size of that part. A web address isn't indexed at open (`super::quick_open`): its length is estimated.

use super::{Result, Source};
use std::io::SeekFrom;

/// A forward seek scans at most this far past the indexed frames (beyond it: the table of contents).
pub const SCAN_LIMIT: u64 = 64 << 20;
/// A file with no frame count is indexed this far at open (about 7 minutes of AAC at 160 kbit/s).
pub const OPEN_SCAN: u64 = 8 << 20;
/// The MP3 decoder's delay (the hybrid filter bank), in samples: what FFmpeg takes off besides the LAME delay.
pub const MP3_DECODER_DELAY: u64 = 529;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Mp3,
    /// MPEG audio layer I or II (`.mp2`, `.mp1`, `.mpa`): no tag frame, no encoder delay.
    Mp2,
    Adts,
}

/// An MPEG audio frame header (the four octets at its start).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Mp3Header {
    /// 1 (MPEG-1), 2 (MPEG-2) or 25 (MPEG-2.5).
    pub version: u8,
    pub layer: u8,
    pub crc: bool,
    pub bitrate: u32,
    pub rate: u32,
    pub padding: bool,
    pub channels: u32,
    /// The frame's length in octets, header included.
    pub size: usize,
    /// Samples per channel.
    pub samples: u32,
}

const BITRATES_V1_L3: [u32; 15] = [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320];
const BITRATES_V2_L3: [u32; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];
// layers I and II (checked against ffprobe's bit_rate and packet sizes on FFmpeg's mp2 and mp1-made files at every
// index: tests::mp2_headers_and_sizes and Latheport work\m12\mp2check12c1b.py); MPEG-2's layer II is layer 3's
const BITRATES_V1_L1: [u32; 15] = [0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448];
const BITRATES_V1_L2: [u32; 15] = [0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384];
const BITRATES_V2_L1: [u32; 15] = [0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256];
const RATES_V1: [u32; 3] = [44100, 48000, 32000];

/// Parses an MPEG audio frame header; None when the octets are not a layer 3 header this reader takes (free
/// format, the reserved values, and layers 1 and 2 included).
pub fn mp3_header(h: &[u8]) -> Option<Mp3Header> {
    mpa_header(h).filter(|h| h.layer == 3)
}

/// A layer I or II (MP1, MP2) frame header; None for layer 3 and what `mpa_header` refuses.
pub fn mp2_header(h: &[u8]) -> Option<Mp3Header> {
    mpa_header(h).filter(|h| h.layer != 3)
}

/// Parses an MPEG audio frame header of any layer (MPEG-2.5 with layer 3 only); None for free format and the
/// reserved values.
pub fn mpa_header(h: &[u8]) -> Option<Mp3Header> {
    if h.len() < 4 || h[0] != 0xFF || h[1] & 0xE0 != 0xE0 {
        return None;
    }
    let version = match (h[1] >> 3) & 3 {
        0 => 25,
        2 => 2,
        3 => 1,
        _ => return None,
    };
    let layer = match (h[1] >> 1) & 3 {
        1 => 3,
        2 => 2,
        3 => 1,
        _ => return None,
    };
    if layer != 3 && version == 25 {
        return None;
    }
    let crc = h[1] & 1 == 0;
    let bi = (h[2] >> 4) as usize;
    let ri = ((h[2] >> 2) & 3) as usize;
    if bi == 0 || bi == 15 || ri == 3 {
        return None;
    }
    let bitrate = match (version == 1, layer) {
        (true, 1) => BITRATES_V1_L1[bi],
        (true, 2) => BITRATES_V1_L2[bi],
        (true, _) => BITRATES_V1_L3[bi],
        (false, 1) => BITRATES_V2_L1[bi],
        (false, _) => BITRATES_V2_L3[bi],
    };
    let rate = RATES_V1[ri] / if version == 1 { 1 } else if version == 2 { 2 } else { 4 };
    let padding = h[2] & 2 != 0;
    let channels = if h[3] >> 6 == 3 { 1 } else { 2 };
    let samples = match layer {
        1 => 384,
        2 => 1152,
        _ if version == 1 => 1152,
        _ => 576,
    };
    // layer I counts in slots of 4 octets (its padding is one slot)
    let size = if layer == 1 { (12 * bitrate * 1000 / rate) as usize * 4 + 4 * padding as usize } else { (samples / 8 * bitrate * 1000 / rate) as usize + padding as usize };
    Some(Mp3Header { version, layer, crc, bitrate, rate, padding, channels, size, samples })
}

impl Mp3Header {
    /// The octets of side information after the header (and its CRC): where a Xing tag starts.
    pub fn side_info(&self) -> usize {
        match (self.version == 1, self.channels) {
            (true, 1) => 17,
            (true, _) => 32,
            (false, 1) => 9,
            (false, _) => 17,
        }
    }
}

/// An ADTS header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AdtsHeader {
    /// MPEG-4 audio object type (the profile plus one): 2 is AAC-LC.
    pub object_type: u8,
    pub rate_index: u8,
    pub rate: u32,
    pub channel_config: u8,
    /// The frame's length in octets, header included.
    pub size: usize,
    /// 7, or 9 with the CRC.
    pub header: usize,
    /// raw_data_blocks in the frame.
    pub blocks: u8,
}

pub const AAC_RATES: [u32; 13] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];

pub fn adts_header(h: &[u8]) -> Option<AdtsHeader> {
    if h.len() < 7 || h[0] != 0xFF || h[1] & 0xF6 != 0xF0 {
        return None;
    }
    let header = if h[1] & 1 == 0 { 9 } else { 7 };
    let object_type = (h[2] >> 6) + 1;
    let rate_index = (h[2] >> 2) & 0xF;
    let channel_config = ((h[2] & 1) << 2) | (h[3] >> 6);
    let size = (((h[3] & 3) as usize) << 11) | ((h[4] as usize) << 3) | (h[5] as usize >> 5);
    let blocks = (h[6] & 3) + 1;
    let rate = *AAC_RATES.get(rate_index as usize)?;
    if size <= header {
        return None;
    }
    Some(AdtsHeader { object_type, rate_index, rate, channel_config, size, header, blocks })
}

impl AdtsHeader {
    /// The AudioSpecificConfig the header implies (object type, rate index, channel configuration).
    pub fn config(&self) -> Vec<u8> {
        let v = ((self.object_type as u16) << 11) | ((self.rate_index as u16) << 7) | ((self.channel_config as u16) << 3);
        v.to_be_bytes().to_vec()
    }
}

/// The CRC-16 of the LAME tag (polynomial 0x8005 reflected, initial value 0); found to match the tag CRC in
/// FFmpeg's files.
pub fn crc16(d: &[u8]) -> u16 {
    let mut c = 0u16;
    for &x in d {
        c ^= x as u16;
        for _ in 0..8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0xA001 } else { c >> 1 };
        }
    }
    c
}

/// What the first frame's Xing/Info tag or VBRI header says.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tag {
    pub kind: &'static str,
    /// Audio frames (the tag's own frame not counted).
    pub frames: Option<u64>,
    pub bytes: Option<u64>,
    /// Xing: 100 entries (offset / bytes x 256 at each percent of the time); VBRI: (frame, octet offset) pairs.
    pub toc: Vec<(u64, u64)>,
    /// LAME extension: encoder delay and padding (samples), when its CRC holds.
    pub delay: Option<(u32, u32)>,
    pub encoder: String,
}

/// Reads a Xing/Info tag or VBRI header from the first frame (`f` holds the whole frame).
pub fn tag(f: &[u8], h: &Mp3Header) -> Option<Tag> {
    let x = 4 + if h.crc { 2 } else { 0 } + h.side_info();
    if f.len() >= x + 8 && (&f[x..x + 4] == b"Xing" || &f[x..x + 4] == b"Info") {
        let be = |p: usize| f.get(p..p + 4).map(|b| u32::from_be_bytes(b.try_into().unwrap()) as u64);
        let flags = be(x + 4)?;
        let mut p = x + 8;
        let mut t = Tag { kind: if &f[x..x + 4] == b"Xing" { "Xing" } else { "Info" }, ..Default::default() };
        if flags & 1 != 0 {
            t.frames = be(p);
            p += 4;
        }
        if flags & 2 != 0 {
            t.bytes = be(p);
            p += 4;
        }
        if flags & 4 != 0 {
            if let Some(toc) = f.get(p..p + 100) {
                t.toc = toc.iter().enumerate().map(|(i, &v)| (i as u64, v as u64)).collect();
            }
            p += 100;
        }
        if flags & 8 != 0 {
            p += 4;
        }
        // the LAME-style extension: an encoder string of 9, then (at +21) the delay and padding, 12 bits each;
        // the tag's CRC at +34, over the frame's first 190 octets with the CRC itself taken as 0 (it lies inside
        // them in MPEG-2 frames) and zeros past the end of a frame shorter than that (found so in FFmpeg's files)
        if let Some(l) = f.get(p..p + 36) {
            if l[..9].iter().all(|&c| c == 0 || (0x20..0x7F).contains(&c)) && l[0].is_ascii_alphabetic() {
                t.encoder = l[..9].iter().take_while(|&&c| c != 0).map(|&c| c as char).collect();
                let crc = u16::from_be_bytes([l[34], l[35]]);
                let mut head = f[..f.len().min(190)].to_vec();
                head.resize(190, 0);
                for b in head.iter_mut().skip(p + 34).take(2) {
                    *b = 0;
                }
                if crc16(&head) == crc {
                    let d = ((l[21] as u32) << 4) | (l[22] as u32 >> 4);
                    let pad = (((l[22] & 0xF) as u32) << 8) | l[23] as u32;
                    t.delay = Some((d, pad));
                }
            }
        }
        return Some(t);
    }
    // VBRI: at 32 octets after the header, whatever the mode
    let v = 4 + 32;
    if f.len() >= v + 26 && &f[v..v + 4] == b"VBRI" {
        let u16at = |p: usize| u16::from_be_bytes([f[p], f[p + 1]]) as u64;
        let u32at = |p: usize| u32::from_be_bytes(f[p..p + 4].try_into().unwrap()) as u64;
        let bytes = u32at(v + 10);
        let frames = u32at(v + 14);
        let entries = u16at(v + 18);
        let scale = u16at(v + 20);
        let size = u16at(v + 22) as usize;
        let per = u16at(v + 24);
        let mut t = Tag { kind: "VBRI", frames: Some(frames), bytes: Some(bytes), ..Default::default() };
        if (1..=4).contains(&size) {
            let mut at = 0u64;
            let mut p = v + 26;
            for k in 0..entries {
                let Some(e) = f.get(p..p + size) else { break };
                t.toc.push((k * per, at));
                at += e.iter().fold(0u64, |a, &b| (a << 8) | b as u64) * scale;
                p += size;
            }
        }
        return Some(t);
    }
    None
}

/// The length of an ID3v2 tag at the start of `h`, else 0.
pub fn id3v2_len(h: &[u8]) -> u64 {
    if h.len() >= 10 && &h[0..3] == b"ID3" && h[3] < 0xFF && h[6..10].iter().all(|&b| b < 0x80) {
        let size = h[6..10].iter().fold(0u64, |a, &b| (a << 7) | b as u64);
        10 + size + if h[5] & 0x10 != 0 { 10 } else { 0 }
    } else {
        0
    }
}

/// A file of frames, read and indexed.
pub struct Frames {
    pub kind: Kind,
    /// The first audio frame's offset (after tags and the Xing frame) and the end of the frames.
    pub start: u64,
    pub end: u64,
    pub rate: u32,
    pub channels: u32,
    /// Samples per channel in one frame.
    pub spf: u32,
    /// ADTS: the AudioSpecificConfig of the first header.
    pub config: Vec<u8>,
    pub tag: Option<Tag>,
    /// Samples taken off the start and the end (MP3 with a LAME delay; else 0 and None).
    pub skip_start: u64,
    pub total: Option<u64>,
    /// Frames counted to the end at open (files with no frame count that fit in `OPEN_SCAN`).
    pub counted: Option<u64>,
    /// Offsets of the frames found so far: index[i] is frame i.
    pub index: Vec<u64>,
    /// The frame number of index[0] (0 unless a long jump left the index behind).
    pub base: u64,
    pub next: usize,
    first: Header,
    buf: Vec<u8>,
}

#[derive(Clone, Copy, Debug)]
enum Header {
    Mp3(Mp3Header),
    Adts(AdtsHeader),
}

fn header(kind: Kind, h: &[u8]) -> Option<Header> {
    match kind {
        Kind::Mp3 => mp3_header(h).map(Header::Mp3),
        Kind::Mp2 => mp2_header(h).map(Header::Mp3),
        Kind::Adts => adts_header(h).map(Header::Adts),
    }
}

fn size(h: &Header) -> usize {
    match h {
        Header::Mp3(m) => m.size,
        Header::Adts(a) => a.size,
    }
}

fn same(a: &Header, b: &Header) -> bool {
    match (a, b) {
        (Header::Mp3(x), Header::Mp3(y)) => x.version == y.version && x.rate == y.rate && x.layer == y.layer,
        (Header::Adts(x), Header::Adts(y)) => x.rate_index == y.rate_index && x.object_type == y.object_type && x.channel_config == y.channel_config,
        _ => false,
    }
}

fn read_at(file: &mut dyn Source, at: u64, buf: &mut [u8]) -> Result<usize> {
    file.seek(SeekFrom::Start(at)).map_err(|e| format!("can't read the file: {e}"))?;
    let mut n = 0;
    while n < buf.len() {
        match file.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) => return Err(format!("can't read the file: {e}")),
        }
    }
    Ok(n)
}

/// How far `sync` looks for a first frame (junk before it included).
const SYNC_WINDOW: u64 = 1 << 20;

impl Frames {
    /// Whether the first octets look like a file of this kind (for telling an .mp3 or .aac file apart).
    pub fn sniff(head: &[u8]) -> Option<Kind> {
        if id3v2_len(head) > 0 {
            return Some(Kind::Mp3);
        }
        if adts_header(head).is_some() {
            return Some(Kind::Adts);
        }
        if mp3_header(head).is_some() {
            return Some(Kind::Mp3);
        }
        if mp2_header(head).is_some() {
            return Some(Kind::Mp2);
        }
        None
    }

    pub fn open(file: &mut dyn Source, kind: Kind) -> Result<Frames> {
        let len = file.seek(SeekFrom::End(0)).map_err(|e| format!("can't read the file: {e}"))?;
        // ID3v2 tags at the start (there can be more than one)
        let mut at = 0u64;
        let mut h = [0u8; 10];
        loop {
            let n = read_at(file, at, &mut h)?;
            let l = id3v2_len(&h[..n]);
            if l == 0 {
                break;
            }
            at += l;
        }
        // ID3v1 (128 octets, "TAG") and an APEv2 footer before it at the end
        let mut end = len;
        let mut t = [0u8; 3];
        if len >= at + 128 && read_at(file, len - 128, &mut t)? == 3 && &t == b"TAG" {
            end -= 128;
        }
        let mut ape = [0u8; 32];
        if end >= at + 32 && read_at(file, end - 32, &mut ape)? == 32 && &ape[..8] == b"APETAGEX" {
            let size = u32::from_le_bytes(ape[12..16].try_into().unwrap()) as u64;
            let with_header = u32::from_le_bytes(ape[20..24].try_into().unwrap()) & 0x8000_0000 != 0;
            let total = size + if with_header { 32 } else { 0 };
            if total <= end - at {
                end -= total;
            }
        }
        let mut f = Frames { kind, start: at, end, rate: 0, channels: 0, spf: 0, config: Vec::new(), tag: None, skip_start: 0, total: None, counted: None, index: Vec::new(), base: 0, next: 0, first: Header::Mp3(mp3_header(&[0xFF, 0xFB, 0x90, 0]).unwrap()), buf: Vec::new() };
        let Some((first_at, first)) = f.sync(file, at, SYNC_WINDOW)? else {
            return Err(match kind {
                Kind::Mp3 => "not an MP3 file reelport reads (no MPEG audio layer 3 frames found)".into(),
                Kind::Mp2 => "not an MP2 file reelport reads (no MPEG audio layer I or II frames found)".into(),
                Kind::Adts => "not an ADTS AAC file (no ADTS frames found)".into(),
            });
        };
        f.first = first;
        f.start = first_at;
        match first {
            Header::Mp3(m) => {
                f.rate = m.rate;
                f.channels = m.channels;
                f.spf = m.samples;
                let mut frame = vec![0u8; m.size];
                let n = read_at(file, first_at, &mut frame)?;
                // Xing, Info and VBRI tags are layer 3 frames
                if let Some(t) = tag(&frame[..n], &m).filter(|_| m.layer == 3) {
                    // the tag's frame is not audio
                    f.start = first_at + m.size as u64;
                    let frames = t.frames;
                    if let Some((d, p)) = t.delay {
                        f.skip_start = d as u64 + MP3_DECODER_DELAY;
                        if let Some(n) = frames {
                            f.total = Some((n * m.samples as u64).saturating_sub(d as u64 + p as u64));
                        }
                    } else if let Some(n) = frames {
                        f.total = Some(n * m.samples as u64);
                    }
                    f.tag = Some(t);
                }
            }
            Header::Adts(a) => {
                if a.blocks != 1 {
                    return Err(format!("ADTS frames of {} raw data blocks are not supported (1 is)", a.blocks));
                }
                f.rate = a.rate;
                f.channels = match a.channel_config {
                    // (the first frame's program config element says: Track::open_frames)
                    0 => 0,
                    7 => 8,
                    c @ 1..=6 => c as u32,
                    c => return Err(format!("ADTS AAC channel configuration {c} is not supported")),
                };
                f.spf = 1024;
                f.config = a.config();
            }
        }
        f.index.push(f.start);
        if f.total.is_none() && !super::quick() && f.extend_index(file, u64::MAX, OPEN_SCAN)? {
            f.counted = Some(f.index.len() as u64);
        }
        Ok(f)
    }

    /// Extends the index frame by frame (the headers read 64 KiB at a time) until it holds frame `want`, the
    /// frames end, or `limit` octets past its last entry have been scanned. True when it reached the end.
    fn extend_index(&mut self, file: &mut dyn Source, want: u64, limit: u64) -> Result<bool> {
        let mut at = *self.index.last().unwrap();
        let stop = at.saturating_add(limit);
        let mut buf = vec![0u8; 1 << 16];
        let (mut buf_at, mut n) = (0u64, 0usize);
        while self.base + (self.index.len() as u64) - 1 < want && at < stop {
            if at >= self.end {
                return Ok(true);
            }
            if at < buf_at || at + 9 > buf_at + n as u64 {
                n = read_at(file, at, &mut buf)?;
                buf_at = at;
            }
            let o = (at - buf_at) as usize;
            let next = match header(self.kind, &buf[o..n.min(o + 9)]).filter(|h| same(h, &self.first)) {
                Some(hd) => at + size(&hd) as u64,
                None => match self.sync(file, at + 1, SYNC_WINDOW)? {
                    Some((p, _)) => {
                        *self.index.last_mut().unwrap() = p;
                        at = p;
                        continue;
                    }
                    None => return Ok(true),
                },
            };
            if next >= self.end {
                return Ok(true);
            }
            self.index.push(next);
            at = next;
        }
        Ok(false)
    }

    /// The first frame at or after `at` (within `window` octets) that the frame after it agrees with (or that
    /// ends the file).
    fn sync(&mut self, file: &mut dyn Source, at: u64, window: u64) -> Result<Option<(u64, Header)>> {
        let mut pos = at;
        let stop = (at.saturating_add(window)).min(self.end);
        let mut buf = vec![0u8; 1 << 16];
        while pos < stop {
            let n = read_at(file, pos, &mut buf)?;
            if n < 4 {
                return Ok(None);
            }
            let lim = n.saturating_sub(3);
            for i in 0..lim {
                if buf[i] != 0xFF {
                    continue;
                }
                let Some(h) = header(self.kind, &buf[i..n]) else { continue };
                let here = pos + i as u64;
                let next = here + size(&h) as u64;
                if next > self.end {
                    continue;
                }
                if next == self.end {
                    return Ok(Some((here, h)));
                }
                let mut nh = [0u8; 9];
                let k = read_at(file, next, &mut nh)?;
                if header(self.kind, &nh[..k]).is_some_and(|h2| same(&h, &h2)) {
                    return Ok(Some((here, h)));
                }
            }
            pos += lim as u64;
        }
        Ok(None)
    }

    /// The MPEG audio layer of the frames (1, 2 or 3; 0 for ADTS).
    pub fn layer(&self) -> u8 {
        match self.first {
            Header::Mp3(m) => m.layer,
            Header::Adts(_) => 0,
        }
    }

    /// The frame number of the frame at index slot `i`.
    pub fn frame_number(&self, i: usize) -> u64 {
        self.base + i as u64
    }

    /// The sample position (after the gapless trim) of frame `n`.
    pub fn pos_of(&self, n: u64) -> i64 {
        (n * self.spf as u64) as i64 - self.skip_start as i64
    }

    /// The next frame's position and payload (ADTS: the header taken off), or None at the end. Damage is
    /// skipped: a frame whose header does not parse is searched past.
    pub fn read(&mut self, file: &mut dyn Source, out: &mut Vec<u8>) -> Result<Option<i64>> {
        loop {
            let Some(&at) = self.index.get(self.next) else { return Ok(None) };
            if at >= self.end {
                return Ok(None);
            }
            let mut h = [0u8; 9];
            let k = read_at(file, at, &mut h)?;
            let ok = header(self.kind, &h[..k]).filter(|h| same(h, &self.first) && at + size(h) as u64 <= self.end);
            let Some(hd) = ok else {
                // damage: on to the next good frame (the index keeps the position, the numbering goes on)
                match self.sync(file, at + 1, SYNC_WINDOW)? {
                    Some((p, _)) => {
                        self.index[self.next] = p;
                        continue;
                    }
                    None => {
                        self.index.truncate(self.next);
                        return Ok(None);
                    }
                }
            };
            let n = size(&hd);
            self.buf.resize(n, 0);
            if read_at(file, at, &mut self.buf)? < n {
                return Ok(None);
            }
            let skip = match hd {
                Header::Adts(a) => a.header,
                Header::Mp3(_) => 0,
            };
            out.clear();
            out.extend_from_slice(&self.buf[skip..]);
            if self.next + 1 == self.index.len() {
                self.index.push(at + n as u64);
            }
            let pos = self.pos_of(self.frame_number(self.next));
            self.next += 1;
            return Ok(Some(pos));
        }
    }

    /// Positions reading at the frame holding sample `target` (after the gapless trim), `back` frames earlier.
    pub fn seek(&mut self, file: &mut dyn Source, target: i64, back: u64) -> Result<()> {
        let want = ((target + self.skip_start as i64).max(0) as u64 / self.spf as u64).saturating_sub(back);
        if want < self.base {
            // before a jump's landing: start over from the first frame
            self.index = vec![self.start];
            self.base = 0;
        }
        let last = self.base + self.index.len() as u64 - 1;
        if want <= last {
            self.next = (want - self.base) as usize;
            return Ok(());
        }
        // scan forward, frame header to frame header, while that is cheap
        let from = *self.index.last().unwrap();
        let est = self.estimate(want);
        if est.saturating_sub(from) <= SCAN_LIMIT {
            self.extend_index(file, want, u64::MAX)?;
            self.next = self.index.len().min((want - self.base + 1) as usize) - 1;
            return Ok(());
        }
        // a long jump: the table of contents (or the average frame size), then the next frame there
        match self.sync(file, est, SYNC_WINDOW)? {
            Some((p, _)) => {
                self.index = vec![p];
                self.base = want;
                self.next = 0;
            }
            None => {
                self.next = self.index.len() - 1;
            }
        }
        Ok(())
    }

    /// Where frame `n` should start: from the Xing/VBRI table, else the average frame size so far.
    fn estimate(&self, n: u64) -> u64 {
        if let Some(t) = &self.tag {
            if let (Some(frames), false) = (t.frames, t.toc.is_empty()) {
                let bytes = t.bytes.unwrap_or(self.end - self.start);
                if t.kind == "VBRI" {
                    let k = t.toc.partition_point(|e| e.0 <= n).saturating_sub(1);
                    return self.start + t.toc[k].1;
                }
                let pct = (n as f64 / frames.max(1) as f64 * 100.0).clamp(0.0, 99.0);
                let i = pct as usize;
                let a = t.toc[i].1 as f64;
                let b = if i < 99 { t.toc[i + 1].1 as f64 } else { 256.0 };
                let x = a + (b - a) * (pct - i as f64);
                return self.start + (x / 256.0 * bytes as f64) as u64;
            }
        }
        let known = self.index.len() as u64;
        let span = self.index.last().unwrap() - self.index[0];
        let avg = if known > 1 { span as f64 / (known - 1) as f64 } else { size(&self.first) as f64 };
        self.index[0] + ((n - self.base) as f64 * avg) as u64
    }

    /// Seconds of sound: from the frame count (the tag's, or counted at open), else estimated from the average
    /// size of the frames indexed at open.
    pub fn duration(&self) -> f64 {
        let samples = match (self.total, self.counted) {
            (Some(t), _) => t,
            (None, Some(n)) => (n * self.spf as u64).saturating_sub(self.skip_start),
            (None, None) => {
                let (first, last, k) = (self.index[0], *self.index.last().unwrap(), self.index.len() as u64 - 1);
                let avg = if k > 0 { (last - first) as f64 / k as f64 } else { size(&self.first) as f64 };
                ((self.end - self.start) as f64 / avg.max(1.0)) as u64 * self.spf as u64
            }
        };
        samples as f64 / self.rate.max(1) as f64
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn mp3_headers_and_sizes() {
        // MPEG-1 layer 3, 128 kbit/s, 44.1 kHz, joint stereo: 417 octets, 418 padded (FFmpeg's CBR files)
        let h = mp3_header(&[0xFF, 0xFB, 0x90, 0x64]).unwrap();
        assert_eq!((h.version, h.bitrate, h.rate, h.channels, h.size, h.samples, h.crc), (1, 128, 44100, 2, 417, 1152, false));
        assert_eq!(mp3_header(&[0xFF, 0xFB, 0x92, 0x64]).unwrap().size, 418);
        // MPEG-2 24 kHz 64 kbit/s mono: 576 samples, 72 x 64000 / 24000 = 192
        let h = mp3_header(&[0xFF, 0xF3, 0x84, 0xC4]).unwrap();
        assert_eq!((h.version, h.rate, h.channels, h.size, h.samples, h.side_info()), (2, 24000, 1, 192, 576, 9));
        // MPEG-2.5 8 kHz 8 kbit/s
        let h = mp3_header(&[0xFF, 0xE3, 0x18, 0xC4]).unwrap();
        assert_eq!((h.version, h.rate, h.bitrate, h.size), (25, 8000, 8, 72));
        // free format, bad bit rate, reserved rate, layer 2, reserved version: refused
        for b in [[0xFF, 0xFB, 0x00, 0], [0xFF, 0xFB, 0xF0, 0], [0xFF, 0xFB, 0x9C, 0], [0xFF, 0xFD, 0x90, 0], [0xFF, 0xEB, 0x90, 0]] {
            assert!(mp3_header(&b).is_none(), "{b:02x?}");
        }
    }

    /// Layers I and II: the frames of FFmpeg's mp2 encoder and Windows' MPEG-2 audio encoder (the s64 MP2 and MP1
    /// fixtures), sizes as ffprobe's packets give them.
    #[test]
    fn mp2_headers_and_sizes() {
        // MPEG-1 layer II 48 kHz 128 kbit/s stereo: 144 x 128000 / 48000 = 384 octets, 385 padded, 1152 samples
        let h = mp2_header(&[0xFF, 0xFD, 0x84, 0x04]).unwrap();
        assert_eq!((h.version, h.layer, h.bitrate, h.rate, h.channels, h.size, h.samples, h.crc), (1, 2, 128, 48000, 2, 384, 1152, false));
        assert_eq!(mp2_header(&[0xFF, 0xFD, 0x86, 0x04]).unwrap().size, 385);
        assert_eq!(mp2_header(&[0xFF, 0xFC, 0xE4, 0x04]).unwrap().bitrate, 384, "layer II's top rate, with a CRC");
        assert!(mp2_header(&[0xFF, 0xFC, 0xE4, 0x04]).unwrap().crc);
        // MPEG-1 layer I 44.1 kHz 192 kbit/s: slots of 4 octets, floor(12 x 192000 / 44100) x 4 = 208, 212 padded
        let h = mp2_header(&[0xFF, 0xFF, 0x60, 0x04]).unwrap();
        assert_eq!((h.layer, h.bitrate, h.size, h.samples), (1, 192, 208, 384));
        assert_eq!(mp2_header(&[0xFF, 0xFF, 0x62, 0x04]).unwrap().size, 212);
        assert_eq!(mp2_header(&[0xFF, 0xFF, 0xE4, 0x04]).unwrap().size, 448, "448 kbit/s at 48 kHz");
        // MPEG-2 layer II 24 kHz 32 kbit/s mono (layer 3's table, 144 not 72): 192 octets, 1152 samples
        let h = mp2_header(&[0xFF, 0xF5, 0x44, 0xC4]).unwrap();
        assert_eq!((h.version, h.layer, h.bitrate, h.rate, h.channels, h.size, h.samples), (2, 2, 32, 24000, 1, 192, 1152));
        // MPEG-2 layer I 16 kHz 32 kbit/s: its own table, floor(12 x 32000 / 16000) x 4 = 96
        let h = mp2_header(&[0xFF, 0xF7, 0x18, 0xC4]).unwrap();
        assert_eq!((h.version, h.layer, h.bitrate, h.rate, h.size, h.samples), (2, 1, 32, 16000, 96, 384));
        assert_eq!(mp2_header(&[0xFF, 0xF7, 0xE4, 0x04]).unwrap().bitrate, 256);
        // MPEG-2.5 layer II, layer 3, free format and the reserved values: not MP2
        for b in [[0xFF, 0xE5, 0x44, 0], [0xFF, 0xFB, 0x90, 0x64], [0xFF, 0xFD, 0x04, 0], [0xFF, 0xFD, 0xF4, 0], [0xFF, 0xFD, 0x8C, 0], [0xFF, 0xF9, 0x84, 0]] {
            assert!(mp2_header(&b).is_none(), "{b:02x?}");
        }
        // and layers I and II are not MP3
        assert!(mp3_header(&[0xFF, 0xFD, 0x84, 0x04]).is_none() && mp3_header(&[0xFF, 0xFF, 0x60, 0x04]).is_none());
        // the fixtures: every frame's header agrees with the next one's place, to the file's end
        for (name, layer, n) in [("s64.mp2", 2, 11), ("s64-mono.mp2", 2, 6), ("s64-l1.mp2", 1, 29), ("s64-dual.mp2", 2, 11)] {
            let d = std::fs::read(format!("{}/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap();
            let (mut at, mut frames) = (0, 0);
            while at < d.len() {
                let h = mp2_header(&d[at..]).unwrap_or_else(|| panic!("{name}: no header at {at}"));
                assert_eq!(h.layer, layer, "{name}");
                at += h.size;
                frames += 1;
            }
            assert_eq!((at, frames), (d.len(), n), "{name}");
            assert_eq!(Frames::sniff(&d), Some(Kind::Mp2), "{name}");
        }
    }

    #[test]
    fn adts_headers() {
        // FFmpeg's: AAC-LC 44.1 kHz stereo, no CRC, 377 octets
        let h = adts_header(&[0xFF, 0xF1, 0x50, 0x80, 0x2F, 0x3F, 0xFC]).unwrap();
        assert_eq!((h.object_type, h.rate, h.channel_config, h.size, h.header, h.blocks), (2, 44100, 2, 377, 7, 1));
        assert_eq!(h.config(), vec![0x12, 0x10]);
        assert!(adts_header(&[0xFF, 0xF1, 0x7C, 0x80, 0x2F, 0x3F, 0xFC]).is_none(), "rate index 15");
        assert!(adts_header(&[0xFF, 0xF1, 0x50, 0x80, 0x00, 0x1F, 0xFC]).is_none(), "a frame shorter than its header");
    }

    /// An ADTS file (AAC-LC 44.1 kHz stereo, no CRC) of frames of the given sizes; frame i's first payload
    /// octet is i.
    pub fn adts_file(sizes: &[usize]) -> Vec<u8> {
        let mut f = Vec::new();
        for (i, &n) in sizes.iter().enumerate() {
            let mut fr = vec![0u8; n];
            fr[..7].copy_from_slice(&[0xFF, 0xF1, 0x50, 0x80 | (n >> 11) as u8, (n >> 3) as u8, ((n & 7) << 5) as u8 | 0x1F, 0xFC]);
            fr[7] = i as u8;
            f.extend(fr);
        }
        f
    }

    #[test]
    fn adts_duration_counts_the_frames_not_the_first_frames_size() {
        // 20 large frames, then 300 small ones: the first frame's size would give 20 + 300 * 40 / 600 = 40
        let sizes: Vec<usize> = (0..320).map(|i| if i < 20 { 600 } else { 40 }).collect();
        let d = adts_file(&sizes);
        let mut c = Cursor::new(d);
        let mut f = Frames::open(&mut c, Kind::Adts).unwrap();
        assert_eq!(f.counted, Some(320));
        assert!((f.duration() - 320.0 * 1024.0 / 44100.0).abs() < 1e-9, "duration {}", f.duration());
        // every frame plays, and a seek after the large frames lands exactly
        f.seek(&mut c, 250 * 1024 + 3, 0).unwrap();
        let mut buf = Vec::new();
        assert_eq!((f.read(&mut c, &mut buf).unwrap(), buf[0]), (Some(250 * 1024), 250));
        // past OPEN_SCAN the rest is estimated from the average of the indexed part (here: all of it again)
        let mut g = Frames::open(&mut Cursor::new(adts_file(&sizes)), Kind::Adts).unwrap();
        g.counted = None;
        assert!((g.duration() - 320.0 * 1024.0 / 44100.0).abs() < 0.05, "estimate {}", g.duration());
    }

    /// A web address's sound (super::quick_open) isn't counted at open: of a stream of 320 ADTS frames, only what
    /// the first frame needs is read (the control, the same stream opened normally, reads all of it and counts 320).
    #[test]
    fn a_quick_open_reads_the_start_only_and_estimates_the_length() {
        struct Counting(Cursor<Vec<u8>>, u64);
        impl std::io::Read for Counting {
            fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
                let n = self.0.read(b)?;
                self.1 += n as u64;
                Ok(n)
            }
        }
        impl std::io::Seek for Counting {
            fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
                self.0.seek(to)
            }
        }
        let sizes: Vec<usize> = vec![2000; 320]; // 640 KB: well past the 64 KB the first frame is looked for in
        let len = adts_file(&sizes).len() as u64;
        let mut normal = Counting(Cursor::new(adts_file(&sizes)), 0);
        let f = Frames::open(&mut normal, Kind::Adts).unwrap();
        assert_eq!(f.counted, Some(320));
        assert!(normal.1 >= len - 2000, "{} of {len}", normal.1);
        let mut quick = Counting(Cursor::new(adts_file(&sizes)), 0);
        let g = {
            let _q = super::super::quick_open(true);
            Frames::open(&mut quick, Kind::Adts).unwrap()
        };
        assert_eq!(g.counted, None);
        assert!(quick.1 < len / 4, "{} of {len}", quick.1);
        assert!((g.duration() - 320.0 * 1024.0 / 44100.0).abs() < 0.05, "estimate {}", g.duration());
        // the guard is gone: the next open counts again
        assert!(!super::super::quick());
    }

    /// An MP3 file of CBR frames (silence-sized, contents zero) with a Xing/Info tag frame first.
    pub fn mp3_file(frames: usize, delay: Option<(u32, u32)>, junk: usize, id3: bool) -> Vec<u8> {
        let hdr = [0xFFu8, 0xFB, 0x90, 0x64];
        let mut f = Vec::new();
        if id3 {
            f.extend_from_slice(b"ID3\x04\x00\x00\x00\x00\x00\x16");
            f.extend(vec![0u8; 22]);
        }
        f.extend(vec![0x55u8; junk]);
        let mut tagf = vec![0u8; 417];
        tagf[..4].copy_from_slice(&hdr);
        tagf[36..40].copy_from_slice(b"Info");
        tagf[40..44].copy_from_slice(&15u32.to_be_bytes());
        tagf[44..48].copy_from_slice(&(frames as u32).to_be_bytes());
        tagf[48..52].copy_from_slice(&((frames * 417) as u32).to_be_bytes());
        for i in 0..100 {
            tagf[52 + i] = (i * 256 / 100) as u8;
        }
        if let Some((d, p)) = delay {
            tagf[156..165].copy_from_slice(b"LAME3.100");
            tagf[177] = (d >> 4) as u8;
            tagf[178] = ((d & 15) << 4) as u8 | (p >> 8) as u8;
            tagf[179] = p as u8;
        }
        let crc = crc16(&tagf[..190]);
        tagf[190..192].copy_from_slice(&crc.to_be_bytes());
        f.extend(tagf);
        for i in 0..frames {
            let mut fr = vec![0u8; 417];
            fr[..4].copy_from_slice(&hdr);
            fr[4] = i as u8;
            f.extend(fr);
        }
        f
    }

    #[test]
    fn tags_junk_and_the_lame_delay() {
        let d = mp3_file(10, Some((576, 1000)), 77, true);
        let mut c = Cursor::new(d.clone());
        let mut f = Frames::open(&mut c, Kind::Mp3).unwrap();
        let t = f.tag.clone().unwrap();
        assert_eq!((t.kind, t.frames, t.delay, t.encoder.as_str()), ("Info", Some(10), Some((576, 1000)), "LAME3.100"));
        assert_eq!((f.start, f.skip_start, f.total), (32 + 77 + 417, 576 + 529, Some(11520 - 1576)));
        let mut buf = Vec::new();
        let mut n = 0;
        while let Some(pos) = f.read(&mut c, &mut buf).unwrap() {
            assert_eq!((pos, buf[4]), (n * 1152 - 1105, n as u8));
            n += 1;
        }
        assert_eq!(n, 10);
        // a damaged tag CRC: the delay is not trusted
        let mut bad = d.clone();
        bad[32 + 77 + 178] ^= 0x10;
        let f = Frames::open(&mut Cursor::new(bad), Kind::Mp3).unwrap();
        assert_eq!((f.tag.unwrap().delay, f.skip_start), (None, 0));
        // an ID3v1 tag at the end is not a frame
        let mut v1 = d.clone();
        v1.extend(b"TAG");
        v1.extend(vec![0u8; 125]);
        let mut c = Cursor::new(v1);
        let mut f = Frames::open(&mut c, Kind::Mp3).unwrap();
        let mut k = 0;
        while f.read(&mut c, &mut buf).unwrap().is_some() {
            k += 1;
        }
        assert_eq!((k, f.end), (10, d.len() as u64));
    }

    #[test]
    fn damage_is_skipped_and_seeks_are_exact() {
        let d = mp3_file(40, None, 0, false);
        let mut bad = d.clone();
        // frame 5's header broken: it is searched past, frame 6 comes next
        let at5 = 417 + 5 * 417;
        bad[at5] = 0;
        let mut c = Cursor::new(bad);
        let mut f = Frames::open(&mut c, Kind::Mp3).unwrap();
        let mut seen = Vec::new();
        let mut buf = Vec::new();
        while f.read(&mut c, &mut buf).unwrap().is_some() {
            seen.push(buf[4]);
        }
        assert_eq!(seen.len(), 39);
        assert!(!seen.contains(&5));
        // seeking: frame 30 exactly, forward (scanning) and back
        let mut c = Cursor::new(d);
        let mut f = Frames::open(&mut c, Kind::Mp3).unwrap();
        f.seek(&mut c, 30 * 1152 + 7, 0).unwrap();
        assert_eq!((f.read(&mut c, &mut buf).unwrap(), buf[4]), (Some(30 * 1152), 30));
        f.seek(&mut c, 3 * 1152, 2).unwrap();
        assert_eq!((f.read(&mut c, &mut buf).unwrap(), buf[4]), (Some(1152), 1));
        f.seek(&mut c, 39 * 1152 + 1, 0).unwrap();
        assert_eq!(f.read(&mut c, &mut buf).unwrap(), Some(39 * 1152));
        assert_eq!(f.read(&mut c, &mut buf).unwrap(), None);
        assert!((f.duration() - 40.0 * 1152.0 / 44100.0).abs() < 1e-9);
    }

    #[test]
    fn a_vbri_header_gives_frames_and_a_table() {
        let mut fr = vec![0u8; 417];
        fr[..4].copy_from_slice(&[0xFF, 0xFB, 0x90, 0x64]);
        fr[36..40].copy_from_slice(b"VBRI");
        fr[40..42].copy_from_slice(&1u16.to_be_bytes());
        fr[46..50].copy_from_slice(&50_000u32.to_be_bytes());
        fr[50..54].copy_from_slice(&120u32.to_be_bytes());
        fr[54..56].copy_from_slice(&3u16.to_be_bytes());
        fr[56..58].copy_from_slice(&2u16.to_be_bytes());
        fr[58..60].copy_from_slice(&2u16.to_be_bytes());
        fr[60..62].copy_from_slice(&40u16.to_be_bytes());
        for (i, v) in [1000u16, 2000, 3000].iter().enumerate() {
            fr[62 + 2 * i..64 + 2 * i].copy_from_slice(&v.to_be_bytes());
        }
        let t = tag(&fr, &mp3_header(&fr).unwrap()).unwrap();
        assert_eq!((t.kind, t.frames, t.bytes), ("VBRI", Some(120), Some(50_000)));
        assert_eq!(t.toc, vec![(0, 0), (40, 2000), (80, 6000)]);
    }
}
