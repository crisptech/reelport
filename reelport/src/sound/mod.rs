//! Sound: the readers (WAV, native FLAC, Ogg, MP3, ADTS AAC, and the sound tracks of MP4, Matroska/WebM, AVI,
//! MPEG transport and program streams and FLV), the
//! decoders (PCM, FLAC, Vorbis, Opus, AC-3 and E-AC-3, DTS, ALAC, AAC and HE-AAC, MPEG audio), raw
//! AC-3/E-AC-3/DTS files (`raw.rs`), the channel mix
//! and the resampler. A `Track` hands out decoded blocks with the
//! number of their first sample; seeking lands at or before the time asked for, and the caller drops what
//! comes before it. Portable: no Windows types. CAF files are recognised and refused.

pub mod aac;
pub mod aacdec;
pub mod ac3;
mod aiff;
pub mod alac;
pub mod bits;
pub mod dts;
pub mod flac;
/// (Windows' decoders, to compare with: for the tests and the tool that makes test files.)
#[cfg(any(test, feature = "windows-sound"))]
pub mod mf;
pub mod mix;
pub mod mpa;
pub mod mpadec;
pub mod ogg;
pub mod opus;
pub mod own;
pub mod raw;
pub mod resample;
pub mod fft;
pub mod stream;
pub mod stretch;
pub mod stretch_fine;
pub mod stretch_offline;
pub mod eq;
pub mod vorbis;
pub mod wav;
pub mod whole;
pub mod feed;
pub mod rack;
pub mod flac_enc;

use crate::{flv, mkv, mp4, mpeg};
use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};

pub type Result<T> = std::result::Result<T, String>;

pub trait Source: Read + Seek + Send {}
impl<T: Read + Seek + Send> Source for T {}

thread_local! {
    static QUICK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// While it lives, sound tracks opened on this thread skip what reads far into the file at open: the count of the
/// frames of an MP3 or ADTS stream without a frame count (its length is then taken from the frames' average size,
/// as for a longer file). For a web address, where that count would fetch the whole file (an AVI's MP3 is spread
/// over all of it). Ends with the guard (the setting before it comes back).
pub struct Quick(bool);

pub fn quick_open(on: bool) -> Quick {
    Quick(QUICK.with(|q| q.replace(on)))
}

impl Drop for Quick {
    fn drop(&mut self) {
        QUICK.with(|q| q.set(self.0));
    }
}

/// Whether a Quick guard is on for this thread.
pub(crate) fn quick() -> bool {
    QUICK.with(|q| q.get())
}

/// A sound track decoded somewhere else (FFmpeg, the fallback decoder) into Matroska with float PCM, read as it is
/// written: each seek starts it again.
pub trait Live: Send {
    /// The track from `seconds` on (counted from the file's start), and where the file starts on the stream's
    /// clock (nanoseconds; its block times are counted from there).
    fn start_at(&mut self, seconds: f64) -> Result<(Box<dyn Source>, i64)>;
    /// The codec as the decoder names it.
    fn describe(&self) -> String;
    /// The track's length in seconds (0 when not known).
    fn duration(&self) -> f64;
}

#[derive(Clone, Debug, Default)]
pub struct Info {
    pub codec: &'static str,
    pub container: &'static str,
    pub rate: u32,
    pub channels: u32,
    /// WAVE channel mask of the decoded channels (which come in WAVE order).
    pub mask: u32,
    /// Bits per sample as stored (0 for Vorbis).
    pub bits: u32,
    /// Samples come out as floats (Vorbis, float PCM); else as 32-bit left-justified integers.
    pub float: bool,
    /// Seconds (0 when unknown).
    pub duration: f64,
    /// The stream's own tags: FLAC's, Vorbis' and Opus' comments (names upper-cased); empty for the others.
    pub tags: Vec<(String, String)>,
}

/// Decoded samples, interleaved: integers (left-justified) or floats, as `Info::float` says.
#[derive(Default)]
pub struct Out {
    pub int: Vec<i32>,
    pub float: Vec<f32>,
}

impl Out {
    pub fn clear(&mut self) {
        self.int.clear();
        self.float.clear();
    }

    /// The samples held of one kind (floats or integers).
    fn len_of(&self, float: bool) -> usize {
        if float {
            self.float.len()
        } else {
            self.int.len()
        }
    }

    fn truncate_of(&mut self, float: bool, n: usize) {
        if float {
            self.float.truncate(n);
        } else {
            self.int.truncate(n);
        }
    }
}

/// A decoded block: the number of its first sample (negative for samples before the start, which are to be
/// dropped) and its length in samples per channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Block {
    pub pos: i64,
    pub frames: usize,
}

enum Dec {
    Pcm(wav::Pcm),
    Flac(Box<flac::Decoder>),
    Vorbis(Box<vorbis::Decoder>),
    Opus(Box<opus::Decoder>),
    /// AAC, MPEG audio and ALAC.
    Own(Box<own::Decoder>),
    Ac3(Box<ac3::Decoder>),
    Dts(Box<dts::Decoder>),
}

enum Reader {
    /// A single run of interleaved PCM samples (WAV, AIFF or the joined chunks of an AVI).
    Pcm { w: wav::Wav, at: u64, signed8: bool },
    Flac { first: u64, len: u64, buf: Vec<u8>, buf_at: u64, meta: Box<flac::Metadata> },
    Ogg(Box<ogg::Stream<Box<dyn Source>>>),
    /// `delay`: the track's CodecDelay (ns), subtracted from block times (RFC 9559); `preroll`: how far before
    /// a seek target decoding starts (ns; SeekPreRoll for Opus).
    Mkv { m: Box<mkv::Matroska>, walker: Box<mkv::Walker>, delay: i64, preroll: i64 },
    Mp4 { track: Box<mp4::Track>, next: usize },
    /// MP3 and ADTS AAC files.
    Frames(Box<mpa::Frames>),
    /// Raw AC-3, E-AC-3 and DTS files.
    Raw(Box<raw::Raw>),
    /// A sound stream of an MPEG transport or program stream.
    Mpeg(Box<mpeg::SoundTrack>),
    /// The sound tags of an FLV file.
    Flv(Box<flv::SoundTrack>),
    /// An HLS address's sound (AAC in TS or fMP4 segments, frames with their places on the stream's time line).
    Hls(Box<crate::hls::Sound>),
    /// A live stream (radio: MP3, ADTS AAC or Ogg as it comes; `stream.rs`).
    Radio(Box<stream::Radio>),
}

/// The sound track of a file, read and decoded.
pub struct Track {
    file: Option<Box<dyn Source>>,
    reader: Reader,
    dec: Dec,
    pub info: Info,
    /// Vorbis in Ogg: blocks whose position waits for a granule position, and the end of the last placed one.
    unplaced: VecDeque<(Vec<f32>, usize)>,
    ready: VecDeque<(i64, Vec<f32>, usize)>,
    known_end: Option<i64>,
    /// Vorbis in Ogg: reading from the first audio page (a first page that is also the last one is end-trimmed).
    from_start: bool,
    /// Opus in Ogg: the pre-skip, taken off granule positions (RFC 7845 4).
    granule_offset: i64,
    /// Ogg: a seek landed on the first audio page (the packets after it are placed from the start).
    restart: bool,
    buf: Vec<u8>,
    /// `own`: samples at or after `limit` are dropped (the edit
    /// list's end, the LAME padding, Matroska's DiscardPadding); `own_spf`: samples a packet gives (output
    /// rate); `own_back`: packets decoded before a seek target.
    limit: Option<i64>,
    own_spf: i64,
    own_back: u64,
    /// `own`: where the next packet starts, counted on from the first one (Matroska's block times
    /// are rounded to the timestamp scale).
    own_in: Option<i64>,
    /// `own`, packets of one size (`own_fixed`: ALAC): where the first one starts. Matroska's rounded
    /// block times are put back on this grid of packets (a seek's first packet included).
    own_fixed: bool,
    own_grid: Option<i64>,
    /// Where the track starts on the file's clock, frames at the output rate: an AVI stream's dwStart (FFmpeg places
    /// its sound and pictures there too). Added to the blocks' positions and taken off seek times; 0 elsewhere.
    delay: i64,
    /// Decoded by FFmpeg (`open_live`): started again at each seek; `live_at`: where it was started, while nothing
    /// was taken from it since.
    live: Option<Box<dyn Live>>,
    live_at: Option<f64>,
    /// Test-only control for Blu-ray LPCM (`set_test_fault`).
    lpcm_fault: u8,
}

const VORBIS_CHANNELS: u32 = 8;

/// What a CAF file is told (Apple's Core Audio Format: its specification is not at hand).
pub const CAF_REFUSED: &str = "CAF (Core Audio Format) files are not supported; the same sound in an M4A, MP4, MOV or Matroska file plays";

/// Whether a file plays as a sound file (no graphics device): WAV, FLAC and Ogg by their first octets, and
/// Matroska, WebM and MP4 files with a sound track and no video track (their headers are read to find out).
pub fn is_sound_file(path: &std::path::Path) -> bool {
    let Ok(f) = crate::net::open(path) else { return false };
    let mut f = crate::near::Near::with_capacity(1 << 16, f);
    let mut head = [0u8; 8];
    if f.read_exact(&mut head).is_err() {
        return false;
    }
    if flv::sniff(&head) {
        // FLV: a sound file when it has sound tags and no video tags
        return flv::read(&mut f).is_ok_and(|v| v.video.is_none() && v.audio.is_some());
    }
    if &head[..4] == b"FORM" {
        let mut kind = [0u8; 4];
        return f.read_exact(&mut kind).is_ok() && matches!(&kind, b"AIFF" | b"AIFC");
    }
    if &head[..4] == b"RIFF" {
        // AVI: a sound file when it has no video stream with data
        let mut h = [0u8; 4];
        if f.read_exact(&mut h).is_ok() && &h == b"AVI " {
            return crate::avi::read(&mut f).is_ok_and(|a| a.video().all(|s| s.chunks.is_empty()) && a.audio().any(|s| !s.chunks.is_empty()));
        }
    }
    if &head[..4] == b"OggS" {
        // Ogg: a sound file unless it holds a Theora video stream
        let theora = crate::net::open(path).ok().and_then(|f| ogg::Stream::open(crate::near::Near::with_capacity(1 << 16, f), |d| d.starts_with(b"\x80theora")).ok());
        return theora.is_none();
    }
    // CAF: a sound file, so that opening it says why it does not play
    if matches!(&head[..4], b"RIFF" | b"RF64" | b"BW64" | b"fLaC" | b"OggS" | b"caff") || head[..3] == *b"ID3" || mpa::Frames::sniff(&head).is_some() || raw::Raw::sniff(&head).is_some() {
        return true;
    }
    // a live address (radio) joined mid-stream begins anywhere in a frame: sound when MP3 or ADTS frames follow, read
    // only as far as needed (a slow station sends 64 KB in seconds); an MPEG stream goes on to be looked at below
    if crate::net::is_live(path) {
        let mut buf = head.to_vec();
        let mut chunk = [0u8; 4096];
        let mpeg = |b: &[u8]| b.len() >= 188 * 5 && crate::mpeg::sniff(b);
        while buf.len() < 64 << 10 && !mpeg(&buf) {
            if stream::has_frames(&buf) {
                return true;
            }
            match f.read(&mut chunk) {
                Ok(0) | Err(_) => return stream::has_frames(&buf),
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
            }
        }
        if !mpeg(&buf) {
            return stream::has_frames(&buf);
        }
    }
    if u32::from_be_bytes(head[..4].try_into().unwrap()) != mkv::id::EBML && &head[4..8] != b"ftyp" && crate::demux::is_mpeg(&mut f).unwrap_or(false) {
        // MPEG: a sound file when its first program has no video stream
        return mpeg::read(&mut f).is_ok_and(|m| {
            let p = m.programs.first().map(|p| p.number);
            !m.video().any(|s| Some(s.program) == p) && m.audio().any(|s| Some(s.program) == p)
        });
    }
    // an MP3 or ADTS file with junk before its first frame: by its name
    let ext = path.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase());
    if let Some(kind) = match ext.as_deref() {
        Some("ac3" | "eac3" | "ec3") => Some(raw::Kind::Ac3),
        Some("dts") => Some(raw::Kind::Dts),
        _ => None,
    } {
        return raw::Raw::open(&mut f, kind).is_ok();
    }
    if let Some(kind) = match ext.as_deref() {
        Some("mp3") => Some(mpa::Kind::Mp3),
        Some("aac" | "adts") => Some(mpa::Kind::Adts),
        _ => None,
    } {
        return mpa::Frames::open(&mut f, kind).is_ok();
    }
    if f.seek(SeekFrom::Start(0)).is_err() {
        return false;
    }
    if u32::from_be_bytes(head[..4].try_into().unwrap()) == mkv::id::EBML {
        return mkv::read(&mut f).is_ok_and(|m| m.video_track().is_none() && m.sound_tracks().next().is_some());
    }
    if &head[4..8] == b"ftyp" {
        return mp4::read(&mut f).is_ok_and(|m| m.video_track().is_none() && !m.tracks.iter().any(|t| &t.handler == b"vide") && m.sound_track().is_some());
    }
    false
}

fn io<T>(r: std::io::Result<T>) -> Result<T> {
    r.map_err(|e| format!("can't read the file: {e}"))
}

/// Matroska's Xiph-laced CodecPrivate of A_VORBIS: the three header packets.
fn xiph_headers(d: &[u8]) -> Result<Vec<&[u8]>> {
    let bad = || "damaged file: the Vorbis headers in CodecPrivate do not parse".to_string();
    let count = *d.first().ok_or_else(bad)? as usize + 1;
    let mut p = 1;
    let mut sizes = Vec::new();
    for _ in 0..count - 1 {
        let mut n = 0usize;
        loop {
            let v = *d.get(p).ok_or_else(bad)?;
            p += 1;
            n += v as usize;
            if v < 255 {
                break;
            }
        }
        sizes.push(n);
    }
    let mut out = Vec::new();
    for n in sizes {
        out.push(d.get(p..p + n).ok_or_else(bad)?);
        p += n;
    }
    out.push(&d[p.min(d.len())..]);
    Ok(out)
}

fn vorbis_dec(id: &[u8], setup: &[u8]) -> Result<(Dec, Info)> {
    let d = vorbis::Decoder::new(id, setup)?;
    let ch = d.ident.channels as u32;
    if ch > VORBIS_CHANNELS {
        return Err(format!("Vorbis with {ch} channels is not supported (1 to 8 are)"));
    }
    let info = Info { codec: "Vorbis", rate: d.ident.rate, channels: ch, mask: flac::default_mask(ch), float: true, ..Default::default() };
    Ok((Dec::Vorbis(Box::new(d)), info))
}

/// Packets decoded before a seek target: MP3 (the bit reservoir reaches back up to 511 octets, several frames
/// at low bit rates, and the filter bank overlaps one more) and AAC (the transform overlaps one frame).
const MP3_BACK: u64 = 10;
const AAC_BACK: u64 = 2;
/// HE-AAC: the high sound's levels are steps from the frame before until a frame starts them afresh.
const HE_BACK: u64 = 16;

/// A decoder for an AAC AudioSpecificConfig (the stream's limits checked first).
fn aac_dec(config: &[u8]) -> Result<Dec> {
    let c = aac::parse_config(config)?;
    if let Some(why) = c.unsupported() {
        return Err(why);
    }
    let input = own::Input::Aac { config: config.to_vec(), rate: c.rate, channels: c.channels };
    Ok(Dec::Own(Box::new(own::Decoder::new(input)?)))
}

/// An MP3 decoder for the stream whose first frame is `first`.
fn mp3_dec(first: &[u8]) -> Result<Dec> {
    let h = mpa::mp3_header(first).ok_or("damaged file: the first MP3 frame's header does not parse (or it is not layer 3)")?;
    Ok(Dec::Own(Box::new(own::Decoder::new(own::Input::Mp3 { rate: h.rate, channels: h.channels })?)))
}

/// Packets decoded before a seek target for MPEG audio layers I and II: no bit reservoir, so the synthesis filter
/// bank's 512-sample overlap alone (one layer II frame, two of layer I's 384-sample frames) and one more.
fn mpa_back(layer: u8) -> u64 {
    if layer == 1 {
        3
    } else {
        2
    }
}

/// The codec name of an MPEG audio layer (as ffprobe names them).
fn mpa_codec(layer: u8) -> &'static str {
    match layer {
        1 => "MP1",
        2 => "MP2",
        _ => "MP3",
    }
}

/// The decoder's input for an MPEG audio stream of a layer.
fn mpa_input(layer: u8, rate: u32, channels: u32) -> own::Input {
    if layer == 3 {
        own::Input::Mp3 { rate, channels }
    } else {
        own::Input::Mpa { layer, rate, channels }
    }
}

/// A decoder for the MPEG audio stream (any layer) whose first frame is `first`, with its track
/// information, the samples in a frame and the packets to decode before a seek target.
fn mpa_dec(first: &[u8]) -> Result<(Dec, Info, i64, u64)> {
    let h = mpa::mpa_header(first).ok_or("damaged file: the first MPEG audio frame's header does not parse")?;
    let back = if h.layer == 3 { MP3_BACK } else { mpa_back(h.layer) };
    let d = own::Decoder::new(mpa_input(h.layer, h.rate, h.channels))?;
    Ok((Dec::Own(Box::new(d)), own_info(mpa_codec(h.layer)), h.samples as i64, back))
}

fn own_info(codec: &'static str) -> Info {
    Info { codec, float: true, ..Default::default() }
}

/// An ALAC decoder for a magic cookie, its track information (integer samples) and the samples
/// in a full packet.
fn alac_dec(cookie: &[u8]) -> Result<(Dec, Info, i64)> {
    let c = alac::parse(cookie)?;
    let input = own::Input::Alac { cookie: c.data.clone(), frame: c.frame, rate: c.rate, channels: c.channels, bits: c.bits };
    let d = own::Decoder::new(input)?;
    Ok((Dec::Own(Box::new(d)), Info { codec: "ALAC", bits: c.bits, float: false, ..Default::default() }, c.frame as i64))
}

/// Seek pre-roll for Opus (RFC 7845 4.6: at least 80 ms), in samples at 48 kHz.
const OPUS_PREROLL: i64 = 3840;

fn opus_dec(head: &opus::Head) -> Result<(Dec, Info)> {
    let d = opus::Decoder::new(head)?;
    let ch = head.channels as u32;
    let info = Info { codec: "Opus", rate: opus::RATE, channels: ch, mask: flac::default_mask(ch), float: true, ..Default::default() };
    Ok((Dec::Opus(Box::new(d)), info))
}

/// The metadata blocks of an MP4 dfLa box (a full box, version 0: a reader stops at other versions).
fn dfla_metadata(config: &[u8]) -> Result<&[u8]> {
    match config {
        [0, 0, 0, 0, rest @ ..] => Ok(rest),
        [v, _, _, _, ..] if *v != 0 => Err(format!("FLAC in MP4: dfLa version {v} is not supported (0 is)")),
        [_, _, _, _, ..] => Err("damaged file: the dfLa box's flags are not 0".into()),
        _ => Err("damaged file: the dfLa box is short".into()),
    }
}

/// An MP4 dOps box (Opus in ISOBMFF 4.3.2: a plain box; Version 0, then OpusHead's fields from the channel
/// count on, big-endian) as an OpusHead. Other versions are refused without reading further, as 4.3.2 says.
fn dops_head(d: &[u8]) -> Result<opus::Head> {
    match d.first() {
        Some(0) => {}
        Some(v) => return Err(format!("Opus in MP4: dOps version {v} is not supported (0 is)")),
        None => return Err("damaged file: the dOps box is empty".into()),
    }
    if d.len() < 11 {
        return Err("damaged file: the dOps box is short".into());
    }
    let mut h = b"OpusHead".to_vec();
    h.push(1);
    h.push(d[1]);
    h.extend(u16::from_be_bytes([d[2], d[3]]).to_le_bytes());
    h.extend(u32::from_be_bytes([d[4], d[5], d[6], d[7]]).to_le_bytes());
    h.extend(i16::from_be_bytes([d[8], d[9]]).to_le_bytes());
    h.extend(&d[10..]);
    opus::Head::parse(&h)
}

fn flac_info(meta: &flac::Metadata) -> Result<Info> {
    let i = &meta.info;
    let mask = meta.mask.filter(|m| m.count_ones() == i.channels).unwrap_or(flac::default_mask(i.channels));
    let duration = if i.total > 0 { i.total as f64 / i.rate as f64 } else { 0.0 };
    Ok(Info { codec: "FLAC", rate: i.rate, channels: i.channels, mask, bits: i.bits, float: false, duration, ..Default::default() })
}

/// The length of an ID3v2 tag at the start of the data (some FLAC files have one), else 0.
fn id3_len(h: &[u8]) -> u64 {
    if h.len() >= 10 && &h[0..3] == b"ID3" && h[6..10].iter().all(|&b| b < 0x80) {
        let size = h[6..10].iter().fold(0u64, |a, &b| (a << 7) | b as u64);
        10 + size + if h[5] & 0x10 != 0 { 10 } else { 0 }
    } else {
        0
    }
}

/// An AC-3 or E-AC-3 decoder for a stream whose first packet is `first`.
fn sync_dec(first: &[u8]) -> Result<(Dec, Info)> {
    let d = ac3::Decoder::new(first)?;
    let info = Info { codec: d.codec, rate: d.rate, channels: d.out_channels() as u32, mask: d.out_mask(), float: true, ..Default::default() };
    Ok((Dec::Ac3(Box::new(d)), info))
}

/// A DTS core decoder for a stream whose first packet is `first`.
fn dts_dec(first: &[u8]) -> Result<(Dec, Info)> {
    let d = dts::Decoder::new(first)?;
    let info = Info { codec: "DTS", rate: d.rate, channels: d.out_channels() as u32, mask: d.out_mask(), float: true, ..Default::default() };
    Ok((Dec::Dts(Box::new(d)), info))
}

/// What an AVI sound stream holds, as far as opening it needs.
enum AviSound {
    Pcm(wav::Pcm, u32, u32, u32),
    Mp3,
    /// MPEG audio layer I or II.
    Mp2,
    Ac3,
    Dts,
    /// AAC in ADTS frames (they may cross chunks).
    Adts,
    /// Raw AAC, one access unit a chunk: the AudioSpecificConfig (the format's extra data, else made from the rate
    /// and channels for AAC LC) and the rate.
    Aac { asc: Vec<u8>, rate: u32 },
}

/// The kind of an AVI sound stream from its WAVEFORMATEX (or WAVEFORMATEXTENSIBLE) tag, checked against its first
/// chunk; why not when reelport does not decode it.
fn avi_sound(file: &mut Box<dyn Source>, s: &crate::avi::Stream) -> Result<AviSound> {
    let f = &s.format;
    let which = |what: &str| format!("stream {}{}: {what}", s.number, if s.name.is_empty() { String::new() } else { format!(" ({})", s.name) });
    if f.len() < 16 {
        return Err(which("the sound format is short"));
    }
    let Some(first) = s.chunks.iter().find(|c| c.size > 0).copied() else { return Err(which("no sound data")) };
    let mut head = vec![0u8; (first.size as usize).min(4096)];
    io(file.seek(SeekFrom::Start(first.offset)))?;
    io(file.read_exact(&mut head))?;
    let channels = u16::from_le_bytes([f[2], f[3]]) as u32;
    let rate = u32::from_le_bytes(f[4..8].try_into().unwrap());
    if channels == 0 || channels > 32 || rate == 0 || rate > 768_000 {
        return Err(which(&format!("damaged sound format ({channels} channels at {rate} Hz)")));
    }
    let tag = s.format_tag();
    let sub = if tag == 0xFFFE && f.len() >= 26 { u16::from_le_bytes([f[24], f[25]]) } else { tag };
    Ok(match sub {
        1 | 3 => {
            let (pcm, rate, channels, mask) = wav::parse_fmt(f).map_err(|e| which(&e.replace("WAV", "PCM")))?;
            AviSound::Pcm(pcm, rate, channels, mask)
        }
        // MPEG audio: layer 3 frames by the MP3 decoder (a stream tagged MPEG-1 audio whose frames are layer 3
        // too), layers I and II by the MPEG audio decoder
        0x55 | 0x50 => {
            if sub == 0x55 || mpa::mp3_header(&head).is_some() {
                AviSound::Mp3
            } else {
                AviSound::Mp2
            }
        }
        0x2000 => AviSound::Ac3,
        0x2001 => AviSound::Dts,
        0xFF | 0x706D | 0x4143 | 0xA106 | 0x1600 | 0x1601 | 0x1602 | 0x1610 => {
            if mpa::adts_header(&head).is_some() {
                AviSound::Adts
            } else {
                let extra = s.audio_extra();
                // HEAACWAVEINFO (0x1610) puts 12 octets before the config
                let extra = if sub == 0x1610 && extra.len() > 12 { &extra[12..] } else { extra };
                let asc = if extra.len() >= 2 {
                    extra.to_vec()
                } else {
                    let ri = mpa::AAC_RATES.iter().position(|&r| r == rate).ok_or_else(|| which(&format!("AAC at {rate} Hz without a configuration")))? as u16;
                    ((2u16 << 11) | (ri << 7) | ((channels.min(7) as u16) << 3)).to_be_bytes().to_vec()
                };
                AviSound::Aac { asc, rate }
            }
        }
        t => return Err(which(&format!("sound format 0x{t:04x} is not one reelport decodes"))),
    })
}

/// AC-3 or DTS in a WAV file's PCM (the S/PDIF form of IEC 61937, or DTS frames in place of PCM): refused.
fn spdif_in_wav(file: &mut Box<dyn Source>, w: &wav::Wav) -> bool {
    let mut d = vec![0u8; (w.len.min(1 << 14)) as usize];
    if file.seek(SeekFrom::Start(w.data)).is_err() || file.read_exact(&mut d).is_err() {
        return false;
    }
    (0..d.len().saturating_sub(16)).step_by(2).any(|i| {
        let q = &d[i..];
        // IEC 61937 burst preamble Pa Pb (0xF872, 0x4E1F) as 16-bit little-endian words; DTS sync words in any form
        q[..4] == [0x72, 0xF8, 0x1F, 0x4E] || q[..4] == [0xF8, 0x72, 0x4E, 0x1F] || dts::sync(q).is_some()
    })
}

impl Track {
    /// Opens the sound track of a file: WAV, AIFF, AIFF-C, FLAC, Ogg, or the first decodable sound track of an MP4 or
    /// Matroska/WebM file (chosen by the first octets).
    pub fn open(file: Box<dyn Source>) -> Result<Track> {
        Self::open_choice(file, None)
    }

    /// As open, with the sound track of an MP4 or Matroska file chosen by its track number (MP4 track ID,
    /// Matroska TrackNumber; None: the first one reelport decodes).
    pub fn open_choice(mut file: Box<dyn Source>, choice: Option<u64>) -> Result<Track> {
        let mut head = [0u8; 16];
        io(file.seek(SeekFrom::Start(0)))?;
        let n = io(file.read(&mut head))?;
        let head = &head[..n];
        let skip = id3_len(head);
        if skip > 0 {
            let mut h = [0u8; 4];
            io(file.seek(SeekFrom::Start(skip)))?;
            if file.read_exact(&mut h).is_ok() && &h == b"fLaC" {
                return Self::open_flac(file, skip + 4);
            }
            // an ID3 tag, then MP3 (or ADTS) frames
            let mut f = [0u8; 9];
            io(file.seek(SeekFrom::Start(skip)))?;
            let n = io(file.read(&mut f))?;
            let kind = if mpa::adts_header(&f[..n]).is_some() {
                mpa::Kind::Adts
            } else if mpa::mp2_header(&f[..n]).is_some() {
                mpa::Kind::Mp2
            } else {
                mpa::Kind::Mp3
            };
            return Self::open_frames(file, kind);
        }
        match head.get(0..4) {
            Some(b"RIFF") if head.get(8..12) == Some(b"AVI ") => Self::open_avi(file, choice),
            Some(b"RIFF") | Some(b"RF64") | Some(b"BW64") => Self::open_pcm(file, false),
            Some(b"FORM") if matches!(head.get(8..12), Some(b"AIFF" | b"AIFC")) => Self::open_pcm(file, true),
            Some(b"fLaC") => Self::open_flac(file, 4),
            Some(b"OggS") => Self::open_ogg(file),
            Some(b"caff") => Err(CAF_REFUSED.into()),
            Some(m) if flv::sniff(m) => Self::open_flv(file, choice),
            Some(m) if u32::from_be_bytes(m.try_into().unwrap()) == mkv::id::EBML => Self::open_mkv(file, choice),
            _ if head.len() >= 8 && &head[4..8] == b"ftyp" => Self::open_mp4(file, choice),
            _ if crate::demux::is_mpeg(&mut file)? => Self::open_mpeg(file, choice),
            _ if raw::Raw::sniff(head).is_some() => Self::open_raw(file, raw::Raw::sniff(head).unwrap()),
            _ => match mpa::Frames::sniff(head) {
                Some(kind) => Self::open_frames(file, kind),
                // not MP4 by its first box: MP4 still (a file without ftyp), else MP3 after junk
                None => {
                    let as_mp4 = mp4::read(&mut file);
                    io(file.seek(SeekFrom::Start(0)))?;
                    // AC-3 or DTS after junk
                    for kind in [raw::Kind::Ac3, raw::Kind::Dts] {
                        if as_mp4.is_err() && raw::Raw::open(&mut file, kind).is_ok() {
                            return Self::open_raw(file, kind);
                        }
                    }
                    io(file.seek(SeekFrom::Start(0)))?;
                    match as_mp4 {
                        Err(e) if mpa::Frames::open(&mut file, mpa::Kind::Mp3).is_err() => Err(e),
                        Err(_) => Self::open_frames(file, mpa::Kind::Mp3),
                        Ok(_) => Self::open_mp4(file, choice),
                    }
                }
            },
        }
    }

    fn new(file: Option<Box<dyn Source>>, reader: Reader, dec: Dec, info: Info) -> Track {
        Track { file, reader, dec, info, unplaced: VecDeque::new(), ready: VecDeque::new(), known_end: None, from_start: true, granule_offset: 0, restart: false, buf: Vec::new(), limit: None, own_spf: 0, own_back: 0, own_in: None, own_fixed: false, own_grid: None, delay: 0, live: None, live_at: None, lpcm_fault: 0 }
    }

    /// A sound track decoded by FFmpeg (or another Live source) from `seconds` on: float PCM in Matroska, read as it
    /// is written.
    pub fn open_live(mut live: Box<dyn Live>, seconds: f64) -> Result<Track> {
        let (file, start) = live.start_at(seconds)?;
        let mut t = Self::open_mkv_from(file, None, Some(start))?;
        if !matches!(t.dec, Dec::Pcm(_)) {
            return Err("the decoded sound is not PCM".into());
        }
        t.info.codec = "PCM float";
        t.info.container = "FFmpeg";
        t.info.duration = live.duration();
        t.live = Some(live);
        t.live_at = Some(seconds);
        Ok(t)
    }

    /// Decoded by FFmpeg: what it decodes.
    pub fn live_source(&self) -> Option<String> {
        self.live.as_ref().map(|l| l.describe())
    }

    /// The sound track `choice` of an HLS or DASH address (None: the default rendition, else the sound in the
    /// segments): AAC, or Opus from DASH WebM segments.
    pub fn open_hls(path: &std::path::Path, choice: Option<u64>) -> Result<Track> {
        let h = crate::hls::Sound::open(path, choice)?;
        if h.g711.is_some() {
            // an RTSP camera's G.711: the reader hands on 16-bit PCM (rtsp::rtp's tables)
            let info = Info { codec: "G.711", container: h.protocol(), rate: h.rate, channels: 1, mask: flac::default_mask(1), bits: 16, float: false, duration: h.duration(), tags: Vec::new() };
            let dec = Dec::Pcm(wav::Pcm { bits: 16, float: false, big_endian: false });
            return Ok(Track::new(Some(Box::new(std::io::Cursor::new(Vec::new()))), Reader::Hls(Box::new(h)), dec, info));
        }
        if let Some(head) = &h.opus_head {
            let (dec, mut info) = opus_dec(&opus::Head::parse(head)?)?;
            info.container = h.protocol();
            info.duration = h.duration();
            return Ok(Track::new(Some(Box::new(std::io::Cursor::new(Vec::new()))), Reader::Hls(Box::new(h)), dec, info));
        }
        let mut info = own_info("AAC");
        info.container = h.protocol();
        info.duration = h.duration();
        let dec = aac_dec(&h.config)?;
        // the segments are read by the HLS reader: the track's file is an empty stand-in
        let mut t = Track::new(Some(Box::new(std::io::Cursor::new(Vec::new()))), Reader::Hls(Box::new(h)), dec, info);
        t.own_back = AAC_BACK;
        t.own_start(1024)?;
        Ok(t)
    }

    /// A raw AC-3, E-AC-3 or DTS file.
    fn open_raw(mut file: Box<dyn Source>, kind: raw::Kind) -> Result<Track> {
        let mut r = raw::Raw::open(&mut file, kind)?;
        let mut first = Vec::new();
        r.read(&mut file, &mut first)?.ok_or("damaged file: no complete first frame")?;
        r.next = 0;
        let (dec, mut info) = match kind {
            raw::Kind::Ac3 => sync_dec(&first)?,
            raw::Kind::Dts => dts_dec(&first)?,
        };
        info.container = match (kind, info.codec) {
            (raw::Kind::Dts, _) => "DTS",
            (_, "E-AC-3") => "E-AC-3",
            _ => "AC-3",
        };
        info.duration = r.duration();
        Ok(Track::new(Some(file), Reader::Raw(Box::new(r)), dec, info))
    }

    /// The output layout for a sound device of `mask`/`channels` (AC-3, E-AC-3 and DTS mix down as their
    /// standards say for a mono or stereo device; other decoders leave it to the mixer). Call before decoding.
    pub fn prefer_layout(&mut self, mask: u32, channels: u32) {
        match &mut self.dec {
            Dec::Ac3(d) => {
                d.set_output(mask, channels as usize);
                self.info.channels = d.out_channels() as u32;
                self.info.mask = d.out_mask();
            }
            Dec::Dts(d) => {
                d.set_output(mask, channels as usize);
                self.info.channels = d.out_channels() as u32;
                self.info.mask = d.out_mask();
            }
            _ => {}
        }
    }

    /// Test switches for AC-3, E-AC-3 and DTS: the share of dynamic range control applied (1 by default, 0 off)
    /// and dialogue normalization on or off.
    pub fn set_options(&mut self, drc: f32, dialnorm: bool) {
        match &mut self.dec {
            Dec::Ac3(d) => {
                d.drc = drc;
                d.dialnorm = dialnorm;
            }
            Dec::Dts(d) => {
                d.drc = drc;
                d.dialnorm = dialnorm;
            }
            _ => {}
        }
    }

    /// Tools: AC-3/E-AC-3 dither off (deterministic output for comparisons).
    pub fn set_dither(&mut self, on: bool) {
        if let Dec::Ac3(d) = &mut self.dec {
            d.set_dither(on);
        }
    }

    /// Tools: DTS coding tools met so far, as JSON members (empty for other codecs).
    pub fn tool_counts(&self) -> String {
        match &self.dec {
            Dec::Dts(d) => {
                let v: Vec<String> = dts::TOOL_NAMES.iter().zip(d.tools).map(|(n, c)| format!("\"{n}\":{c}")).collect();
                format!(",\"unsupported_frames\":{},\"dts_tools\":{{{}}}", d.unsupported_frames, v.join(","))
            }
            _ => String::new(),
        }
    }

    /// Frames decoded and frames concealed (AC-3, E-AC-3, DTS), for the tools.
    pub fn frame_counts(&self) -> Option<(u64, u64)> {
        match &self.dec {
            Dec::Ac3(d) => Some((d.frames, d.bad_frames)),
            Dec::Dts(d) => Some((d.frames, d.bad_frames)),
            Dec::Own(d) if d.is_alac() => Some((d.packets, d.empty)),
            _ => None,
        }
    }

    /// An MP3 or ADTS AAC file.
    fn open_frames(mut file: Box<dyn Source>, kind: mpa::Kind) -> Result<Track> {
        let mut f = mpa::Frames::open(&mut file, kind)?;
        let (input, back, codec, container) = match kind {
            mpa::Kind::Mp3 => (own::Input::Mp3 { rate: f.rate, channels: f.channels }, MP3_BACK, "MP3", "MP3"),
            mpa::Kind::Mp2 => {
                let layer = f.layer();
                (mpa_input(layer, f.rate, f.channels), mpa_back(layer), mpa_codec(layer), mpa_codec(layer))
            }
            mpa::Kind::Adts => {
                let mut c = aac::parse_config(&f.config)?;
                if c.channel_config == 0 {
                    // (the channels stand in the first frame)
                    let mut first = Vec::new();
                    f.read(&mut file, &mut first)?;
                    f.next = 0;
                    f.config = aac::with_program(std::mem::take(&mut f.config), &first);
                    c = aac::parse_config(&f.config)?;
                }
                if let Some(why) = c.unsupported() {
                    return Err(why);
                }
                (own::Input::Aac { config: f.config.clone(), rate: c.rate, channels: c.channels }, AAC_BACK, "AAC", "ADTS")
            }
        };
        let limit = f.total.map(|t| t as i64);
        let duration = f.duration();
        let spf = f.spf as i64;
        let mut t = Track::new(Some(file), Reader::Frames(Box::new(f)), Dec::Own(Box::new(own::Decoder::new(input)?)), Info { codec, container, float: true, duration, ..Default::default() });
        t.limit = limit;
        t.own_back = back;
        t.own_start(spf)?;
        Ok(t)
    }

    /// The first packets of AAC, MPEG audio or ALAC decoded to learn the output format (SBR doubles the rate, PS
    /// makes stereo of mono), then back to the start.
    fn own_start(&mut self, spf_in: i64) -> Result<()> {
        let in_rate = match &self.dec {
            Dec::Own(d) => d.input_rate().max(1),
            _ => return Ok(()),
        };
        let mut out = Out::default();
        for _ in 0..8 {
            out.clear();
            match self.step_own(&mut out, true)? {
                Step::Block(_) if !matches!(&self.dec, Dec::Own(d) if d.may_change()) => break,
                Step::End => break,
                Step::Block(_) | Step::Again => {}
            }
        }
        let Dec::Own(d) = &mut self.dec else { unreachable!() };
        d.settle();
        if d.reaches_back() {
            self.own_back = self.own_back.max(HE_BACK);
        }
        // the probe's packets are not counted
        (d.packets, d.empty) = (0, 0);
        self.info.rate = d.rate;
        self.info.channels = d.channels;
        self.info.mask = d.mask;
        self.own_spf = spf_in * d.rate as i64 / in_rate as i64;
        self.seek(0.0)
    }

    fn open_pcm(mut file: Box<dyn Source>, aiff: bool) -> Result<Track> {
        let (w, container, bits) = if aiff {
            aiff::read(&mut file)?
        } else {
            let w = wav::read(&mut file)?;
            if !w.pcm.float && w.pcm.bits == 16 && spdif_in_wav(&mut file, &w) {
                return Err("AC-3 or DTS carried in a WAV file (the S/PDIF form) is not supported".into());
            }
            (w, if w.rf64 { "RF64" } else { "WAV" }, w.pcm.bits)
        };
        let mask = if w.mask != 0 { w.mask } else if w.channels <= 8 { flac::default_mask(w.channels) } else { 0 };
        let duration = w.len as f64 / w.frame_bytes() as f64 / w.rate as f64;
        let info = Info { codec: if w.pcm.float { "PCM float" } else { "PCM" }, container, rate: w.rate, channels: w.channels, mask, bits, float: w.pcm.float, duration, tags: Vec::new() };
        let reader = Reader::Pcm { w, at: 0, signed8: aiff && w.pcm.bits == 8 };
        Ok(Track::new(Some(file), reader, Dec::Pcm(w.pcm), info))
    }

    fn open_flac(mut file: Box<dyn Source>, at: u64) -> Result<Track> {
        let len = io(file.seek(SeekFrom::End(0)))?;
        io(file.seek(SeekFrom::Start(at)))?;
        let mut meta = flac::Metadata::default();
        let mut pos = at;
        let mut first = true;
        loop {
            let mut h = [0u8; 4];
            file.read_exact(&mut h).map_err(|_| "damaged FLAC file: the metadata ends early")?;
            let size = u32::from_be_bytes([0, h[1], h[2], h[3]]) as usize;
            let mut body = vec![0u8; size];
            file.read_exact(&mut body).map_err(|_| "damaged FLAC file: a metadata block is cut short")?;
            flac::add_block(&mut meta, h[0] & 0x7F, &body, first)?;
            first = false;
            pos += 4 + size as u64;
            if h[0] & 0x80 != 0 {
                break;
            }
        }
        let mut info = flac_info(&meta)?;
        info.container = "FLAC";
        info.tags = meta.comments.clone();
        let dec = Dec::Flac(Box::new(flac::Decoder::new(meta.info)));
        Ok(Track::new(Some(file), Reader::Flac { first: pos, len, buf: Vec::new(), buf_at: pos, meta: Box::new(meta) }, dec, info))
    }

    fn open_ogg(file: Box<dyn Source>) -> Result<Track> {
        let mut s = ogg::Stream::open(file, |p| (p.len() >= 7 && &p[..7] == b"\x01vorbis") || (p.len() >= 13 && &p[..5] == b"\x7FFLAC") || (p.len() >= 19 && &p[..8] == b"OpusHead"))?;
        let first = s.packet()?.ok_or("damaged Ogg file: the stream has no packets")?;
        if first.data.starts_with(b"OpusHead") {
            // Opus in Ogg (RFC 7845 3): OpusHead, then OpusTags, then the audio
            let head = opus::Head::parse(&first.data)?;
            let tags = s.packet()?.ok_or("damaged Ogg Opus file: no OpusTags header")?;
            if !tags.data.starts_with(b"OpusTags") {
                return Err("damaged Ogg Opus file: the second packet is not OpusTags".into());
            }
            let (dec, mut info) = opus_dec(&head)?;
            info.container = "Ogg";
            // OpusTags (RFC 7845 5.2): the signature, then a Vorbis comment block
            info.tags = flac::comments(&tags.data[8..]);
            s.data_start = s.pages.pos;
            let mut t = Track::new(None, Reader::Ogg(Box::new(s)), dec, info);
            t.granule_offset = head.pre_skip as i64;
            t.info.duration = t.ogg_duration();
            return Ok(t);
        }
        if first.data[0] == 1 {
            let comment = s.packet()?.ok_or("damaged Ogg Vorbis file: no comment header")?;
            if comment.data.first() != Some(&3) {
                return Err("damaged Ogg Vorbis file: the second packet is not the comment header".into());
            }
            let setup = s.packet()?.ok_or("damaged Ogg Vorbis file: no setup header")?;
            let (dec, mut info) = vorbis_dec(&first.data, &setup.data)?;
            info.container = "Ogg";
            // the comment header: packet type 3 and "vorbis", then the comments (Vorbis I 5.2.1)
            info.tags = flac::comments(comment.data.get(7..).unwrap_or_default());
            s.data_start = s.pages.pos;
            let mut t = Track::new(None, Reader::Ogg(Box::new(s)), dec, info);
            t.info.duration = t.ogg_duration();
            return Ok(t);
        }
        // FLAC in Ogg (RFC 9639 10.1): the first packet holds the streaminfo, then one metadata block a packet
        let d = &first.data;
        if d.len() < 13 + 4 + 34 || &d[9..13] != b"fLaC" {
            return Err("damaged Ogg FLAC file: the first packet is short".into());
        }
        let mut meta = flac::Metadata::default();
        flac::add_block(&mut meta, d[13] & 0x7F, &d[17..17 + 34], true)?;
        let mut last = d[13] & 0x80 != 0;
        // the count of header packets after this one; 0 is "unknown": then the block marked last ends them
        let mut headers = u16::from_be_bytes([d[7], d[8]]) as usize;
        let counted = headers > 0;
        while !last && (headers > 0 || !counted) {
            let p = s.packet()?.ok_or("damaged Ogg FLAC file: the metadata ends early")?;
            if p.data.len() < 4 {
                return Err("damaged Ogg FLAC file: a metadata packet is short".into());
            }
            flac::add_block(&mut meta, p.data[0] & 0x7F, &p.data[4..], false)?;
            last = p.data[0] & 0x80 != 0;
            headers = headers.saturating_sub(1);
        }
        s.data_start = s.pages.pos;
        let mut info = flac_info(&meta)?;
        info.container = "Ogg";
        info.tags = meta.comments.clone();
        let dec = Dec::Flac(Box::new(flac::Decoder::new(meta.info)));
        let mut t = Track::new(None, Reader::Ogg(Box::new(s)), dec, info);
        if meta.info.total == 0 {
            // total samples unknown (RFC 9639 8.2; FFmpeg writes 0 in Ogg): the last granule position counts
            // the samples through the last frame (RFC 9639 10.1)
            t.info.duration = t.ogg_duration();
        }
        Ok(t)
    }

    /// The last page's granule position over the rate (Vorbis, Opus and FLAC in Ogg).
    fn ogg_duration(&mut self) -> f64 {
        let Reader::Ogg(s) = &mut self.reader else { return 0.0 };
        let keep = s.pages.pos;
        let len = s.pages.len;
        s.pages.pos = len.saturating_sub(1 << 16).max(s.data_start);
        let mut g = None;
        while let Ok(Some((p, _))) = s.pages.next_page() {
            if p.serial == s.serial && p.granule != -1 {
                g = Some(p.granule);
            }
        }
        s.pages.pos = keep;
        g.map_or(0.0, |g| (g - self.granule_offset).max(0) as f64 / self.info.rate.max(1) as f64)
    }

    /// FFmpeg started again at `seconds` (not when it was just started there and nothing was taken since).
    fn seek_live(&mut self, seconds: f64) -> Result<()> {
        // just started at or a little before there, nothing taken since: the pipeline drops what comes before
        if self.live_at.is_some_and(|at| at <= seconds + 1e-6 && seconds - at < 0.25) {
            return Ok(());
        }
        let Some(live) = self.live.as_mut() else { return Ok(()) };
        // the old process ends with its pipe before the new one starts
        self.file = None;
        let (mut file, start) = live.start_at(seconds)?;
        let m = mkv::read_live(&mut file, start)?;
        let t = m.sound_tracks().next().ok_or("FFmpeg's output has no sound track")?.number;
        self.reader = Reader::Mkv { walker: Box::new(mkv::Walker::new(&m, t)), m: Box::new(m), delay: 0, preroll: 0 };
        self.file = Some(file);
        self.ready.clear();
        self.unplaced.clear();
        self.known_end = None;
        self.live_at = Some(seconds);
        Ok(())
    }

    fn open_mkv(file: Box<dyn Source>, choice: Option<u64>) -> Result<Track> {
        Self::open_mkv_from(file, choice, None)
    }

    /// `live`: the Matroska is read as it is written (a pipe), its times counted from there (nanoseconds).
    fn open_mkv_from(mut file: Box<dyn Source>, choice: Option<u64>, live: Option<i64>) -> Result<Track> {
        let m = match live {
            Some(start) => mkv::read_live(&mut file, start)?,
            None => mkv::read(&mut file)?,
        };
        let mut names = Vec::new();
        for t in m.sound_tracks().filter(|t| choice.is_none_or(|c| c == t.number)) {
            if t.encoded {
                names.push(format!("{} (compressed inside the file)", t.codec_id));
                continue;
            }
            let a = t.audio.clone().unwrap_or_default();
            let mut alac_frame = 0;
            let mut mpa_frame: Option<(i64, u64)> = None;
            let made = match t.codec_id.as_str() {
                "A_VORBIS" => {
                    let h = xiph_headers(&t.private)?;
                    if h.len() != 3 {
                        return Err("damaged file: A_VORBIS CodecPrivate does not hold three headers".into());
                    }
                    Some(vorbis_dec(h[0], h[2])?)
                }
                // CodecPrivate is the OpusHead (draft-ietf-cellar-codec 3.4.32)
                "A_OPUS" => Some(opus_dec(&opus::Head::parse(&t.private)?)?),
                "A_FLAC" => {
                    let p = &t.private;
                    if p.len() < 4 || &p[..4] != b"fLaC" {
                        return Err("damaged file: A_FLAC CodecPrivate does not start with fLaC".into());
                    }
                    let (meta, _) = flac::parse_metadata(&p[4..])?;
                    Some((Dec::Flac(Box::new(flac::Decoder::new(meta.info))), flac_info(&meta)?))
                }
                id @ ("A_PCM/INT/LIT" | "A_PCM/INT/BIG" | "A_PCM/FLOAT/IEEE") => {
                    let bits = a.bit_depth.unwrap_or(16) as u32;
                    let float = id.ends_with("IEEE");
                    let ok = if float { matches!(bits, 32 | 64) } else { matches!(bits, 8 | 16 | 24 | 32) };
                    let (ch, rate) = (a.channels as u32, a.rate.round() as u32);
                    if !ok || ch == 0 || ch > 8 || rate == 0 {
                        return Err(format!("{id} with {bits} bits, {ch} channels at {rate} Hz is not supported"));
                    }
                    let pcm = wav::Pcm { bits, float, big_endian: id.ends_with("BIG") };
                    Some((Dec::Pcm(pcm), Info { codec: if float { "PCM float" } else { "PCM" }, rate, channels: ch, mask: flac::default_mask(ch), bits, float, ..Default::default() }))
                }
                // CodecPrivate is the AudioSpecificConfig; the older ids name the profile and carry none
                "A_AAC" if !t.private.is_empty() => Some((aac_dec(&t.private)?, own_info("AAC"))),
                id if id.starts_with("A_AAC") => {
                    let aot = if id.contains("/MAIN") { 1 } else if id.contains("/SSR") { 3 } else if id.contains("/LTP") { 4 } else { 2 };
                    let rate = a.rate.round() as u32;
                    let ri = mpa::AAC_RATES.iter().position(|&r| r == rate).ok_or_else(|| format!("{id} at {rate} Hz: no AAC rate index"))? as u16;
                    let cc = if a.channels == 8 { 7 } else { a.channels.min(15) as u16 };
                    let asc = ((aot as u16) << 11) | (ri << 7) | (cc << 3);
                    Some((aac_dec(&asc.to_be_bytes())?, own_info("AAC")))
                }
                "A_AC3" | "A_EAC3" | "A_DTS" | "A_AC3/BSID9" | "A_AC3/BSID10" => {
                    // no CodecPrivate: the decoder is set up from the first block
                    let mut w = mkv::Walker::new(&m, t.number);
                    let mut b = Vec::new();
                    w.read(&mut file, &m, &mut b)?.ok_or("no sound blocks")?;
                    Some(if t.codec_id == "A_DTS" { dts_dec(&b)? } else { sync_dec(&b)? })
                }
                "A_MPEG/L3" | "A_MPEG/L2" | "A_MPEG/L1" => {
                    // set up from the first block whose header parses (its layer, rate and mode, whatever the track
                    // says): the first one, in a file that isn't damaged
                    let mut w = mkv::Walker::new(&m, t.number);
                    let mut b = Vec::new();
                    w.read(&mut file, &m, &mut b)?.ok_or("no sound blocks")?;
                    for _ in 0..32 {
                        if mpa::mpa_header(&b).is_some() {
                            break;
                        }
                        b.clear();
                        if w.read(&mut file, &m, &mut b)?.is_none() {
                            break;
                        }
                    }
                    let (dec, info, spf, back) = mpa_dec(&b)?;
                    mpa_frame = Some((spf, back));
                    Some((dec, info))
                }
                // CodecPrivate is the magic cookie (draft-ietf-cellar-codec 3.4.14)
                "A_ALAC" => {
                    let (dec, info, frame) = alac_dec(&t.private)?;
                    alac_frame = frame;
                    Some((dec, info))
                }
                _ => None,
            };
            match made {
                Some((dec, mut info)) => {
                    info.container = if m.doc_type == "webm" { "WebM" } else { "Matroska" };
                    info.duration = m.duration.unwrap_or(0.0);
                    let walker = mkv::Walker::new(&m, t.number);
                    let mut delay = t.codec_delay.min(i64::MAX as u64) as i64;
                    let mut preroll = t.seek_pre_roll.min(1 << 40) as i64;
                    if let Dec::Opus(d) = &dec {
                        // CodecDelay is required for Opus; a file without it gets the pre-skip, which it encodes
                        if delay == 0 {
                            delay = d.head.pre_skip as i64 * 1_000_000_000 / 48_000;
                        }
                        preroll = preroll.max(80_000_000);
                    } else if matches!(dec, Dec::Vorbis(_)) {
                        preroll = preroll.max(100_000_000);
                    } else if matches!(dec, Dec::Ac3(_) | Dec::Dts(_)) {
                        // one frame before the target fills the transform's (filter bank's) overlap
                        preroll = preroll.max(64_000_000);
                    }
                    let mf = match &dec {
                        // ALAC packets stand alone: no pre-roll
                        Dec::Own(_) if alac_frame > 0 => Some((alac_frame, 0)),
                        Dec::Own(d) => {
                            let (spf, back) = match mpa_frame {
                                Some((spf, back)) => (spf as u64, back),
                                None => (1024, AAC_BACK),
                            };
                            let rate = if mpa_frame.is_some() { d.rate as f64 } else { a.rate };
                            preroll = preroll.max((back * spf * 1_000_000_000) as i64 / rate.max(1.0) as i64);
                            Some((spf as i64, back))
                        }
                        _ => None,
                    };
                    let mut tr = Track::new(Some(file), Reader::Mkv { m: Box::new(m.clone()), walker: Box::new(walker), delay, preroll }, dec, info);
                    if let Some((spf, back)) = mf {
                        tr.own_back = back;
                        tr.own_fixed = alac_frame > 0;
                        tr.own_start(spf)?;
                    }
                    return Ok(tr);
                }
                None => names.push(t.codec_id.clone()),
            }
        }
        Err(if names.is_empty() { "no sound track".into() } else { format!("no sound track in a codec reelport decodes ({} found)", names.join(", ")) })
    }

    fn open_mp4(mut file: Box<dyn Source>, choice: Option<u64>) -> Result<Track> {
        let movie = mp4::read(&mut file)?;
        Self::open_mp4_movie(file, &movie, choice)
    }

    /// A sound track of an MP4 file whose movie is read already (the probe has it: the index is not read twice).
    pub fn open_mp4_movie(mut file: Box<dyn Source>, movie: &mp4::Movie, choice: Option<u64>) -> Result<Track> {
        let pick = match choice {
            Some(c) => movie.tracks.iter().find(|t| &t.handler == b"soun" && t.config.is_some() && !t.samples.is_empty() && t.id as u64 == c),
            None => movie.sound_track(),
        };
        let Some(t) = pick.cloned() else {
            let what: Vec<String> = movie.tracks.iter().filter(|t| &t.handler == b"soun").map(|t| t.codec.iter().map(|&c| if c.is_ascii_graphic() { c as char } else { '?' }).collect()).collect();
            return Err(if what.is_empty() { "no sound track".into() } else { format!("no sound track in a codec reelport decodes ({} found)", what.join(", ")) });
        };
        let (kind, config) = t.config.clone().unwrap_or_default();
        let mut mf = None;
        let (dec, mut info) = if matches!(&kind, b"dac3" | b"dec3" | b"ddts") {
            let s = *t.samples.first().ok_or("no sound samples")?;
            let mut b = Vec::new();
            mp4::read_sample(&mut file, &s, &mut b)?;
            if &kind == b"ddts" {
                dts_dec(&b)?
            } else {
                sync_dec(&b)?
            }
        } else if &kind == b"dOps" {
            opus_dec(&dops_head(&config)?)?
        } else if &kind == b"alac" {
            // a full box: version 0 and flags, then the magic cookie
            match config.first() {
                Some(0) if config.len() >= 4 => {}
                Some(v) if *v != 0 => return Err(format!("ALAC in MP4: 'alac' box version {v} is not supported (0 is)")),
                _ => return Err("damaged file: the 'alac' box is short".into()),
            }
            let (dec, info, frame) = alac_dec(&config[4..])?;
            mf = Some((frame, 0));
            (dec, info)
        } else if &kind == b"esds" {
            let (oti, dsi) = aac::esds(&config)?;
            match oti {
                // MPEG-4 audio (AAC), MPEG-2 AAC main, LC, SSR
                0x40 | 0x66..=0x68 => {
                    let asc = if dsi.is_empty() || oti != 0x40 {
                        let aot: u16 = match oti {
                            0x66 => 1,
                            0x68 => 3,
                            _ => 2,
                        };
                        let ri = mpa::AAC_RATES.iter().position(|&r| r == t.sample_rate).ok_or("damaged file: an AAC track without a configuration at a rate AAC does not have")? as u16;
                        ((aot << 11) | (ri << 7) | (t.channels.min(15) << 3)).to_be_bytes().to_vec()
                    } else {
                        dsi
                    };
                    mf = Some((1024, AAC_BACK));
                    (aac_dec(&asc)?, own_info("AAC"))
                }
                // MPEG-1 and MPEG-2 audio: the layer from the first frame's header
                0x6B | 0x69 => {
                    let s = *t.samples.first().ok_or("no sound samples")?;
                    let mut b = Vec::new();
                    mp4::read_sample(&mut file, &s, &mut b)?;
                    let (dec, info, spf, back) = mpa_dec(&b)?;
                    mf = Some((spf, back));
                    (dec, info)
                }
                // DTS by the MP4 registration authority's object types (0xA9 core, 0xAA to 0xAC DTS-HD): samples
                // are DTS frames, their core decoded
                0xA9..=0xAC => {
                    let s = *t.samples.first().ok_or("no sound samples")?;
                    let mut b = Vec::new();
                    mp4::read_sample(&mut file, &s, &mut b)?;
                    dts_dec(&b)?
                }
                o => return Err(format!("no sound track in a codec reelport decodes (MPEG-4 object type 0x{o:02x} found)")),
            }
        } else {
            let (meta, _) = flac::parse_metadata(dfla_metadata(&config)?)?;
            (Dec::Flac(Box::new(flac::Decoder::new(meta.info))), flac_info(&meta)?)
        };
        info.container = "MP4";
        info.duration = t.seconds(t.edit_end.unwrap_or(t.media_end));
        let end = t.edit_end.unwrap_or(t.media_end);
        let scale = t.timescale.max(1) as i128;
        let mut tr = Track::new(Some(file), Reader::Mp4 { track: Box::new(t), next: 0 }, dec, info);
        if let Some((spf, back)) = mf {
            tr.own_back = back;
            tr.own_fixed = tr.info.codec == "ALAC";
            tr.own_start(spf)?;
            tr.limit = Some((end as i128 * tr.info.rate as i128 / scale) as i64);
        }
        Ok(tr)
    }

    /// The first decodable sound stream of an AVI file (`choice`: its stream number), streams marked disabled
    /// last.
    fn open_avi(mut file: Box<dyn Source>, choice: Option<u64>) -> Result<Track> {
        let a = crate::avi::read(&mut file)?;
        let mut picks: Vec<&crate::avi::Stream> = a.audio().filter(|s| choice.is_none_or(|c| c == s.number as u64)).collect();
        picks.sort_by_key(|s| s.disabled());
        let mut names = Vec::new();
        for s in picks {
            match avi_sound(&mut file, s) {
                Ok(kind) => {
                    let s = s.clone();
                    return Self::open_avi_stream(file, &s, kind);
                }
                Err(why) => names.push(why),
            }
        }
        Err(if names.is_empty() { "no sound track".into() } else { format!("no sound track in a codec reelport decodes ({})", names.join("; ")) })
    }

    fn open_avi_stream(file: Box<dyn Source>, s: &crate::avi::Stream, kind: AviSound) -> Result<Track> {
        let header = s.header_seconds();
        let mut t = match kind {
            AviSound::Pcm(pcm, rate, channels, mask) => {
                let chunks = crate::avi::Chunks::new(file, &s.chunks);
                let fb = pcm.bytes() as u64 * channels as u64;
                let len = chunks.len() - chunks.len() % fb.max(1);
                let w = wav::Wav { pcm, rate, channels, mask, data: 0, len, rf64: false };
                let mask = if mask != 0 { mask } else if channels <= 8 { flac::default_mask(channels) } else { 0 };
                let duration = len as f64 / fb.max(1) as f64 / rate as f64;
                let info = Info { codec: if pcm.float { "PCM float" } else { "PCM" }, rate, channels, mask, bits: pcm.bits, float: pcm.float, duration, ..Default::default() };
                Track::new(Some(Box::new(chunks)), Reader::Pcm { w, at: 0, signed8: false }, Dec::Pcm(pcm), info)
            }
            AviSound::Mp3 => Self::open_frames(Box::new(crate::avi::Chunks::new(file, &s.chunks)), mpa::Kind::Mp3)?,
            AviSound::Mp2 => Self::open_frames(Box::new(crate::avi::Chunks::new(file, &s.chunks)), mpa::Kind::Mp2)?,
            AviSound::Adts => Self::open_frames(Box::new(crate::avi::Chunks::new(file, &s.chunks)), mpa::Kind::Adts)?,
            AviSound::Ac3 => Self::open_raw(Box::new(crate::avi::Chunks::new(file, &s.chunks)), raw::Kind::Ac3)?,
            AviSound::Dts => Self::open_raw(Box::new(crate::avi::Chunks::new(file, &s.chunks)), raw::Kind::Dts)?,
            AviSound::Aac { asc, rate } => {
                // raw AAC: one access unit a chunk, 1024 samples each
                let mut tr = mp4::Track { handler: *b"soun", timescale: rate, sample_rate: rate, ..Default::default() };
                for (k, c) in s.chunks.iter().filter(|c| c.size > 0).enumerate() {
                    let at = k as i64 * 1024;
                    tr.samples.push(mp4::Sample { offset: c.offset, size: c.size, dts: at, pts: at, key: true });
                }
                tr.media_end = tr.samples.len() as i64 * 1024;
                let end = tr.media_end;
                let mut t = Track::new(Some(file), Reader::Mp4 { track: Box::new(tr), next: 0 }, aac_dec(&asc)?, own_info("AAC"));
                t.own_back = AAC_BACK;
                t.own_start(1024)?;
                t.limit = Some((end as i128 * t.info.rate as i128 / rate.max(1) as i128) as i64);
                t.info.duration = end as f64 / rate.max(1) as f64;
                t
            }
        };
        t.info.container = "AVI";
        // compressed sound: the stream header's length when it gives one (the readers estimate past 8 MB)
        if header > 0.0 && t.info.codec != "PCM" && t.info.codec != "PCM float" && t.info.codec != "AAC" {
            t.info.duration = header;
        }
        // dwStart: the stream begins that far into the file, as the video's pictures do (FFmpeg places both there)
        let late = s.unit().map_or(0.0, |u| s.start as f64 * u);
        if late > 0.0 && late.is_finite() {
            t.delay = (late * t.info.rate as f64).round() as i64;
            if t.info.duration > 0.0 {
                t.info.duration += late;
            }
        }
        Ok(t)
    }

    /// The sound of an FLV file (`choice`: flv::SOUND_ID, or None): AAC (its AudioSpecificConfig from the AAC
    /// sequence header), MP3, or linear PCM (8-bit unsigned or 16-bit little-endian at SoundRate's rate).
    fn open_flv(mut file: Box<dyn Source>, choice: Option<u64>) -> Result<Track> {
        let f = flv::read(&mut file)?;
        if choice.is_some_and(|c| c != flv::SOUND_ID) {
            return Err("no such sound track".into());
        }
        let Some(a) = f.audio.as_ref() else { return Err("no sound track".into()) };
        if let Some(why) = f.sound_refusal() {
            return Err(format!("no sound track in a codec reelport decodes ({why})"));
        }
        let st = Box::new(flv::SoundTrack::open(&f));
        let mut mf = None;
        let (dec, info) = match a.head.format {
            10 => {
                mf = Some((1024, AAC_BACK));
                (aac_dec(a.config.as_deref().unwrap_or_default())?, own_info("AAC"))
            }
            2 | 14 => {
                let first = a.first.as_deref().ok_or("no sound data")?;
                let h = mpa::mp3_header(first).ok_or("damaged file: the first MP3 frame's header does not parse (or it is not layer 3)")?;
                mf = Some((h.samples as i64, MP3_BACK));
                (mp3_dec(first)?, own_info("MP3"))
            }
            _ => {
                // linear PCM (format 0, platform endian, taken as little-endian like format 3)
                let bits = if a.head.bits16 { 16 } else { 8 };
                let channels = if a.head.stereo { 2 } else { 1 };
                let pcm = wav::Pcm { bits, float: false, big_endian: false };
                (Dec::Pcm(pcm), Info { codec: "PCM", rate: flv::pcm_rate(a.head.rate), channels, mask: flac::default_mask(channels), bits, float: false, ..Default::default() })
            }
        };
        let duration = f.duration();
        let mut t = Track::new(Some(file), Reader::Flv(st), dec, info);
        t.info.container = "FLV";
        t.info.duration = duration;
        if let Some((spf, back)) = mf {
            t.own_back = back;
            t.own_start(spf)?;
        }
        Ok(t)
    }

    /// The first decodable sound stream of an MPEG transport or program stream (`choice`: its number: TS the PID,
    /// PS the stream_id, times 256 plus the sub-stream number for private stream 1); with no choice, the first
    /// program's.
    fn open_mpeg(mut file: Box<dyn Source>, choice: Option<u64>) -> Result<Track> {
        let m = mpeg::read(&mut file)?;
        let prog = m.programs.first().map(|p| p.number);
        let picks: Vec<usize> = (0..m.streams.len())
            .filter(|&i| m.streams[i].es.kind() == mpeg::Kind::Audio)
            .filter(|&i| match choice {
                Some(c) => m.streams[i].number() == c,
                None => Some(m.streams[i].program) == prog,
            })
            .collect();
        let mut names = Vec::new();
        for si in picks {
            let s = &m.streams[si];
            let label = |why: &str| format!("stream {:#x} ({}): {why}", s.number(), s.es.name());
            if let Some(why) = s.refusal() {
                names.push(label(&why));
                continue;
            }
            match Self::mpeg_decoder(&mut file, &m, si) {
                Ok((st, dec, mut info, mf)) => {
                    info.container = m.container();
                    info.duration = m.seconds(s);
                    let mut t = Track::new(Some(file), Reader::Mpeg(st), dec, info);
                    if let Some((spf, back)) = mf {
                        t.own_back = back;
                        t.own_start(spf)?;
                    }
                    return Ok(t);
                }
                Err(e) => names.push(label(&e)),
            }
        }
        Err(if names.is_empty() { "no sound track".into() } else { format!("no sound track in a codec reelport decodes ({})", names.join("; ")) })
    }

    /// The decoder for an MPEG sound stream, set up from its first frame.
    #[allow(clippy::type_complexity)]
    fn mpeg_decoder(file: &mut Box<dyn Source>, m: &mpeg::Mpeg, si: usize) -> Result<(Box<mpeg::SoundTrack>, Dec, Info, Option<(i64, u64)>)> {
        let mut st = Box::new(mpeg::SoundTrack::open(m, si));
        let (_, first) = st.next(file)?.ok_or("no complete sound frame")?;
        let mut mf = None;
        let (dec, info) = match st.stream.es {
            mpeg::Es::Adts => {
                let h = mpa::adts_header(&first.data).ok_or("damaged stream: the first ADTS header does not parse")?;
                if h.blocks != 1 {
                    return Err(format!("ADTS frames of {} raw data blocks are not supported (1 is)", h.blocks));
                }
                mf = Some((1024, AAC_BACK));
                (aac_dec(&h.config())?, own_info("AAC"))
            }
            mpeg::Es::Mpa => {
                let (dec, info, spf, back) = mpa_dec(&first.data)?;
                mf = Some((spf, back));
                (dec, info)
            }
            mpeg::Es::Ac3 | mpeg::Es::Eac3 => sync_dec(&first.data)?,
            mpeg::Es::Dts => dts_dec(&first.data)?,
            mpeg::Es::DvdLpcm => {
                let l = st.frames.lpcm.ok_or("damaged stream: no LPCM header")?;
                if l.bits == 20 {
                    return Err("20-bit LPCM is not supported yet (16 and 24 bits are)".into());
                }
                let pcm = wav::Pcm { bits: l.bits, float: false, big_endian: true };
                (Dec::Pcm(pcm), Info { codec: "PCM", rate: l.rate, channels: l.channels, mask: flac::default_mask(l.channels), bits: l.bits, float: false, ..Default::default() })
            }
            mpeg::Es::BdLpcm => {
                // the first frame's header sets the form; frames in another form are left out
                let h = mpeg::BdLpcm::parse(&first.data).ok_or("damaged stream: no LPCM header")?;
                let pcm = wav::Pcm { bits: 8 * h.sample_octets() as u32, float: false, big_endian: true };
                (Dec::Pcm(pcm), Info { codec: "PCM", rate: h.rate, channels: h.channels(), mask: h.mask(), bits: h.bits, float: false, ..Default::default() })
            }
            e => return Err(format!("{} is not decoded", e.name())),
        };
        st.rewind();
        Ok((st, dec, info, mf))
    }

    /// Test-only: a control for the accuracy checks that must make a comparison fail (Opus: 1 a SILK step
    /// wrong, 2 a CELT step wrong, 3 the channel order wrong; AAC, MPEG audio and ALAC: 3 the first two
    /// channels swapped). Other decoders ignore it.
    pub fn set_test_fault(&mut self, what: u8) {
        // Blu-ray LPCM: 3 the channels in reverse order, 5 the samples' octets reversed
        self.lpcm_fault = what;
        match &mut self.dec {
            Dec::Opus(d) => d.set_fault(what),
            Dec::Own(d) => d.swap_channels = what == 3,
            Dec::Ac3(d) => d.set_fault(what),
            Dec::Dts(d) => d.fault = what,
            _ => {}
        }
    }

    /// The decoder's name and the container, for the stats.
    pub fn describe(&self) -> String {
        let i = &self.info;
        if let Some(l) = &self.live {
            return format!("{}, {} Hz, {} channels", l.describe(), i.rate, i.channels);
        }
        let bits = if i.bits > 0 { format!(", {} bits", i.bits) } else { String::new() };
        format!("{} in {}, {} Hz, {} channels{bits}", i.codec, i.container, i.rate, i.channels)
    }

    /// Decodes the next block, appending its samples to `out`; None at the end of the track.
    pub fn next(&mut self, out: &mut Out) -> Result<Option<Block>> {
        self.live_at = None;
        let b = self.next_block(out)?;
        Ok(b.map(|b| Block { pos: b.pos + self.delay, ..b }))
    }

    fn next_block(&mut self, out: &mut Out) -> Result<Option<Block>> {
        loop {
            if let Some((pos, data, frames)) = self.ready.pop_front() {
                out.float.extend_from_slice(&data[..frames * self.info.channels as usize]);
                return Ok(Some(Block { pos: pos - self.granule_offset, frames }));
            }
            match self.step(out)? {
                Step::Block(b) => return Ok(Some(b)),
                Step::Again => {}
                Step::End => {
                    // Vorbis blocks still waiting for a position: after the last placed one
                    let mut pos = self.known_end.unwrap_or(0);
                    while let Some((d, n)) = self.unplaced.pop_front() {
                        self.ready.push_back((pos, d, n));
                        pos += n as i64;
                    }
                    if self.ready.is_empty() {
                        return Ok(None);
                    }
                }
            }
        }
    }

    fn decode_packet(dec: &mut Dec, data: &[u8], out: &mut Out, channels: u32) -> Result<(usize, Option<u64>)> {
        match dec {
            Dec::Pcm(p) => {
                let before = if p.float { out.float.len() } else { out.int.len() };
                if p.float {
                    p.to_f32(data, &mut out.float);
                } else {
                    p.to_i32(data, &mut out.int);
                }
                let after = if p.float { out.float.len() } else { out.int.len() };
                let frames = (after - before) / channels as usize;
                let keep = before + frames * channels as usize;
                out.int.truncate(if p.float { out.int.len() } else { keep });
                out.float.truncate(if p.float { keep } else { out.float.len() });
                Ok((frames, None))
            }
            Dec::Flac(d) => match d.decode(data, &mut out.int) {
                Ok((h, _)) => Ok((h.block as usize, Some(h.first_sample(&d.info)))),
                Err(flac::FrameError::Short) => Err("damaged FLAC frame: cut short".into()),
                Err(flac::FrameError::Bad(e)) => Err(e),
            },
            Dec::Vorbis(d) => Ok((d.decode(data, &mut out.float), None)),
            Dec::Opus(d) => Ok((d.decode(Some(data), 0, &mut out.float)?, None)),
            Dec::Own(d) => Ok((d.decode(data, out)?, None)),
            Dec::Ac3(d) => Ok((d.decode(data, &mut out.float)?, None)),
            Dec::Dts(d) => Ok((d.decode(data, &mut out.float)?, None)),
        }
    }

    /// The next block of AAC, MPEG audio or ALAC: the next packet decoded (blocks follow on from the first packet's
    /// position). `probing`: a change of the output format is taken, not refused.
    fn step_own(&mut self, out: &mut Out, probing: bool) -> Result<Step> {
        let rate = self.info.rate.max(1) as i64;
        let file = self.file.as_mut().unwrap();
        self.buf.clear();
        // the packet, its position (samples at the output rate) and the samples to drop at its end
        let mut drop = 0i64;
        let pos: Option<i64> = match &mut self.reader {
            Reader::Frames(f) => {
                let in_rate = f.rate.max(1) as i64;
                f.read(file, &mut self.buf)?.map(|p| p * rate / in_rate)
            }
            Reader::Mp4 { track, next } => match track.samples.get(*next).copied() {
                Some(s) => {
                    *next += 1;
                    mp4::read_sample(file, &s, &mut self.buf)?;
                    Some((s.pts as i128 * rate as i128 / track.timescale.max(1) as i128) as i64)
                }
                None => None,
            },
            Reader::Mpeg(st) => match st.next(file)? {
                Some((p, f)) => {
                    // ADTS: the header taken off (the decoder has the configuration)
                    let skip = if st.stream.es == mpeg::Es::Adts { mpa::adts_header(&f.data).map_or(0, |h| h.header) } else { 0 };
                    self.buf.extend_from_slice(&f.data[skip.min(f.data.len())..]);
                    Some(p * rate / f.rate.max(1) as i64)
                }
                None => None,
            },
            // FLV: the tag's time (ms) in samples at the output rate
            Reader::Flv(st) => st.next(file, &mut self.buf)?.map(|ms| (ms as i128 * rate as i128 + 500).div_euclid(1000) as i64),
            Reader::Hls(h) => {
                let in_rate = h.rate.max(1) as i64;
                h.next()?.map(|(p, data)| {
                    self.buf.extend_from_slice(&data);
                    (p as i128 * rate as i128 / in_rate as i128) as i64
                })
            }
            Reader::Mkv { m, walker, delay, .. } => match walker.read(file, m, &mut self.buf)? {
                Some(f) => {
                    let t = f.time as i128 - *delay as i128;
                    let mut pos = (t * rate as i128 + 500_000_000).div_euclid(1_000_000_000) as i64;
                    if self.own_fixed {
                        // packets of one size: the nearest packet start counted from the first packet (block
                        // times are rounded to the timestamp scale, a few samples off)
                        match self.own_grid {
                            Some(g) if self.own_spf > 0 => pos = g + (pos - g + self.own_spf / 2).div_euclid(self.own_spf) * self.own_spf,
                            Some(_) => {}
                            None => self.own_grid = Some(pos),
                        }
                    }
                    if f.discard > 0 {
                        // DiscardPadding: the end of this block's samples is not played
                        drop = ((f.discard as i128 * rate as i128 + 500_000_000) / 1_000_000_000) as i64;
                    }
                    Some(pos)
                }
                None => None,
            },
            _ => unreachable!(),
        };
        // the packet's start counted on from the first packet (unless it is more than two packets away)
        let pos = pos.map(|p| match self.own_in {
            Some(e) if (p - e).abs() <= 2 * self.own_spf.max(1) => e,
            _ => p,
        });
        if let Some(p) = pos {
            self.own_in = Some(p + self.own_spf);
            if drop > 0 {
                self.limit = Some(p + self.own_spf - drop);
            }
        }
        let Dec::Own(d) = &mut self.dec else { unreachable!() };
        let float = self.info.float;
        let base = out.len_of(float);
        let (start, n) = match pos {
            Some(p) => {
                // the first packet places the stream ; a gap of
                // more than two packets (damage, a lost frame) places it again
                // ALAC: a packet's samples come out with it, so its own position holds (a packet the decoder
                // gives nothing for leaves a gap, not a shift of everything after it)
                let at = match self.known_end {
                    Some(e) if !self.own_fixed && (p - e).abs() <= 2 * self.own_spf.max(1) => e,
                    _ => p,
                };
                let n = d.decode(&self.buf, out).unwrap_or_else(|_| {
                    out.truncate_of(float, base);
                    0
                });
                (at, n)
            }
            None => return Ok(Step::End),
        };
        if d.changed && !probing {
            return Err("the sound stream changed its format midway (not supported)".into());
        }
        let ch = self.info.channels.max(1) as usize;
        if out.len_of(float) != base + n * ch {
            // a block that does not fill whole frames of the known channel count
            out.truncate_of(float, base);
            self.known_end = Some(start);
            return Ok(Step::Again);
        }
        self.known_end = Some(start + n as i64);
        let mut keep = n;
        if let Some(l) = self.limit {
            keep = (l - start).clamp(0, n as i64) as usize;
            out.truncate_of(float, base + keep * ch);
        }
        if keep == 0 {
            return Ok(Step::Again);
        }
        Ok(Step::Block(Block { pos: start, frames: keep }))
    }

    fn step(&mut self, out: &mut Out) -> Result<Step> {
        if matches!(self.reader, Reader::Radio(_)) {
            return self.step_radio(out);
        }
        if matches!(self.dec, Dec::Own(_)) {
            return self.step_own(out, false);
        }
        let ch = self.info.channels;
        let rate = self.info.rate as i64;
        match &mut self.reader {
            Reader::Pcm { w, at, signed8 } => {
                let fb = w.frame_bytes();
                let left = w.len.saturating_sub(*at);
                if left == 0 {
                    return Ok(Step::End);
                }
                let n = left.min(4096 * fb) as usize;
                let file = self.file.as_mut().unwrap();
                io(file.seek(SeekFrom::Start(w.data + *at)))?;
                self.buf.resize(n, 0);
                io(file.read_exact(&mut self.buf))?;
                if *signed8 {
                    // The shared PCM decoder expects unsigned 8-bit samples, as stored in WAV.
                    for b in &mut self.buf {
                        *b ^= 0x80;
                    }
                }
                let pos = (*at / fb) as i64;
                *at += n as u64;
                let (frames, _) = Self::decode_packet(&mut self.dec, &self.buf, out, ch)?;
                Ok(Step::Block(Block { pos, frames }))
            }
            Reader::Flac { len, buf, buf_at, meta, .. } => {
                let file = self.file.as_mut().unwrap();
                let Dec::Flac(d) = &mut self.dec else { unreachable!() };
                let max_frame = if meta.info.max_frame > 0 { meta.info.max_frame as usize + 16 } else { 1 << 16 };
                loop {
                    if buf.is_empty() && *buf_at >= *len {
                        return Ok(Step::End);
                    }
                    match d.decode(buf, &mut out.int) {
                        Ok((h, used)) => {
                            buf.drain(..used);
                            *buf_at += used as u64;
                            return Ok(Step::Block(Block { pos: h.first_sample(&d.info) as i64, frames: h.block as usize }));
                        }
                        Err(flac::FrameError::Short) if *buf_at + (buf.len() as u64) < *len && buf.len() < (4 << 20) => {
                            // more of the file
                            let want = (max_frame.max(buf.len() * 2)).max(1 << 16);
                            let from = *buf_at + buf.len() as u64;
                            let n = want.min((*len - from) as usize);
                            let have = buf.len();
                            buf.resize(have + n, 0);
                            io(file.seek(SeekFrom::Start(from)))?;
                            io(file.read_exact(&mut buf[have..]))?;
                        }
                        Err(flac::FrameError::Short) if buf.len() < 16 && *buf_at + (buf.len() as u64) >= *len => {
                            *buf_at += buf.len() as u64;
                            buf.clear();
                            return Ok(Step::End);
                        }
                        Err(_) => {
                            // damage: on to the next frame header
                            let at = (1..buf.len()).find(|&i| buf[i] == 0xFF && flac::frame_header(&buf[i..], &d.info).is_some()).unwrap_or(buf.len());
                            buf.drain(..at);
                            *buf_at += at as u64;
                            if buf.is_empty() && *buf_at >= *len {
                                return Ok(Step::End);
                            }
                        }
                    }
                }
            }
            Reader::Ogg(s) => {
                let Some(p) = s.packet()? else { return Ok(Step::End) };
                match &mut self.dec {
                    Dec::Flac(d) => {
                        if p.data.first() != Some(&0xFF) {
                            return Ok(Step::Again);
                        }
                        match d.decode(&p.data, &mut out.int) {
                            Ok((h, _)) => Ok(Step::Block(Block { pos: h.first_sample(&d.info) as i64, frames: h.block as usize })),
                            Err(_) => Ok(Step::Again),
                        }
                    }
                    Dec::Vorbis(_) | Dec::Opus(_) => {
                        if p.after_gap {
                            match &mut self.dec {
                                Dec::Vorbis(d) => d.reset(),
                                Dec::Opus(d) => d.reset(),
                                _ => {}
                            }
                            self.known_end = None;
                            self.from_start = std::mem::take(&mut self.restart);
                            self.unplaced.clear();
                        }
                        let mut tmp = Vec::new();
                        let mut n = match &mut self.dec {
                            Dec::Vorbis(d) => d.decode(&p.data, &mut tmp),
                            Dec::Opus(d) => d.decode(Some(&p.data), 0, &mut tmp).unwrap_or(0),
                            _ => 0,
                        };
                        match self.known_end {
                            Some(e) if self.unplaced.is_empty() => {
                                if let (true, Some(g)) = (p.eos, p.granule) {
                                    n = n.min((g - e).max(0) as usize);
                                }
                                self.known_end = Some(e + n as i64);
                                if n > 0 {
                                    self.ready.push_back((e, tmp, n));
                                }
                            }
                            _ => {
                                self.unplaced.push_back((tmp, n));
                                if let Some(g) = p.granule {
                                    let total: i64 = self.unplaced.iter().map(|u| u.1 as i64).sum();
                                    // a first page that is also the last: the stream starts at 0 and the granule
                                    // is its end (Vorbis I, A.2: end trimming); otherwise blocks end at the granule
                                    let trim_end = self.from_start && p.eos && g < total;
                                    let mut pos = if trim_end { 0 } else { g - total };
                                    while let Some((d, n)) = self.unplaced.pop_front() {
                                        let n = if trim_end { n.min((g - pos).max(0) as usize) } else { n };
                                        if n > 0 {
                                            self.ready.push_back((pos, d, n));
                                        }
                                        pos += n as i64;
                                    }
                                    self.from_start = false;
                                    self.known_end = Some(g);
                                }
                            }
                        }
                        Ok(Step::Again)
                    }
                    Dec::Pcm(_) | Dec::Own(_) | Dec::Ac3(_) | Dec::Dts(_) => Ok(Step::End),
                }
            }
            Reader::Mkv { m, walker, delay, .. } => {
                let file = self.file.as_mut().unwrap();
                self.buf.clear();
                let Some(f) = walker.read(file, m, &mut self.buf)? else { return Ok(Step::End) };
                // the first block's time places it; later blocks follow on sample by sample (block times are
                // rounded to the timestamp scale)
                let t = f.time as i128 - *delay as i128;
                let pos = self.known_end.unwrap_or(((t * rate as i128 + 500_000_000).div_euclid(1_000_000_000)) as i64);
                match Self::decode_packet(&mut self.dec, &self.buf, out, ch) {
                    Ok((mut frames, _)) if frames > 0 => {
                        if f.discard > 0 {
                            // the end of this block's samples (the last ones in `out`) is dropped
                            let drop = (((f.discard as i128 * rate as i128 + 500_000_000) / 1_000_000_000) as usize).min(frames);
                            frames -= drop;
                            let v = if self.info.float { out.float.len() } else { out.int.len() };
                            let cut = v - drop * ch as usize;
                            out.int.truncate(if self.info.float { out.int.len() } else { cut });
                            out.float.truncate(if self.info.float { cut } else { out.float.len() });
                        }
                        self.known_end = Some(pos + frames as i64);
                        Ok(Step::Block(Block { pos, frames }))
                    }
                    Ok(_) => Ok(Step::Again),
                    Err(_) if matches!(self.dec, Dec::Flac(_)) => Ok(Step::Again),
                    Err(e) => Err(e),
                }
            }
            Reader::Mp4 { track, next } => {
                let Some(s) = track.samples.get(*next).copied() else { return Ok(Step::End) };
                *next += 1;
                let file = self.file.as_mut().unwrap();
                self.buf.clear();
                mp4::read_sample(file, &s, &mut self.buf)?;
                let pos = self.known_end.unwrap_or((s.pts as i128 * rate as i128 / track.timescale.max(1) as i128) as i64);
                match Self::decode_packet(&mut self.dec, &self.buf, out, ch) {
                    Ok((mut frames, _)) => {
                        // the edit list's end (or, for an edit without a duration, the end of the last sample, whose
                        // duration counts only valid samples): the padding after it is dropped
                        {
                            let end = track.edit_end.unwrap_or(track.media_end);
                            let end = (end as i128 * rate as i128 / track.timescale.max(1) as i128) as i64;
                            if pos + frames as i64 > end {
                                let keep = (end - pos).clamp(0, frames as i64) as usize;
                                let drop = (frames - keep) * ch as usize;
                                if self.info.float {
                                    out.float.truncate(out.float.len() - drop);
                                } else {
                                    out.int.truncate(out.int.len() - drop);
                                }
                                frames = keep;
                            }
                        }
                        self.known_end = Some(pos + frames as i64);
                        Ok(Step::Block(Block { pos, frames }))
                    }
                    Err(e) if matches!(self.dec, Dec::Dts(_)) => Err(e),
                    Err(_) => Ok(Step::Again),
                }
            }
            Reader::Raw(r) => loop {
                let file = self.file.as_mut().unwrap();
                self.buf.clear();
                let Some(pos) = r.read(file, &mut self.buf)? else { return Ok(Step::End) };
                match Self::decode_packet(&mut self.dec, &self.buf, out, ch) {
                    Ok((frames, _)) if frames > 0 => return Ok(Step::Block(Block { pos, frames })),
                    // a DTS frame that needs code books the standard does not print: stop, said plainly
                    Err(e) if matches!(self.dec, Dec::Dts(_)) => return Err(e),
                    _ => continue,
                }
            },
            Reader::Mpeg(st) => loop {
                let file = self.file.as_mut().unwrap();
                let Some((pos, f)) = st.next(file)? else { return Ok(Step::End) };
                self.buf.clear();
                match (st.frames.lpcm, st.stream.es) {
                    (Some(l), mpeg::Es::DvdLpcm) => mpeg::lpcm_plain(&l, &f.data, &mut self.buf),
                    // Blu-ray LPCM: frames in the first frame's form only (a change of form is left out)
                    (_, mpeg::Es::BdLpcm) => {
                        if let Some(h) = mpeg::BdLpcm::parse(&f.data).filter(|h| h.channels() == self.info.channels && h.rate == self.info.rate && (h.bits == 16) == (self.info.bits == 16)) {
                            h.plain(&f.data[4..], self.lpcm_fault, &mut self.buf);
                        }
                    }
                    _ => self.buf.extend_from_slice(&f.data),
                }
                match Self::decode_packet(&mut self.dec, &self.buf, out, ch) {
                    Ok((frames, _)) if frames > 0 => return Ok(Step::Block(Block { pos, frames })),
                    Err(e) if matches!(self.dec, Dec::Dts(_)) => return Err(e),
                    _ => continue,
                }
            },
            Reader::Flv(st) => loop {
                // linear PCM: the first tag's time places it, later tags follow on sample by sample (the times are
                // whole milliseconds) unless they are further off than 20 ms or data was lost before them
                let file = self.file.as_mut().unwrap();
                self.buf.clear();
                let Some(ms) = st.next(file, &mut self.buf)? else { return Ok(Step::End) };
                let lost = std::mem::take(&mut st.after_loss);
                let p = (ms as i128 * rate as i128 + 500).div_euclid(1000) as i64;
                let pos = match self.known_end {
                    Some(e) if !lost && (p - e).abs() <= rate / 50 + 1 => e,
                    _ => p,
                };
                match Self::decode_packet(&mut self.dec, &self.buf, out, ch) {
                    Ok((frames, _)) if frames > 0 => {
                        self.known_end = Some(pos + frames as i64);
                        return Ok(Step::Block(Block { pos, frames }));
                    }
                    _ => continue,
                }
            },
            // DASH WebM sound decoded by reelport (Opus): the reader places each packet
            Reader::Hls(h) => {
                let in_rate = h.rate.max(1) as i64;
                let Some((p, data)) = h.next()? else { return Ok(Step::End) };
                let pos = (p as i128 * rate as i128 / in_rate as i128) as i64;
                match Self::decode_packet(&mut self.dec, &data, out, ch) {
                    Ok((frames, _)) if frames > 0 => Ok(Step::Block(Block { pos, frames })),
                    _ => Ok(Step::Again),
                }
            }
            Reader::Frames(_) | Reader::Radio(_) => unreachable!(),
        }
    }

    /// Positions the track so that the blocks that follow start at or before `seconds` (as close as the
    /// format allows); the caller drops samples before the time it wants.
    pub fn seek(&mut self, seconds: f64) -> Result<()> {
        if self.is_radio() {
            // a live stream plays on from where it is
            return Ok(());
        }
        if self.live.is_some() {
            return self.seek_live(seconds);
        }
        let seconds = seconds - self.delay as f64 / self.info.rate.max(1) as f64;
        let rate = self.info.rate as f64;
        let target = (seconds.max(0.0) * rate) as i64;
        self.ready.clear();
        self.unplaced.clear();
        let own_back = if let Dec::Own(d) = &mut self.dec {
            d.flush();
            self.own_in = None;
            self.own_back
        } else {
            0
        };
        let sync_back = match &mut self.dec {
            Dec::Ac3(d) => {
                d.reset();
                1
            }
            Dec::Dts(d) => {
                d.reset();
                1
            }
            _ => 0,
        };
        match &mut self.reader {
            Reader::Hls(h) => {
                // Opus: its pre-roll (80 ms, four 20 ms packets) decoded before the target
                let back = if let Dec::Opus(d) = &mut self.dec {
                    d.reset();
                    (OPUS_PREROLL / 960) as u32
                } else {
                    (own_back + sync_back) as u32
                };
                h.seek(seconds.max(0.0), back)?
            }
            Reader::Frames(f) => {
                let file = self.file.as_mut().unwrap();
                let t = (seconds.max(0.0) * f.rate as f64) as i64;
                f.seek(file, t, own_back)?;
            }
            Reader::Raw(r) => {
                let file = self.file.as_mut().unwrap();
                r.seek(file, target, sync_back)?;
            }
            Reader::Mpeg(st) => {
                let file = self.file.as_mut().unwrap();
                st.seek(file, (seconds.max(0.0) * mpeg::TICKS as f64) as i64, (own_back + sync_back) as u32)?;
            }
            Reader::Flv(st) => {
                let file = self.file.as_mut().unwrap();
                st.seek(file, (seconds.max(0.0) * 1000.0) as i64, (own_back + sync_back) as u32)?;
            }
            Reader::Pcm { w, at, .. } => {
                let fb = w.frame_bytes();
                *at = (target as u64 * fb).min(w.len);
            }
            Reader::Flac { first, len, buf, buf_at, meta } => {
                let file = self.file.as_mut().unwrap();
                let Dec::Flac(d) = &self.dec else { unreachable!() };
                let info = d.info;
                let pos = match meta.seek.iter().rev().find(|p| p.sample as i64 <= target) {
                    Some(p) if !meta.seek.is_empty() => *first + p.offset,
                    _ => flac_bisect(file, *first, *len, target as u64, &info)?,
                };
                buf.clear();
                *buf_at = pos.min(*len);
            }
            Reader::Ogg(s) => {
                let margin = match &mut self.dec {
                    Dec::Vorbis(d) => {
                        d.reset();
                        2 * d.ident.bs1 as i64
                    }
                    Dec::Opus(d) => {
                        d.reset();
                        OPUS_PREROLL
                    }
                    _ => 0,
                };
                let g = target + self.granule_offset - margin;
                s.seek(g)?;
                self.known_end = None;
                // landing on the first audio page: its packets are placed from the start (a stream of one
                // page is end-trimmed)
                self.from_start = g <= 0 || s.pages.pos <= s.data_start;
                self.restart = self.from_start;
                if g <= 0 {
                    // from the start: positions come from the first granule again
                    s.seek(-1)?;
                }
            }
            Reader::Mkv { m, walker, delay, preroll } => {
                let file = self.file.as_mut().unwrap();
                match &mut self.dec {
                    Dec::Vorbis(d) => d.reset(),
                    Dec::Opus(d) => d.reset(),
                    _ => {}
                }
                let t = ((seconds.max(0.0) * 1e9) as i64 - *preroll).max(0) + *delay;
                if walker.has_cues(m) {
                    walker.seek(file, m, t)?;
                } else if !walker.seek_near(m, t) {
                    // no cue points at all: scan the frames' times without reading their data
                    walker.restart_at(m.first_cluster.unwrap_or(m.segment_end));
                    let mut best = m.first_cluster.unwrap_or(m.segment_end);
                    while let Some(f) = walker.next(file, m)? {
                        if f.time > t {
                            break;
                        }
                        best = f.cluster;
                    }
                    walker.restart_at(best);
                }
            }
            Reader::Mp4 { track, next } => {
                let ts = track.timescale.max(1) as i64;
                let mut t = (seconds.max(0.0) * ts as f64) as i64;
                let at = track.samples.partition_point(|s| s.pts <= t).saturating_sub(1);
                if let Dec::Opus(d) = &mut self.dec {
                    // pre-roll: at least 80 ms (RFC 7845 4.6), or the track's roll distance when that is more
                    d.reset();
                    t -= OPUS_PREROLL * ts / 48_000;
                }
                let by_time = track.samples.partition_point(|s| s.pts <= t).saturating_sub(1);
                *next = by_time.min(at.saturating_sub(track.roll as usize)).saturating_sub((own_back + sync_back) as usize);
            }
            Reader::Radio(_) => {}
        }
        self.known_end = None;
        Ok(())
    }
}

enum Step {
    Block(Block),
    Again,
    End,
}

/// The file offset of a FLAC frame at or before the one holding sample `target`, by bisection over the
/// frame headers (for files without a seek table).
fn flac_bisect(file: &mut Box<dyn Source>, first: u64, len: u64, target: u64, info: &flac::StreamInfo) -> Result<u64> {
    // the first frame header at or after `at`: (offset, first sample)
    let mut probe = |at: u64| -> Result<Option<(u64, u64)>> {
        let mut buf = vec![0u8; (1 << 16).min((len - at.min(len)) as usize)];
        io(file.seek(SeekFrom::Start(at)))?;
        io(file.read_exact(&mut buf))?;
        for i in 0..buf.len().saturating_sub(16) {
            if buf[i] == 0xFF {
                if let Some(h) = flac::frame_header(&buf[i..], info) {
                    if h.channels == info.channels && h.bits == info.bits {
                        return Ok(Some((at + i as u64, h.first_sample(info))));
                    }
                }
            }
        }
        Ok(None)
    };
    let (mut lo, mut hi) = (first, len);
    while hi > lo + (1 << 16) {
        let mid = lo + (hi - lo) / 2;
        match probe(mid)? {
            Some((pos, s)) if s <= target && pos < hi => lo = pos,
            _ => hi = mid,
        }
    }
    Ok(lo)
}

/// A stretch of the output queue: its frames, the input position (device-rate frames from the seek) its first
/// frame stands for, and the speed over it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Seg {
    pub frames: usize,
    pub media: f64,
    pub speed: f64,
}

/// What the player asks of the sound: speed, equalizer, volume, mute.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Controls {
    pub speed: f64,
    pub eq: eq::Settings,
    pub volume: f64,
    pub mute: bool,
}

impl Default for Controls {
    fn default() -> Self {
        Controls { speed: 1.0, eq: eq::Settings::default(), volume: 1.0, mute: false }
    }
}

/// From a track to the sound device: decoded blocks placed by their sample numbers (gaps filled with silence,
/// samples before a seek's time dropped), mixed to the device's channels and resampled to its rate, then
/// time-stretched when the speed is not 1 (stretch.rs), equalized (eq.rs), turned up or down and kept within
/// full scale. Silence when there is no track, after its end, or after a decoding error. Every frame handed out
/// comes with the media time it stands for (`take`'s segments), which the sound clock follows.
pub struct Pipeline {
    pub track: Option<Track>,
    mix: mix::Mix,
    rs: resample::Resampler,
    out_channels: usize,
    rate: u32,
    queue: VecDeque<f32>,
    /// The queue's frames as segments of the time line.
    segs: VecDeque<Seg>,
    /// The next source sample number wanted (the seek target, then the end of the last block taken).
    next: i64,
    ended: bool,
    flushed: bool,
    pub error: Option<String>,
    scratch: Out,
    f32s: Vec<f32>,
    mixed: Vec<f32>,
    resampled: Vec<f32>,
    hopped: Vec<f32>,
    /// Media time of input frame 0 (the last seek's target) and the device-rate input frames copied straight
    /// to the queue so far (while the stretcher is out).
    t0: f64,
    in_pos: i64,
    /// Past the end: the input position the silence stands for.
    silent_at: Option<f64>,
    /// Media time (seconds) where the sound stopped and the silence after it began: the file's end as played.
    end_media: Option<f64>,
    pub stretch: stretch::Stretch,
    stretching: bool,
    controls: Controls,
    pub eq: eq::Eq,
    pub gain: eq::Gain,
    /// Test switch (a control): a speed change restarts the stretcher instead of carrying on.
    pub restart_on_change: bool,
    /// Frames of silence handed out past the end since the last seek.
    pub padded: u64,
    /// When on, `pre_gain` gets each take's frames after the speed and the equalizer but before the volume (the
    /// visualizer shows the sound as played, at any volume or muted).
    pub keep_pre_gain: bool,
    pub pre_gain: Vec<f32>,
    /// When on, `sound_at` is the first frame of the last take that is not silence before the volume (the first
    /// sound of a muted start is found too); None when it was all silence.
    pub find_sound: bool,
    pub sound_at: Option<usize>,
}

/// Silence inserted for a gap is capped (a damaged time stamp must not stall the sound).
const MAX_GAP_SECONDS: i64 = 5;

impl Pipeline {
    pub fn new(mut track: Option<Track>, rate: u32, channels: u32, mask: u32) -> Pipeline {
        if let Some(t) = track.as_mut() {
            t.prefer_layout(mask, channels);
        }
        let (src_rate, src_ch, src_mask) = track.as_ref().map_or((rate, channels, mask), |t| (t.info.rate, t.info.channels, t.info.mask));
        Pipeline {
            track,
            mix: mix::Mix::new(src_mask, src_ch as usize, mask, channels as usize),
            rs: resample::Resampler::new(src_rate, rate, channels as usize),
            out_channels: channels as usize,
            rate,
            queue: VecDeque::new(),
            segs: VecDeque::new(),
            next: 0,
            ended: false,
            flushed: false,
            error: None,
            scratch: Out::default(),
            f32s: Vec::new(),
            mixed: Vec::new(),
            resampled: Vec::new(),
            hopped: Vec::new(),
            t0: 0.0,
            in_pos: 0,
            silent_at: None,
            end_media: None,
            stretch: stretch::Stretch::new(rate, channels as usize),
            stretching: false,
            controls: Controls::default(),
            eq: eq::Eq::new(rate, channels as usize),
            gain: eq::Gain::new(rate, channels as usize),
            restart_on_change: false,
            padded: 0,
            keep_pre_gain: false,
            pre_gain: Vec::new(),
            find_sound: false,
            sound_at: None,
        }
    }

    /// New speed, equalizer, volume or mute: the speed from the next hop on, the rest from the next frame
    /// taken (gliding).
    pub fn set_controls(&mut self, c: Controls) {
        self.controls = c;
        self.eq.set(c.eq);
        self.gain.set(if c.mute { 0.0 } else { c.volume });
    }

    pub fn controls(&self) -> Controls {
        self.controls
    }

    /// As set_controls with no glide: for the start (a muted start must not click on).
    pub fn start_controls(&mut self, c: Controls) {
        let glide = self.eq.no_glide;
        self.eq.no_glide = true;
        self.set_controls(c);
        self.eq.no_glide = glide;
        self.gain.jump();
    }

    /// Whether the track has been decoded to its end (or there is none) and everything queued was taken.
    pub fn done(&self) -> bool {
        self.queue.is_empty() && (self.silent_at.is_some() || ((self.track.is_none() || self.ended) && !self.stretching))
    }

    /// Media time (seconds) where the sound ends: the first frame of the silence after it, once the end has been
    /// taken (None before).
    pub fn sound_end(&self) -> Option<f64> {
        self.end_media
    }

    /// Starts again at media time `t` (seconds).
    pub fn seek(&mut self, t: f64) {
        self.queue.clear();
        self.segs.clear();
        self.rs.reset();
        self.ended = false;
        self.flushed = false;
        self.t0 = t.max(0.0);
        self.in_pos = 0;
        self.silent_at = None;
        self.end_media = None;
        self.padded = 0;
        self.stretch.forget();
        self.stretching = self.controls.speed != 1.0;
        if self.stretching {
            self.stretch.start(0, self.controls.speed);
        }
        if let Some(tr) = self.track.as_mut() {
            self.next = (t.max(0.0) * tr.info.rate as f64).round() as i64;
            if let Err(e) = tr.seek(t) {
                self.error = Some(e);
                self.ended = true;
            }
        }
    }

    /// Device-rate input on its way out: into the stretcher, or straight onto the queue.
    fn route(&mut self) {
        if self.stretching {
            self.stretch.push(&self.resampled);
        } else {
            let frames = self.resampled.len() / self.out_channels;
            self.stretch.remember(&self.resampled);
            self.queue.extend(self.resampled.iter());
            self.push_seg(Seg { frames, media: self.in_pos as f64, speed: 1.0 });
            self.in_pos += frames as i64;
        }
    }

    fn push_seg(&mut self, s: Seg) {
        if s.frames == 0 {
            return;
        }
        if let Some(last) = self.segs.back_mut() {
            if last.speed == s.speed && (last.media + last.frames as f64 * last.speed - s.media).abs() < 1e-6 {
                last.frames += s.frames;
                return;
            }
        }
        self.segs.push_back(s);
    }

    /// Decodes one block onto its way out; false at the end.
    fn pump(&mut self) -> bool {
        let Some(tr) = self.track.as_mut() else { return false };
        if self.ended {
            if !self.flushed {
                self.flushed = true;
                self.resampled.clear();
                self.rs.flush(&mut self.resampled);
                self.route();
                return true;
            }
            return false;
        }
        self.scratch.clear();
        let b = match tr.next(&mut self.scratch) {
            Ok(Some(b)) => b,
            Ok(None) => {
                self.ended = true;
                return true;
            }
            Err(e) => {
                self.error = Some(e);
                self.ended = true;
                return true;
            }
        };
        let ch = tr.info.channels as usize;
        let end = b.pos + b.frames as i64;
        if end <= self.next {
            return true;
        }
        self.f32s.clear();
        if b.pos > self.next {
            let gap = (b.pos - self.next).min(MAX_GAP_SECONDS * tr.info.rate as i64) as usize;
            self.f32s.resize(gap * ch, 0.0);
        }
        let from = (self.next - b.pos).max(0) as usize;
        if tr.info.float {
            // a damaged stream can decode to infinities: they never reach the device
            self.f32s.extend(self.scratch.float[from * ch..b.frames * ch].iter().map(|&v| if v.is_finite() { v } else { 0.0 }));
        } else {
            const SCALE: f32 = 1.0 / 2_147_483_648.0;
            self.f32s.extend(self.scratch.int[from * ch..b.frames * ch].iter().map(|&v| v as f32 * SCALE));
        }
        self.next = end;
        self.mixed.clear();
        self.mix.run(&self.f32s, &mut self.mixed);
        self.resampled.clear();
        self.rs.run(&self.mixed, &mut self.resampled);
        self.route();
        true
    }

    /// Fills the queue to `want` samples; false when nothing more will come (the end, or no track).
    fn fill(&mut self, want: usize) -> bool {
        let ch = self.out_channels;
        while self.queue.len() < want {
            let speed = self.controls.speed;
            if self.restart_on_change && self.stretching && speed != self.stretch.speed() {
                // the control: a speed change that starts the stretcher afresh (what was buffered is lost)
                let at = self.stretch.fed();
                self.stretch.start(at, speed);
            }
            if !self.stretching && speed != 1.0 {
                // the stretcher takes over where the copied input ends
                self.stretch.start(self.in_pos, speed);
                self.stretching = true;
            }
            if !self.stretching {
                if !self.pump() {
                    return false;
                }
                continue;
            }
            self.stretch.set_speed(speed);
            if speed == 1.0 && self.stretch.in_step() {
                // back at 1x: the input from here on is copied again
                self.hopped.clear();
                let at = self.stretch.hand_back(&mut self.hopped);
                self.stretching = false;
                let frames = self.hopped.len() / ch;
                self.stretch.remember(&self.hopped);
                self.queue.extend(self.hopped.iter());
                self.push_seg(Seg { frames, media: at as f64, speed: 1.0 });
                self.in_pos = at + frames as i64;
                continue;
            }
            if self.stretch.wanted() > 0 && !self.stretch.ended() && !self.pump() {
                self.stretch.finish();
            }
            if self.stretch.wanted() > 0 {
                continue;
            }
            if self.stretch.ended() && self.stretch.reached() >= self.stretch.fed() as f64 {
                return false;
            }
            self.hopped.clear();
            if let Some(h) = self.stretch.hop(&mut self.hopped) {
                self.queue.extend(self.hopped.iter());
                self.push_seg(Seg { frames: h.frames, media: h.at, speed: h.speed });
            }
        }
        true
    }

    /// Appends `frames` frames for the device to `out` (decoding as needed; silence past the end), and the
    /// segments of the time line they stand for (media time in seconds) to `segs`.
    pub fn take_timed(&mut self, frames: usize, out: &mut Vec<f32>, segs: &mut Vec<Seg>) {
        let ch = self.out_channels;
        let want = frames * ch;
        if self.silent_at.is_none() && !self.fill(want) && self.queue.len() < want {
            // nothing more will come: what is queued, then silence from where the input ended
            let end = if self.stretching { self.stretch.reached() } else { self.in_pos as f64 };
            let last = self.segs.back().map(|s| s.media + s.frames as f64 * s.speed);
            self.silent_at = Some(last.unwrap_or(end).max(0.0));
            self.stretching = false;
        }
        let n = want.min(self.queue.len());
        let start = out.len();
        out.extend(self.queue.drain(..n));
        // the time line of what was taken
        let mut left = n / ch;
        let rate = self.rate as f64;
        while left > 0 {
            let Some(s) = self.segs.front_mut() else { break };
            let k = s.frames.min(left);
            segs.push(Seg { frames: k, media: self.t0 + s.media / rate, speed: s.speed });
            s.media += k as f64 * s.speed;
            s.frames -= k;
            left -= k;
            if s.frames == 0 {
                self.segs.pop_front();
            }
        }
        // silence past the end goes on at the speed
        let pad = want - n;
        self.padded += (pad / ch) as u64;
        if pad > 0 {
            // silence past the end goes on at the speed
            let speed = self.controls.speed;
            let at = *self.silent_at.get_or_insert(self.in_pos as f64);
            if self.end_media.is_none() {
                self.end_media = Some(self.t0 + at / rate);
            }
            segs.push(Seg { frames: pad / ch, media: self.t0 + at / rate, speed });
            self.silent_at = Some(at + (pad / ch) as f64 * speed);
            out.resize(out.len() + pad, 0.0);
        }
        let boosting = self.eq.boosts();
        self.eq.run(&mut out[start..]);
        self.sound_at = if self.find_sound { out[start..].iter().position(|&v| v != 0.0).map(|i| i / ch) } else { None };
        self.pre_gain.clear();
        if self.keep_pre_gain {
            self.pre_gain.extend_from_slice(&out[start..]);
        }
        self.gain.run(&mut out[start..], boosting);
    }

    /// Appends `frames` frames for the device to `out` (decoding as needed; silence past the end).
    pub fn take(&mut self, frames: usize, out: &mut Vec<f32>) {
        let mut segs = Vec::new();
        self.take_timed(frames, out, &mut segs);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn xiph_laced_headers_split() {
        let mut d = vec![2u8, 255, 4, 3];
        d.extend(vec![1u8; 259]);
        d.extend([2u8; 3]);
        d.extend([3u8; 5]);
        let h = xiph_headers(&d).unwrap();
        assert_eq!(h.iter().map(|p| p.len()).collect::<Vec<_>>(), vec![259, 3, 5]);
        assert!(xiph_headers(&[2, 255]).is_err());
    }

    fn decode_all(file: &[u8]) -> (Track, Vec<f32>, i64) {
        let mut t = Track::open(Box::new(Cursor::new(file.to_vec()))).unwrap();
        let ch = t.info.channels as usize;
        let mut out = Out::default();
        let mut all = Vec::new();
        let mut first = None;
        while let Some(b) = t.next(&mut out).unwrap() {
            first.get_or_insert(b.pos);
            let lo = ((-b.pos).max(0) as usize).min(b.frames);
            all.extend_from_slice(&out.float[lo * ch..b.frames * ch]);
            out.clear();
        }
        (t, all, first.unwrap_or(0))
    }

    /// A whole track's integer samples from position 0 on, and the first block's position.
    fn decode_ints(file: &[u8]) -> (Track, Vec<i32>, i64) {
        let mut t = Track::open(Box::new(Cursor::new(file.to_vec()))).unwrap();
        let ch = t.info.channels as usize;
        let mut out = Out::default();
        let (mut all, mut first) = (Vec::new(), None);
        while let Some(b) = t.next(&mut out).unwrap() {
            first.get_or_insert(b.pos);
            let lo = ((-b.pos).max(0) as usize).min(b.frames);
            all.extend_from_slice(&out.int[lo * ch..b.frames * ch]);
            out.clear();
        }
        (t, all, first.unwrap_or(0))
    }

    /// An AVI sound stream that starts late by its stream header (a64-start.avi: dwStart 0.5 s, where FFmpeg puts
    /// its first packet; work/fixturegen/make-offset.py) plays that late: its first block at 4000 (8 kHz), its
    /// length 1.5 s, the same samples as the control (a64.avi, the same bytes with dwStart 0: at 0, 1.0 s), and a
    /// seek to 0.75 s gives blocks from 0.25 s into its samples (the control's from 0.75 s in).
    #[test]
    fn an_avi_sound_stream_that_starts_late_plays_that_late() {
        let f = |n: &str| std::fs::read(format!("{}/fixtures/{n}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        let (late, a, first) = decode_ints(&f("a64-start.avi"));
        let (plain, b, first0) = decode_ints(&f("a64.avi"));
        assert_eq!((first0, first), (0, 4000));
        assert!(a.len() == 8000 && a == b, "{} {}", a.len(), b.len());
        assert!((late.info.duration - 1.5).abs() < 1e-3 && (plain.info.duration - 1.0).abs() < 1e-3, "{} {}", late.info.duration, plain.info.duration);
        for (name, start) in [("a64-start.avi", 4000), ("a64.avi", 0)] {
            let mut t = Track::open(Box::new(Cursor::new(f(name)))).unwrap();
            t.seek(0.75).unwrap();
            let mut out = Out::default();
            let blk = t.next(&mut out).unwrap().unwrap();
            // at or before the time, by less than a block
            assert!(blk.pos <= 6000 && blk.pos + blk.frames as i64 > 6000 - 2048, "{name}: {} {}", blk.pos, blk.frames);
            // the block's samples are the file's from (pos - start) on
            let from = (blk.pos - start) as usize;
            assert_eq!(&out.int[..64], &b[from..from + 64], "{name}");
        }
    }

    /// ALAC is lossless: each ALAC fixture (FFmpeg's, made from a WAV or FLAC fixture)
    /// decodes to the same integers as the file it was made from, count included, in WAVE channel order (5.1
    /// from ALAC's own order); MP4, QuickTime and Matroska alike. Controls: the first two channels swapped, and
    /// the source shifted by one sample, must differ.
    #[test]
    fn alac_decodes_to_the_samples_it_was_made_from() {
        let f = |n: &str| std::fs::read(format!("{}/fixtures/{n}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        for (alac, src, bits, ch, mask, container) in [
            ("s64-alac.m4a", "s64.wav", 16, 2, 3, "MP4"),
            ("s64-alac.mov", "s64.wav", 16, 2, 3, "MP4"),
            ("s64-alac24.mka", "s64.flac", 24, 2, 3, "Matroska"),
            ("s64-alac6.m4a", "s64-6ch.flac", 24, 6, 0x3F, "MP4"),
        ] {
            let (t, got, first) = decode_ints(&f(alac));
            let (_, want, _) = decode_ints(&f(src));
            assert_eq!((t.info.codec, t.info.container, t.info.bits, t.info.channels, t.info.mask, t.info.float, first), ("ALAC", container, bits, ch, mask, false, 0), "{alac}");
            assert_eq!(got.len(), want.len(), "{alac}: sample count");
            assert!(got == want, "{alac}: not bit-exact");
            assert!((t.info.duration - want.len() as f64 / ch as f64 / t.info.rate as f64).abs() < 1e-6, "{alac}: duration {}", t.info.duration);
            // controls
            let mut swapped = Track::open(Box::new(Cursor::new(f(alac)))).unwrap();
            swapped.set_test_fault(3);
            let mut out = Out::default();
            let mut s = Vec::new();
            while swapped.next(&mut out).unwrap().is_some() {
                s.extend_from_slice(&out.int);
                out.clear();
            }
            assert!(s.len() == want.len() && s != want, "{alac}: the swapped control must differ");
            assert!(got[ch as usize..] != want[..want.len() - ch as usize], "{alac}: the shifted control must differ");
        }
    }

    /// Seeks land on the packet holding the target (packets stand alone): in MP4 by the sample table, in Matroska
    /// by block times rounded to the millisecond put back on the 4096-sample grid; what follows is the source's
    /// samples from there. Control: without the grid, the Matroska landing is off by the rounding.
    #[test]
    fn alac_seeks_land_on_the_packet_holding_the_target() {
        let f = |n: &str| std::fs::read(format!("{}/fixtures/{n}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        // 11025 Hz: a 4096-sample packet lasts 371.5 ms, so Matroska's millisecond block times are rounded
        let (_, want, _) = decode_ints(&f("s64-alac-seek.m4a"));
        assert_eq!(want.len(), 17640 * 2);
        for (name, grid) in [("s64-alac-seek.m4a", true), ("s64-alac-seek.mka", true), ("s64-alac-seek.mka", false)] {
            let mut t = Track::open(Box::new(Cursor::new(f(name)))).unwrap();
            t.own_fixed = grid;
            let (rate, ch) = (t.info.rate as f64, t.info.channels as usize);
            let mut off = 0;
            for s in [0.0, 0.2, 0.5, 0.987_654, 4096.0 / rate, 8193.0 / rate, 1.55] {
                t.seek(s).unwrap();
                let k = (s * rate) as i64;
                let mut out = Out::default();
                // the first block that reaches the target (Matroska lands on the cluster before it; the blocks
                // before the target are skipped, as the player does)
                let b = loop {
                    out.clear();
                    let b = t.next(&mut out).unwrap().unwrap();
                    if b.pos + b.frames as i64 > k {
                        break b;
                    }
                };
                off += (b.pos - (k - k % 4096)).abs();
                if grid {
                    assert_eq!(b.pos, k - k % 4096, "{name} at {s}");
                    let at = b.pos as usize * ch;
                    assert!(out.int[..] == want[at..at + out.int.len()], "{name} at {s}: samples");
                }
            }
            println!("{name}: total landing error {off} samples over 7 seeks (grid {grid})");
            assert_eq!(off > 0, !grid, "{name}: total landing error {off} samples (grid {grid})");
        }
    }

    /// A packet Windows' ALAC decoder gives nothing for (measured: 2460 samples of -32768 then 0) is decoded here. The
    /// same packet damaged leaves a gap where it was: the packet after it keeps its own place (and its samples), and the
    /// track counts the empty packet. Control: placing blocks one after another (as for AAC) moves the third
    /// packet's samples 4096 early.
    #[test]
    fn a_damaged_alac_packet_leaves_a_gap_not_a_shift() {
        let mut d = std::fs::read(format!("{}/fixtures/s64-alac-gap.m4a", env!("CARGO_MANIFEST_DIR"))).unwrap();
        let (mut t, got, _) = decode_ints(&d);
        assert_eq!((got.len() / t.info.channels as usize, t.frame_counts()), (3 * 4096, Some((3, 0))));
        let second = &got[4096 * t.info.channels as usize..];
        assert!(second[0] == i32::MIN && second[2458 * 2] == i32::MIN && second[2460 * 2] == 0);
        t.seek(0.0).unwrap();
        let m = crate::mp4::read(&mut Cursor::new(&d[..])).unwrap();
        let at = m.tracks[0].samples[1].offset as usize;
        d[at] = 0xE0; // its first element is the end
        for fixed in [true, false] {
            let mut t = Track::open(Box::new(Cursor::new(d.clone()))).unwrap();
            t.own_fixed = fixed;
            let mut out = Out::default();
            let mut blocks = Vec::new();
            while let Some(b) = t.next(&mut out).unwrap() {
                blocks.push((b.pos, b.frames, out.int[..4].to_vec()));
                out.clear();
            }
            let third = vec![-45 << 16, -46 << 16, 94 << 16, 47 << 16];
            let want = if fixed { vec![(0, 4096), (8192, 4096)] } else { vec![(0, 4096), (4096, 4096)] };
            assert_eq!(blocks.iter().map(|b| (b.0, b.1)).collect::<Vec<_>>(), want, "fixed {fixed}");
            assert_eq!(blocks[1].2, third);
            assert_eq!(t.frame_counts(), Some((3, 1)));
        }
    }

    /// What is refused at open says why, and nothing is decoded: a CAF file by name, a cookie cut short or with impossible fields, an 'alac' box of another
    /// version, and a Matroska ALAC track whose CodecPrivate is missing.
    #[test]
    fn alac_and_caf_refusals_say_why() {
        let f = |n: &str| std::fs::read(format!("{}/fixtures/{n}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        let open = |d: Vec<u8>| Track::open(Box::new(Cursor::new(d))).err().unwrap_or_default();
        let mut caf = b"caff\x00\x01\x00\x00desc".to_vec();
        caf.extend([0u8; 40]);
        assert!(open(caf).contains("CAF (Core Audio Format)"));
        // the cookie inside the 'alac' box (after its version and flags): its fields changed in place
        let m4a = f("s64-alac.m4a");
        let at = m4a.windows(8).rposition(|w| &w[4..] == b"alac").unwrap() + 12;
        let with = |i: usize, v: u8| {
            let mut d = m4a.clone();
            d[at + i] = v;
            open(d)
        };
        assert!(with(5, 7).contains("bits per sample"), "{}", with(5, 7));
        assert!(with(9, 0).contains("channels"));
        assert!(with(9, 12).contains("channels"));
        assert!(with(0, 0x80).contains("frame length"));
        assert!(with(4, 3).contains("version"));
        assert!(with(20, 0x7F).contains("Hz"));
        assert!(with(9, 2).is_empty(), "the control: the same value written back opens");
        let mut v1 = m4a.clone();
        v1[at - 4] = 1;
        assert!(open(v1).contains("'alac' box version 1"));
        // Matroska: the CodecPrivate element (ID 63 A2, 24 octets) made a Void element (EC) of the same length
        let mut mka = f("s64-alac24.mka");
        let p = mka.windows(3).position(|w| w == [0x63, 0xA2, 0x98]).unwrap();
        mka[p..p + 2].copy_from_slice(&[0xEC, 0x99]);
        let e = open(mka);
        assert!(e.contains("cookie is short"), "{e}");
    }

    #[test]
    fn ac3_eac3_and_dts_files_and_containers() {
        use crate::mutate::S64;
        // raw AC-3: 8 syncframes of 1536 samples, duration from the index at open
        let (t, ac3, first) = decode_all(S64[21]);
        assert_eq!((t.info.codec, t.info.container, t.info.rate, t.info.channels, t.info.mask, first), ("AC-3", "AC-3", 48000, 2, 3, 0));
        assert_eq!(ac3.len() / 2, 12288);
        assert!((t.info.duration - 0.256).abs() < 1e-9, "{}", t.info.duration);
        // E-AC-3 raw and in MP4 (dec3) decode alike; 5.1 in WAVE order
        let (t, eac3, _) = decode_all(S64[23]);
        assert_eq!((t.info.codec, t.info.channels, t.info.mask), ("E-AC-3", 6, 0x60F));
        let (t, mp4, _) = decode_all(S64[24]);
        assert_eq!((t.info.container, mp4.len()), ("MP4", eac3.len()));
        assert_eq!(mp4, eac3);
        // a dependent substream adds Lrs/Rrs (back left and right) to the 5.1: 7.1
        let (t, dep, _) = decode_all(S64[25]);
        assert_eq!((t.info.channels, t.info.mask), (8, 0x63F));
        // the independent substream's channels are those of the 5.1 alone (the same coded data)
        for (i, j) in [(0, 0), (1, 1), (2, 2), (3, 3), (6, 4), (7, 5)] {
            assert!((0..12288).all(|k| dep[k * 8 + i] == eac3[k * 6 + j]), "channel {i}");
        }
        // DTS: the 16-bit big-endian and 14-bit little-endian forms decode alike
        let (t, dts, _) = decode_all(S64[26]);
        assert_eq!((t.info.codec, t.info.container, t.info.channels), ("DTS", "DTS", 2));
        let (_, dts14, _) = decode_all(S64[27]);
        assert_eq!(dts14, dts);
        // seeking in a raw file lands on a unit boundary at or before the target
        for f in [S64[21], S64[23], S64[26]] {
            let mut t = Track::open(Box::new(Cursor::new(f.to_vec()))).unwrap();
            t.seek(0.15).unwrap();
            let mut out = Out::default();
            let b = t.next(&mut out).unwrap().unwrap();
            assert!(b.pos <= 7200 && b.pos >= 7200 - 2 * 1536, "{} starts at {}", t.info.codec, b.pos);
        }
    }

    #[test]
    fn ac3_crc_finds_a_flipped_bit() {
        use crate::mutate::S64;
        let f = S64[21];
        let s = ac3::sync(f).unwrap();
        assert!(ac3::crc_ok(&f[..s.size], &s));
        // every bit of the first frame flipped in turn: crc1 or crc2 catches each one past the sync word
        let mut caught = 0;
        for bit in 16..s.size * 8 {
            let mut g = f[..s.size].to_vec();
            g[bit / 8] ^= 0x80 >> (bit % 8);
            caught += (!ac3::sync(&g).is_some_and(|t| t.size == s.size && ac3::crc_ok(&g, &t))) as usize;
        }
        assert_eq!(caught, s.size * 8 - 16);
        // and the decoder conceals such a frame, counting it
        let mut d = f.to_vec();
        d[s.size + s.size / 2] ^= 0x10;
        let mut t = Track::open(Box::new(Cursor::new(d))).unwrap();
        let mut out = Out::default();
        while t.next(&mut out).unwrap().is_some() {
            out.clear();
        }
        assert_eq!(t.frame_counts(), Some((8, 1)));
    }

    #[test]
    fn dts_extension_substreams_are_skipped() {
        use crate::mutate::S64;
        let core = S64[26];
        let (_, plain, _) = decode_all(core);
        // a DTS-HD extension substream (clause 7.5.2 header, 64 octets of pattern) after every core frame
        let mut ext = vec![0x64, 0x58, 0x20, 0x25, 0x00, 0x01, 0xE0, 0x07, 0xE0];
        ext.extend((ext.len()..64).map(|i| (i * 29 + 7) as u8));
        assert_eq!(dts::ext_len(&ext), Some(64));
        let mut d = Vec::new();
        let mut at = 0;
        while let Some(s) = dts::sync(&core[at..]) {
            d.extend_from_slice(&core[at..at + s.file_len]);
            d.extend_from_slice(&ext);
            at += s.file_len;
        }
        assert_eq!(at, core.len());
        let (t, with_ext, _) = decode_all(&d);
        assert_eq!(t.frame_counts().map(|c| c.1), Some(0));
        assert_eq!(with_ext, plain);
    }

    #[test]
    fn spdif_in_wav_is_refused() {
        // a 16-bit stereo PCM WAV whose data starts with an IEC 61937 burst preamble
        let mut body = vec![0x72, 0xF8, 0x1F, 0x4E, 0x01, 0x00, 0x00, 0x30];
        body.resize(4096, 0);
        let mut w = b"RIFF".to_vec();
        w.extend((36 + body.len() as u32).to_le_bytes());
        w.extend(b"WAVEfmt ");
        w.extend(16u32.to_le_bytes());
        w.extend([1, 0, 2, 0]);
        w.extend(48000u32.to_le_bytes());
        w.extend(192000u32.to_le_bytes());
        w.extend([4, 0, 16, 0]);
        w.extend(b"data");
        w.extend((body.len() as u32).to_le_bytes());
        w.extend(&body);
        let e = Track::open(Box::new(Cursor::new(w))).err().unwrap();
        assert!(e.contains("S/PDIF"), "{e}");
    }

    #[test]
    fn opus_in_ogg_webm_and_mp4() {
        use crate::mutate::S64;
        // Ogg (RFC 7845): the pre-skip comes off the start, the last granule position trims the end
        let (t, ogg, first) = decode_all(S64[8]);
        assert_eq!((t.info.codec, t.info.container, t.info.rate, t.info.channels, t.info.mask, t.info.float), ("Opus", "Ogg", 48000, 2, 3, true));
        assert!((t.info.duration - 0.25).abs() < 1e-9, "{}", t.info.duration);
        assert_eq!((ogg.len() / 2, first), (12000, -120));
        // Matroska (CodecDelay, the OpusHead as CodecPrivate) and MP4 (dOps, the edit list) decode alike
        let (t, webm, first) = decode_all(S64[12]);
        assert_eq!((t.info.container, first), ("WebM", -120));
        assert_eq!(webm, ogg);
        let (t, mp4, first) = decode_all(S64[13]);
        assert_eq!((t.info.container, first), ("MP4", -120));
        assert!((t.info.duration - 0.25).abs() < 1e-9, "{}", t.info.duration);
        assert_eq!(mp4, ogg);
        // seeking starts at least 80 ms early (pre-roll) and not more than a page or block further
        for f in [S64[8], S64[12], S64[13]] {
            let mut t = Track::open(Box::new(Cursor::new(f.to_vec()))).unwrap();
            t.seek(0.2).unwrap();
            let mut out = Out::default();
            let b = t.next(&mut out).unwrap().unwrap();
            // (the Ogg fixture is one page: its seek lands on the start)
            assert!(b.pos <= 9600 - 3840 && b.pos >= -120, "{} starts at {}", t.info.container, b.pos);
        }
    }

    /// FLAC in Ogg (RFC 9639 10.1 and Xiph's mapping): FFmpeg writes STREAMINFO's total samples as 0 ("unknown",
    /// RFC 9639 8.2), so the length comes from the last granule position; the count of header packets may be 0
    /// ("unknown") too, and the metadata then ends at the block marked last. The samples are those of the native
    /// FLAC fixture made from the same source, and seeks give the source's samples from round(t x rate) on.
    /// Controls: one sample changed, a one-sample shift and the Vorbis fixture must all differ.
    #[test]
    fn flac_in_ogg_has_its_length_tags_and_seeks() {
        let f = |n: &str| std::fs::read(format!("{}/fixtures/{n}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        let oga = f("s64-flac.oga");
        let (_, want, _) = decode_ints(&f("s64.flac"));
        // the first page (79 octets: one segment of 51) with the header count set to 0, its CRC made right again
        let mut unknown = oga.clone();
        assert_eq!((&unknown[28..33], unknown[26], unknown[27], &unknown[35..37]), (&b"\x7FFLAC"[..], 1, 51, &[0, 1][..]));
        unknown[35..37].fill(0);
        unknown[22..26].fill(0);
        let c = ogg::crc32(&unknown[..79], 0);
        unknown[22..26].copy_from_slice(&c.to_le_bytes());
        for (name, file) in [("as written", &oga), ("header count 0", &unknown)] {
            let (t, got, first) = decode_ints(file);
            let ch = t.info.channels as usize;
            let rate = t.info.rate as f64;
            assert_eq!((t.info.codec, t.info.container, t.info.float, first), ("FLAC", "Ogg", false, 0), "{name}");
            assert!((t.info.duration - (want.len() / ch) as f64 / rate).abs() < 1e-9, "{name}: duration {}", t.info.duration);
            assert!(t.info.tags.iter().any(|(k, _)| k == "ENCODER"), "{name}: tags {:?}", t.info.tags);
            assert_eq!(got.len(), want.len(), "{name}: sample count");
            assert!(got == want, "{name}: not bit-exact");
            // controls
            let mut changed = got.clone();
            changed[want.len() / 2] ^= 1 << 16;
            assert!(changed != want, "{name}: the changed control must differ");
            assert!(got[ch..] != want[..want.len() - ch], "{name}: the shifted control must differ");
            // seeks, the blocks before the target skipped as the player does (one target lands on a half)
            assert_eq!((0.100_062_5 * rate).fract(), 0.5);
            for s in [0.05, 0.100_062_5, 0.2] {
                let mut t = Track::open(Box::new(Cursor::new(file.to_vec()))).unwrap();
                t.seek(s).unwrap();
                let k = (s * rate).round() as i64;
                let mut out = Out::default();
                let mut from = Vec::new();
                while let Some(b) = t.next(&mut out).unwrap() {
                    if b.pos + b.frames as i64 > k {
                        assert!(b.pos <= k || !from.is_empty(), "{name} at {s}: the first block starts at {} after {k}", b.pos);
                        let lo = (k - b.pos).max(0) as usize;
                        from.extend_from_slice(&out.int[lo * ch..b.frames * ch]);
                    }
                    out.clear();
                }
                assert!(from[..] == want[k as usize * ch..], "{name} at {s}: not the source's samples from {k}");
                assert!(from[..] != want[(k as usize + 1) * ch..], "{name} at {s}: the shifted control must differ");
            }
        }
        // a file that is not FLAC: the same tone in Vorbis, its floats taken to left-justified integers
        let (t, s, _) = decode_all(&f("s64.ogg"));
        let s: Vec<i32> = s.iter().map(|&v| (v as f64 * 2_147_483_648.0).clamp(i32::MIN as f64, i32::MAX as f64) as i32).collect();
        assert_eq!((t.info.codec, t.info.container), ("Vorbis", "Ogg"));
        assert!(s != want, "the Vorbis control must differ");
    }

    #[test]
    fn opus_surround_comes_out_in_wave_order() {
        // FFmpeg's 5.1 source: FL 440, FR 550, FC 660, LFE 50, BL 770, BR 880 Hz; Opus stores them in the Vorbis
        // order (mapping family 1); out they come in the WAVE order again
        let (t, s, _) = decode_all(crate::mutate::S64[11]);
        assert_eq!((t.info.channels, t.info.mask), (6, 0x3F));
        let n = s.len() / 6;
        let from = 2400;
        for (c, want) in [440.0, 550.0, 660.0, 50.0, 770.0, 880.0].iter().enumerate() {
            let mut crossings = 0;
            for i in from + 1..n {
                if (s[i * 6 + c] >= 0.0) != (s[(i - 1) * 6 + c] >= 0.0) {
                    crossings += 1;
                }
            }
            let f = crossings as f64 / 2.0 / ((n - from - 1) as f64 / 48000.0);
            assert!((f - want).abs() < want * 0.05 + 5.0, "channel {c}: {f:.0} Hz, not {want}");
        }
    }

    #[test]
    fn files_without_video_play_as_sound_files() {
        let fx = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures");
        for (name, sound) in [("s64.wav", true), ("s64.opus", true), ("s64-opus.webm", true), ("s64-flac.mka", true), ("s64-opus.mp4", true), ("s64-flac.mp4", true), ("h64.mkv", false), ("h64.mp4", false), ("v64.webm", false), ("a64.mp4", false)] {
            assert_eq!(is_sound_file(&fx.join(name)), sound, "{name}");
        }
        assert!(!is_sound_file(&fx.join("not-there.webm")));
    }

    #[test]
    fn mp4_sound_configuration_boxes() {
        // dfLa is a full box: version 0, flags 0 (isoflac 3.3.2); other versions are refused
        assert_eq!(dfla_metadata(&[0, 0, 0, 0, 0x80, 1]).unwrap(), &[0x80, 1]);
        assert!(dfla_metadata(&[1, 0, 0, 0, 0x80]).unwrap_err().contains("version 1"));
        assert!(dfla_metadata(&[0, 0, 0]).is_err());
        // dOps: OpusHead's fields, big-endian, after a version octet
        let h = dops_head(&[0, 2, 0x01, 0x38, 0, 0, 0xBB, 0x80, 0xFF, 0x00, 0]).unwrap();
        assert_eq!((h.channels, h.pre_skip, h.input_rate, h.gain, h.family), (2, 312, 48000, -256, 0));
        let h = dops_head(&[0, 6, 0, 0x78, 0, 0, 0xBB, 0x80, 0, 0, 1, 4, 2, 0, 4, 1, 2, 3, 5]).unwrap();
        assert_eq!((h.streams, h.coupled, h.mapping.clone()), (4, 2, vec![0, 4, 1, 2, 3, 5]));
        assert!(dops_head(&[1, 2, 0, 0, 0, 0, 0xBB, 0x80, 0, 0, 0]).unwrap_err().contains("version 1"));
        // a later version is refused without reading its fields (Opus in ISOBMFF 4.3.2), even a short one
        assert!(dops_head(&[2]).unwrap_err().contains("version 2"));
        assert!(dops_head(&[]).is_err() && dops_head(&[0, 2, 0]).is_err());
    }

    /// Opus in ISOBMFF 4.4 and 4.3.6.2, on FFmpeg's file: the edit list trims the priming samples (media_time)
    /// and the end (segment_duration); an edit without a duration ends at the last sample's end, whose
    /// duration counts only the valid samples; the roll group gives the pre-roll in samples.
    #[test]
    fn opus_in_mp4_follows_the_edit_list_and_roll_group() {
        use crate::mutate::S64;
        let f = S64[13];
        let m = mp4::read(&mut Cursor::new(f.to_vec())).unwrap();
        let t = m.sound_track().unwrap();
        assert_eq!((t.edit_end, t.media_end, t.roll, t.channels), (Some(12000), 12000, 4, 2));
        let find = |k: &[u8]| f.windows(4).position(|w| w == k).unwrap();
        // segment_duration 0: the implicit duration, the same 12000 samples
        let mut z = f.to_vec();
        let e = find(b"elst") + 4 + 8;
        z[e..e + 4].copy_from_slice(&0u32.to_be_bytes());
        let (t0, a, _) = decode_all(&z);
        let (_, b, _) = decode_all(f);
        assert_eq!((a.len() / 2, a == b), (12000, true));
        assert!((t0.info.duration - 0.25).abs() < 1e-9);
        // and a last sample of 100 valid samples (stts: 12 x 960, then 1 x 600 -> 100) ends 500 earlier
        let s = find(b"stts") + 4 + 8 + 8 + 4;
        assert_eq!(u32::from_be_bytes(z[s..s + 4].try_into().unwrap()), 600);
        z[s..s + 4].copy_from_slice(&100u32.to_be_bytes());
        let (_, c, _) = decode_all(&z);
        assert_eq!(c.len() / 2, 11500);
        assert_eq!(&c[..], &b[..c.len()]);
        // media_time decides the start, not PreSkip (informative only): a dOps PreSkip of 0 changes nothing
        let mut p = f.to_vec();
        let d = find(b"dOps") + 4 + 2;
        p[d..d + 2].copy_from_slice(&0u16.to_be_bytes());
        let (_, q, first) = decode_all(&p);
        assert_eq!((first, q == b), (-120, true));
    }

    /// AAC from 8 to 96 kHz, channels named by a program config element, HE-AAC (twice the core's rate) and HE-AAC v2
    /// (one channel that becomes two): the format is right from the first sample on.
    #[test]
    fn low_and_high_rate_aac_plays() {
        for (name, rate, channels, mask) in [("s64-he.aac", 44100, 2, 3), ("s64-he2.aac", 48000, 2, 3), ("s64-odd-22.aac", 22050, 2, 3), ("s64-odd-8.aac", 8000, 1, 4), ("s64-odd-96.aac", 96000, 2, 3), ("s64-pce.aac", 48000, 8, 0x63F)] {
            let d = std::fs::read(format!("{}/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap();
            let (t, _, first) = decode_all(&d);
            assert_eq!((t.info.rate, t.info.channels, t.info.mask, first), (rate, channels, mask, 0), "{name}");
        }
    }

    /// A seek in HE-AAC reaches back far enough for its high sound, whose levels are steps from the frames before: from the
    /// target on it is what playing through gives. Control: with the run-up plain AAC has it is not.
    #[test]
    fn he_aac_seeks_with_its_high_sound() {
        for name in ["s64-he.aac", "s64-he2.aac"] {
            let one = std::fs::read(format!("{}/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap();
            let (_, whole, _) = decode_all(&one);
            let off = |back: Option<u64>| {
                let mut t = Track::open(Box::new(Cursor::new(one.clone()))).unwrap();
                assert_eq!(t.own_back, HE_BACK);
                t.own_back = back.unwrap_or(t.own_back);
                let rate = t.info.rate as f64;
                t.seek(11.0 * 2048.0 / rate).unwrap();
                let mut out = Out::default();
                let b = t.next(&mut out).unwrap().unwrap();
                let at = b.pos as usize * 2;
                (out.float.iter().zip(&whole[at..]).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max), b.pos)
            };
            let (near, short) = (off(None), off(Some(1)));
            assert!(near.0 < 1e-5 && short.0 > 1e-3, "{name}: {near:?}, control {short:?}");
        }
    }

    /// Every two-octet AudioSpecificConfig either is refused or makes a decoder that takes garbage frames without bringing
    /// the process down.
    #[test]
    fn aac_configurations_are_refused_or_survive_garbage() {
        let (mut refused, mut made) = (0, 0);
        let mut seed = 0x1234_5678u32;
        for v in 0..=u16::MAX {
            match aac_dec(&v.to_be_bytes()) {
                Err(_) => refused += 1,
                Ok(Dec::Own(mut d)) => {
                    made += 1;
                    let mut out = Out::default();
                    for len in [1usize, 7, 200, 700] {
                        let junk: Vec<u8> = (0..len)
                            .map(|_| {
                                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                                (seed >> 24) as u8
                            })
                            .collect();
                        let _ = d.decode(&junk, &mut out);
                    }
                    assert!(out.float.iter().all(|x| x.is_finite()));
                }
                Ok(_) => unreachable!(),
            }
        }
        println!("AAC configurations: {made} made a decoder, {refused} refused");
        assert!(made >= 9 * 6 && refused > 60_000);
    }

    /// MP2 and MP1: the copies in Matroska, AVI, MP4 and the MPEG program and
    /// transport streams decode as the plain file does; mono stays mono; both channels of a dual-channel stream
    /// are played.
    #[test]
    fn mp2_and_mp1_decode_alike_in_every_container() {
        use crate::mutate::S64_MPA;
        let (t, plain, first) = decode_all(S64_MPA[0]);
        assert_eq!((t.info.codec, t.info.container, t.info.rate, t.info.channels, first, plain.len()), ("MP2", "MP2", 48000, 2, 0, 12672 * 2));
        for f in &S64_MPA[4..9] {
            let (t, s, first) = decode_all(f);
            assert_eq!((t.info.codec, t.info.rate, t.info.channels, first), ("MP2", 48000, 2, 0), "{}", t.info.container);
            assert!(s == plain, "{}: {} samples, not the plain file's", t.info.container, s.len());
        }
        let differ = |s: &[f32]| s.chunks(2).map(|p| (p[0] - p[1]).abs()).fold(0f32, f32::max);
        assert!(differ(&plain) > 0.3);
        let (t, s, _) = decode_all(S64_MPA[1]);
        assert_eq!((t.info.rate, t.info.channels, t.info.mask, s.len()), (24000, 1, 4, 6912));
        let (t, s, _) = decode_all(S64_MPA[2]);
        assert_eq!((t.info.codec, t.info.rate, t.info.channels, s.len()), ("MP1", 44100, 2, 11136 * 2));
        assert!(differ(&s) > 0.3);
        // dual channel: two different channels, not the first twice
        let (t, s, _) = decode_all(S64_MPA[3]);
        assert_eq!(t.info.channels, 2);
        assert!(differ(&s) > 0.3, "dual channel played as {}", differ(&s));
    }

    /// An MP3 track whose container claims another sample rate plays at its frames' own (Matroska: the
    /// SamplingFrequency changed in place).
    #[test]
    fn an_mp3s_own_sample_rate_wins_over_the_containers() {
        let mut d = crate::mutate::S64[20].to_vec();
        let (t, plain, _) = decode_all(&d);
        let rate = t.info.rate as f64;
        let was = [&[0xB5, 0x88][..], &rate.to_be_bytes()].concat();
        let at = d.windows(was.len()).position(|w| w == was).expect("SamplingFrequency");
        d[at + 2..at + 10].copy_from_slice(&(rate / 2.0).to_be_bytes());
        let (t, s, _) = decode_all(&d);
        assert!(t.info.rate as f64 == rate && s == plain, "{} Hz", t.info.rate);
    }

    /// Layer I at 22.05 kHz, whose padded frames Windows' decoder drops, plays whole.
    #[test]
    #[cfg_attr(not(windows), ignore = "made with Windows' MPEG audio encoder")]
    fn layer_1_at_22_khz_plays_whole() {
        let pcm: Vec<f32> = (0..22050 * 2).map(|i| (i as f32 * 0.01).sin() * 0.3).collect();
        for rate in [22050, 48000] {
            let (t, s, _) = decode_all(&mf::encode_mpa(&pcm, rate, 2, 1, 128, None).unwrap());
            assert_eq!((t.info.codec, t.info.rate, t.info.channels), ("MP1", rate, 2));
            assert!(s.len() / 2 >= 22050 - 384 && s[4000..].iter().fold(0f32, |m, v| m.max(v.abs())) > 0.25, "{rate}: {} samples", s.len() / 2);
        }
    }

    #[test]
    fn aac_and_mp3_files_play_as_sound_files() {
        let fx = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures");
        for name in ["s64.mp3", "s64-8k.mp3", "s64.aac", "s64-aac.m4a", "s64-aac6.mka", "s64-mp3.mp4", "s64-mp3.mka"] {
            assert!(is_sound_file(&fx.join(name)), "{name}");
        }
        // an MP3 after junk is found by its name
        let mut junk = vec![0x37u8; 3000];
        junk.extend_from_slice(crate::mutate::S64[17]);
        // (in the repository's git-ignored work folder, overwritten each run)
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..").join("work").join("test-files");
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("junk.mp3");
        std::fs::write(&p, &junk).unwrap();
        assert!(is_sound_file(&p));
        let (_, a, _) = decode_all(&junk);
        let (_, b, _) = decode_all(crate::mutate::S64[17]);
        assert_eq!(a, b);
    }

    #[test]
    fn a_wav_track_reads_and_seeks() {
        let data: Vec<u8> = (0..20000u32).flat_map(|i| (i as i16).to_le_bytes()).collect();
        let f = wav::tests::file(1, 2, 8000, 16, None, &data);
        let mut t = Track::open(Box::new(Cursor::new(f))).unwrap();
        assert_eq!((t.info.rate, t.info.channels, t.info.float, t.info.mask), (8000, 2, false, 3));
        assert!((t.info.duration - 1.25).abs() < 1e-9);
        let mut out = Out::default();
        let b = t.next(&mut out).unwrap().unwrap();
        assert_eq!((b.pos, b.frames), (0, 4096));
        assert_eq!(out.int[3] >> 16, 3);
        t.seek(1.0).unwrap();
        out.clear();
        let b = t.next(&mut out).unwrap().unwrap();
        assert_eq!(b.pos, 8000);
        assert_eq!(out.int[0] >> 16, 16000);
        let mut n = b.frames;
        while let Some(b) = t.next(&mut out).unwrap() {
            n += b.frames;
        }
        assert_eq!(n, 2000);
        assert!(Track::open(Box::new(Cursor::new(b"nothing here at all".to_vec()))).is_err());
    }

    /// Every sample of a Blu-ray LPCM track in a TS, in WAVE order, placed by the frames' time stamps; the controls
    /// (channels reversed, octets reversed) change them.
    #[test]
    fn blu_ray_lpcm_in_a_transport_stream_decodes_sample_for_sample() {
        // 5.1 (3/2+LFE) at 48 kHz, 24 bits, 240 samples a frame (5 ms: 450 ticks)
        let value = |s: usize, c: usize| ((c as i32 + 1) << 16) | (s as i32 & 0xFFFF);
        let frames: Vec<Vec<u8>> = (0..20).map(|k| mpeg::tests::bd_lpcm_frame(9, 1, 3, 6, 240, |s, c| value(240 * k + s, c))).collect();
        let file = mpeg::tests::bd_lpcm_file(&frames, 450);
        let decode = |fault: u8| {
            let mut t = Track::open(Box::new(Cursor::new(file.clone()))).unwrap();
            t.set_test_fault(fault);
            let (mut out, mut blocks) = (Out::default(), Vec::new());
            while let Some(b) = t.next(&mut out).unwrap() {
                blocks.push(b);
            }
            (t.info.clone(), out.int, blocks)
        };
        let (info, int, blocks) = decode(0);
        assert_eq!((info.codec, info.rate, info.channels, info.mask, info.bits), ("PCM", 48000, 6, 0x60F, 24));
        assert_eq!(int.len(), 20 * 240 * 6);
        // coded L R C LS RS LFE: WAVE order L R C LFE LS RS
        let order = [0, 1, 2, 5, 3, 4];
        for (i, v) in int.iter().enumerate() {
            let (s, k) = (i / 6, i % 6);
            assert_eq!(v >> 8, value(s, order[k]), "sample {s} channel {k}");
        }
        assert_eq!(blocks.first().map(|b| b.pos), Some(0));
        assert!(blocks.windows(2).all(|w| w[1].pos == w[0].pos + w[0].frames as i64), "{blocks:?}");
        assert_ne!(decode(3).1, int, "the channel order control");
        assert_ne!(decode(5).1, int, "the octet order control");
    }

    /// Damaged Blu-ray LPCM headers (seeded): no panic, no more samples than the frames hold, and every frame with an
    /// unharmed header still decoded; a planted panic in the decoder is the control.
    #[test]
    fn blu_ray_lpcm_header_mutation_loop() {
        let frames: Vec<Vec<u8>> = (0..12).map(|k| mpeg::tests::bd_lpcm_frame(3, 1, 1, 2, 240, |s, c| ((k * 240 + s) as i32 * 3 + c as i32) & 0x7FFF)).collect();
        let run = |seed: u64, plant: bool| -> std::thread::Result<(usize, usize)> {
            let mut rng = seed;
            let mut next = || {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                rng
            };
            let mut damaged = frames.clone();
            let mut harmed = 0;
            for f in damaged.iter_mut() {
                if !plant && next() % 3 == 0 {
                    harmed += 1;
                    // one to four header octets set to anything
                    for _ in 0..1 + next() % 4 {
                        let at = (next() % 4) as usize;
                        f[at] = next() as u8;
                    }
                }
            }
            let file = mpeg::tests::bd_lpcm_file(&damaged, 450);
            std::panic::catch_unwind(move || {
                let Ok(mut t) = Track::open(Box::new(Cursor::new(file))) else { return (0, harmed) };
                if plant {
                    t.set_test_fault(9);
                }
                let mut out = Out::default();
                let mut n = 0;
                while let Ok(Some(b)) = t.next(&mut out) {
                    n += b.frames;
                    assert!(n <= 12 * 240 * 2, "more samples than the frames hold");
                }
                (n, harmed)
            })
        };
        let (mut panics, mut opened_whole, mut samples) = (0, 0, 0);
        let cases = 3000;
        for k in 0..cases {
            match run(0x9e37_79b9_7f4a_7c15 ^ k, false) {
                Ok((n, harmed)) => {
                    samples += n;
                    if harmed == 0 {
                        assert_eq!(n, 12 * 240, "an undamaged file decodes whole");
                        opened_whole += 1;
                    } else {
                        // a frame whose header is unharmed is never lost unless the stream's first frame is
                        assert!(n <= 12 * 240);
                    }
                }
                Err(_) => panics += 1,
            }
        }
        let planted = (0..8).filter(|&k| run(k + 1, true).is_err()).count();
        println!("blu-ray lpcm header mutation loop: {cases} cases, {panics} panics, {opened_whole} undamaged decoded whole, {samples} samples; control: {planted} of 8 planted panics caught");
        assert_eq!(panics, 0);
        assert_eq!(planted, 8, "the control");
    }

    /// The file's end as played: the media time where the silence after the sound begins, once it is taken (a sound
    /// file is ENDED when the device plays it); a seek forgets it.
    #[test]
    fn the_pipeline_says_where_the_sound_ends() {
        // 1.25 s of 8 kHz stereo, played on a 48 kHz device
        let data: Vec<u8> = (0..20000u32).flat_map(|i| (i as i16).to_le_bytes()).collect();
        let f = wav::tests::file(1, 2, 8000, 16, None, &data);
        let mut p = Pipeline::new(Some(Track::open(Box::new(Cursor::new(f))).unwrap()), 48000, 2, 3);
        let (mut out, mut segs) = (Vec::new(), Vec::new());
        let mut taken = 0;
        while !p.done() {
            assert_eq!(p.sound_end(), None, "before the end at {taken} frames");
            out.clear();
            p.take_timed(4800, &mut out, &mut segs);
            taken += 4800;
            assert!(taken < 48000 * 3, "never done");
        }
        // taken in 0.1 s steps: the end is in the take that went past 1.25 s
        let end = p.sound_end().expect("the end is known once done");
        assert!((end - 1.25).abs() < 0.01, "{end}");
        p.take_timed(4800, &mut out, &mut segs);
        assert_eq!(p.sound_end(), Some(end), "silence after it does not move it");
        p.seek(0.5);
        assert_eq!(p.sound_end(), None);
    }
}
