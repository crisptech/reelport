//! Matroska and WebM reader (IETF RFC 9559), as far as playing a file needs: the EBML header, the Segment, its
//! SeekHead, Info (timestamp scale, duration), Tracks (every track's codec ID, private data and the video and
//! audio fields, kept for the decoders and for later stages), Cues for seeking, and the Clusters with their
//! SimpleBlocks and BlockGroups in all four lacing modes. Files without Cues are seeked by scanning the
//! Clusters' element headers from the nearest keyframe seen so far.
//!
//! Clusters are read as playback reaches them (a two-hour film is not indexed at open): `Walker` hands out the
//! frames of one track in file order (decoding order) with their presentation times and byte ranges.
//!
//! The EBML coding (variable-size integers for element IDs and data sizes, unknown sizes) is as RFC 9559 uses
//! it; the EBML header's element IDs are the ones every Matroska file starts with. Hostile input is refused
//! with an error: data sizes beyond the parent or the file, IDs or sizes longer than the header allows,
//! unknown sizes outside the Segment and Clusters, nesting deeper than MAX_DEPTH, more than MAX_TRACKS tracks,
//! and header elements larger than MAX_HEADER bytes. Portable: no Windows types; no panics on bad input.

use std::io::{Read, Seek, SeekFrom};

pub type Result<T> = std::result::Result<T, String>;

/// The largest header element (SeekHead, Info, Tracks, Cues) read into memory.
const MAX_HEADER: u64 = 64 << 20;
/// Master elements nested deeper than this (below the Segment) are refused.
const MAX_DEPTH: u32 = 8;
const MAX_TRACKS: usize = 128;
/// Elements before the Segment (after the EBML header) that are skipped before giving up.
const MAX_PREAMBLE: usize = 64;

/// Element IDs, RFC 9559 section 5 (the EBML header's as Matroska files carry them).
pub mod id {
    pub const EBML: u32 = 0x1A45_DFA3;
    pub const EBML_MAX_ID_LENGTH: u32 = 0x42F2;
    pub const EBML_MAX_SIZE_LENGTH: u32 = 0x42F3;
    pub const DOC_TYPE: u32 = 0x4282;
    pub const DOC_TYPE_READ_VERSION: u32 = 0x4285;
    pub const SEGMENT: u32 = 0x1853_8067;
    pub const SEEK_HEAD: u32 = 0x114D_9B74;
    pub const SEEK: u32 = 0x4DBB;
    pub const SEEK_ID: u32 = 0x53AB;
    pub const SEEK_POSITION: u32 = 0x53AC;
    pub const INFO: u32 = 0x1549_A966;
    pub const TIMESTAMP_SCALE: u32 = 0x2A_D7B1;
    pub const DURATION: u32 = 0x4489;
    pub const TRACKS: u32 = 0x1654_AE6B;
    pub const TRACK_ENTRY: u32 = 0xAE;
    pub const TRACK_NUMBER: u32 = 0xD7;
    pub const TRACK_TYPE: u32 = 0x83;
    pub const FLAG_ENABLED: u32 = 0xB9;
    pub const FLAG_DEFAULT: u32 = 0x88;
    pub const FLAG_FORCED: u32 = 0x55AA;
    pub const FLAG_LACING: u32 = 0x9C;
    pub const DEFAULT_DURATION: u32 = 0x23_E383;
    pub const TRACK_TIMESTAMP_SCALE: u32 = 0x23_314F;
    pub const LANGUAGE: u32 = 0x22_B59C;
    pub const CODEC_ID: u32 = 0x86;
    pub const CODEC_PRIVATE: u32 = 0x63A2;
    pub const CODEC_DELAY: u32 = 0x56AA;
    pub const SEEK_PRE_ROLL: u32 = 0x56BB;
    pub const CONTENT_ENCODINGS: u32 = 0x6D80;
    pub const VIDEO: u32 = 0xE0;
    pub const PIXEL_WIDTH: u32 = 0xB0;
    pub const PIXEL_HEIGHT: u32 = 0xBA;
    pub const FLAG_INTERLACED: u32 = 0x9A;
    pub const PIXEL_CROP_BOTTOM: u32 = 0x54AA;
    pub const PIXEL_CROP_TOP: u32 = 0x54BB;
    pub const PIXEL_CROP_LEFT: u32 = 0x54CC;
    pub const PIXEL_CROP_RIGHT: u32 = 0x54DD;
    pub const DISPLAY_WIDTH: u32 = 0x54B0;
    pub const DISPLAY_HEIGHT: u32 = 0x54BA;
    pub const DISPLAY_UNIT: u32 = 0x54B2;
    pub const COLOUR: u32 = 0x55B0;
    pub const MATRIX_COEFFICIENTS: u32 = 0x55B1;
    pub const BITS_PER_CHANNEL: u32 = 0x55B2;
    pub const RANGE: u32 = 0x55B9;
    pub const TRANSFER_CHARACTERISTICS: u32 = 0x55BA;
    pub const PROJECTION: u32 = 0x7670;
    pub const PROJECTION_TYPE: u32 = 0x7671;
    pub const PROJECTION_POSE_ROLL: u32 = 0x7675;
    pub const AUDIO: u32 = 0xE1;
    pub const SAMPLING_FREQUENCY: u32 = 0xB5;
    pub const CHANNELS: u32 = 0x9F;
    pub const BIT_DEPTH: u32 = 0x6264;
    pub const CLUSTER: u32 = 0x1F43_B675;
    pub const TIMESTAMP: u32 = 0xE7;
    pub const SIMPLE_BLOCK: u32 = 0xA3;
    pub const BLOCK_GROUP: u32 = 0xA0;
    pub const BLOCK: u32 = 0xA1;
    pub const BLOCK_DURATION: u32 = 0x9B;
    pub const REFERENCE_BLOCK: u32 = 0xFB;
    pub const DISCARD_PADDING: u32 = 0x75A2;
    pub const CUES: u32 = 0x1C53_BB6B;
    pub const CUE_POINT: u32 = 0xBB;
    pub const CUE_TIME: u32 = 0xB3;
    pub const CUE_TRACK_POSITIONS: u32 = 0xB7;
    pub const CUE_TRACK: u32 = 0xF7;
    pub const CUE_CLUSTER_POSITION: u32 = 0xF1;
    pub const CUE_RELATIVE_POSITION: u32 = 0xF0;
    pub const TITLE: u32 = 0x7BA9;
    pub const TRACK_UID: u32 = 0x73C5;
    pub const NAME: u32 = 0x536E;
    pub const LANGUAGE_BCP47: u32 = 0x22_B59D;
    pub const TAGS: u32 = 0x1254_C367;
    pub const TAG: u32 = 0x7373;
    pub const TARGETS: u32 = 0x63C0;
    pub const TAG_TRACK_UID: u32 = 0x63C5;
    pub const TAG_EDITION_UID: u32 = 0x63C9;
    pub const TAG_CHAPTER_UID: u32 = 0x63C4;
    pub const TAG_ATTACHMENT_UID: u32 = 0x63C6;
    pub const SIMPLE_TAG: u32 = 0x67C8;
    pub const TAG_NAME: u32 = 0x45A3;
    pub const TAG_STRING: u32 = 0x4487;
    pub const CHAPTERS: u32 = 0x1043_A770;
    pub const EDITION_ENTRY: u32 = 0x45B9;
    pub const EDITION_FLAG_DEFAULT: u32 = 0x45DB;
    pub const CHAPTER_ATOM: u32 = 0xB6;
    pub const CHAPTER_TIME_START: u32 = 0x91;
    pub const CHAPTER_TIME_END: u32 = 0x92;
    pub const CHAPTER_FLAG_HIDDEN: u32 = 0x98;
    pub const CHAPTER_FLAG_ENABLED: u32 = 0x4598;
    pub const CHAPTER_DISPLAY: u32 = 0x80;
    pub const CHAP_STRING: u32 = 0x85;
    pub const ATTACHMENTS: u32 = 0x1941_A469;
}

/// Elements that may appear at the Segment's top level: one of them ends a Cluster of unknown size.
const TOP_LEVEL: [u32; 9] = [id::SEEK_HEAD, id::INFO, id::TRACKS, id::CLUSTER, id::CUES, id::TAGS, id::CHAPTERS, id::ATTACHMENTS, id::EBML];

// ---- EBML coding -----------------------------------------------------------------------------------------------
/// Length in octets of the variable-size integer whose first octet is `b` (the leading zero bits + 1).
fn vint_len(b: u8) -> Option<usize> {
    if b == 0 {
        None
    } else {
        Some(b.leading_zeros() as usize + 1)
    }
}

/// An element ID at the start of `d`: (ID with its marker bits, length).
fn read_id(d: &[u8], max_len: usize) -> Result<(u32, usize)> {
    let b = *d.first().ok_or("damaged file: an element ID is cut off")?;
    let n = vint_len(b).filter(|&n| n <= max_len).ok_or_else(|| format!("damaged file: an element ID starts with {b:#04x} (IDs are at most {max_len} octets)"))?;
    let bytes = d.get(..n).ok_or("damaged file: an element ID is cut off")?;
    Ok((bytes.iter().fold(0u32, |v, &x| v << 8 | x as u32), n))
}

/// A data size at the start of `d`: (size, or None for the unknown size, length).
fn read_size(d: &[u8], max_len: usize) -> Result<(Option<u64>, usize)> {
    let b = *d.first().ok_or("damaged file: an element size is cut off")?;
    let n = vint_len(b).filter(|&n| n <= max_len).ok_or_else(|| format!("damaged file: an element size starts with {b:#04x} (sizes are at most {max_len} octets)"))?;
    let bytes = d.get(..n).ok_or("damaged file: an element size is cut off")?;
    let mask = if n == 8 { 0 } else { 0xFFu8 >> n };
    let mut v = (bytes[0] & mask) as u64;
    let mut all_ones = bytes[0] & mask == mask;
    for &x in &bytes[1..] {
        v = v << 8 | x as u64;
        all_ones &= x == 0xFF;
    }
    Ok((if all_ones { None } else { Some(v) }, n))
}

/// An unsigned variable-size integer (a block's track number, a lace size): (value, length).
fn read_vint(d: &[u8]) -> Result<(u64, usize)> {
    match read_size(d, 8)? {
        (Some(v), n) => Ok((v, n)),
        (None, n) => Ok(((1u64 << (7 * n)) - 1, n)),
    }
}

fn uint(d: &[u8]) -> Result<u64> {
    if d.len() > 8 {
        return Err(format!("damaged file: an unsigned integer of {} octets", d.len()));
    }
    Ok(d.iter().fold(0u64, |v, &x| v << 8 | x as u64))
}

#[cfg(test)]
fn sint(d: &[u8]) -> Result<i64> {
    if d.len() > 8 {
        return Err(format!("damaged file: a signed integer of {} octets", d.len()));
    }
    if d.is_empty() {
        return Ok(0);
    }
    let v = d.iter().fold(0u64, |v, &x| v << 8 | x as u64);
    let shift = 64 - 8 * d.len() as u32;
    Ok(((v << shift) as i64) >> shift)
}

fn float(d: &[u8]) -> Result<f64> {
    match d.len() {
        0 => Ok(0.0),
        4 => Ok(f32::from_be_bytes(d.try_into().unwrap()) as f64),
        8 => Ok(f64::from_be_bytes(d.try_into().unwrap())),
        n => Err(format!("damaged file: a float of {n} octets")),
    }
}

fn string(d: &[u8]) -> String {
    let end = d.iter().position(|&b| b == 0).unwrap_or(d.len());
    String::from_utf8_lossy(&d[..end]).into_owned()
}

/// The children of a master element held in memory: (ID, data). Unknown sizes are refused here (only the
/// Segment and Clusters, which are never read whole, may have them).
fn children(d: &[u8], max_id: usize, max_size: usize) -> Result<Vec<(u32, &[u8])>> {
    let mut out = Vec::new();
    let mut p = 0;
    while p < d.len() {
        let (i, n) = read_id(&d[p..], max_id)?;
        let (size, m) = read_size(&d[p + n..], max_size)?;
        let size = size.ok_or_else(|| format!("damaged file: element {i:#x} has an unknown size where that is not allowed"))?;
        let start = p + n + m;
        if size > (d.len() - start) as u64 {
            return Err(format!("damaged file: element {i:#x} claims {size} octets, {} are left in its parent", d.len() - start));
        }
        out.push((i, &d[start..start + size as usize]));
        p = start + size as usize;
    }
    Ok(out)
}

// ---- the file --------------------------------------------------------------------------------------------------
/// An element header read from the file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Head {
    pub id: u32,
    /// File offset of the element ID.
    pub pos: u64,
    /// File offset of the element data.
    pub data: u64,
    /// None: unknown size (runs to the end of its parent).
    pub size: Option<u64>,
}

impl Head {
    fn end(&self, parent_end: u64) -> u64 {
        self.size.map_or(parent_end, |s| self.data + s)
    }
}

/// Positioned reads with a small window kept for the next element header (the octets after a frame).
struct Io<'a, R> {
    r: &'a mut R,
    len: u64,
    win_pos: u64,
    win: Vec<u8>,
}

const WINDOW: usize = 64;

impl<'a, R: Read + Seek> Io<'a, R> {
    fn new(r: &'a mut R, len: u64, win: (u64, Vec<u8>)) -> Self {
        Io { r, len, win_pos: win.0, win: win.1 }
    }

    fn read_at(&mut self, pos: u64, buf: &mut [u8]) -> Result<usize> {
        self.r.seek(SeekFrom::Start(pos)).map_err(|e| format!("can't read the file: {e}"))?;
        let mut got = 0;
        while got < buf.len() {
            match self.r.read(&mut buf[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(format!("can't read the file: {e}")),
            }
        }
        Ok(got)
    }

    /// Up to `n` (at most WINDOW) octets at `pos`, fewer at the end of the file.
    fn peek(&mut self, pos: u64, n: usize) -> Result<&[u8]> {
        let n = n.min(WINDOW);
        let have = pos >= self.win_pos && pos + n as u64 <= self.win_pos + self.win.len() as u64;
        if !have {
            let mut w = vec![0u8; WINDOW];
            let got = self.read_at(pos, &mut w)?;
            w.truncate(got);
            self.win_pos = pos;
            self.win = w;
        }
        let at = (pos - self.win_pos) as usize;
        Ok(&self.win[at..(at + n).min(self.win.len())])
    }

    /// Reads `size` octets at `pos` into `buf`, keeping the octets that follow for the next header.
    fn read_into(&mut self, pos: u64, size: usize, buf: &mut Vec<u8>) -> Result<()> {
        let start = buf.len();
        let tail = (WINDOW as u64).min(self.len.saturating_sub(pos + size as u64)) as usize;
        buf.resize(start + size + tail, 0);
        let got = self.read_at(pos, &mut buf[start..])?;
        if got < size {
            buf.truncate(start);
            return Err("damaged file: a frame is cut off".into());
        }
        self.win_pos = pos + size as u64;
        self.win = buf[start + size..start + got].to_vec();
        buf.truncate(start + size);
        Ok(())
    }

    /// The element header at `pos`, inside a parent that ends at `limit`.
    fn head(&mut self, pos: u64, limit: u64, max_id: usize, max_size: usize) -> Result<Head> {
        let d = self.peek(pos, 12)?.to_vec();
        let (i, n) = read_id(&d, max_id)?;
        let (size, m) = read_size(d.get(n..).unwrap_or(&[]), max_size)?;
        let data = pos + (n + m) as u64;
        if data > limit {
            return Err(format!("damaged file: the header of element {i:#x} at {pos} runs past its parent"));
        }
        if let Some(s) = size {
            if s > limit - data {
                return Err(format!("damaged file: element {i:#x} at {pos} claims {s} octets, {} are left", limit - data));
            }
        }
        Ok(Head { id: i, pos, data, size })
    }

    fn body(&mut self, h: &Head, what: &str) -> Result<Vec<u8>> {
        let size = h.size.ok_or_else(|| format!("damaged file: the {what} element has an unknown size"))?;
        if size > MAX_HEADER {
            return Err(format!("the {what} element is {size} octets, more than {MAX_HEADER} are not read"));
        }
        let mut d = vec![0u8; size as usize];
        if self.read_at(h.data, &mut d)? != d.len() {
            return Err(format!("damaged file: the {what} element is cut off"));
        }
        Ok(d)
    }
}

// ---- what the headers say --------------------------------------------------------------------------------------
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VideoInfo {
    pub width: u32,
    pub height: u32,
    pub interlaced: u64,
    /// (top, bottom, left, right) pixels cropped from the decoded picture.
    pub crop: (u32, u32, u32, u32),
    /// Colour: MatrixCoefficients, Range (0 unspecified, 1 broadcast, 2 full), TransferCharacteristics,
    /// BitsPerChannel; None when the file does not say.
    pub matrix: Option<u8>,
    pub range: Option<u8>,
    pub transfer: Option<u8>,
    pub bits: Option<u8>,
    /// How far the picture is turned for showing, counter-clockwise degrees (0, 90, 180, -90): the
    /// Projection's ProjectionPoseRoll for a rectangular projection (RFC 9559 5.1.4.1.32.6).
    pub rotation: i32,
    /// DisplayWidth, DisplayHeight (0 when absent) and DisplayUnit.
    pub display: (u64, u64, u64),
}

impl VideoInfo {
    /// The sample aspect ratio the track's display size gives its pictures (RFC 9559 5.1.4.1.28.12 to 14: the
    /// display size applies to the picture after PixelCrop; with DisplayUnit 0 a missing DisplayWidth or
    /// DisplayHeight is the cropped size's, so a track without either has square pixels). None when it gives
    /// none (no pixel size, or another unit with a side missing).
    pub fn sar(&self) -> Option<crate::shape::Sar> {
        let (top, bottom, left, right) = self.crop;
        let w = self.width.saturating_sub(left.saturating_add(right));
        let h = self.height.saturating_sub(top.saturating_add(bottom));
        let (mut dw, mut dh, unit) = self.display;
        if unit == 0 {
            dw = if dw == 0 { w as u64 } else { dw };
            dh = if dh == 0 { h as u64 } else { dh };
        }
        crate::shape::sar_of_display(w, h, dw, dh)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AudioInfo {
    pub rate: f64,
    pub channels: u64,
    pub bit_depth: Option<u64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TrackEntry {
    pub number: u64,
    /// 1 video, 2 audio, 17 subtitle, ...
    pub kind: u64,
    pub codec_id: String,
    pub private: Vec<u8>,
    /// Nanoseconds per frame, when the file says.
    pub default_duration: Option<u64>,
    pub track_scale: f64,
    pub enabled: bool,
    pub default: bool,
    /// FlagForced: shown even when subtitles are off (a film's foreign-language lines).
    pub forced: bool,
    pub lacing: bool,
    pub language: String,
    /// The track's name (Name; empty without one) and TrackUID (0 without one).
    pub name: String,
    pub uid: u64,
    pub codec_delay: u64,
    pub seek_pre_roll: u64,
    /// The track's data is compressed or encrypted (ContentEncodings): not played.
    pub encoded: bool,
    pub video: Option<VideoInfo>,
    pub audio: Option<AudioInfo>,
}

impl Default for TrackEntry {
    fn default() -> Self {
        TrackEntry {
            number: 0,
            kind: 0,
            codec_id: String::new(),
            private: Vec::new(),
            default_duration: None,
            track_scale: 1.0,
            enabled: true,
            default: true,
            forced: false,
            lacing: true,
            language: "eng".into(),
            name: String::new(),
            uid: 0,
            codec_delay: 0,
            seek_pre_roll: 0,
            encoded: false,
            video: None,
            audio: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cue {
    /// Segment ticks.
    pub time: u64,
    pub track: u64,
    /// File offset of the Cluster.
    pub cluster: u64,
    /// Offset of the block inside the Cluster's data, when the file says.
    pub relative: Option<u64>,
}

#[derive(Clone, Debug, Default)]
pub struct Matroska {
    pub doc_type: String,
    /// Nanoseconds per Segment tick.
    pub timestamp_scale: u64,
    /// Seconds, when the file says.
    pub duration: Option<f64>,
    pub tracks: Vec<TrackEntry>,
    /// Sorted by time.
    pub cues: Vec<Cue>,
    /// File offset of the Segment's data (Segment Positions count from here) and of its end.
    pub segment: u64,
    pub segment_end: u64,
    /// File offset of the first Cluster.
    pub first_cluster: Option<u64>,
    pub file_len: u64,
    /// The segment's title (Info's Title; empty without one).
    pub title: String,
    /// Tags that apply to the whole segment (a Tag whose Targets name no track, edition, chapter or
    /// attachment): (TagName upper-cased, TagString).
    pub tags: Vec<(String, String)>,
    /// The chapters of the default edition (the first when none is marked), hidden and disabled ones left out.
    pub chapters: Vec<crate::media::Chapter>,
    /// Where the file starts on the Segment's clock (nanoseconds): the earliest presentation time of its video and
    /// sound tracks (what ffprobe calls the start time). Frame and cue times, the length and the chapters are
    /// counted from it.
    pub start: i64,
    /// Read from a pipe as it is written (`read_live`): the Segment ends where the data does, and only what comes
    /// before the first Cluster is read.
    pub live: bool,
    max_id: usize,
    max_size: usize,
}

impl Matroska {
    pub fn track(&self, number: u64) -> Option<&TrackEntry> {
        self.tracks.iter().find(|t| t.number == number)
    }

    /// The first enabled video track.
    pub fn video_track(&self) -> Option<&TrackEntry> {
        self.tracks.iter().find(|t| t.kind == 1 && t.enabled)
    }

    /// The enabled sound tracks, in file order.
    pub fn sound_tracks(&self) -> impl Iterator<Item = &TrackEntry> {
        self.tracks.iter().filter(|t| t.kind == 2 && t.enabled)
    }

    pub fn seconds(&self, ns: i64) -> f64 {
        ns as f64 / 1e9
    }

    /// A cue point's time in nanoseconds from the file's start.
    pub fn cue_ns(&self, c: &Cue) -> i64 {
        (c.time as f64 * self.timestamp_scale as f64) as i64 - self.start
    }
}

/// Reads the headers of a Matroska or WebM file: everything up to the first Cluster, and the Cues wherever the
/// SeekHead says they are. Times are counted from the file's start (`Matroska::start`).
pub fn read<R: Read + Seek>(r: &mut R) -> Result<Matroska> {
    let mut m = read_headers(r, false)?;
    m.start = first_time(r, &m);
    if m.start != 0 {
        let s = m.start as f64 / 1e9;
        m.duration = m.duration.map(|d| (d - s).max(0.0));
        m.chapters = crate::media::Chapter::count_from(std::mem::take(&mut m.chapters), s);
    }
    Ok(m)
}

/// Reads the headers of Matroska written into a pipe as it is read (FFmpeg's output: a Segment of unknown size,
/// the headers before the first Cluster, no Cues): `r` goes forward only, but for a few octets back, and its
/// length is unknown (any large number). Frame times are counted from `start` (nanoseconds on the stream's
/// clock); the Clusters end where the data ends.
pub fn read_live<R: Read + Seek>(r: &mut R, start: i64) -> Result<Matroska> {
    let mut m = read_headers(r, true)?;
    m.live = true;
    m.start = start;
    m.cues.clear();
    Ok(m)
}

/// Frames looked at for each track's first presentation time, and how far into the Clusters (octets).
const FIRST_FRAMES: usize = 16;
const FIRST_SPAN: u64 = 8 << 20;

/// The file's start on its own clock (nanoseconds): the earliest presentation time among the first frames of each
/// video and sound track (what ffprobe calls the start time). 0 when none is found near the first Cluster.
fn first_time<R: Read + Seek>(r: &mut R, m: &Matroska) -> i64 {
    let Some(from) = m.first_cluster else { return 0 };
    let mut best: Option<i64> = None;
    for t in m.tracks.iter().filter(|t| matches!(t.kind, 1 | 2)) {
        let mut w = Walker::new(m, t.number);
        let mut seen = 0;
        while seen < FIRST_FRAMES && w.pos < from.saturating_add(FIRST_SPAN) {
            match w.next(r, m) {
                Ok(Some(f)) => {
                    best = Some(best.map_or(f.time, |b| b.min(f.time)));
                    seen += 1;
                }
                // damage further in is the walker's to report when playing; the start comes from what was read
                Ok(None) | Err(_) => break,
            }
        }
    }
    best.unwrap_or(0)
}

fn read_headers<R: Read + Seek>(r: &mut R, live: bool) -> Result<Matroska> {
    let len = r.seek(SeekFrom::End(0)).map_err(|e| format!("can't read the file: {e}"))?;
    let mut io = Io::new(r, len, (0, Vec::new()));
    let mut m = Matroska { timestamp_scale: 1_000_000, file_len: len, max_id: 4, max_size: 8, ..Default::default() };
    // the EBML header
    let h = io.head(0, len, 4, 8).map_err(|_| "not a Matroska or WebM file".to_string())?;
    if h.id != id::EBML {
        return Err("not a Matroska or WebM file (no EBML header)".into());
    }
    let header = io.body(&h, "EBML header")?;
    for (i, d) in children(&header, 4, 8)? {
        match i {
            id::DOC_TYPE => m.doc_type = string(d),
            id::DOC_TYPE_READ_VERSION if uint(d)? > 4 => return Err(format!("Matroska version {} is needed to read this file (4 is read)", uint(d)?)),
            id::EBML_MAX_ID_LENGTH => m.max_id = uint(d)?.clamp(1, 8) as usize,
            id::EBML_MAX_SIZE_LENGTH => m.max_size = uint(d)?.clamp(1, 8) as usize,
            _ => {}
        }
    }
    if m.max_id > 4 {
        return Err(format!("damaged file: element IDs of up to {} octets (Matroska allows 4)", m.max_id));
    }
    if m.doc_type != "matroska" && m.doc_type != "webm" {
        return Err(format!("not a Matroska or WebM file (document type {:?})", m.doc_type));
    }
    // the Segment
    let mut pos = h.end(len);
    let mut seg = None;
    for _ in 0..MAX_PREAMBLE {
        if pos >= len {
            break;
        }
        let e = io.head(pos, len, m.max_id, m.max_size)?;
        if e.id == id::SEGMENT {
            seg = Some(e);
            break;
        }
        if e.size.is_none() {
            return Err(format!("damaged file: element {:#x} before the Segment has an unknown size", e.id));
        }
        pos = e.end(len);
    }
    let seg = seg.ok_or("damaged file: no Segment")?;
    m.segment = seg.data;
    m.segment_end = seg.end(len);
    // the top level up to the first Cluster, then what the SeekHead points to
    let mut seen = (false, false, false, false, false); // Info, Tracks, Cues, Chapters, Tags
    let mut sought: Vec<(u32, u64)> = Vec::new();
    let mut pos = seg.data;
    let mut heads = 0;
    while pos < m.segment_end {
        let e = io.head(pos, m.segment_end, m.max_id, m.max_size)?;
        heads += 1;
        match e.id {
            id::CLUSTER => {
                m.first_cluster = Some(e.pos);
                break;
            }
            id::SEEK_HEAD if sought.is_empty() => sought = parse_seek_head(&io.body(&e, "SeekHead")?, &m)?,
            id::INFO => {
                parse_info(&io.body(&e, "Info")?, &mut m)?;
                seen.0 = true;
            }
            id::TRACKS => {
                parse_tracks(&io.body(&e, "Tracks")?, &mut m)?;
                seen.1 = true;
            }
            id::CUES => {
                parse_cues(&io.body(&e, "Cues")?, &mut m)?;
                seen.2 = true;
            }
            id::CHAPTERS | id::TAGS if e.size.is_some() => {
                if let Ok(d) = io.body(&e, "Chapters or Tags") {
                    let _ = parse_extra(e.id, &d, &mut m);
                }
                if e.id == id::CHAPTERS {
                    seen.3 = true;
                } else {
                    seen.4 = true;
                }
            }
            _ if e.size.is_none() => return Err(format!("damaged file: top-level element {:#x} has an unknown size", e.id)),
            _ => {}
        }
        if heads > 4096 {
            return Err("damaged file: no Cluster among the first 4096 top-level elements".into());
        }
        pos = e.end(m.segment_end);
    }
    if live {
        // a pipe goes forward only: what the SeekHead points to after the first Cluster is not there yet
        sought.clear();
    }
    for (what, at) in sought {
        let todo = match what {
            id::INFO => !seen.0,
            id::TRACKS => !seen.1,
            id::CUES => !seen.2,
            id::CHAPTERS => !seen.3,
            id::TAGS => !seen.4,
            _ => false,
        };
        if !todo {
            continue;
        }
        if matches!(what, id::CHAPTERS | id::TAGS) {
            // optional: a damaged or misplaced one gives no chapters or tags, the file still plays
            if let Ok(e) = io.head(at, m.segment_end, m.max_id, m.max_size) {
                if e.id == what && e.size.is_some() {
                    if let Ok(d) = io.body(&e, "sought") {
                        let _ = parse_extra(what, &d, &mut m);
                    }
                }
            }
            if what == id::CHAPTERS {
                seen.3 = true;
            } else {
                seen.4 = true;
            }
            continue;
        }
        let e = io.head(at, m.segment_end, m.max_id, m.max_size)?;
        if e.id != what {
            return Err(format!("damaged file: the SeekHead points to {:#x} at {at}, element {:#x} is there", what, e.id));
        }
        let d = io.body(&e, "sought")?;
        match what {
            id::INFO => {
                parse_info(&d, &mut m)?;
                seen.0 = true;
            }
            id::TRACKS => {
                parse_tracks(&d, &mut m)?;
                seen.1 = true;
            }
            _ => {
                parse_cues(&d, &mut m)?;
                seen.2 = true;
            }
        }
    }
    if !seen.1 {
        return Err("damaged file: no Tracks element".into());
    }
    m.cues.sort_by_key(|c| (c.time, c.cluster));
    Ok(m)
}

fn parse_seek_head(d: &[u8], m: &Matroska) -> Result<Vec<(u32, u64)>> {
    let mut out = Vec::new();
    for (i, seek) in children(d, m.max_id, m.max_size)? {
        if i != id::SEEK {
            continue;
        }
        let (mut what, mut at) = (None, None);
        for (j, v) in children(seek, m.max_id, m.max_size)? {
            match j {
                id::SEEK_ID => what = Some(uint(v)? as u32),
                id::SEEK_POSITION => at = Some(uint(v)?),
                _ => {}
            }
        }
        if let (Some(w), Some(a)) = (what, at) {
            let file_at = m.segment.checked_add(a).filter(|&p| p < m.segment_end);
            if let Some(p) = file_at {
                out.push((w, p));
            }
        }
    }
    Ok(out)
}

fn parse_info(d: &[u8], m: &mut Matroska) -> Result<()> {
    let mut duration = None;
    for (i, v) in children(d, m.max_id, m.max_size)? {
        match i {
            id::TIMESTAMP_SCALE => {
                m.timestamp_scale = uint(v)?;
                if m.timestamp_scale == 0 {
                    return Err("damaged file: the timestamp scale is 0".into());
                }
            }
            id::DURATION => duration = Some(float(v)?),
            id::TITLE => m.title = string(v),
            _ => {}
        }
    }
    m.duration = duration.filter(|d| d.is_finite() && *d >= 0.0).map(|d| d * m.timestamp_scale as f64 / 1e9);
    Ok(())
}

/// Chapters (RFC 9559 5.1.7) or Tags (5.1.8).
fn parse_extra(what: u32, d: &[u8], m: &mut Matroska) -> Result<()> {
    let kids = |d| children(d, m.max_id, m.max_size);
    if what == id::CHAPTERS {
        let editions: Vec<&[u8]> = kids(d)?.into_iter().filter(|(i, _)| *i == id::EDITION_ENTRY).map(|(_, e)| e).collect();
        let default = editions.iter().find(|e| kids(e).is_ok_and(|k| k.iter().any(|(i, v)| *i == id::EDITION_FLAG_DEFAULT && uint(v).is_ok_and(|x| x == 1))));
        let Some(edition) = default.or(editions.first()) else { return Ok(()) };
        let mut out = Vec::new();
        for (i, atom) in kids(edition)? {
            if i != id::CHAPTER_ATOM || out.len() >= 1000 {
                continue;
            }
            let (mut start, mut end, mut shown, mut title) = (None, None, true, String::new());
            for (j, v) in kids(atom)? {
                match j {
                    id::CHAPTER_TIME_START => start = Some(uint(v)?),
                    id::CHAPTER_TIME_END => end = Some(uint(v)?),
                    id::CHAPTER_FLAG_HIDDEN if uint(v)? == 1 => shown = false,
                    id::CHAPTER_FLAG_ENABLED if uint(v)? == 0 => shown = false,
                    // the first display's string (ChapLanguage is not chosen by)
                    id::CHAPTER_DISPLAY if title.is_empty() => {
                        if let Some((_, s)) = kids(v)?.into_iter().find(|(k, _)| *k == id::CHAP_STRING) {
                            title = string(s);
                        }
                    }
                    _ => {}
                }
            }
            if let (Some(s), true) = (start, shown) {
                out.push((s as f64 / 1e9, end.map(|e| e as f64 / 1e9), title));
            }
        }
        out.sort_by(|a, b| a.0.total_cmp(&b.0));
        m.chapters = crate::media::Chapter::close_ends(out, m.duration.unwrap_or(0.0));
        return Ok(());
    }
    for (i, tag) in kids(d)? {
        if i != id::TAG {
            continue;
        }
        let mut whole = true;
        let mut simple = Vec::new();
        for (j, v) in kids(tag)? {
            match j {
                id::TARGETS => {
                    for (k, x) in kids(v)? {
                        if matches!(k, id::TAG_TRACK_UID | id::TAG_EDITION_UID | id::TAG_CHAPTER_UID | id::TAG_ATTACHMENT_UID) && uint(x)? != 0 {
                            whole = false;
                        }
                    }
                }
                id::SIMPLE_TAG => simple.push(v),
                _ => {}
            }
        }
        if !whole {
            continue;
        }
        for st in simple {
            let (mut name, mut value) = (None, None);
            for (k, x) in kids(st)? {
                match k {
                    id::TAG_NAME => name = Some(string(x).to_uppercase()),
                    id::TAG_STRING => value = Some(string(x)),
                    _ => {}
                }
            }
            if let (Some(n), Some(v)) = (name, value) {
                if m.tags.len() < 1000 {
                    m.tags.push((n, v));
                }
            }
        }
    }
    Ok(())
}

fn parse_tracks(d: &[u8], m: &mut Matroska) -> Result<()> {
    for (i, entry) in children(d, m.max_id, m.max_size)? {
        if i != id::TRACK_ENTRY {
            continue;
        }
        if m.tracks.len() >= MAX_TRACKS {
            return Err(format!("damaged file: more than {MAX_TRACKS} tracks"));
        }
        let t = parse_track(entry, m, 2)?;
        if t.number == 0 {
            return Err("damaged file: a track numbered 0".into());
        }
        if m.track(t.number).is_some() {
            return Err(format!("damaged file: two tracks numbered {}", t.number));
        }
        m.tracks.push(t);
    }
    Ok(())
}

fn parse_track(d: &[u8], m: &Matroska, depth: u32) -> Result<TrackEntry> {
    let mut t = TrackEntry::default();
    // LanguageBCP47 wins over Language wherever it is (RFC 9559: Language is ignored when it is there)
    let mut bcp47 = None;
    for (i, v) in children(d, m.max_id, m.max_size)? {
        match i {
            id::TRACK_NUMBER => t.number = uint(v)?,
            id::TRACK_TYPE => t.kind = uint(v)?,
            id::FLAG_ENABLED => t.enabled = uint(v)? != 0,
            id::FLAG_DEFAULT => t.default = uint(v)? != 0,
            id::FLAG_FORCED => t.forced = uint(v)? != 0,
            id::FLAG_LACING => t.lacing = uint(v)? != 0,
            id::DEFAULT_DURATION => t.default_duration = Some(uint(v)?).filter(|&n| n > 0),
            id::TRACK_TIMESTAMP_SCALE => {
                t.track_scale = float(v)?;
                if !(t.track_scale.is_finite() && t.track_scale > 0.0) {
                    return Err("damaged file: a track timestamp scale that is not above 0".into());
                }
            }
            id::LANGUAGE => t.language = string(v),
            id::NAME => t.name = string(v),
            id::LANGUAGE_BCP47 => bcp47 = Some(string(v)),
            id::TRACK_UID => t.uid = uint(v)?,
            id::CODEC_ID => t.codec_id = string(v),
            id::CODEC_PRIVATE => t.private = v.to_vec(),
            id::CODEC_DELAY => t.codec_delay = uint(v)?,
            id::SEEK_PRE_ROLL => t.seek_pre_roll = uint(v)?,
            id::CONTENT_ENCODINGS => t.encoded = true,
            id::VIDEO => t.video = Some(parse_video(v, m, depth + 1)?),
            id::AUDIO => {
                let mut a = AudioInfo { rate: 8000.0, channels: 1, bit_depth: None };
                for (j, x) in children(v, m.max_id, m.max_size)? {
                    match j {
                        id::SAMPLING_FREQUENCY => a.rate = float(x)?,
                        id::CHANNELS => a.channels = uint(x)?,
                        id::BIT_DEPTH => a.bit_depth = Some(uint(x)?),
                        _ => {}
                    }
                }
                t.audio = Some(a);
            }
            _ => {}
        }
    }
    if let Some(l) = bcp47 {
        t.language = l;
    }
    Ok(t)
}

fn parse_video(d: &[u8], m: &Matroska, depth: u32) -> Result<VideoInfo> {
    if depth > MAX_DEPTH {
        return Err("damaged file: elements nested too deep".into());
    }
    let mut v = VideoInfo::default();
    let small = |x: &[u8]| -> Result<u32> { Ok(uint(x)?.min(u32::MAX as u64) as u32) };
    for (j, x) in children(d, m.max_id, m.max_size)? {
        match j {
            id::PIXEL_WIDTH => v.width = small(x)?,
            id::PIXEL_HEIGHT => v.height = small(x)?,
            id::FLAG_INTERLACED => v.interlaced = uint(x)?,
            id::PIXEL_CROP_TOP => v.crop.0 = small(x)?,
            id::PIXEL_CROP_BOTTOM => v.crop.1 = small(x)?,
            id::PIXEL_CROP_LEFT => v.crop.2 = small(x)?,
            id::PIXEL_CROP_RIGHT => v.crop.3 = small(x)?,
            id::DISPLAY_WIDTH => v.display.0 = uint(x)?,
            id::DISPLAY_HEIGHT => v.display.1 = uint(x)?,
            id::DISPLAY_UNIT => v.display.2 = uint(x)?,
            id::COLOUR => {
                for (k, c) in children(x, m.max_id, m.max_size)? {
                    let byte = || -> Result<Option<u8>> { Ok(Some(uint(c)?.min(255) as u8)) };
                    match k {
                        id::MATRIX_COEFFICIENTS => v.matrix = byte()?,
                        id::RANGE => v.range = byte()?,
                        id::TRANSFER_CHARACTERISTICS => v.transfer = byte()?,
                        id::BITS_PER_CHANNEL => v.bits = byte()?,
                        _ => {}
                    }
                }
            }
            id::PROJECTION => {
                let (mut kind, mut roll) = (0, 0.0);
                for (k, c) in children(x, m.max_id, m.max_size)? {
                    match k {
                        id::PROJECTION_TYPE => kind = uint(c)?,
                        id::PROJECTION_POSE_ROLL => roll = float(c)?,
                        _ => {}
                    }
                }
                // 0: rectangular (a flat picture); the spherical kinds are not turned pictures
                if kind == 0 {
                    v.rotation = crate::mp4::quarter_turn(roll);
                }
            }
            _ => {}
        }
    }
    Ok(v)
}

fn parse_cues(d: &[u8], m: &mut Matroska) -> Result<()> {
    for (i, point) in children(d, m.max_id, m.max_size)? {
        if i != id::CUE_POINT {
            continue;
        }
        let mut time = None;
        let mut positions = Vec::new();
        for (j, v) in children(point, m.max_id, m.max_size)? {
            match j {
                id::CUE_TIME => time = Some(uint(v)?),
                id::CUE_TRACK_POSITIONS => {
                    let (mut track, mut cluster, mut relative) = (None, None, None);
                    for (k, x) in children(v, m.max_id, m.max_size)? {
                        match k {
                            id::CUE_TRACK => track = Some(uint(x)?),
                            id::CUE_CLUSTER_POSITION => cluster = Some(uint(x)?),
                            id::CUE_RELATIVE_POSITION => relative = Some(uint(x)?),
                            _ => {}
                        }
                    }
                    if let (Some(t), Some(c)) = (track, cluster) {
                        positions.push((t, c, relative));
                    }
                }
                _ => {}
            }
        }
        let Some(time) = time else { continue };
        for (track, c, relative) in positions {
            // a cue that points outside the Segment is dropped, not followed
            if let Some(cluster) = m.segment.checked_add(c).filter(|&p| p < m.segment_end) {
                m.cues.push(Cue { time, track, cluster, relative });
            }
        }
    }
    Ok(())
}

// ---- blocks ----------------------------------------------------------------------------------------------------
/// One frame of a track: where its data is and when it is shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    pub track: u64,
    /// Presentation time in nanoseconds.
    pub time: i64,
    pub key: bool,
    pub invisible: bool,
    pub offset: u64,
    pub size: u32,
    /// File offset of the Cluster the frame is in.
    pub cluster: u64,
    /// Nanoseconds of the frame's end to drop after decoding (a BlockGroup's DiscardPadding; sound).
    pub discard: i64,
    /// How long the frame lasts, nanoseconds (a BlockGroup's BlockDuration; subtitles). None without one.
    pub duration: Option<i64>,
}

/// Splits a block's data (from its track number on) into frames: `d` holds at least the header and lacing,
/// `size` is the whole block's size and `at` its file offset.
/// A block's track number, timestamp, flags and frames (file offset, size).
pub type BlockFrames = (u64, i16, u8, Vec<(u64, u32)>);

pub fn block_frames(d: &[u8], at: u64, size: u64) -> Result<BlockFrames> {
    let (track, n) = read_vint(d)?;
    let fixed = d.get(n..n + 3).ok_or("damaged file: a block header is cut off")?;
    let ts = i16::from_be_bytes([fixed[0], fixed[1]]);
    let flags = fixed[2];
    let mut p = n + 3;
    if p as u64 > size {
        return Err("damaged file: a block is shorter than its header".into());
    }
    let lacing = (flags >> 1) & 3;
    if lacing == 0 {
        let len = size - p as u64;
        let len = u32::try_from(len).map_err(|_| "damaged file: a frame larger than 4 GB")?;
        return Ok((track, ts, flags, vec![(at + p as u64, len)]));
    }
    let count = *d.get(p).ok_or("damaged file: a lace header is cut off")? as usize + 1;
    p += 1;
    let mut sizes: Vec<u64> = Vec::with_capacity(count);
    match lacing {
        1 => {
            // Xiph: each size but the last as a run of 255s and a final octet below 255
            for _ in 0..count - 1 {
                let mut s = 0u64;
                loop {
                    let b = *d.get(p).ok_or("damaged file: a Xiph lace is cut off")?;
                    p += 1;
                    s += b as u64;
                    if b != 255 {
                        break;
                    }
                }
                sizes.push(s);
            }
        }
        3 => {
            // EBML: the first size as a VINT, the others as signed differences from the one before
            let (first, k) = read_vint(d.get(p..).unwrap_or(&[]))?;
            p += k;
            sizes.push(first);
            for _ in 1..count - 1 {
                let (raw, k) = read_vint(d.get(p..).unwrap_or(&[]))?;
                p += k;
                let bias = (1i64 << (7 * k as u32 - 1)) - 1;
                let s = *sizes.last().unwrap() as i64 + (raw as i64 - bias);
                if s < 0 {
                    return Err("damaged file: an EBML lace gives a negative frame size".into());
                }
                sizes.push(s as u64);
            }
        }
        _ => {}
    }
    let head = p as u64;
    if head > size {
        return Err("damaged file: a lace header runs past its block".into());
    }
    let left = size - head;
    if lacing == 2 {
        if !left.is_multiple_of(count as u64) {
            return Err(format!("damaged file: {left} octets do not split into {count} frames of one size"));
        }
        sizes = vec![left / count as u64; count];
    } else {
        let known: u64 = sizes.iter().sum();
        if known > left {
            return Err("damaged file: a lace's frame sizes are larger than its block".into());
        }
        sizes.push(left - known);
    }
    let mut out = Vec::with_capacity(count);
    let mut off = at + head;
    for s in sizes {
        let s32 = u32::try_from(s).map_err(|_| "damaged file: a frame larger than 4 GB")?;
        out.push((off, s32));
        off += s;
    }
    Ok((track, ts, flags, out))
}

#[derive(Clone, Copy, Debug)]
struct ClusterAt {
    pos: u64,
    end: u64,
    unknown: bool,
    time: Option<u64>,
}

/// Walks the Clusters and hands out the frames of one track in file order. Keeps the keyframes it has seen
/// (for seeking files without Cues).
#[derive(Clone, Debug)]
pub struct Walker {
    pub track: u64,
    pos: u64,
    cluster: Option<ClusterAt>,
    pending: std::collections::VecDeque<Frame>,
    /// After a seek: frames before the keyframe at this time are passed over.
    skip_to: Option<i64>,
    /// Keyframes seen: (time, cluster offset), sorted by time.
    pub keys: Vec<(i64, u64)>,
    win: (u64, Vec<u8>),
}

impl Walker {
    pub fn new(m: &Matroska, track: u64) -> Walker {
        Walker {
            track,
            pos: m.first_cluster.unwrap_or(m.segment_end),
            cluster: None,
            pending: Default::default(),
            skip_to: None,
            keys: Vec::new(),
            win: (0, Vec::new()),
        }
    }

    /// The next frame of the track (None at the end of the Segment).
    pub fn next<R: Read + Seek>(&mut self, r: &mut R, m: &Matroska) -> Result<Option<Frame>> {
        let mut io = Io::new(r, m.file_len, std::mem::take(&mut self.win));
        let got = self.next_in(&mut io, m);
        self.win = (io.win_pos, std::mem::take(&mut io.win));
        got
    }

    /// The next frame and its data appended to `buf`.
    pub fn read<R: Read + Seek>(&mut self, r: &mut R, m: &Matroska, buf: &mut Vec<u8>) -> Result<Option<Frame>> {
        let mut io = Io::new(r, m.file_len, std::mem::take(&mut self.win));
        let got = match self.next_in(&mut io, m) {
            Ok(Some(f)) => io.read_into(f.offset, f.size as usize, buf).map(|_| Some(f)),
            other => other,
        };
        self.win = (io.win_pos, std::mem::take(&mut io.win));
        got
    }

    fn next_in<R: Read + Seek>(&mut self, io: &mut Io<R>, m: &Matroska) -> Result<Option<Frame>> {
        loop {
            while let Some(f) = self.pending.pop_front() {
                if let Some(t) = self.skip_to {
                    if !(f.key && f.time >= t) {
                        continue;
                    }
                    self.skip_to = None;
                }
                return Ok(Some(f));
            }
            if !self.step(io, m)? {
                return Ok(None);
            }
        }
    }

    /// Reads one element: a block (whose frames of the track go to `pending`), a cluster timestamp, or the
    /// start of the next Cluster. False at the end of the Segment.
    fn step<R: Read + Seek>(&mut self, io: &mut Io<R>, m: &Matroska) -> Result<bool> {
        if let Some(mut c) = self.cluster {
            if self.pos < c.end && m.live && c.unknown && io.peek(self.pos, 1)?.is_empty() {
                // a pipe's last Cluster of unknown size ends with the data
                return Ok(false);
            }
            if self.pos < c.end {
                let h = io.head(self.pos, c.end, m.max_id, m.max_size)?;
                if c.unknown && TOP_LEVEL.contains(&h.id) {
                    // a Cluster of unknown size ends where the next top-level element starts
                    self.cluster = None;
                    return Ok(true);
                }
                if h.size.is_none() {
                    return Err(format!("damaged file: element {:#x} at {} has an unknown size inside a Cluster", h.id, h.pos));
                }
                let end = h.end(c.end);
                match h.id {
                    id::TIMESTAMP => {
                        c.time = Some(uint(io.peek(h.data, (end - h.data) as usize)?)?);
                        self.cluster = Some(c);
                    }
                    id::SIMPLE_BLOCK => self.block(io, m, &c, h.data, end - h.data, None)?,
                    id::BLOCK_GROUP => self.group(io, m, &c, &h, end)?,
                    _ => {}
                }
                self.pos = end;
                return Ok(true);
            }
            self.cluster = None;
        }
        if self.pos >= m.segment_end || (m.live && io.peek(self.pos, 1)?.is_empty()) {
            return Ok(false);
        }
        let h = io.head(self.pos, m.segment_end, m.max_id, m.max_size)?;
        if h.id == id::CLUSTER {
            self.cluster = Some(ClusterAt { pos: h.pos, end: h.end(m.segment_end), unknown: h.size.is_none(), time: None });
            self.pos = h.data;
            return Ok(true);
        }
        if h.size.is_none() {
            return Err(format!("damaged file: top-level element {:#x} at {} has an unknown size", h.id, h.pos));
        }
        self.pos = h.end(m.segment_end);
        Ok(true)
    }

    fn group<R: Read + Seek>(&mut self, io: &mut Io<R>, m: &Matroska, c: &ClusterAt, g: &Head, end: u64) -> Result<()> {
        let mut block = None;
        let mut referenced = false;
        let mut discard = 0i64;
        let mut duration = None;
        let mut p = g.data;
        while p < end {
            let h = io.head(p, end, m.max_id, m.max_size)?;
            if h.size.is_none() {
                return Err(format!("damaged file: element {:#x} at {} has an unknown size inside a BlockGroup", h.id, h.pos));
            }
            match h.id {
                id::BLOCK => block = Some((h.data, h.end(end) - h.data)),
                id::REFERENCE_BLOCK => referenced = true,
                id::BLOCK_DURATION => {
                    let d = io.peek(h.data, (h.end(end) - h.data).min(8) as usize)?;
                    let ticks = d.iter().fold(0u64, |a, &b| (a << 8) | b as u64);
                    duration = i64::try_from(ticks.saturating_mul(m.timestamp_scale)).ok();
                }
                id::DISCARD_PADDING => {
                    let d = io.peek(h.data, (h.end(end) - h.data).min(8) as usize)?;
                    discard = d.iter().fold(if d.first().is_some_and(|&b| b & 0x80 != 0) { -1i64 } else { 0 }, |a, &b| (a << 8) | b as i64);
                }
                _ => {}
            }
            p = h.end(end);
        }
        if let Some((at, size)) = block {
            let before = self.pending.len();
            self.block(io, m, c, at, size, Some(!referenced))?;
            if self.pending.len() > before {
                if let Some(f) = self.pending.back_mut() {
                    f.discard = discard;
                    f.duration = duration;
                }
            }
        }
        Ok(())
    }

    /// A Block or SimpleBlock; `key` is given for a Block (from its BlockGroup), read from the flags otherwise.
    fn block<R: Read + Seek>(&mut self, io: &mut Io<R>, m: &Matroska, c: &ClusterAt, at: u64, size: u64, key: Option<bool>) -> Result<()> {
        let mut d = io.peek(at, (size as usize).min(WINDOW))?.to_vec();
        let (track, n) = read_vint(&d)?;
        if track != self.track {
            return Ok(());
        }
        let laced = d.get(n + 2).is_some_and(|f| (f >> 1) & 3 != 0);
        if laced && (d.len() as u64) < size {
            // lace sizes can be long (Xiph): read enough for the largest lace header
            d = vec![0u8; size.min(16 + 8 * 256) as usize];
            let got = io.read_at(at, &mut d)?;
            d.truncate(got);
        }
        let (_, ts, flags, frames) = block_frames(&d, at, size)?;
        let cluster_time = c.time.ok_or("damaged file: a block comes before its Cluster's timestamp")?;
        let t = m.track(track).ok_or("damaged file: a block of a track that is not declared")?;
        let tick = |v: f64| v * m.timestamp_scale as f64;
        let base = tick(cluster_time as f64 + ts as f64 * t.track_scale);
        if !base.is_finite() || base.abs() > 9.0e18 {
            return Err("damaged file: a block time out of range".into());
        }
        let key = key.unwrap_or(flags & 0x80 != 0);
        let invisible = flags & 0x08 != 0;
        let step = t.default_duration.unwrap_or(0) as i64;
        for (i, (offset, size)) in frames.into_iter().enumerate() {
            // counted from the file's start (it is 0 while `read` looks for it)
            let time = base as i64 + i as i64 * step - m.start;
            let f = Frame { track, time, key: key && i == 0, invisible, offset, size, cluster: c.pos, discard: 0, duration: None };
            if f.key {
                if let Err(i) = self.keys.binary_search_by_key(&time, |e| e.0) {
                    self.keys.insert(i, (time, c.pos));
                }
            }
            self.pending.push_back(f);
        }
        Ok(())
    }

    /// Positions the walker so that the next frame is the track's keyframe at or before `t` (nanoseconds),
    /// from the Cues when the file has them for this track, else by scanning Clusters from the nearest
    /// keyframe already seen. Returns that keyframe's time, or None when the track has no keyframe at all.
    pub fn seek<R: Read + Seek>(&mut self, r: &mut R, m: &Matroska, t: i64) -> Result<Option<i64>> {
        let mine: Vec<&Cue> = m.cues.iter().filter(|c| c.track == self.track).collect();
        let cue_ns = |c: &Cue| m.cue_ns(c);
        if !mine.is_empty() {
            let best = mine.iter().rev().find(|c| cue_ns(c) <= t).unwrap_or(&mine[0]);
            // a cue's time is in Segment ticks, the block's in track ticks: allow half a tick between them
            self.restart(best.cluster, Some(cue_ns(best) - m.timestamp_scale as i64 / 2));
            return Ok(Some(cue_ns(best)));
        }
        // no Cues: scan forward from the last keyframe seen at or before t (or the first Cluster)
        let start = self.keys.iter().rev().find(|k| k.0 <= t).copied();
        self.restart(start.map_or(m.first_cluster.unwrap_or(m.segment_end), |k| k.1), None);
        let mut best = start;
        let mut io = Io::new(r, m.file_len, std::mem::take(&mut self.win));
        let result = (|| -> Result<()> {
            while let Some(f) = self.next_in(&mut io, m)? {
                if f.key {
                    if f.time > t {
                        break;
                    }
                    best = Some((f.time, f.cluster));
                }
            }
            Ok(())
        })();
        self.win = (io.win_pos, std::mem::take(&mut io.win));
        result?;
        match best {
            Some((time, cluster)) => {
                self.restart(cluster, Some(time));
                Ok(Some(time))
            }
            None => {
                self.restart(m.first_cluster.unwrap_or(m.segment_end), None);
                Ok(None)
            }
        }
    }

    /// Positions the walker at the Cluster of the last cue point (of any track) at or before `t`, for a track
    /// without cue points of its own (sound next to video); true when the file has cue points at all.
    pub fn seek_near(&mut self, m: &Matroska, t: i64) -> bool {
        let cue_ns = |c: &Cue| m.cue_ns(c);
        let best = m.cues.iter().rev().find(|c| cue_ns(c) <= t).or(m.cues.first());
        self.restart(best.map_or(m.first_cluster.unwrap_or(m.segment_end), |c| c.cluster), None);
        !m.cues.is_empty()
    }

    /// Positions the walker at a Cluster (from a frame's `cluster`): its frames of the track come next.
    pub fn restart_at(&mut self, cluster: u64) {
        self.restart(cluster, None);
    }

    fn restart(&mut self, cluster: u64, key_at: Option<i64>) {
        self.pos = cluster;
        self.cluster = None;
        self.pending.clear();
        self.skip_to = key_at;
    }

    /// Whether seeking uses the file's Cues.
    pub fn has_cues(&self, m: &Matroska) -> bool {
        m.cues.iter().any(|c| c.track == self.track)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Cursor;

    // ---- a small writer for test files ------------------------------------------------------------------------
    pub fn el(id: u32, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let bytes = id.to_be_bytes();
        let skip = bytes.iter().position(|&b| b != 0).unwrap_or(3);
        out.extend_from_slice(&bytes[skip..]);
        out.extend_from_slice(&size8(data.len() as u64));
        out.extend_from_slice(data);
        out
    }

    fn size8(n: u64) -> [u8; 8] {
        let mut s = n.to_be_bytes();
        s[0] = 0x01;
        s
    }

    pub fn el_unknown(id: u32, data: &[u8]) -> Vec<u8> {
        let mut out = el(id, &[]);
        let l = out.len();
        out[l - 8..].copy_from_slice(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        out.extend_from_slice(data);
        out
    }

    pub fn u(id: u32, v: u64) -> Vec<u8> {
        el(id, &v.to_be_bytes())
    }

    pub fn ebml_header(doc: &str) -> Vec<u8> {
        el(id::EBML, &[u(id::EBML_MAX_ID_LENGTH, 4), u(id::EBML_MAX_SIZE_LENGTH, 8), el(id::DOC_TYPE, doc.as_bytes()), u(id::DOC_TYPE_READ_VERSION, 2)].concat())
    }

    pub fn simple_block(track: u8, ts: i16, key: bool, data: &[u8]) -> Vec<u8> {
        let mut b = vec![0x80 | track];
        b.extend_from_slice(&ts.to_be_bytes());
        b.push(if key { 0x80 } else { 0 });
        b.extend_from_slice(data);
        el(id::SIMPLE_BLOCK, &b)
    }

    pub fn tracks() -> Vec<u8> {
        let video = el(id::VIDEO, &[u(id::PIXEL_WIDTH, 64), u(id::PIXEL_HEIGHT, 48)].concat());
        let t1 = el(id::TRACK_ENTRY, &[u(id::TRACK_NUMBER, 1), u(id::TRACK_TYPE, 1), el(id::CODEC_ID, b"V_TEST"), el(id::CODEC_PRIVATE, &[9, 8, 7]), u(id::DEFAULT_DURATION, 40_000_000), video].concat());
        let audio = el(id::AUDIO, &[el(id::SAMPLING_FREQUENCY, &48000f64.to_be_bytes()), u(id::CHANNELS, 2)].concat());
        let t2 = el(id::TRACK_ENTRY, &[u(id::TRACK_NUMBER, 2), u(id::TRACK_TYPE, 2), el(id::CODEC_ID, b"A_TEST"), audio].concat());
        el(id::TRACKS, &[t1, t2].concat())
    }

    /// Clusters of 5 frames each at 40 ms (25 fps): a keyframe first, then 4 others; audio blocks between.
    pub fn clusters(n: usize, unknown_size: bool) -> Vec<Vec<u8>> {
        (0..n)
            .map(|c| {
                let mut body = u(id::TIMESTAMP, c as u64 * 200);
                for f in 0..5u8 {
                    body.extend(simple_block(1, f as i16 * 40, f == 0, &[c as u8, f, 0xAA]));
                    body.extend(simple_block(2, f as i16 * 40, true, &[0x55; 7]));
                }
                if unknown_size {
                    el_unknown(id::CLUSTER, &body)
                } else {
                    el(id::CLUSTER, &body)
                }
            })
            .collect()
    }

    /// A file of `n` clusters; with cues, a CuePoint per cluster (track 1), placed after the clusters and found
    /// through the SeekHead.
    pub fn file(n: usize, cues: bool, unknown_size: bool) -> Vec<u8> {
        let info = el(id::INFO, &[u(id::TIMESTAMP_SCALE, 1_000_000), el(id::DURATION, &(n as f64 * 200.0).to_be_bytes())].concat());
        let tracks = tracks();
        let cl = clusters(n, unknown_size);
        // the SeekHead has a fixed size: its Cues position is filled in once known
        let seek_head = |cues_at: u64| {
            el(id::SEEK_HEAD, &el(id::SEEK, &[el(id::SEEK_ID, &id::CUES.to_be_bytes()), u(id::SEEK_POSITION, cues_at)].concat()))
        };
        let head_len = seek_head(0).len() + info.len() + tracks.len();
        let mut cluster_at = Vec::new();
        let mut at = head_len as u64;
        for c in &cl {
            cluster_at.push(at);
            at += c.len() as u64;
        }
        let cues_el = el(
            id::CUES,
            &cluster_at
                .iter()
                .enumerate()
                .map(|(i, &p)| el(id::CUE_POINT, &[u(id::CUE_TIME, i as u64 * 200), el(id::CUE_TRACK_POSITIONS, &[u(id::CUE_TRACK, 1), u(id::CUE_CLUSTER_POSITION, p)].concat())].concat()))
                .collect::<Vec<_>>()
                .concat(),
        );
        let mut seg = seek_head(if cues { at } else { 1 << 40 });
        seg.extend(info);
        seg.extend(tracks);
        for c in cl {
            seg.extend(c);
        }
        if cues {
            seg.extend(cues_el);
        }
        let mut f = ebml_header("matroska");
        f.extend(el(id::SEGMENT, &seg));
        f
    }

    fn walk_all(d: &[u8]) -> Result<Vec<Frame>> {
        let mut c = Cursor::new(d);
        let m = read(&mut c)?;
        let mut w = Walker::new(&m, 1);
        let mut out = Vec::new();
        while let Some(f) = w.next(&mut c, &m)? {
            out.push(f);
            if out.len() > 10_000 {
                return Err("runaway".into());
            }
        }
        Ok(out)
    }

    #[test]
    fn headers_tracks_and_cues_are_read() {
        let d = file(4, true, false);
        let m = read(&mut Cursor::new(&d)).unwrap();
        assert_eq!(m.doc_type, "matroska");
        assert_eq!(m.timestamp_scale, 1_000_000);
        assert_eq!(m.duration, Some(0.8));
        assert_eq!(m.tracks.len(), 2);
        let v = m.video_track().unwrap();
        assert_eq!((v.number, v.codec_id.as_str(), v.private.as_slice()), (1, "V_TEST", &[9u8, 8, 7][..]));
        assert_eq!(v.video.as_ref().map(|x| (x.width, x.height)), Some((64, 48)));
        assert_eq!(v.default_duration, Some(40_000_000));
        let a = m.track(2).unwrap();
        assert_eq!(a.audio.as_ref().map(|x| (x.rate, x.channels)), Some((48000.0, 2)));
        assert_eq!(m.cues.len(), 4);
        assert!(m.cues.windows(2).all(|w| w[0].time < w[1].time));
        assert!(m.first_cluster.is_some());
    }

    #[test]
    fn frames_come_in_order_with_times_and_data() {
        for unknown in [false, true] {
            let d = file(3, false, unknown);
            let f = walk_all(&d).unwrap();
            assert_eq!(f.len(), 15, "unknown sizes {unknown}");
            for (i, fr) in f.iter().enumerate() {
                assert_eq!(fr.time, i as i64 * 40_000_000);
                assert_eq!(fr.key, i % 5 == 0);
                let data = &d[fr.offset as usize..][..fr.size as usize];
                assert_eq!(data, &[(i / 5) as u8, (i % 5) as u8, 0xAA]);
            }
        }
    }

    #[test]
    fn seeking_with_and_without_cues_lands_on_the_keyframe_before() {
        for cues in [true, false] {
            let d = file(6, cues, false);
            let mut c = Cursor::new(&d);
            let m = read(&mut c).unwrap();
            let mut w = Walker::new(&m, 1);
            assert_eq!(w.has_cues(&m), cues);
            for (target_ms, key_ms) in [(650, 600), (200, 200), (0, 0), (1199, 1000), (5000, 1000), (390, 200)] {
                let got = w.seek(&mut c, &m, target_ms * 1_000_000).unwrap();
                assert_eq!(got, Some(key_ms * 1_000_000), "cues {cues} target {target_ms}");
                let f = w.next(&mut c, &m).unwrap().unwrap();
                assert!(f.key);
                assert_eq!(f.time, key_ms * 1_000_000);
                let f2 = w.next(&mut c, &m).unwrap().unwrap();
                assert_eq!(f2.time, (key_ms + 40) * 1_000_000);
            }
        }
    }

    #[test]
    fn every_lacing_mode_splits_frames() {
        let frames: [&[u8]; 3] = [&[1u8; 800], &[2u8; 500], &[3u8; 1000]];
        let payload: Vec<u8> = frames.concat();
        // Xiph: 800 = 255;255;255;35, 500 = 255;245
        let xiph = [vec![0x81, 0, 0, 0x02, 2, 255, 255, 255, 35, 255, 245], payload.clone()].concat();
        // EBML: 800 as a 2-octet VINT (0x43 0x20), then 500 - 800 = -300 as a signed 2-octet VINT
        let diff = (-300i64 + (1 << 13) - 1) as u16 | 0x4000;
        let ebml = [vec![0x81, 0, 0, 0x06, 2, 0x43, 0x20], diff.to_be_bytes().to_vec(), payload.clone()].concat();
        for (d, what) in [(xiph, "xiph"), (ebml, "ebml")] {
            let (track, ts, _, f) = block_frames(&d, 1000, d.len() as u64).unwrap();
            assert_eq!((track, ts), (1, 0), "{what}");
            let sizes: Vec<u32> = f.iter().map(|x| x.1).collect();
            assert_eq!(sizes, vec![800, 500, 1000], "{what}");
            for (k, (off, size)) in f.iter().enumerate() {
                let local = (*off - 1000) as usize;
                assert_eq!(&d[local..local + *size as usize], frames[k], "{what}");
            }
        }
        let fixed = [vec![0x81, 0, 0, 0x04, 2], vec![7u8; 2400]].concat();
        let (_, _, _, f) = block_frames(&fixed, 0, fixed.len() as u64).unwrap();
        assert_eq!(f.iter().map(|x| x.1).collect::<Vec<_>>(), vec![800, 800, 800]);
        let bad = [vec![0x81, 0, 0, 0x04, 2], vec![7u8; 2401]].concat();
        assert!(block_frames(&bad, 0, bad.len() as u64).is_err());
        // a lace whose sizes add up to more than the block
        let over = vec![0x81, 0, 0, 0x02, 1, 255, 255, 10];
        assert!(block_frames(&over, 0, over.len() as u64).is_err());
    }

    #[test]
    fn variable_size_integers_have_every_length() {
        for n in 1..=8usize {
            let v = (1u64 << (7 * n as u32 - 1)) + 3;
            let mut b = v.to_be_bytes()[8 - n..].to_vec();
            b[0] |= 0x80 >> (n - 1);
            assert_eq!(read_size(&b, 8).unwrap(), (Some(v), n));
            let ones: Vec<u8> = (0..n).map(|i| if i == 0 { 0xFFu8 >> (n - 1) | 0x80 >> (n - 1) } else { 0xFF }).collect();
            assert_eq!(read_size(&ones, 8).unwrap(), (None, n), "unknown size, {n} octets");
        }
        assert!(read_size(&[0], 8).is_err());
        assert!(read_size(&[0x01, 0, 0], 8).is_err(), "cut off");
        assert!(read_id(&[0x08, 0, 0, 0, 0], 4).is_err(), "5-octet ID");
        assert_eq!(sint(&[0xFF, 0xFE]).unwrap(), -2);
    }

    #[test]
    fn hostile_files_are_refused() {
        let good = file(2, true, false);
        // a size beyond the file
        let mut big = good.clone();
        let seg_at = ebml_header("matroska").len();
        big[seg_at + 4..seg_at + 12].copy_from_slice(&size8(1 << 40));
        assert!(read(&mut Cursor::new(&big)).unwrap_err().contains("claims"));
        // not Matroska at all
        assert!(read(&mut Cursor::new(b"RIFF....AVI LIST".to_vec())).is_err());
        assert!(read(&mut Cursor::new([ebml_header("mpegts"), el(id::SEGMENT, &[])].concat())).unwrap_err().contains("document type"));
        // an unknown size where it is not allowed (the Tracks element)
        let tr = tracks();
        let bad = [ebml_header("webm"), el(id::SEGMENT, &el_unknown(id::TRACKS, &tr[12..]))].concat();
        assert!(read(&mut Cursor::new(&bad)).unwrap_err().contains("unknown size"));
        // nesting: a Video element inside Video inside ... is only read to MAX_DEPTH
        let mut v = u(id::PIXEL_WIDTH, 1);
        for _ in 0..64 {
            v = el(id::COLOUR, &v);
        }
        let deep = el(id::TRACKS, &el(id::TRACK_ENTRY, &[u(id::TRACK_NUMBER, 1), u(id::TRACK_TYPE, 1), el(id::VIDEO, &v)].concat()));
        let f = [ebml_header("webm"), el(id::SEGMENT, &deep)].concat();
        assert!(read(&mut Cursor::new(&f)).is_ok(), "unknown children are skipped, not walked");
        // too many tracks
        let many: Vec<u8> = (1..=200u64).flat_map(|n| el(id::TRACK_ENTRY, &[u(id::TRACK_NUMBER, n), u(id::TRACK_TYPE, 2)].concat())).collect();
        let f = [ebml_header("webm"), el(id::SEGMENT, &el(id::TRACKS, &many))].concat();
        assert!(read(&mut Cursor::new(&f)).unwrap_err().contains("tracks"));
        // a block inside a cluster that claims more than the cluster holds
        let mut d = file(1, false, false);
        let at = d.windows(4).position(|w| w == [0x1F, 0x43, 0xB6, 0x75]).unwrap();
        let sb = d[at..].iter().position(|&b| b == id::SIMPLE_BLOCK as u8).unwrap() + at;
        d[sb + 1..sb + 9].copy_from_slice(&size8(1 << 30));
        assert!(walk_all(&d).is_err());
    }

    #[test]
    fn every_truncation_is_an_error_or_fewer_frames() {
        let d = file(2, true, false);
        let full = walk_all(&d).unwrap().len();
        for cut in 0..d.len() {
            let part = &d[..cut];
            if let Ok(frames) = walk_all(part) {
                assert!(frames.len() <= full);
                for f in frames {
                    assert!(f.offset + f.size as u64 <= cut as u64);
                }
            }
        }
    }

    #[test]
    fn the_display_size_gives_the_pixels_shape() {
        let v = |w, h, crop, display| VideoInfo { width: w, height: h, crop, display, ..Default::default() };
        // FFmpeg: the display aspect (unit 3); mkvmerge: pixels (unit 0)
        assert_eq!(v(720, 576, (0, 0, 0, 0), (16, 9, 3)).sar(), Some((64, 45)));
        assert_eq!(v(1440, 1080, (0, 0, 0, 0), (1920, 1080, 0)).sar(), Some((4, 3)));
        // no display size with unit 0: the cropped size, square pixels (RFC 9559's default)
        assert_eq!(v(1440, 1080, (0, 0, 0, 0), (0, 0, 0)).sar(), Some((1, 1)));
        // the display size applies after the crop: 1920 x 1080 with 240 cut each side is 1440 wide
        assert_eq!(v(1920, 1080, (0, 0, 240, 240), (1920, 1080, 0)).sar(), Some((4, 3)));
        assert_eq!(v(1920, 1088, (0, 8, 0, 0), (0, 0, 0)).sar(), Some((1, 1)));
        // another unit with a side missing says nothing
        assert_eq!(v(720, 576, (0, 0, 0, 0), (16, 0, 3)).sar(), None);
        // read from the file's elements
        let video = el(id::VIDEO, &[u(id::PIXEL_WIDTH, 720), u(id::PIXEL_HEIGHT, 576), u(id::DISPLAY_WIDTH, 16), u(id::DISPLAY_HEIGHT, 9), u(id::DISPLAY_UNIT, 3)].concat());
        let m = Matroska { max_id: 4, max_size: 8, ..Default::default() };
        let (_, body) = children(&video, 4, 8).unwrap()[0];
        assert_eq!(parse_video(body, &m, 0).unwrap().sar(), Some((64, 45)));
    }

}
