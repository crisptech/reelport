//! Sound: the readers (WAV, native FLAC, Ogg, and the sound tracks of MP4 and Matroska/WebM), the decoders
//! (PCM, FLAC, Vorbis), the channel mix and the resampler. A `Track` hands out decoded blocks with the
//! number of their first sample; seeking lands at or before the time asked for, and the caller drops what
//! comes before it. Portable: no Windows types.

pub mod bits;
pub mod flac;
pub mod mix;
pub mod ogg;
pub mod resample;
pub mod vorbis;
pub mod wav;

use crate::{mkv, mp4};
use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};

pub type Result<T> = std::result::Result<T, String>;

pub trait Source: Read + Seek + Send {}
impl<T: Read + Seek + Send> Source for T {}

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
}

enum Reader {
    Wav { w: wav::Wav, at: u64 },
    Flac { first: u64, len: u64, buf: Vec<u8>, buf_at: u64, meta: Box<flac::Metadata> },
    Ogg(Box<ogg::Stream<Box<dyn Source>>>),
    /// `delay`: the track's CodecDelay (ns), subtracted from block times (RFC 9559).
    Mkv { m: Box<mkv::Matroska>, walker: Box<mkv::Walker>, delay: i64 },
    Mp4 { track: Box<mp4::Track>, next: usize },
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
    buf: Vec<u8>,
}

const VORBIS_CHANNELS: u32 = 8;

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

impl Track {
    /// Opens the sound track of a file: WAV, FLAC, Ogg, or the first decodable sound track of an MP4 or
    /// Matroska/WebM file (chosen by the first octets).
    pub fn open(mut file: Box<dyn Source>) -> Result<Track> {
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
            return Err("not a sound file reelport reads (an ID3 tag, then no FLAC stream)".into());
        }
        match head.get(0..4) {
            Some(b"RIFF") | Some(b"RF64") | Some(b"BW64") => Self::open_wav(file),
            Some(b"fLaC") => Self::open_flac(file, 4),
            Some(b"OggS") => Self::open_ogg(file),
            Some(m) if u32::from_be_bytes(m.try_into().unwrap()) == mkv::id::EBML => Self::open_mkv(file),
            _ => Self::open_mp4(file),
        }
    }

    fn new(file: Option<Box<dyn Source>>, reader: Reader, dec: Dec, info: Info) -> Track {
        Track { file, reader, dec, info, unplaced: VecDeque::new(), ready: VecDeque::new(), known_end: None, from_start: true, buf: Vec::new() }
    }

    fn open_wav(mut file: Box<dyn Source>) -> Result<Track> {
        let w = wav::read(&mut file)?;
        let mask = if w.mask != 0 { w.mask } else if w.channels <= 8 { flac::default_mask(w.channels) } else { 0 };
        let duration = w.len as f64 / w.frame_bytes() as f64 / w.rate as f64;
        let info = Info { codec: if w.pcm.float { "PCM float" } else { "PCM" }, container: if w.rf64 { "RF64" } else { "WAV" }, rate: w.rate, channels: w.channels, mask, bits: w.pcm.bits, float: w.pcm.float, duration };
        Ok(Track::new(Some(file), Reader::Wav { w, at: 0 }, Dec::Pcm(w.pcm), info))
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
        let dec = Dec::Flac(Box::new(flac::Decoder::new(meta.info)));
        Ok(Track::new(Some(file), Reader::Flac { first: pos, len, buf: Vec::new(), buf_at: pos, meta: Box::new(meta) }, dec, info))
    }

    fn open_ogg(file: Box<dyn Source>) -> Result<Track> {
        let mut s = ogg::Stream::open(file, |p| (p.len() >= 7 && &p[..7] == b"\x01vorbis") || (p.len() >= 13 && &p[..5] == b"\x7FFLAC"))?;
        let first = s.packet()?.ok_or("damaged Ogg file: the stream has no packets")?;
        if first.data[0] == 1 {
            let comment = s.packet()?.ok_or("damaged Ogg Vorbis file: no comment header")?;
            if comment.data.first() != Some(&3) {
                return Err("damaged Ogg Vorbis file: the second packet is not the comment header".into());
            }
            let setup = s.packet()?.ok_or("damaged Ogg Vorbis file: no setup header")?;
            let (dec, mut info) = vorbis_dec(&first.data, &setup.data)?;
            info.container = "Ogg";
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
        let mut headers = u16::from_be_bytes([d[7], d[8]]) as usize;
        while !last && headers > 0 {
            let p = s.packet()?.ok_or("damaged Ogg FLAC file: the metadata ends early")?;
            if p.data.len() < 4 {
                return Err("damaged Ogg FLAC file: a metadata packet is short".into());
            }
            flac::add_block(&mut meta, p.data[0] & 0x7F, &p.data[4..], false)?;
            last = p.data[0] & 0x80 != 0;
            headers -= 1;
        }
        s.data_start = s.pages.pos;
        let mut info = flac_info(&meta)?;
        info.container = "Ogg";
        let dec = Dec::Flac(Box::new(flac::Decoder::new(meta.info)));
        Ok(Track::new(None, Reader::Ogg(Box::new(s)), dec, info))
    }

    /// The last page's granule position over the rate (Vorbis in Ogg).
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
        g.map_or(0.0, |g| g.max(0) as f64 / self.info.rate.max(1) as f64)
    }

    fn open_mkv(mut file: Box<dyn Source>) -> Result<Track> {
        let m = mkv::read(&mut file)?;
        let mut names = Vec::new();
        for t in m.sound_tracks() {
            if t.encoded {
                names.push(format!("{} (compressed inside the file)", t.codec_id));
                continue;
            }
            let a = t.audio.clone().unwrap_or_default();
            let made = match t.codec_id.as_str() {
                "A_VORBIS" => {
                    let h = xiph_headers(&t.private)?;
                    if h.len() != 3 {
                        return Err("damaged file: A_VORBIS CodecPrivate does not hold three headers".into());
                    }
                    Some(vorbis_dec(h[0], h[2])?)
                }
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
                _ => None,
            };
            match made {
                Some((dec, mut info)) => {
                    info.container = if m.doc_type == "webm" { "WebM" } else { "Matroska" };
                    info.duration = m.duration.unwrap_or(0.0);
                    let walker = mkv::Walker::new(&m, t.number);
                    let delay = t.codec_delay.min(i64::MAX as u64) as i64;
                    return Ok(Track::new(Some(file), Reader::Mkv { m: Box::new(m.clone()), walker: Box::new(walker), delay }, dec, info));
                }
                None => names.push(t.codec_id.clone()),
            }
        }
        Err(if names.is_empty() { "no sound track".into() } else { format!("no sound track in a codec reelport decodes ({} found)", names.join(", ")) })
    }

    fn open_mp4(mut file: Box<dyn Source>) -> Result<Track> {
        let movie = mp4::read(&mut file)?;
        let Some(t) = movie.sound_track().cloned() else {
            let what: Vec<String> = movie.tracks.iter().filter(|t| &t.handler == b"soun").map(|t| t.codec.iter().map(|&c| if c.is_ascii_graphic() { c as char } else { '?' }).collect()).collect();
            return Err(if what.is_empty() { "no sound track".into() } else { format!("no sound track in a codec reelport decodes ({} found)", what.join(", ")) });
        };
        let (_, config) = t.config.clone().unwrap_or_default();
        // dfLa: a full box (version and flags), then the metadata blocks
        if config.len() < 4 {
            return Err("damaged file: the dfLa box is short".into());
        }
        let (meta, _) = flac::parse_metadata(&config[4..])?;
        let mut info = flac_info(&meta)?;
        info.container = "MP4";
        info.duration = t.duration_seconds();
        let dec = Dec::Flac(Box::new(flac::Decoder::new(meta.info)));
        Ok(Track::new(Some(file), Reader::Mp4 { track: Box::new(t), next: 0 }, dec, info))
    }

    /// The decoder's name and the container, for the stats.
    pub fn describe(&self) -> String {
        let i = &self.info;
        let bits = if i.bits > 0 { format!(", {} bits", i.bits) } else { String::new() };
        format!("{} in {}, {} Hz, {} channels{bits}", i.codec, i.container, i.rate, i.channels)
    }

    /// Decodes the next block, appending its samples to `out`; None at the end of the track.
    pub fn next(&mut self, out: &mut Out) -> Result<Option<Block>> {
        loop {
            if let Some((pos, data, frames)) = self.ready.pop_front() {
                out.float.extend_from_slice(&data[..frames * self.info.channels as usize]);
                return Ok(Some(Block { pos, frames }));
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
        }
    }

    fn step(&mut self, out: &mut Out) -> Result<Step> {
        let ch = self.info.channels;
        let rate = self.info.rate as i64;
        match &mut self.reader {
            Reader::Wav { w, at } => {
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
                    Dec::Vorbis(d) => {
                        if p.after_gap {
                            d.reset();
                            self.known_end = None;
                            self.from_start = false;
                            self.unplaced.clear();
                        }
                        let mut tmp = Vec::new();
                        let mut n = d.decode(&p.data, &mut tmp);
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
                    Dec::Pcm(_) => Ok(Step::End),
                }
            }
            Reader::Mkv { m, walker, delay } => {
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
                    Ok((frames, _)) => {
                        self.known_end = Some(pos + frames as i64);
                        Ok(Step::Block(Block { pos, frames }))
                    }
                    Err(_) => Ok(Step::Again),
                }
            }
        }
    }

    /// Positions the track so that the blocks that follow start at or before `seconds` (as close as the
    /// format allows); the caller drops samples before the time it wants.
    pub fn seek(&mut self, seconds: f64) -> Result<()> {
        let rate = self.info.rate as f64;
        let target = (seconds.max(0.0) * rate) as i64;
        self.ready.clear();
        self.unplaced.clear();
        match &mut self.reader {
            Reader::Wav { w, at } => {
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
                    _ => 0,
                };
                s.seek(target - margin)?;
                self.known_end = None;
                self.from_start = target - margin <= 0;
                if target - margin <= 0 {
                    // from the start: positions come from the first granule again
                    s.seek(-1)?;
                }
            }
            Reader::Mkv { m, walker, delay } => {
                let file = self.file.as_mut().unwrap();
                let margin = match &mut self.dec {
                    Dec::Vorbis(d) => {
                        d.reset();
                        0.1
                    }
                    _ => 0.0,
                };
                let t = ((seconds - margin).max(0.0) * 1e9) as i64 + *delay;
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
                let t = (seconds.max(0.0) * ts as f64) as i64;
                *next = track.samples.partition_point(|s| s.pts <= t).saturating_sub(1);
            }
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

/// From a track to the sound device: decoded blocks placed by their sample numbers (gaps filled with silence,
/// samples before a seek's time dropped), mixed to the device's channels and resampled to its rate. Silence
/// when there is no track, after its end, or after a decoding error.
pub struct Pipeline {
    pub track: Option<Track>,
    mix: mix::Mix,
    rs: resample::Resampler,
    out_channels: usize,
    queue: VecDeque<f32>,
    /// The next source sample number wanted (the seek target, then the end of the last block taken).
    next: i64,
    ended: bool,
    flushed: bool,
    pub error: Option<String>,
    scratch: Out,
    f32s: Vec<f32>,
    mixed: Vec<f32>,
    resampled: Vec<f32>,
}

/// Silence inserted for a gap is capped (a damaged time stamp must not stall the sound).
const MAX_GAP_SECONDS: i64 = 5;

impl Pipeline {
    pub fn new(track: Option<Track>, rate: u32, channels: u32, mask: u32) -> Pipeline {
        let (src_rate, src_ch, src_mask) = track.as_ref().map_or((rate, channels, mask), |t| (t.info.rate, t.info.channels, t.info.mask));
        Pipeline {
            track,
            mix: mix::Mix::new(src_mask, src_ch as usize, mask, channels as usize),
            rs: resample::Resampler::new(src_rate, rate, channels as usize),
            out_channels: channels as usize,
            queue: VecDeque::new(),
            next: 0,
            ended: false,
            flushed: false,
            error: None,
            scratch: Out::default(),
            f32s: Vec::new(),
            mixed: Vec::new(),
            resampled: Vec::new(),
        }
    }

    /// Whether the track has been decoded to its end (or there is none) and everything queued was taken.
    pub fn done(&self) -> bool {
        (self.track.is_none() || self.ended) && self.queue.is_empty()
    }

    /// Starts again at media time `t` (seconds).
    pub fn seek(&mut self, t: f64) {
        self.queue.clear();
        self.rs.reset();
        self.ended = false;
        self.flushed = false;
        if let Some(tr) = self.track.as_mut() {
            self.next = (t.max(0.0) * tr.info.rate as f64).round() as i64;
            if let Err(e) = tr.seek(t) {
                self.error = Some(e);
                self.ended = true;
            }
        }
    }

    /// Decodes one block onto the queue; false at the end.
    fn pump(&mut self) -> bool {
        let Some(tr) = self.track.as_mut() else { return false };
        if self.ended {
            if !self.flushed {
                self.flushed = true;
                self.resampled.clear();
                self.rs.flush(&mut self.resampled);
                self.queue.extend(self.resampled.iter());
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
        self.queue.extend(self.resampled.iter());
        true
    }

    /// Appends `frames` frames for the device to `out` (decoding as needed; silence past the end).
    pub fn take(&mut self, frames: usize, out: &mut Vec<f32>) {
        let want = frames * self.out_channels;
        while self.queue.len() < want && self.pump() {}
        let n = want.min(self.queue.len());
        out.extend(self.queue.drain(..n));
        out.resize(out.len() + (want - n), 0.0);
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
}
