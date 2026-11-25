//! FLV (Flash Video) files, from Adobe's Video File Format Specification 10.1, Annex E (the header, tags and
//! back-pointers, AMF0 script data, onMetaData) and Enhanced RTMP v1 (FourCC video tags: HEVC, AV1, VP9).
//! Video goes to the graphics card's decoders (H.264 by CodecID 7; HEVC, AV1 and VP9 by FourCC) and sound to
//! the sound decoders (AAC, MP3, linear PCM); the other codecs the specifications name are refused by name.
//!
//! Tags are read in file order from any tag on. A tag whose header does not check out (a known type, StreamID
//! 0) or whose back-pointer does not match is resynchronised on the next valid tag: a wrong back-pointer with a
//! tag after it keeps the tag, a wrong DataSize is put right from the next tag's back-pointer, anything else is
//! skipped; all of it is counted and said. Times are the tags' (milliseconds, plus the composition time offset
//! for video), counted from the earliest sound or picture shown, so a live recording that starts late starts at 0.
//! Seeking takes onMetaData's keyframes index (a widespread convention, not in the specification) when its
//! entries are keyframe tags of the times it gives, else bisects on the tag times and scans tag by tag; video
//! lands on the keyframe at or before the time asked for. Portable: no Windows types.

use crate::demux::Codec;
use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};

pub type Result<T> = std::result::Result<T, String>;

/// Track numbers (the tag types): the video track is 9, the sound track 8.
pub const VIDEO_ID: u64 = 9;
pub const SOUND_ID: u64 = 8;

/// A tag header's length (E.4.1) and the back-pointer after each tag (E.3).
const TAG: u64 = 11;
const BACK: u64 = 4;
/// At open: tags read for the metadata and the codecs' configurations (at most this far and this many), and
/// the stretch read at the end for the last times.
const HEAD_SCAN: u64 = 16 << 20;
const HEAD_TAGS: usize = 4096;
const TAIL_SCAN: u64 = 2 << 20;
/// How far a resynchronisation looks for the next valid tag.
const RESYNC_SPAN: u64 = 32 << 20;
/// The window kept on the file for tag headers, and the stretch searched at a time when resynchronising.
const WINDOW: usize = 16 << 10;
const CHUNK: usize = 64 << 10;
/// Bisection stops when the stretch left is this short; a probe reads at most this far for a tag.
const BISECT_SPAN: u64 = 64 << 10;
const PROBE_SPAN: u64 = 4 << 20;
/// A script data tag is read at most this long; AMF0 values nest at most this deep.
const SCRIPT_MAX: u32 = 4 << 20;
const AMF_DEPTH: usize = 32;
/// A jump in the tag times larger than this (ms) is a new time base: times count on across it.
const JUMP: i64 = 30_000;
/// A seek first looks this far (ms) before its target, then four times further each time it finds nothing.
const SEEK_BACK: i64 = 2_000;

fn io<T>(r: std::io::Result<T>) -> Result<T> {
    r.map_err(|e| format!("can't read the file: {e}"))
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

/// A window on the file, refilled as reading moves on.
struct Win {
    buf: Vec<u8>,
    at: u64,
}

impl Win {
    fn new() -> Win {
        Win { buf: Vec::new(), at: 0 }
    }
    /// `n` octets at `pos` (fewer at the end of the file), the window moved there when they are not in it.
    fn get<R: Read + Seek>(&mut self, r: &mut R, pos: u64, n: usize) -> Result<&[u8]> {
        let inside = pos >= self.at && pos + n as u64 <= self.at + self.buf.len() as u64;
        if !inside {
            self.buf.resize(n.max(WINDOW), 0);
            let got = read_at(r, pos, &mut self.buf)?;
            self.buf.truncate(got);
            self.at = pos;
        }
        let s = (pos - self.at) as usize;
        let e = (s + n).min(self.buf.len());
        Ok(&self.buf[s.min(e)..e])
    }
}

fn u24(d: &[u8]) -> u32 {
    ((d[0] as u32) << 16) | ((d[1] as u32) << 8) | d[2] as u32
}

fn si24(d: &[u8]) -> i32 {
    ((u24(d) << 8) as i32) >> 8
}

fn u32_at(d: &[u8]) -> u32 {
    u32::from_be_bytes([d[0], d[1], d[2], d[3]])
}

/// Damage met while reading.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Damage {
    /// Times the chain of tags was lost and found again, and the octets skipped doing so.
    pub resyncs: u64,
    pub skipped: u64,
    /// Back-pointers that do not match their tag (the tag kept: a valid tag follows it).
    pub bad_back: u64,
    /// Tags whose DataSize was wrong, put right from the next tag's back-pointer.
    pub sizes_fixed: u64,
    /// Tags whose contents do not parse (left out).
    pub bad_tags: u64,
    /// Octets of a last tag the file ends inside (cut short).
    pub cut: u64,
    /// H.264: jumps in frame_num that the stream does not allow (whole tags taken out: pictures lost).
    pub gaps: u64,
}

impl Damage {
    pub fn any(&self) -> bool {
        self.resyncs + self.bad_back + self.sizes_fixed + self.bad_tags + self.cut + self.gaps > 0
    }
    pub fn add(&mut self, o: &Damage) {
        self.resyncs += o.resyncs;
        self.skipped += o.skipped;
        self.bad_back += o.bad_back;
        self.sizes_fixed += o.sizes_fixed;
        self.bad_tags += o.bad_tags;
        self.cut += o.cut;
        self.gaps += o.gaps;
    }
    /// In words, for the media info's note (empty when there was none).
    pub fn describe(&self) -> String {
        let mut v = Vec::new();
        let n = |k: u64, one: &str, many: &str| if k == 1 { format!("1 {one}") } else { format!("{k} {many}") };
        if self.resyncs > 0 {
            v.push(format!("{} ({} octets skipped)", n(self.resyncs, "loss of sync", "losses of sync"), self.skipped));
        }
        if self.bad_back > 0 {
            v.push(n(self.bad_back, "wrong back-pointer (the tag kept)", "wrong back-pointers (the tags kept)"));
        }
        if self.sizes_fixed > 0 {
            v.push(n(self.sizes_fixed, "tag size put right from the next tag", "tag sizes put right from the next tags"));
        }
        if self.bad_tags > 0 {
            v.push(n(self.bad_tags, "tag that does not parse (left out)", "tags that do not parse (left out)"));
        }
        if self.cut > 0 {
            v.push(format!("the file ends {} into a tag (cut short)", n(self.cut, "octet", "octets")));
        }
        if self.gaps > 0 {
            v.push(n(self.gaps, "gap in the H.264 frame numbers (pictures lost)", "gaps in the H.264 frame numbers (pictures lost)"));
        }
        v.join(", ")
    }
}

/// A tag's header (E.4.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Head {
    pub pos: u64,
    /// TagType: 8 audio, 9 video, 18 script data (15: AMF3 script data, Enhanced RTMP).
    pub kind: u8,
    /// Filter: the tag is encrypted (Annex F).
    pub filter: bool,
    pub size: u32,
    /// Timestamp and TimestampExtended as the SI32 they make (milliseconds).
    pub time: i64,
}

impl Head {
    /// Where the tag's data starts and ends.
    pub fn data(&self) -> u64 {
        self.pos + TAG
    }
    pub fn end(&self) -> u64 {
        self.pos + TAG + self.size as u64
    }
}

/// A tag header at the start of `d` that could be one: reserved bits 0, a known type and StreamID 0.
fn head_at(d: &[u8], pos: u64) -> Option<Head> {
    if d.len() < TAG as usize || d[0] >> 6 != 0 || d[8..11] != [0, 0, 0] {
        return None;
    }
    let kind = d[0] & 0x1F;
    if !matches!(kind, 8 | 9 | 15 | 18) {
        return None;
    }
    let time = (((d[7] as u32) << 24) | u24(&d[4..7])) as i32 as i64;
    Some(Head { pos, kind, filter: d[0] & 0x20 != 0, size: u24(&d[1..4]), time })
}

/// Tags in file order from a position, with resynchronisation on damage (counted).
pub struct Tags {
    pub pos: u64,
    len: u64,
    win: Win,
    pub damage: Damage,
    /// Data was lost before the tag last handed out (a resynchronisation, a cut).
    pub lost: bool,
}

impl Tags {
    pub fn new(pos: u64, len: u64) -> Tags {
        Tags { pos, len, win: Win::new(), damage: Damage::default(), lost: false }
    }

    pub fn restart(&mut self, pos: u64) {
        self.pos = pos;
        self.lost = false;
    }

    fn back_at<R: Read + Seek>(&mut self, r: &mut R, at: u64) -> Result<Option<u32>> {
        if at + BACK > self.len {
            return Ok(None);
        }
        let d = self.win.get(r, at, 4)?;
        Ok((d.len() == 4).then(|| u32_at(d)))
    }

    /// A tag that starts at `q`: a header that could be one, with data, whose back-pointer matches (or which ends
    /// the file, its back-pointer cut off).
    pub fn valid_at<R: Read + Seek>(&mut self, r: &mut R, q: u64) -> Result<Option<Head>> {
        if q + TAG > self.len {
            return Ok(None);
        }
        let d = self.win.get(r, q, TAG as usize)?;
        let Some(h) = head_at(d, q).filter(|h| h.size > 0) else { return Ok(None) };
        let end = h.end();
        if end + BACK <= self.len {
            Ok((self.back_at(r, end)? == Some(h.size + TAG as u32)).then_some(h))
        } else {
            Ok((end <= self.len).then_some(h))
        }
    }

    /// The first valid tag at or after `from` (looking at most `RESYNC_SPAN` ahead).
    pub fn find<R: Read + Seek>(&mut self, r: &mut R, from: u64) -> Result<Option<u64>> {
        let stop = self.len.min(from.saturating_add(RESYNC_SPAN));
        let mut p = from;
        let mut cands = Vec::new();
        while p + TAG <= stop {
            cands.clear();
            let n = {
                let d = self.win.get(r, p, CHUNK + TAG as usize - 1)?;
                if d.len() < TAG as usize {
                    break;
                }
                for i in 0..=d.len() - TAG as usize {
                    let c = &d[i..];
                    if matches!(c[0] & 0xDF, 8 | 9 | 15 | 18) && c[8] == 0 && c[9] == 0 && c[10] == 0 {
                        cands.push(p + i as u64);
                    }
                }
                d.len() - (TAG as usize - 1)
            };
            for &q in &cands {
                if q + TAG <= stop && self.valid_at(r, q)?.is_some() {
                    return Ok(Some(q));
                }
            }
            p += n as u64;
        }
        Ok(None)
    }

    fn skip_to(&mut self, q: u64) {
        self.damage.resyncs += 1;
        self.damage.skipped += q - self.pos;
        self.pos = q;
        self.lost = true;
    }

    /// The rest of the file is lost (no valid tag after `self.pos`).
    fn lose_rest(&mut self, cut: bool) {
        if cut {
            self.damage.cut += self.len - self.pos;
        } else {
            self.damage.resyncs += 1;
            self.damage.skipped += self.len - self.pos;
        }
        self.pos = self.len;
        self.lost = true;
    }

    /// The next tag's header (the reader then stands after its back-pointer); damage is skipped and counted.
    pub fn next<R: Read + Seek>(&mut self, r: &mut R) -> Result<Option<Head>> {
        loop {
            let pos = self.pos;
            if pos >= self.len {
                return Ok(None);
            }
            if pos + TAG > self.len {
                // a piece of a header at the end
                self.lose_rest(true);
                return Ok(None);
            }
            let d = self.win.get(r, pos, TAG as usize)?;
            if let Some(h) = head_at(d, pos) {
                let end = h.end();
                if end + BACK <= self.len {
                    if self.back_at(r, end)? == Some(h.size + TAG as u32) {
                        self.pos = end + BACK;
                        return Ok(Some(h));
                    }
                    // a wrong back-pointer: the tag is kept when a tag (or the end of the file) follows it
                    if end + BACK == self.len || self.valid_at(r, end + BACK)?.is_some() {
                        self.damage.bad_back += 1;
                        self.pos = end + BACK;
                        return Ok(Some(h));
                    }
                } else if end <= self.len {
                    // the last tag, its back-pointer cut off
                    self.pos = self.len;
                    return Ok(Some(h));
                }
                // the size does not lead to a tag: the next valid tag's back-pointer may give the right size
                match self.find(r, pos + TAG)? {
                    Some(q) => {
                        if q >= pos + TAG + BACK {
                            let size = q - BACK - pos - TAG;
                            if size <= 0xFF_FFFF && self.back_at(r, q - BACK)? == Some(size as u32 + TAG as u32) {
                                self.damage.sizes_fixed += 1;
                                self.pos = q;
                                return Ok(Some(Head { size: size as u32, ..h }));
                            }
                        }
                        self.skip_to(q);
                        continue;
                    }
                    None => {
                        self.lose_rest(end > self.len);
                        return Ok(None);
                    }
                }
            }
            match self.find(r, pos + 1)? {
                Some(q) => self.skip_to(q),
                None => {
                    self.lose_rest(false);
                    return Ok(None);
                }
            }
        }
    }

    /// A tag's data from octet `off` on, appended to `buf` (fewer octets when the file ends inside it).
    pub fn read_data<R: Read + Seek>(&mut self, r: &mut R, h: &Head, off: u32, buf: &mut Vec<u8>) -> Result<usize> {
        let n = h.size.saturating_sub(off) as usize;
        let at = buf.len();
        buf.resize(at + n, 0);
        let got = read_at(r, h.data() + off as u64, &mut buf[at..])?;
        buf.truncate(at + got);
        Ok(got)
    }

    /// The first octets of a tag's data (up to 16): enough for the sound and video tag headers.
    pub fn peek<R: Read + Seek>(&mut self, r: &mut R, h: &Head) -> Result<([u8; 16], usize)> {
        let d = self.win.get(r, h.data(), (h.size as usize).min(16))?;
        let mut out = [0u8; 16];
        out[..d.len()].copy_from_slice(d);
        Ok((out, d.len()))
    }
}

/// A video codec: by the legacy CodecID, or by FourCC (Enhanced RTMP).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VCodec {
    Id(u8),
    FourCc([u8; 4]),
}

fn fourcc_text(c: &[u8; 4]) -> String {
    c.iter().map(|&b| if b.is_ascii_graphic() { b as char } else { '?' }).collect()
}

impl VCodec {
    /// The codec reelport decodes it with.
    pub fn codec(&self) -> Option<Codec> {
        match self {
            VCodec::Id(7) => Some(Codec::H264),
            VCodec::FourCc(c) => match c {
                b"hvc1" => Some(Codec::Hevc),
                b"av01" => Some(Codec::Av1),
                b"vp09" => Some(Codec::Vp9),
                _ => None,
            },
            VCodec::Id(_) => None,
        }
    }

    pub fn name(&self) -> String {
        if let Some(c) = self.codec() {
            return c.name().into();
        }
        match self {
            VCodec::Id(2) => "Sorenson H.263".into(),
            VCodec::Id(3) => "Screen Video".into(),
            VCodec::Id(4) => "On2 VP6".into(),
            VCodec::Id(5) => "On2 VP6 with alpha".into(),
            VCodec::Id(6) => "Screen Video 2".into(),
            VCodec::Id(n) => format!("FLV video codec {n}"),
            VCodec::FourCc(c) => fourcc_text(c),
        }
    }

    /// How the file names it: "CodecID 7" or "FourCC hvc1".
    pub fn tag(&self) -> String {
        match self {
            VCodec::Id(n) => format!("CodecID {n}"),
            VCodec::FourCc(c) => format!("FourCC {}", fourcc_text(c)),
        }
    }

    /// Why reelport does not play it (None when it does).
    pub fn refusal(&self) -> Option<String> {
        if self.codec().is_some() {
            return None;
        }
        Some(match self {
            VCodec::Id(n @ 2..=6) => format!("{} video (FLV CodecID {n}) is not decoded by reelport", self.name()),
            VCodec::Id(n) => format!("FLV video CodecID {n} is not defined by the FLV specification 10.1"),
            VCodec::FourCc(c) => format!("video FourCC '{}' is not one reelport decodes (hvc1, av01 and vp09 are)", fourcc_text(c)),
        })
    }
}

/// What a video tag holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VPacket {
    /// A decoder configuration record (AVC sequence header, PacketTypeSequenceStart).
    Config,
    /// Coded frames.
    Frame,
    /// End of sequence, metadata (colorInfo), a video info/command frame, an MPEG-2 TS sequence start or a
    /// reserved packet type: no picture.
    Other(u8),
}

/// A video tag's header (E.4.3.1, and Enhanced RTMP's ExVideoTagHeader).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VHead {
    pub codec: VCodec,
    /// FrameType 1 (a key frame, a seekable frame).
    pub key: bool,
    pub packet: VPacket,
    /// CompositionTime (ms).
    pub cts: i32,
    /// Octets of header before the payload.
    pub body: u32,
}

/// A video tag's header from its first octets.
pub fn video_head(d: &[u8]) -> Option<VHead> {
    let b = *d.first()?;
    let frame_type = (b >> 4) & 7;
    if b & 0x80 != 0 {
        // IsExHeader: PacketType in the low 4 bits, then a FourCC
        let packet = b & 0x0F;
        let cc: [u8; 4] = d.get(1..5)?.try_into().ok()?;
        let codec = VCodec::FourCc(cc);
        let key = frame_type == 1;
        if frame_type == 5 {
            // a video info/command frame (and PacketTypeMetadata, whose FrameType is ignored): no picture
            return Some(VHead { codec, key, packet: VPacket::Other(packet), cts: 0, body: 5 });
        }
        return Some(match packet {
            0 => VHead { codec, key, packet: VPacket::Config, cts: 0, body: 5 },
            // only HEVC's PacketTypeCodedFrames carries a composition time offset
            1 if &cc == b"hvc1" => VHead { codec, key, packet: VPacket::Frame, cts: si24(d.get(5..8)?), body: 8 },
            1 | 3 => VHead { codec, key, packet: VPacket::Frame, cts: 0, body: 5 },
            p => VHead { codec, key, packet: VPacket::Other(p), cts: 0, body: 5 },
        });
    }
    let codec = VCodec::Id(b & 0x0F);
    let key = frame_type == 1;
    if frame_type == 5 {
        return Some(VHead { codec, key, packet: VPacket::Other(5), cts: 0, body: 1 });
    }
    if b & 0x0F == 7 {
        let t = *d.get(1)?;
        let cts = si24(d.get(2..5)?);
        let packet = match t {
            0 => VPacket::Config,
            1 => VPacket::Frame,
            p => VPacket::Other(p),
        };
        return Some(VHead { codec, key, packet, cts: if t == 1 { cts } else { 0 }, body: 5 });
    }
    Some(VHead { codec, key, packet: VPacket::Frame, cts: 0, body: 1 })
}

/// A sound tag's header (E.4.2.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AHead {
    pub format: u8,
    /// SoundRate (0 to 3: 5.5, 11, 22, 44 kHz), SoundSize 16 bits, SoundType stereo.
    pub rate: u8,
    pub bits16: bool,
    pub stereo: bool,
    /// AACPacketType (AAC only): 0 the AudioSpecificConfig, 1 a raw frame.
    pub aac: Option<u8>,
    pub body: u32,
}

pub fn audio_head(d: &[u8]) -> Option<AHead> {
    let b = *d.first()?;
    let format = b >> 4;
    let aac = if format == 10 { Some(*d.get(1)?) } else { None };
    Some(AHead { format, rate: (b >> 2) & 3, bits16: b & 2 != 0, stereo: b & 1 != 0, aac, body: if aac.is_some() { 2 } else { 1 } })
}

/// The sample rate SoundRate names (linear PCM; the compressed formats carry their own).
pub fn pcm_rate(index: u8) -> u32 {
    [5512, 11025, 22050, 44100][index as usize & 3]
}

/// SoundFormat's name (E.4.2.1).
pub fn sound_name(format: u8) -> String {
    match format {
        0 => "PCM (platform endian)".into(),
        1 => "ADPCM".into(),
        2 => "MP3".into(),
        3 => "PCM".into(),
        4 => "Nellymoser 16 kHz".into(),
        5 => "Nellymoser 8 kHz".into(),
        6 => "Nellymoser".into(),
        7 => "G.711 A-law".into(),
        8 => "G.711 mu-law".into(),
        10 => "AAC".into(),
        11 => "Speex".into(),
        14 => "MP3 8 kHz".into(),
        15 => "device-specific".into(),
        n => format!("FLV SoundFormat {n}"),
    }
}

/// Why reelport does not play a SoundFormat (None when it does: linear PCM, MP3, AAC).
pub fn sound_refusal(format: u8) -> Option<String> {
    match format {
        0 | 2 | 3 | 10 | 14 => None,
        1 | 4..=8 | 11 | 15 => Some(format!("{} sound (FLV SoundFormat {format}) is not decoded by reelport", sound_name(format))),
        9 => Some("FLV SoundFormat 9 is reserved in the FLV specification 10.1 (later Enhanced RTMP versions use it for FourCC sound, which reelport does not read)".into()),
        n => Some(format!("FLV SoundFormat {n} is not defined by the FLV specification 10.1")),
    }
}

/// An AMF0 value (E.4.4.2).
#[derive(Clone, Debug, PartialEq)]
pub enum Amf {
    Number(f64),
    Bool(bool),
    Str(String),
    /// An object or an ECMA array: its properties in order.
    Object(Vec<(String, Amf)>),
    Array(Vec<Amf>),
    Date(f64),
    Null,
    Undefined,
    Reference(u16),
}

impl Amf {
    pub fn get(&self, key: &str) -> Option<&Amf> {
        match self {
            Amf::Object(v) => v.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    pub fn num(&self) -> Option<f64> {
        match self {
            Amf::Number(x) if x.is_finite() => Some(*x),
            _ => None,
        }
    }
    /// The numbers of a strict array (None when anything in it is not a finite number).
    pub fn numbers(&self) -> Option<Vec<f64>> {
        match self {
            Amf::Array(v) => v.iter().map(|x| x.num()).collect(),
            _ => None,
        }
    }
}

struct AmfReader<'a> {
    d: &'a [u8],
    p: usize,
}

impl AmfReader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8]> {
        let s = self.d.get(self.p..self.p + n).ok_or("broken AMF0 script data: it ends inside a value")?;
        self.p += n;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        let s = self.take(2)?;
        Ok(u16::from_be_bytes([s[0], s[1]]))
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32_at(self.take(4)?))
    }
    fn f64(&mut self) -> Result<f64> {
        Ok(f64::from_be_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn string(&mut self, long: bool) -> Result<String> {
        let n = if long { self.u32()? as usize } else { self.u16()? as usize };
        Ok(String::from_utf8_lossy(self.take(n)?).into_owned())
    }
    fn value(&mut self, depth: usize) -> Result<Amf> {
        if depth > AMF_DEPTH {
            return Err("broken AMF0 script data: values nested too deeply".into());
        }
        Ok(match self.u8()? {
            0 => Amf::Number(self.f64()?),
            1 => Amf::Bool(self.u8()? != 0),
            2 => Amf::Str(self.string(false)?),
            3 => Amf::Object(self.props(depth)?),
            5 => Amf::Null,
            6 => Amf::Undefined,
            7 => Amf::Reference(self.u16()?),
            8 => {
                // ECMAArrayLength is only approximate (E.4.4.4): the list ends with its end marker
                self.u32()?;
                Amf::Object(self.props(depth)?)
            }
            10 => {
                let n = self.u32()? as usize;
                // every value takes at least an octet
                if n > self.d.len() - self.p {
                    return Err(format!("broken AMF0 script data: a strict array of {n} values in {} octets", self.d.len() - self.p));
                }
                let mut v = Vec::with_capacity(n);
                for _ in 0..n {
                    v.push(self.value(depth + 1)?);
                }
                Amf::Array(v)
            }
            11 => {
                let t = self.f64()?;
                self.u16()?;
                Amf::Date(t)
            }
            12 => Amf::Str(self.string(true)?),
            4 => return Err("broken AMF0 script data: a MovieClip value (reserved)".into()),
            9 => return Err("broken AMF0 script data: an object end marker out of place".into()),
            t => return Err(format!("broken AMF0 script data: value type {t} is not defined")),
        })
    }
    fn props(&mut self, depth: usize) -> Result<Vec<(String, Amf)>> {
        let mut out = Vec::new();
        loop {
            // some writers leave out the last end marker: the data's end ends the list
            if self.p >= self.d.len() {
                return Ok(out);
            }
            let name = self.string(false)?;
            if name.is_empty() && self.d.get(self.p) == Some(&9) {
                self.p += 1;
                return Ok(out);
            }
            let v = self.value(depth + 1)?;
            out.push((name, v));
        }
    }
}

/// A script data tag's body (E.4.4.1): the name and the first value.
pub fn script(d: &[u8]) -> Result<(String, Amf)> {
    let mut a = AmfReader { d, p: 0 };
    let name = match a.value(0)? {
        Amf::Str(s) => s,
        _ => return Err("broken AMF0 script data: the name is not a string".into()),
    };
    if a.p >= d.len() {
        return Ok((name, Amf::Undefined));
    }
    let v = a.value(0)?;
    Ok((name, v))
}

/// What onMetaData says (E.5), as far as playing needs it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Meta {
    pub found: bool,
    pub duration: Option<f64>,
    pub width: Option<f64>,
    pub height: Option<f64>,
    pub framerate: Option<f64>,
    pub videocodecid: Option<f64>,
    pub audiocodecid: Option<f64>,
    /// The keyframes object (times in seconds, file positions), when there is one with two arrays of numbers.
    pub keyframes: Option<(Vec<f64>, Vec<f64>)>,
    /// The string-valued properties (title, encoder, ...), names upper-cased.
    pub tags: Vec<(String, String)>,
    /// Why the metadata could not be read (it is then left out).
    pub error: Option<String>,
}

impl Meta {
    pub fn from(v: &Amf) -> Meta {
        let num = |k: &str| v.get(k).and_then(|x| x.num());
        let pos = |k: &str| num(k).filter(|x| *x > 0.0 && *x < 1e9);
        let keyframes = v.get("keyframes").and_then(|k| Some((k.get("times")?.numbers()?, k.get("filepositions")?.numbers()?)));
        let tags = match v {
            Amf::Object(p) => p.iter().filter_map(|(k, x)| if let Amf::Str(s) = x { Some((k.to_ascii_uppercase(), s.clone())) } else { None }).take(64).collect(),
            _ => Vec::new(),
        };
        Meta {
            found: true,
            duration: pos("duration"),
            width: pos("width"),
            height: pos("height"),
            framerate: num("framerate").filter(|f| (0.5..=1000.0).contains(f)),
            videocodecid: num("videocodecid"),
            audiocodecid: num("audiocodecid"),
            keyframes,
            tags,
            error: None,
        }
    }
}

/// The video stream as the start of the file shows it.
#[derive(Clone, Debug)]
pub struct VideoInfo {
    pub codec: VCodec,
    /// The first decoder configuration record (AVCDecoderConfigurationRecord, hvcC, av1C, vpcC).
    pub config: Option<Vec<u8>>,
    /// Decoding times (ms) of the first coded frames, for the frame rate.
    pub times: Vec<i64>,
    /// Tags of another video codec (left out).
    pub others: u64,
}

/// The sound stream as the start of the file shows it.
#[derive(Clone, Debug)]
pub struct AudioInfo {
    pub head: AHead,
    /// AAC: the AudioSpecificConfig (AACPacketType 0).
    pub config: Option<Vec<u8>>,
    /// The first tag's sound data (after its header).
    pub first: Option<Vec<u8>>,
}

/// How seeking finds its place.
#[derive(Clone, Debug, PartialEq)]
pub enum Index {
    /// onMetaData's keyframes index, checked against the file: (decoding time in ms, tag position).
    Keyframes(Vec<(i64, u64)>),
    /// No index: bisection on the tag times, then a scan by tag.
    None,
    /// An index that does not match the file (why), ignored.
    Rejected(String),
}

/// An FLV file as its first and last tags show it.
#[derive(Clone, Debug)]
pub struct Flv {
    pub version: u8,
    /// TypeFlagsAudio (4) and TypeFlagsVideo (1).
    pub flags: u8,
    /// The first tag's position.
    pub first: u64,
    pub len: u64,
    pub meta: Meta,
    pub video: Option<VideoInfo>,
    pub audio: Option<AudioInfo>,
    /// The time (ms) of the first sound or picture shown (a picture's decoding time plus its composition time
    /// offset): times are counted from it.
    pub t0: i64,
    /// From the end of the file: the latest video presentation time and sound time (ms, as in the file).
    pub last_video: Option<i64>,
    pub last_audio: Option<i64>,
    pub index: Index,
    /// Damage seen at open, at the start of the file.
    pub damage: Damage,
    /// Encrypted (filtered) sound or video tags seen at open.
    pub encrypted: u64,
}

/// The keyframe an index entry at `pos` stands for: the first coded video frame among the tags from there (FFmpeg's
/// entries point at the tags that go with it, such as a colorInfo metadata tag): (its position, decoding time,
/// presentation time) when there is a valid tag at `pos` and that frame is a key frame.
fn key_near<R: Read + Seek>(tags: &mut Tags, r: &mut R, pos: u64, codec: VCodec) -> Result<Option<(u64, i64, i64)>> {
    if tags.valid_at(r, pos)?.is_none() {
        return Ok(None);
    }
    let keep = (tags.pos, tags.damage, tags.lost);
    tags.restart(pos);
    let mut out = Ok(None);
    for _ in 0..8 {
        let h = match tags.next(r) {
            Ok(Some(h)) => h,
            Ok(None) => break,
            Err(e) => {
                out = Err(e);
                break;
            }
        };
        if h.kind != 9 || h.filter {
            continue;
        }
        let (p, n) = match tags.peek(r, &h) {
            Ok(x) => x,
            Err(e) => {
                out = Err(e);
                break;
            }
        };
        match video_head(&p[..n]) {
            Some(v) if v.codec == codec && v.packet == VPacket::Frame && v.body < h.size => {
                if v.key {
                    out = Ok(Some((h.pos, h.time, h.time + v.cts as i64)));
                }
                break;
            }
            _ => continue,
        }
    }
    (tags.pos, tags.damage, tags.lost) = keep;
    out
}

/// The file's start as an FLV header says (FLV, version 1 or later).
pub fn sniff(head: &[u8]) -> bool {
    head.len() >= 4 && &head[..3] == b"FLV" && head[3] >= 1
}

/// Reads an FLV file's header, its first tags (the metadata, the codecs and their configurations) and its last
/// tags (the end times); checks the keyframes index.
pub fn read<R: Read + Seek>(r: &mut R) -> Result<Flv> {
    let len = io(r.seek(SeekFrom::End(0)))?;
    let mut h = [0u8; 9];
    if read_at(r, 0, &mut h)? < 9 || !sniff(&h) {
        return Err("not an FLV file".into());
    }
    let off = u32_at(&h[5..9]) as u64;
    let mut tags = Tags::new(9 + BACK, len);
    // DataOffset: the header's length (9 for version 1); a value that cannot be, or that leads to no tag where
    // one follows a 9-octet header, is taken for 9
    let first = if off != 9 && (9..=len.min(1 << 20)).contains(&off) && (tags.valid_at(r, off + BACK)?.is_some() || tags.valid_at(r, 9 + BACK)?.is_none()) { off + BACK } else { 9 + BACK };
    tags.restart(first);
    let mut f = Flv {
        version: h[3],
        flags: h[4],
        first,
        len,
        meta: Meta::default(),
        video: None,
        audio: None,
        t0: 0,
        last_video: None,
        last_audio: None,
        index: Index::None,
        damage: Damage::default(),
        encrypted: 0,
    };
    let mut data_times: Vec<i64> = Vec::new();
    let mut n = 0usize;
    let mut audio_tags = 0u64;
    while let Some(t) = tags.next(r)? {
        if t.pos > first + HEAD_SCAN || n >= HEAD_TAGS {
            break;
        }
        n += 1;
        if t.filter && matches!(t.kind, 8 | 9) {
            f.encrypted += 1;
            continue;
        }
        match t.kind {
            18 if !f.meta.found && f.meta.error.is_none() => {
                let mut d = Vec::new();
                tags.read_data(r, &Head { size: t.size.min(SCRIPT_MAX), ..t }, 0, &mut d)?;
                match script(&d) {
                    // E.5 spells it onMetadata, writers onMetaData
                    Ok((name, v)) if name.eq_ignore_ascii_case("onMetaData") => f.meta = Meta::from(&v),
                    Ok(_) => {}
                    Err(e) => {
                        f.meta.error = Some(e);
                        tags.damage.bad_tags += 1;
                    }
                }
            }
            9 => {
                let (p, k) = tags.peek(r, &t)?;
                let Some(vh) = video_head(&p[..k]) else {
                    tags.damage.bad_tags += 1;
                    continue;
                };
                if matches!(vh.packet, VPacket::Other(_)) {
                    continue;
                }
                let v = f.video.get_or_insert(VideoInfo { codec: vh.codec, config: None, times: Vec::new(), others: 0 });
                if vh.codec != v.codec {
                    v.others += 1;
                    continue;
                }
                match vh.packet {
                    VPacket::Config if v.config.is_none() => {
                        let mut c = Vec::new();
                        tags.read_data(r, &t, vh.body, &mut c)?;
                        v.config = Some(c);
                    }
                    VPacket::Frame if vh.body < t.size => {
                        if v.times.len() < 32 {
                            v.times.push(t.time);
                        }
                        // a picture's presentation time (its tag's decoding time plus the composition time offset):
                        // the file starts at the earliest picture or sound shown, as ffprobe's start time
                        if data_times.len() < 16 {
                            data_times.push(t.time + vh.cts as i64);
                        }
                    }
                    _ => {}
                }
            }
            8 => {
                let (p, k) = tags.peek(r, &t)?;
                let Some(ah) = audio_head(&p[..k]) else {
                    tags.damage.bad_tags += 1;
                    continue;
                };
                let a = f.audio.get_or_insert(AudioInfo { head: ah, config: None, first: None });
                if ah.format != a.head.format {
                    continue;
                }
                if ah.aac == Some(0) {
                    if a.config.is_none() {
                        let mut c = Vec::new();
                        tags.read_data(r, &t, ah.body, &mut c)?;
                        a.config = Some(c);
                    }
                    continue;
                }
                if ah.body >= t.size {
                    continue;
                }
                audio_tags += 1;
                if a.first.is_none() {
                    let mut c = Vec::new();
                    tags.read_data(r, &Head { size: t.size.min(1 << 16), ..t }, ah.body, &mut c)?;
                    a.first = Some(c);
                }
                if data_times.len() < 16 {
                    data_times.push(t.time);
                }
            }
            _ => {}
        }
        // enough when each stream has its configuration and some frames, or has not shown up in a while
        let video_done = match &f.video {
            Some(v) => v.times.len() >= 17 && (v.config.is_some() || v.codec.codec() != Some(Codec::H264)),
            None => n >= 300 || (f.flags & 1 == 0 && n >= 8),
        };
        let audio_done = match &f.audio {
            Some(a) => audio_tags >= 1 && (a.head.format != 10 || a.config.is_some()),
            None => n >= 300 || (f.flags & 4 == 0 && n >= 8),
        };
        if video_done && audio_done && (f.meta.found || n >= 8) {
            break;
        }
    }
    f.damage = tags.damage;
    f.t0 = data_times.iter().copied().min().unwrap_or(0);
    // the end: the latest times among the last tags
    let mut tail = Tags::new(first, len);
    if let Some(q) = tail.find(r, len.saturating_sub(TAIL_SCAN).max(first))? {
        tail.restart(q);
        let vcodec = f.video.as_ref().map(|v| v.codec);
        while let Some(t) = tail.next(r)? {
            if t.filter {
                continue;
            }
            match t.kind {
                9 => {
                    let (p, k) = tail.peek(r, &t)?;
                    if let Some(vh) = video_head(&p[..k]).filter(|vh| vh.packet == VPacket::Frame && Some(vh.codec) == vcodec) {
                        let pts = t.time + vh.cts as i64;
                        f.last_video = Some(f.last_video.map_or(pts, |x| x.max(pts)));
                    }
                }
                8 => f.last_audio = Some(f.last_audio.map_or(t.time, |x| x.max(t.time))),
                _ => {}
            }
        }
        // a file cut short (a live recording stopped): said at open (the head's walk counts it when it got there)
        if f.damage.cut == 0 {
            f.damage.cut = tail.damage.cut;
        }
    }
    let index = f.check_index(r, &mut tags)?;
    f.index = index;
    Ok(f)
}

impl Flv {
    /// The keyframes index when it holds up: two arrays of the same length, times not going back, positions
    /// going forward inside the file, and its first, middle and last entries keyframe tags of their times.
    fn check_index<R: Read + Seek>(&self, r: &mut R, tags: &mut Tags) -> Result<Index> {
        let Some((times, pos)) = &self.meta.keyframes else { return Ok(Index::None) };
        let Some(v) = self.video.as_ref() else { return Ok(Index::None) };
        if times.is_empty() {
            return Ok(Index::None);
        }
        if times.len() != pos.len() {
            return Ok(Index::Rejected(format!("its {} times and {} positions differ in number", times.len(), pos.len())));
        }
        let mut ix = Vec::with_capacity(times.len());
        for (k, (&t, &p)) in times.iter().zip(pos).enumerate() {
            if !(0.0..1e9).contains(&t) || !(0.0..self.len as f64).contains(&p) || p.fract() != 0.0 {
                return Ok(Index::Rejected(format!("entry {k} is out of range")));
            }
            let e = ((t * 1000.0).round() as i64, p as u64);
            if let Some(&(lt, lp)) = ix.last() {
                if e.0 < lt || e.1 <= lp {
                    return Ok(Index::Rejected(format!("entry {k} goes back")));
                }
            }
            ix.push(e);
        }
        for k in [0, ix.len() / 2, ix.len() - 1] {
            let (t, p) = ix[k];
            if !key_near(tags, r, p, v.codec)?.is_some_and(|(_, dts, _)| (dts - t).abs() <= 1) {
                return Ok(Index::Rejected(format!("entry {k} (octet {p}) is not a keyframe of its time")));
            }
        }
        Ok(Index::Keyframes(ix))
    }

    /// Seconds a video frame lasts: onMetaData's frame rate, else the first frames' decoding times (0 unknown).
    pub fn frame(&self) -> f64 {
        if let Some(fr) = self.meta.framerate {
            return 1.0 / fr;
        }
        match self.video.as_ref().map(|v| &v.times) {
            Some(t) if t.len() >= 2 => {
                let span = (t[t.len() - 1] - t[0]) as f64 / 1000.0;
                if span > 0.0 { span / (t.len() - 1) as f64 } else { 0.0 }
            }
            _ => 0.0,
        }
    }

    /// The file's length in seconds: from the last tags when they were found, else onMetaData's duration.
    pub fn duration(&self) -> f64 {
        let video = self.last_video.map(|t| (t - self.t0) as f64 / 1000.0 + self.frame());
        let audio = self.last_audio.map(|t| (t - self.t0) as f64 / 1000.0);
        match (video, audio) {
            (None, None) => self.meta.duration.unwrap_or(0.0),
            (v, a) => v.unwrap_or(0.0).max(a.unwrap_or(0.0)).max(0.0),
        }
    }

    pub fn index_entries(&self) -> &[(i64, u64)] {
        match &self.index {
            Index::Keyframes(v) => v,
            _ => &[],
        }
    }

    /// Anything a user should know about how the file was read (empty otherwise).
    pub fn note(&self) -> String {
        let mut v = Vec::new();
        let d = self.damage.describe();
        if !d.is_empty() {
            v.push(d);
        }
        if let Index::Rejected(why) = &self.index {
            v.push(format!("the keyframes index does not match the file ({why}): seeking scans the tags"));
        }
        if let Some(e) = &self.meta.error {
            v.push(format!("the metadata does not parse ({e}): left out"));
        }
        if let Some(n) = self.video.as_ref().map(|v| v.others).filter(|&n| n > 0) {
            v.push(format!("{n} video tags of another codec left out"));
        }
        if self.encrypted > 0 {
            v.push(format!("{} encrypted tags", self.encrypted));
        }
        v.join("; ")
    }

    /// Why the video does not play (None when it does or there is none).
    pub fn video_refusal(&self) -> Option<String> {
        if self.encrypted > 0 {
            return Some("the file is encrypted (FLV Annex F): reelport does not play encrypted files".into());
        }
        let v = self.video.as_ref()?;
        if let Some(why) = v.codec.refusal() {
            return Some(why);
        }
        if v.codec.codec() == Some(Codec::H264) && v.config.is_none() {
            return Some("the H.264 video has no AVC sequence header (AVCDecoderConfigurationRecord) at its start".into());
        }
        if v.codec.codec() == Some(Codec::Hevc) && v.config.is_none() {
            return Some("the HEVC video has no sequence start (HEVCDecoderConfigurationRecord) at its start".into());
        }
        None
    }

    /// Why the sound does not play (None when it does or there is none).
    pub fn sound_refusal(&self) -> Option<String> {
        if self.encrypted > 0 {
            return Some("the file is encrypted (FLV Annex F): reelport does not play encrypted files".into());
        }
        let a = self.audio.as_ref()?;
        if let Some(why) = sound_refusal(a.head.format) {
            return Some(why);
        }
        if a.head.format == 10 && a.config.is_none() {
            return Some("the AAC sound has no AudioSpecificConfig (AACPacketType 0) at its start".into());
        }
        None
    }
}

/// Times that count on across a jump (a new time base in a recording).
#[derive(Clone, Copy, Debug, Default)]
struct Line {
    last: Option<i64>,
    offset: i64,
    jumps: u64,
}

impl Line {
    fn reset(&mut self) {
        self.last = None;
        self.offset = 0;
    }
    /// `raw` placed after the last time; `step`: the expected step across a jump.
    fn place(&mut self, raw: i64, step: i64) -> i64 {
        let t = raw + self.offset;
        if let Some(l) = self.last {
            if (t - l).abs() > JUMP {
                self.jumps += 1;
                self.offset = l + step - raw;
            }
        }
        let t = raw + self.offset;
        self.last = Some(t);
        t
    }
}

/// The first sound or video tag at or after `pos` (reading at most `PROBE_SPAN` past it): (its position, time).
fn probe<R: Read + Seek>(tags: &mut Tags, r: &mut R, pos: u64) -> Result<Option<(u64, i64)>> {
    let Some(q) = tags.find(r, pos)? else { return Ok(None) };
    tags.restart(q);
    while let Some(h) = tags.next(r)? {
        if h.pos > q + PROBE_SPAN {
            break;
        }
        if matches!(h.kind, 8 | 9) && !h.filter {
            return Ok(Some((h.pos, h.time)));
        }
    }
    Ok(None)
}

/// A tag from which the times are at or before `target` (ms as in the file): the index's entry at or before it,
/// else by bisection; the first tag when there is none.
fn locate<R: Read + Seek>(tags: &mut Tags, r: &mut R, first: u64, len: u64, index: &[(i64, u64)], target: i64) -> Result<u64> {
    if !index.is_empty() {
        let k = index.partition_point(|e| e.0 <= target);
        return Ok(if k == 0 { first } else { index[k - 1].1 });
    }
    let (mut lo, mut hi, mut at) = (first, len, first);
    while hi - lo > BISECT_SPAN {
        let mid = lo + (hi - lo) / 2;
        match probe(tags, r, mid)? {
            Some((p, t)) if t <= target && p < hi => {
                lo = mid;
                at = p;
            }
            _ => hi = mid,
        }
    }
    Ok(at)
}

/// The nal_unit_type of an HEVC access unit's first VCL NAL unit (length-prefixed NAL units).
fn first_vcl(d: &[u8], len_size: usize) -> Option<u8> {
    let mut i = 0;
    while i + len_size < d.len() {
        let n = d[i..i + len_size].iter().fold(0usize, |a, &b| (a << 8) | b as usize);
        let nal = d.get(i + len_size..i + len_size + n)?;
        let t = (nal.first()? >> 1) & 0x3F;
        if t < 32 {
            return Some(t);
        }
        i += len_size + n;
    }
    None
}

/// H.264: follows frame_num from picture to picture (7.4.3) to find reference pictures that are missing (a whole
/// tag taken out leaves a valid file, so the tags cannot tell). Each reference picture's frame_num is the last
/// one's or one more (modulo MaxFrameNum) unless the SPS allows gaps; an IDR picture or memory_management_control
/// operation 5 starts again from 0. Pictures whose header does not parse are not judged.
struct FrameNums {
    params: crate::h264::Params,
    len_size: usize,
    prev: Option<u32>,
}

impl FrameNums {
    fn new(config: &[u8]) -> Option<FrameNums> {
        let c = crate::mp4::parse_avcc(config).ok()?;
        let mut params = crate::h264::Params::default();
        for n in c.sps.iter().chain(&c.pps) {
            let _ = params.add(n);
        }
        Some(FrameNums { params, len_size: c.length_size as usize, prev: None })
    }

    /// Takes the next picture in decoding order; false when a reference picture before it is missing.
    fn take(&mut self, d: &[u8]) -> bool {
        use crate::h264::{nal_header, parse_slice_header};
        let mut i = 0;
        while i + self.len_size <= d.len() {
            let n = d[i..i + self.len_size].iter().fold(0usize, |a, &b| (a << 8) | b as usize);
            let Some(nal) = d.get(i + self.len_size..i + self.len_size + n) else { break };
            i += self.len_size + n;
            let Ok(h) = nal_header(nal) else { continue };
            match h.kind {
                7 | 8 => {
                    let _ = self.params.add(nal);
                }
                1 | 5 => {
                    let p = &self.params;
                    let Ok(s) = parse_slice_header(nal, |id| p.sps(id), |id| p.pps(id)) else { return true };
                    let Some(sps) = p.pps(s.pps_id).and_then(|pps| p.sps(pps.sps_id)) else { return true };
                    let max = sps.max_frame_num();
                    let ok = h.kind == 5
                        || sps.gaps_allowed
                        || self.prev.is_none_or(|q| s.frame_num == q || s.frame_num == (q + 1) % max);
                    if h.ref_idc > 0 {
                        self.prev = Some(if s.has_mmco5() { 0 } else { s.frame_num });
                    }
                    return ok;
                }
                _ => {}
            }
        }
        true
    }
}

/// A video frame handed out: its tag's position, decoding and presentation times (ms from `Flv::t0`), key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoFrame {
    pub pos: u64,
    pub dts: i64,
    pub pts: i64,
    pub key: bool,
}

/// The video track: coded frames in decoding order, seeking to keyframes.
pub struct VideoTrack {
    tags: Tags,
    pub codec: VCodec,
    first: u64,
    len: u64,
    pub t0: i64,
    index: Vec<(i64, u64)>,
    /// The index stopped matching the file at a seek (seeking scans from then on).
    pub index_failed: bool,
    config: Vec<u8>,
    /// HEVC: the NAL unit length size (for the RASL pictures dropped after a seek or damage).
    nal_len: usize,
    frame_nums: Option<FrameNums>,
    need_key: bool,
    drop_rasl: bool,
    line: Line,
    step: i64,
    /// The playback check's control (flags::TEST_MPEG_DTS): decoding times handed out for presentation times.
    pub decode_times: bool,
    /// Frames skipped while waiting for a keyframe (at the start, after damage or a seek), times the data was
    /// broken (a resynchronisation or a cut), tags left out (another codec, encrypted, empty, not parsing), and
    /// sequence headers that differ from the first one.
    pub waited: u64,
    pub losses: u64,
    pub left_out: u64,
    pub config_changes: u64,
}

impl VideoTrack {
    pub fn open(f: &Flv) -> VideoTrack {
        let v = f.video.as_ref();
        let codec = v.map_or(VCodec::Id(0), |v| v.codec);
        let config = v.and_then(|v| v.config.clone()).unwrap_or_default();
        let nal_len = if codec.codec() == Some(Codec::Hevc) && config.len() > 21 { (config[21] & 3) as usize + 1 } else { 4 };
        let frame_nums = if codec.codec() == Some(Codec::H264) { FrameNums::new(&config) } else { None };
        VideoTrack {
            tags: Tags::new(f.first, f.len),
            codec,
            first: f.first,
            len: f.len,
            t0: f.t0,
            index: f.index_entries().to_vec(),
            index_failed: false,
            config,
            nal_len,
            frame_nums,
            need_key: true,
            drop_rasl: false,
            line: Line::default(),
            step: (f.frame() * 1000.0).round().max(1.0) as i64,
            decode_times: false,
            waited: 0,
            losses: 0,
            left_out: 0,
            config_changes: 0,
        }
    }

    pub fn damage(&self) -> Damage {
        self.tags.damage
    }

    pub fn jumps(&self) -> u64 {
        self.line.jumps
    }

    /// The next coded frame (its data appended to `buf`); frames before the first keyframe (and, after damage, up
    /// to the next one) are skipped.
    pub fn next<R: Read + Seek>(&mut self, r: &mut R, buf: &mut Vec<u8>) -> Result<Option<VideoFrame>> {
        loop {
            let Some(h) = self.tags.next(r)? else { return Ok(None) };
            if std::mem::take(&mut self.tags.lost) {
                self.need_key = true;
                self.losses += 1;
            }
            if h.kind != 9 {
                continue;
            }
            let (p, n) = self.tags.peek(r, &h)?;
            let v = match video_head(&p[..n]) {
                Some(v) if !h.filter && v.codec == self.codec => v,
                _ => {
                    self.left_out += 1;
                    continue;
                }
            };
            match v.packet {
                VPacket::Frame => {}
                VPacket::Config => {
                    let mut c = Vec::new();
                    self.tags.read_data(r, &h, v.body, &mut c)?;
                    if c != self.config {
                        self.config_changes += 1;
                        if let (Some(fnums), Ok(a)) = (self.frame_nums.as_mut(), crate::mp4::parse_avcc(&c)) {
                            for n in a.sps.iter().chain(&a.pps) {
                                let _ = fnums.params.add(n);
                            }
                        }
                    }
                    continue;
                }
                VPacket::Other(_) => continue,
            }
            if v.body >= h.size {
                self.left_out += 1;
                continue;
            }
            if self.need_key && !v.key {
                self.waited += 1;
                continue;
            }
            if self.need_key {
                self.drop_rasl = self.codec.codec() == Some(Codec::Hevc);
                self.need_key = false;
                if let Some(fnums) = self.frame_nums.as_mut() {
                    fnums.prev = None;
                }
            }
            let at = buf.len();
            let got = self.tags.read_data(r, &h, v.body, buf)?;
            if got != (h.size - v.body) as usize {
                // the file ends inside the frame
                buf.truncate(at);
                self.need_key = true;
                continue;
            }
            if let Some(fnums) = self.frame_nums.as_mut() {
                if !fnums.take(&buf[at..]) {
                    // a reference picture is missing: wait for the next keyframe
                    buf.truncate(at);
                    self.tags.damage.gaps += 1;
                    self.losses += 1;
                    self.need_key = true;
                    self.waited += 1;
                    continue;
                }
            }
            if self.drop_rasl && !v.key {
                // decoding starts at this keyframe: its RASL pictures (8, 9) cannot be decoded; RADL (6, 7) can
                match first_vcl(&buf[at..], self.nal_len) {
                    Some(8 | 9) => {
                        buf.truncate(at);
                        self.waited += 1;
                        continue;
                    }
                    Some(6 | 7) => {}
                    _ => self.drop_rasl = false,
                }
            }
            let dts = self.line.place(h.time, self.step);
            let pts = if self.decode_times { dts } else { dts + v.cts as i64 };
            return Ok(Some(VideoFrame { pos: h.pos, dts: dts - self.t0, pts: pts - self.t0, key: v.key }));
        }
    }


    /// From `from`: the last keyframe at or before `target` (presentation time) and the first keyframe after it.
    #[allow(clippy::type_complexity)]
    fn scan<R: Read + Seek>(&mut self, r: &mut R, from: u64, target: i64) -> Result<(Option<(u64, i64)>, Option<(u64, i64)>)> {
        self.tags.restart(from);
        let (mut best, mut after) = (None, None);
        while let Some(h) = self.tags.next(r)? {
            if h.kind != 9 || h.filter {
                continue;
            }
            let (p, n) = self.tags.peek(r, &h)?;
            let Some(v) = video_head(&p[..n]).filter(|v| v.packet == VPacket::Frame && v.codec == self.codec && v.body < h.size) else { continue };
            let pts = h.time + v.cts as i64;
            if v.key {
                if pts <= target {
                    best = Some((h.pos, pts));
                } else if after.is_none() {
                    after = Some((h.pos, pts));
                }
            }
            // nothing later shows at or before the target (presentation times do not come before decoding times)
            if h.time > target && (best.is_some() || after.is_some() || from != self.first) {
                break;
            }
        }
        Ok((best, after))
    }

    /// Positions the track at the last keyframe at or before `t` (ms from `t0`; the first keyframe when there is
    /// none before); returns that keyframe's presentation time (ms from `t0`).
    pub fn seek<R: Read + Seek>(&mut self, r: &mut R, t: i64) -> Result<Option<i64>> {
        let target = self.t0 + t.max(0);
        let keep = self.tags.damage;
        let found = self.find_key(r, target);
        self.tags.damage = keep;
        let found = found?;
        if let Some((pos, _)) = found {
            self.tags.restart(pos);
            self.need_key = true;
            self.drop_rasl = false;
            self.line.reset();
        }
        Ok(found.map(|(_, pts)| pts - self.t0))
    }

    fn find_key<R: Read + Seek>(&mut self, r: &mut R, target: i64) -> Result<Option<(u64, i64)>> {
        if !self.index.is_empty() && !self.index_failed {
            // the index's entries at or before the target, latest first (by decoding time; a keyframe whose
            // presentation time is past the target steps back one more); the first entry when none is
            let mut k = self.index.partition_point(|e| e.0 <= target).max(1);
            loop {
                let (t, p) = self.index[k - 1];
                match key_near(&mut self.tags, r, p, self.codec)? {
                    Some((at, dts, pts)) if (dts - t).abs() <= 1 => {
                        if pts <= target || k == 1 {
                            return Ok(Some((at, pts)));
                        }
                        k -= 1;
                    }
                    _ => {
                        self.index_failed = true;
                        break;
                    }
                }
            }
        }
        let mut back = SEEK_BACK;
        loop {
            let index: &[(i64, u64)] = if self.index_failed { &[] } else { &self.index };
            let index = index.to_vec();
            let from = locate(&mut self.tags, r, self.first, self.len, &index, target - back)?;
            let (best, after) = self.scan(r, from, target)?;
            if best.is_some() {
                return Ok(best);
            }
            if from == self.first {
                return Ok(after);
            }
            back = back.saturating_mul(4);
        }
    }

    /// Back to the start of the file.
    pub fn rewind(&mut self) {
        self.tags.restart(self.first);
        self.need_key = true;
        self.drop_rasl = false;
        self.line.reset();
    }
}

/// The sound track: each tag's sound data with its time.
pub struct SoundTrack {
    tags: Tags,
    pub head: AHead,
    first: u64,
    len: u64,
    pub t0: i64,
    index: Vec<(i64, u64)>,
    line: Line,
    config: Vec<u8>,
    /// Times the data was broken (a resynchronisation, a cut), tags left out (another format, encrypted, empty,
    /// not parsing), AAC configurations that differ from the first one.
    pub losses: u64,
    pub left_out: u64,
    pub config_changes: u64,
    /// Data was lost before the packet last handed out.
    pub after_loss: bool,
}

impl SoundTrack {
    pub fn open(f: &Flv) -> SoundTrack {
        let a = f.audio.as_ref();
        SoundTrack {
            tags: Tags::new(f.first, f.len),
            head: a.map_or(AHead { format: 15, rate: 0, bits16: false, stereo: false, aac: None, body: 1 }, |a| a.head),
            first: f.first,
            len: f.len,
            t0: f.t0,
            index: f.index_entries().to_vec(),
            line: Line::default(),
            config: a.and_then(|a| a.config.clone()).unwrap_or_default(),
            losses: 0,
            left_out: 0,
            config_changes: 0,
            after_loss: false,
        }
    }

    pub fn damage(&self) -> Damage {
        self.tags.damage
    }

    /// The next tag's sound data (after its header) appended to `buf`; its time in ms from `t0`.
    pub fn next<R: Read + Seek>(&mut self, r: &mut R, buf: &mut Vec<u8>) -> Result<Option<i64>> {
        loop {
            let Some(h) = self.tags.next(r)? else { return Ok(None) };
            if std::mem::take(&mut self.tags.lost) {
                self.losses += 1;
                self.after_loss = true;
            }
            if h.kind != 8 {
                continue;
            }
            let (p, n) = self.tags.peek(r, &h)?;
            let a = match audio_head(&p[..n]) {
                Some(a) if !h.filter && a.format == self.head.format => a,
                _ => {
                    self.left_out += 1;
                    continue;
                }
            };
            if a.aac == Some(0) {
                let mut c = Vec::new();
                self.tags.read_data(r, &h, a.body, &mut c)?;
                if c != self.config {
                    self.config_changes += 1;
                }
                continue;
            }
            if a.body >= h.size || (a.aac.is_some() && a.aac != Some(1)) {
                self.left_out += 1;
                continue;
            }
            let at = buf.len();
            let got = self.tags.read_data(r, &h, a.body, buf)?;
            if got != (h.size - a.body) as usize {
                buf.truncate(at);
                self.after_loss = true;
                continue;
            }
            let t = self.line.place(h.time, 20);
            return Ok(Some(t - self.t0));
        }
    }

    /// Positions the track so that the next tag starts at or before `t` (ms from `t0`; the first one when `t`
    /// is before it), `back` tags earlier.
    pub fn seek<R: Read + Seek>(&mut self, r: &mut R, t: i64, back: u32) -> Result<()> {
        let target = self.t0 + t.max(0);
        let keep = self.tags.damage;
        let found = self.find(r, target, back);
        self.tags.damage = keep;
        let pos = found?;
        self.tags.restart(pos);
        self.line.reset();
        self.after_loss = false;
        Ok(())
    }

    fn find<R: Read + Seek>(&mut self, r: &mut R, target: i64, back: u32) -> Result<u64> {
        let mut margin = SEEK_BACK;
        loop {
            let index = self.index.clone();
            let from = locate(&mut self.tags, r, self.first, self.len, &index, target - margin)?;
            self.tags.restart(from);
            let mut seen: VecDeque<u64> = VecDeque::new();
            let mut after = None;
            while let Some(h) = self.tags.next(r)? {
                if h.kind != 8 || h.filter {
                    continue;
                }
                let (p, n) = self.tags.peek(r, &h)?;
                match audio_head(&p[..n]) {
                    Some(a) if a.format == self.head.format && a.aac != Some(0) && a.body < h.size => {}
                    _ => continue,
                }
                if h.time <= target {
                    seen.push_back(h.pos);
                    if seen.len() > back as usize + 1 {
                        seen.pop_front();
                    }
                } else {
                    after = Some(h.pos);
                    break;
                }
            }
            if !seen.is_empty() || from == self.first {
                return Ok(seen.front().copied().or(after).unwrap_or(self.first));
            }
            margin = margin.saturating_mul(4);
        }
    }

    pub fn rewind(&mut self) {
        self.tags.restart(self.first);
        self.line.reset();
        self.after_loss = false;
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Cursor;

    /// A tag: type, time, data; then its back-pointer.
    pub fn tag(kind: u8, time: i64, data: &[u8]) -> Vec<u8> {
        let mut t = vec![kind];
        t.extend(&(data.len() as u32).to_be_bytes()[1..]);
        t.extend(&(time as u32 & 0xFF_FFFF).to_be_bytes()[1..]);
        t.push((time as u32 >> 24) as u8);
        t.extend([0, 0, 0]);
        t.extend(data);
        t.extend((data.len() as u32 + 11).to_be_bytes());
        t
    }

    fn amf_str(s: &str) -> Vec<u8> {
        let mut v = vec![2];
        v.extend((s.len() as u16).to_be_bytes());
        v.extend(s.as_bytes());
        v
    }

    fn amf_num(x: f64) -> Vec<u8> {
        let mut v = vec![0];
        v.extend(x.to_be_bytes());
        v
    }

    fn prop(name: &str, v: &[u8]) -> Vec<u8> {
        let mut o = (name.len() as u16).to_be_bytes().to_vec();
        o.extend(name.as_bytes());
        o.extend(v);
        o
    }

    fn strict(v: &[f64]) -> Vec<u8> {
        let mut o = vec![10];
        o.extend((v.len() as u32).to_be_bytes());
        for &x in v {
            o.extend(amf_num(x));
        }
        o
    }

    /// onMetaData with a duration, a frame rate, a title and (optionally) a keyframes index.
    pub fn meta(duration: f64, keys: Option<(&[f64], &[f64])>) -> Vec<u8> {
        let mut d = amf_str("onMetaData");
        d.push(8);
        d.extend(4u32.to_be_bytes());
        d.extend(prop("duration", &amf_num(duration)));
        d.extend(prop("framerate", &amf_num(25.0)));
        d.extend(prop("title", &amf_str("Test Card")));
        if let Some((t, p)) = keys {
            let mut k = vec![3];
            k.extend(prop("times", &strict(t)));
            k.extend(prop("filepositions", &strict(p)));
            k.extend([0, 0, 9]);
            d.extend(prop("keyframes", &k));
        }
        d.extend([0, 0, 9]);
        d
    }

    /// An FLV file: AVC video at 25 frames a second (a keyframe every `gop` frames, a CTS of 40 ms), AAC sound
    /// tags between them, `frames` frames from time `start` (ms); with an index when asked.
    pub fn file(frames: usize, gop: usize, start: i64, index: bool) -> Vec<u8> {
        let body = |times: &[f64], pos: &[f64]| {
            let mut f = b"FLV\x01\x05\x00\x00\x00\x09\x00\x00\x00\x00".to_vec();
            f.extend(tag(18, 0, &meta(frames as f64 * 0.04, index.then_some((times, pos)))));
            let mut keys = (Vec::new(), Vec::new());
            f.extend(tag(9, start, &[0x17, 0, 0, 0, 0, 1, 0x64, 0, 0x1F, 0xFF, 0xE0, 0xE0]));
            f.extend(tag(8, start, &[0xAF, 0, 0x12, 0x10]));
            for k in 0..frames {
                let t = start + k as i64 * 40;
                let key = k % gop == 0;
                if key {
                    keys.0.push((t as f64) / 1000.0);
                    keys.1.push(f.len() as f64);
                }
                let mut d = vec![if key { 0x17 } else { 0x27 }, 1, 0, 0, 40];
                d.extend([0, 0, 0, 2, 0x65 + k as u8 % 3, k as u8]);
                d.extend(vec![0xAB; 30 + k % 7]);
                f.extend(tag(9, t, &d));
                f.extend(tag(8, t + 5, &[0xAF, 1, 0x21, k as u8, 0x77]));
            }
            (f, keys)
        };
        let (f, keys) = body(&[], &[]);
        if !index {
            return f;
        }
        // the index's positions move by the metadata's own growth: made twice
        let (_, k2) = body(&keys.0, &keys.1);
        let (g, _) = body(&k2.0, &k2.1);
        g
    }

    fn walk(d: &[u8]) -> (Vec<VideoFrame>, Damage) {
        let mut c = Cursor::new(d);
        let f = read(&mut c).unwrap();
        let mut v = VideoTrack::open(&f);
        let mut out = Vec::new();
        let mut buf = Vec::new();
        while let Some(x) = v.next(&mut c, &mut buf).unwrap() {
            out.push(x);
        }
        (out, v.damage())
    }

    #[test]
    fn tags_metadata_and_times_are_read() {
        let d = file(50, 10, 0, false);
        let f = read(&mut Cursor::new(&d)).unwrap();
        // the first sound at 5 ms comes before the first picture shown (decoded at 0, shown at 40): the file starts
        // there, as ffprobe counts it
        assert_eq!((f.version, f.flags, f.first, f.t0), (1, 5, 13, 5));
        assert!(f.meta.found && f.meta.duration == Some(2.0) && f.meta.framerate == Some(25.0));
        assert_eq!(f.meta.tags, vec![("TITLE".to_string(), "Test Card".to_string())]);
        let v = f.video.as_ref().unwrap();
        assert_eq!((v.codec, v.config.as_deref()), (VCodec::Id(7), Some(&[1u8, 0x64, 0, 0x1F, 0xFF, 0xE0, 0xE0][..])));
        let a = f.audio.as_ref().unwrap();
        assert_eq!((a.head.format, a.config.as_deref()), (10, Some(&[0x12u8, 0x10][..])));
        assert_eq!((f.last_video, f.last_audio), (Some(49 * 40 + 40), Some(49 * 40 + 5)));
        // the last picture shows at 2.0 s (1.995 from the start) for a frame
        assert!((f.duration() - 2.035).abs() < 1e-9, "{}", f.duration());
        assert_eq!(f.index, Index::None);
        let (frames, dmg) = walk(&d);
        assert_eq!(frames.len(), 50);
        assert_eq!(frames[3], VideoFrame { pos: frames[3].pos, dts: 115, pts: 155, key: false });
        assert!(frames.iter().step_by(10).all(|x| x.key) && !dmg.any());
        // sound: 50 raw frames, the configuration left out
        let mut c = Cursor::new(&d);
        let mut s = SoundTrack::open(&f);
        let mut buf = Vec::new();
        let mut times = Vec::new();
        while let Some(t) = s.next(&mut c, &mut buf).unwrap() {
            times.push(t);
        }
        assert_eq!((times.len(), times[1], buf.len()), (50, 40, 150));
    }

    #[test]
    fn a_live_recording_starts_at_its_first_sound_or_picture() {
        let d = file(30, 10, 123_456, false);
        let f = read(&mut Cursor::new(&d)).unwrap();
        assert_eq!(f.t0, 123_461);
        let (frames, _) = walk(&d);
        assert_eq!((frames[0].pts, frames[29].dts), (35, 29 * 40 - 5));
        // cut inside the last video tag (the last sound tag, 20 octets, and 10 more): what is there plays, the
        // cut said
        let cut = &d[..d.len() - 30];
        let (frames, dmg) = walk(cut);
        assert_eq!(frames.len(), 29);
        assert!(dmg.cut > 0 && dmg.describe().contains("cut short"), "{dmg:?}");
        // and said at open, from the look at the end
        assert!(read(&mut Cursor::new(cut)).unwrap().note().contains("cut short"));
    }

    #[test]
    fn seeks_land_on_the_keyframe_at_or_before_with_and_without_the_index() {
        for index in [true, false] {
            let d = file(250, 25, 0, index);
            let mut c = Cursor::new(&d);
            let f = read(&mut c).unwrap();
            assert_eq!(matches!(f.index, Index::Keyframes(_)), index, "{:?}", f.index);
            let mut v = VideoTrack::open(&f);
            let mut buf = Vec::new();
            // keyframes every second (pts 35, 1035, ... from the start at 5 ms)
            for (t, want) in [(0, 35), (34, 35), (1034, 35), (1035, 1035), (5500, 5035), (9999, 9035), (60_000, 9035)] {
                let got = v.seek(&mut c, t).unwrap();
                assert_eq!(got, Some(want), "index {index}: seek {t}");
                let x = v.next(&mut c, &mut buf).unwrap().unwrap();
                assert!(x.key && x.pts == want, "index {index}: {x:?}");
            }
            assert!(!v.index_failed && !v.damage().any());
            // the sound lands at or before the time
            let mut s = SoundTrack::open(&f);
            s.seek(&mut c, 5000, 2).unwrap();
            let t = s.next(&mut c, &mut buf).unwrap().unwrap();
            assert!((4880..=5000).contains(&t), "sound {t}");
        }
    }

    #[test]
    fn an_index_that_does_not_match_is_rejected() {
        let mut d = file(100, 25, 0, true);
        let f = read(&mut Cursor::new(&d)).unwrap();
        let Index::Keyframes(ix) = f.index.clone() else { panic!("{:?}", f.index) };
        // the middle entry's tag made an inter frame: the check fails, seeking scans
        let mid = ix[ix.len() / 2].1 as usize;
        d[mid + 11] = 0x27;
        let mut c = Cursor::new(&d);
        let f = read(&mut c).unwrap();
        assert!(matches!(&f.index, Index::Rejected(w) if w.contains("entry 2")), "{:?}", f.index);
        assert!(f.note().contains("keyframes index does not match"));
        let mut v = VideoTrack::open(&f);
        assert_eq!(v.seek(&mut c, 2100).unwrap(), Some(1035));
    }

    #[test]
    fn damage_is_resynchronised_counted_and_said() {
        let d = file(40, 10, 0, false);
        let (whole, _) = walk(&d);
        let tag_at = {
            // a tag boundary near the middle: after a back-pointer
            let f = read(&mut Cursor::new(&d)).unwrap();
            let mut t = Tags::new(f.first, f.len);
            let mut c = Cursor::new(&d);
            let mut p = 0;
            while let Some(h) = t.next(&mut c).unwrap() {
                // an inter frame's tag past the middle
                if h.pos as usize > d.len() / 2 && h.kind == 9 && d[h.pos as usize + 11] == 0x27 {
                    p = h.pos as usize;
                    break;
                }
            }
            p
        };
        // junk between two tags: skipped and counted; after it, pictures from the next keyframe on (whatever
        // was lost cannot be told), each the same as in the whole file
        let mut j = d.clone();
        j.splice(tag_at..tag_at, vec![0x5Au8; 777]);
        let (frames, dmg) = walk(&j);
        assert_eq!((dmg.resyncs, dmg.skipped), (1, 777), "{dmg:?}");
        let pts = |v: &[VideoFrame]| v.iter().map(|x| (x.pts, x.key)).collect::<Vec<_>>();
        assert!(frames.len() < whole.len() && pts(&frames).iter().all(|x| pts(&whole).contains(x)), "{} of {}", frames.len(), whole.len());
        // a wrong back-pointer: the tag kept
        let mut b = d.clone();
        let size = u24(&b[tag_at + 1..tag_at + 4]) as usize;
        b[tag_at + 11 + size + 3] ^= 0x40;
        let (frames, dmg) = walk(&b);
        assert_eq!((dmg.bad_back, frames.len()), (1, whole.len()), "{dmg:?}");
        // a wrong DataSize: put right from the next tag's back-pointer
        let mut s = d.clone();
        s[tag_at + 3] = s[tag_at + 3].wrapping_add(9);
        let (frames, dmg) = walk(&s);
        assert_eq!((dmg.sizes_fixed, frames.len()), (1, whole.len()), "{dmg:?}");
        assert_eq!(frames, whole);
        // a header made unreadable: skipped, then up to the next keyframe
        let mut h = d.clone();
        h[tag_at + 8] = 7;
        let (frames, dmg) = walk(&h);
        assert!(dmg.resyncs == 1 && frames.len() < whole.len(), "{dmg:?}");
        assert!(dmg.describe().contains("loss of sync"));
        // the header's DataOffset wrong: taken for 9
        let mut o = d.clone();
        o[8] = 200;
        assert_eq!(walk(&o).0.len(), whole.len());
    }

    #[test]
    fn amf0_values_parse_and_broken_ones_are_refused() {
        let (name, v) = script(&meta(12.5, Some((&[0.0, 2.0], &[100.0, 900.0])))).unwrap();
        assert_eq!(name, "onMetaData");
        let m = Meta::from(&v);
        assert_eq!(m.keyframes, Some((vec![0.0, 2.0], vec![100.0, 900.0])));
        assert_eq!(m.duration, Some(12.5));
        // a strict array claiming more values than there are octets, a nest too deep, an end marker alone
        let mut bad = amf_str("onMetaData");
        bad.extend([10, 0xFF, 0xFF, 0xFF, 0xFF, 0]);
        assert!(script(&bad).unwrap_err().contains("strict array"));
        let mut deep = amf_str("x");
        for _ in 0..40 {
            deep.extend([3, 0, 1, b'a']);
        }
        assert!(script(&deep).unwrap_err().contains("deeply"));
        assert!(script(&[9]).is_err());
        // dates, nulls, long strings and booleans
        let mut d = amf_str("onCuePoint");
        d.push(3);
        d.extend(prop("d", &[11, 0x41, 0x70, 0, 0, 0, 0, 0, 0, 0, 0]));
        d.extend(prop("n", &[5]));
        d.extend(prop("s", &[12, 0, 0, 0, 2, b'o', b'k']));
        d.extend(prop("b", &[1, 1]));
        d.extend([0, 0, 9]);
        let (_, v) = script(&d).unwrap();
        assert_eq!(v.get("s"), Some(&Amf::Str("ok".into())));
        assert_eq!(v.get("b"), Some(&Amf::Bool(true)));
        assert_eq!(v.get("n"), Some(&Amf::Null));
    }

    #[test]
    fn video_and_sound_headers_and_refusals() {
        let h = video_head(&[0x91, b'h', b'v', b'c', b'1', 0, 0, 0x43]).unwrap();
        assert_eq!((h.codec.codec(), h.key, h.packet, h.cts, h.body), (Some(Codec::Hevc), true, VPacket::Frame, 67, 8));
        let h = video_head(&[0xA1, b'v', b'p', b'0', b'9', 0x82]).unwrap();
        assert_eq!((h.codec.codec(), h.key, h.packet, h.body), (Some(Codec::Vp9), false, VPacket::Frame, 5));
        let h = video_head(&[0xD4, b'a', b'v', b'0', b'1']).unwrap();
        assert_eq!(h.packet, VPacket::Other(4));
        let h = video_head(&[0x27, 1, 0xFF, 0xFF, 0xFE]).unwrap();
        assert_eq!((h.cts, h.key), (-2, false));
        assert!(video_head(&[0x17, 1]).is_none());
        for (id, word) in [(2u8, "Sorenson H.263"), (3, "Screen Video"), (4, "VP6"), (5, "alpha"), (6, "Screen Video 2")] {
            assert!(VCodec::Id(id).refusal().unwrap().contains(word), "{id}");
        }
        assert!(VCodec::FourCc(*b"avc3").refusal().unwrap().contains("avc3"));
        for (f, word) in [(1u8, "ADPCM"), (4, "Nellymoser"), (5, "Nellymoser"), (6, "Nellymoser"), (7, "A-law"), (8, "mu-law"), (11, "Speex"), (9, "reserved"), (15, "device")] {
            assert!(sound_refusal(f).unwrap().contains(word), "{f}");
        }
        assert!([0u8, 2, 3, 10, 14].iter().all(|&f| sound_refusal(f).is_none()));
        let a = audio_head(&[0xAF, 1]).unwrap();
        assert_eq!((a.format, a.rate, a.bits16, a.stereo, a.aac, a.body), (10, 3, true, true, Some(1), 2));
        assert!(!sniff(b"FLV\x00") && sniff(b"FLV\x01") && !sniff(b"FL"));
        assert!(read(&mut Cursor::new(b"FLV".to_vec())).is_err());
    }

    #[test]
    fn a_lost_h264_reference_picture_is_found_by_its_frame_number() {
        let d = include_bytes!("../fixtures/b64.flv").to_vec();
        let (whole, dmg) = walk(&d);
        assert_eq!((whole.len(), dmg.gaps), (30, 0));
        // inter frames' tags, by whether their first slice is a reference picture
        let f = read(&mut Cursor::new(&d)).unwrap();
        let mut t = Tags::new(f.first, f.len);
        let mut c = Cursor::new(&d);
        let (mut reference, mut other) = (Vec::new(), Vec::new());
        while let Some(h) = t.next(&mut c).unwrap() {
            let p = h.pos as usize + 11;
            if h.kind != 9 || d[p] != 0x27 || d[p + 1] != 1 {
                continue;
            }
            let mut i = p + 5;
            while i + 4 < p + h.size as usize {
                let n = u32_at(&d[i..]) as usize;
                let b = d[i + 4];
                if matches!(b & 0x1F, 1 | 5) {
                    if b & 0x60 != 0 { reference.push(h) } else { other.push(h) }
                    break;
                }
                i += 4 + n;
            }
        }
        let cut = |h: &Head| {
            let mut x = d.clone();
            x.drain(h.pos as usize..h.pos as usize + 11 + h.size as usize + 4);
            x
        };
        // a reference picture taken out (tag and back-pointer: the file is still valid): found, counted and said,
        // and nothing more is handed out until the next keyframe
        let h = reference[reference.len() / 2];
        let (frames, dmg) = walk(&cut(&h));
        assert_eq!(dmg.gaps, 1, "{dmg:?}");
        assert!(dmg.describe().contains("frame numbers"));
        assert!(frames.len() + 1 < whole.len(), "{} of {}", frames.len(), whole.len());
        assert!(frames.iter().all(|x| whole.iter().any(|w| (w.pts, w.key) == (x.pts, x.key))));
        // control: a picture that is not a reference leaves no gap
        if let Some(h) = other.first() {
            assert_eq!(walk(&cut(h)).1.gaps, 0);
        }
        println!("{} reference and {} other inter pictures", reference.len(), other.len());
    }
}