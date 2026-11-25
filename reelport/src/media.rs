//! What a file holds, without playing it: the container, its length, title and tags, the chapters, and every
//! video and sound track with its codec, language, name and format, and whether reelport plays it (sound tracks
//! are opened to find out, so the rate and channels are the decoder's). The session API's track, chapter and
//! media-info calls read this. Portable: no Windows types.

use crate::look::{self, Boxed, Look};
use crate::{avi, demux, flv, mkv, mp4, mpeg, sound};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

pub type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Debug, PartialEq)]
pub struct Chapter {
    /// Seconds from the start of the file.
    pub start: f64,
    pub end: f64,
    pub title: String,
}

impl Chapter {
    /// Chapters sorted by start, each missing end set to the next chapter's start (the last one's to the
    /// file's end; to its own start when the file's end is not known or comes before it).
    pub fn close_ends(mut v: Vec<(f64, Option<f64>, String)>, duration: f64) -> Vec<Chapter> {
        v.retain(|c| c.0.is_finite() && c.0 >= 0.0);
        v.sort_by(|a, b| a.0.total_cmp(&b.0));
        let starts: Vec<f64> = v.iter().map(|c| c.0).collect();
        v.into_iter()
            .enumerate()
            .map(|(i, (start, end, title))| {
                let next = starts.get(i + 1).copied().unwrap_or(duration);
                let end = end.filter(|e| e.is_finite() && *e >= start).unwrap_or(next.max(start));
                Chapter { start, end, title }
            })
            .collect()
    }

    pub fn from_starts(v: Vec<(f64, String)>, duration: f64) -> Vec<Chapter> {
        Self::close_ends(v.into_iter().map(|(s, t)| (s, None, t)).collect(), duration)
    }

    /// Chapters on the file's own clock, counted from the file's start (`start` seconds on that clock, as every
    /// other time reelport gives): a chapter that begins before the start begins at 0, one that ends by then is left
    /// out. When none would be left (FFmpeg writes a file made with -output_ts_offset with its chapters on the
    /// content's clock, 0, 3, 6 s, while its frames are at 100 s), they are kept as written.
    pub fn count_from(v: Vec<Chapter>, start: f64) -> Vec<Chapter> {
        if start == 0.0 || !start.is_finite() {
            return v;
        }
        let moved: Vec<Chapter> =
            v.iter().filter(|c| c.end - start > 1e-9).map(|c| Chapter { start: (c.start - start).max(0.0), end: c.end - start, title: c.title.clone() }).collect();
        if moved.is_empty() { v } else { moved }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Video,
    Sound,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TrackInfo {
    pub kind: Kind,
    /// The number the file gives the track (Matroska TrackNumber, MP4 track ID; 0 for a sound file's only
    /// track). Track selection takes this number.
    pub id: u64,
    /// The codec by name (H.264, FLAC, ...) when reelport knows it, else as the file names it.
    pub codec: String,
    /// ISO 639-2 or BCP 47 language as the file gives it (empty or "und" when it does not say).
    pub language: String,
    pub name: String,
    /// The file marks the track as the one to play (Matroska FlagDefault; the first of its kind in MP4).
    pub default: bool,
    pub playable: bool,
    /// Why reelport does not play the track (empty when it does).
    pub why: String,
    /// Sound: samples a second and channels (the decoder's when playable).
    pub rate: u32,
    pub channels: u32,
    /// Video: coded size and frames a second (0 when the file does not say).
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    /// Video: how far the picture is turned for showing, counter-clockwise degrees (0, 90, 180, -90; the sign as
    /// FFmpeg reports it). width and height are the stored picture's, before the turn.
    pub rotation: i32,
    /// Video: how the pictures are stored, by the names FFmpeg's ffprobe gives them (look.rs): the pixel format
    /// (yuv420p, yuv422p10le, gbrp, rgb24, ...) and the colour matrix the file names (bt709, smpte170m, ...;
    /// "unknown" when it names none). Empty when reelport does not read that codec's headers.
    pub pix_fmt: String,
    pub color_space: String,
}

impl TrackInfo {
    fn new(kind: Kind, id: u64) -> TrackInfo {
        TrackInfo { kind, id, codec: String::new(), language: String::new(), name: String::new(), default: false, playable: false, why: String::new(), rate: 0, channels: 0, width: 0, height: 0, fps: 0.0, rotation: 0, pix_fmt: String::new(), color_space: String::new() }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Media {
    /// Matroska, WebM, MP4, FLAC, Ogg, WAV, MP3, ...
    pub container: String,
    /// Seconds (0 when not known).
    pub duration: f64,
    pub title: String,
    /// The file's own tags (Matroska Tags for the whole segment, MP4 ilst items, Vorbis comments), names
    /// upper-cased.
    pub tags: Vec<(String, String)>,
    pub chapters: Vec<Chapter>,
    pub tracks: Vec<TrackInfo>,
    /// Anything about how the file was read that a user should know (an AVI without a usable index, rebuilt by
    /// scanning); empty otherwise.
    pub note: String,
}

fn io<T>(r: std::io::Result<T>) -> Result<T> {
    r.map_err(|e| format!("can't read the file: {e}"))
}

fn open(path: &Path) -> Result<std::io::BufReader<std::fs::File>> {
    Ok(std::io::BufReader::with_capacity(1 << 16, io(std::fs::File::open(path))?))
}

fn fourcc(k: &[u8; 4]) -> String {
    k.iter().map(|&c| if c.is_ascii_graphic() { c as char } else { '?' }).collect()
}

/// The sound track `id` opened by the sound reader: its decoder's codec, rate and channels, or why not.
fn sound_track(path: &Path, id: Option<u64>, t: &mut TrackInfo) {
    sound_info(open(path).and_then(|f| sound::Track::open_choice(Box::new(f), id)), t);
}

fn sound_info(opened: Result<sound::Track>, t: &mut TrackInfo) {
    match opened {
        Ok(s) => {
            t.playable = true;
            t.codec = s.info.codec.to_string();
            t.rate = s.info.rate;
            t.channels = s.info.channels;
        }
        Err(e) => t.why = e,
    }
}

impl TrackInfo {
    fn set_look(&mut self, l: Look) {
        (self.pix_fmt, self.color_space) = (l.pix_fmt, l.color_space);
    }
}

/// The first SPS of an avcC (H.264) as look sees it, with the container's colour.
fn avc_look(avcc: &[u8], b: Boxed) -> Look {
    mp4::parse_avcc(avcc).ok().and_then(|c| crate::h264::parse_sps(c.sps.first()?).ok()).map(|s| look::h264(&s).look(b)).unwrap_or_default()
}

/// The SPS of an hvcC (HEVC), as avc_look.
fn hvc_look(hvcc: &[u8], b: Boxed) -> Look {
    crate::hevc::parse_hvcc(hvcc)
        .ok()
        .and_then(|c| {
            let sps = c.nals.iter().find(|n| n.first().is_some_and(|x| (x >> 1) & 0x3F == 33))?;
            crate::hevc::parse_sps(sps).ok()
        })
        .map(|s| look::hevc(&s).look(b))
        .unwrap_or_default()
}

/// AV1's sequence header from its configuration record, else from the first sample.
fn av1_look(config: &[u8], first: Option<Vec<u8>>, b: Boxed) -> Look {
    let seq = match crate::av1::parse_av1c(config) {
        Ok(Some(s)) => Some(s),
        _ => first.and_then(|d| crate::av1::sequence_header_in(&d).ok().flatten()),
    };
    seq.map(|s| look::av1(&s).look(b)).unwrap_or_default()
}

/// VP9's first key frame header.
fn vp9_look(first: Option<Vec<u8>>, b: Boxed) -> Look {
    first.and_then(|d| crate::vp9::stored_format(&d).ok().flatten()).and_then(|s| look::vp9(&s)).map(|c| c.look(b)).unwrap_or_default()
}

/// `size` octets at `offset` (at most `most` of them).
fn read_part<R: Read + Seek>(r: &mut R, offset: u64, size: u32, most: usize) -> Option<Vec<u8>> {
    let mut d = vec![0u8; (size as usize).min(most)];
    r.seek(SeekFrom::Start(offset)).ok()?;
    r.read_exact(&mut d).ok()?;
    Some(d)
}

/// A first sample (or frame) is read whole up to this size for its headers.
const FIRST_SAMPLE: usize = 4 << 20;

/// Reads what the file at `path` holds.
pub fn probe(path: &Path) -> Result<Media> {
    let mut f = open(path)?;
    let mut head = [0u8; 8];
    let n = io(f.read(&mut head))?;
    io(f.seek(SeekFrom::Start(0)))?;
    if n >= 4 && u32::from_be_bytes(head[..4].try_into().unwrap()) == mkv::id::EBML {
        return probe_mkv(path, &mut f);
    }
    if n == 8 && &head[4..8] == b"ftyp" {
        return probe_mp4(path, &mut f);
    }
    if n == 8 && &head[0..4] == b"RIFF" {
        let mut form = [0u8; 4];
        io(f.seek(SeekFrom::Start(8)))?;
        if f.read_exact(&mut form).is_ok() && &form == b"AVI " {
            return probe_avi(path, &mut f);
        }
        io(f.seek(SeekFrom::Start(0)))?;
    }
    if flv::sniff(&head[..n]) {
        return probe_flv(path, &mut f);
    }
    // before the MPEG sniff: Ogg pages can look like transport stream packets
    if n >= 4 && &head[..4] == b"OggS" {
        return probe_ogg(path);
    }
    if !(n == 8 && &head[4..8] == b"ftyp") && demux::is_mpeg(&mut f)? {
        return probe_mpeg(path, &mut f);
    }
    if !sound::is_sound_file(path) {
        // an MP4 file without an ftyp box
        if let Ok(m) = probe_mp4(path, &mut f) {
            return Ok(m);
        }
    }
    let s = sound::Track::open(Box::new(open(path)?))?;
    let mut t = TrackInfo::new(Kind::Sound, 0);
    (t.codec, t.rate, t.channels, t.playable, t.default) = (s.info.codec.to_string(), s.info.rate, s.info.channels, true, true);
    let tags = s.info.tags.clone();
    let title = tags.iter().find(|(k, _)| k == "TITLE").map(|(_, v)| v.clone()).unwrap_or_default();
    Ok(Media { container: s.info.container.to_string(), duration: s.info.duration, title, tags, chapters: Vec::new(), tracks: vec![t], note: String::new() })
}

fn probe_avi<R: Read + Seek>(path: &Path, r: &mut R) -> Result<Media> {
    let a = avi::read(r)?;
    let mut out = Media { container: if a.opendml { "AVI (OpenDML)" } else { "AVI" }.into(), note: a.note.clone(), ..Default::default() };
    let (mut video_seen, mut sound_seen) = (false, false);
    for s in &a.streams {
        let kind = match s.kind {
            avi::Kind::Video => Kind::Video,
            avi::Kind::Audio => Kind::Sound,
            avi::Kind::Other => continue,
        };
        let mut t = TrackInfo::new(kind, s.number as u64);
        t.name = s.name.clone();
        if kind == Kind::Video {
            let code = s.compression();
            (t.width, t.height) = s.picture_size();
            // the time scale may be finer than the pictures (empty chunks fill the steps between them)
            let unit = s.unit().filter(|u| (1e-5..=10.0).contains(u)).unwrap_or(0.0);
            let frame = unit * s.picture_units() as f64;
            t.fps = if frame > 0.0 { 1.0 / frame } else { 0.0 };
            out.duration = out.duration.max((s.start as f64 + s.chunks.len() as f64) * unit);
            if avi::is_h264(&code) {
                t.codec = demux::Codec::H264.name().into();
                t.playable = !s.chunks.is_empty();
                if !t.playable {
                    t.why = "the stream has no frames".into();
                }
                if let Ok((config, _)) = demux::avi_avcc(r, s) {
                    t.set_look(avc_look(&config, Boxed::default()));
                    // the last picture shows as late after its chunk as the player shows it
                    out.duration = out.duration.max((s.start as f64 + s.chunks.len() as f64) * unit + demux::avi_delay(&config, frame));
                }
            } else if let Some(name) = avi::mpeg4_part2(&code) {
                t.codec = format!("{name} (MPEG-4 Part 2)");
                t.why = "recognised but not decoded yet: its software decoder comes with milestone M12".into();
                let frame = s.chunks.iter().find(|c| c.size > 0).and_then(|c| read_part(r, c.offset, c.size, FIRST_SAMPLE)).unwrap_or_default();
                t.set_look(look::mpeg4_part2(&[s.video_extra(), &frame]));
            } else if code == [0; 4] {
                t.codec = "uncompressed".into();
                t.why = "reelport does not decode uncompressed pictures".into();
                t.set_look(look::avi_rgb(s.bit_count()));
            } else {
                t.codec = avi::fourcc(&code);
                t.why = format!("reelport does not decode {}", t.codec);
            }
            t.default = !video_seen && !s.disabled();
            video_seen |= t.default;
        } else {
            let f = &s.format;
            if f.len() >= 8 {
                t.channels = u16::from_le_bytes([f[2], f[3]]) as u32;
                t.rate = u32::from_le_bytes(f[4..8].try_into().unwrap());
            }
            t.codec = format!("format 0x{:04x}", s.format_tag());
            sound_track(path, Some(s.number as u64), &mut t);
            if s.disabled() {
                t.why = if t.why.is_empty() { "the track is marked disabled".into() } else { t.why };
            }
            t.default = !sound_seen && !s.disabled() && t.playable;
            sound_seen |= t.default;
            out.duration = out.duration.max(s.header_seconds());
        }
        out.tracks.push(t);
    }
    Ok(out)
}

fn probe_mpeg<R: Read + Seek>(path: &Path, r: &mut R) -> Result<Media> {
    // a file up to FULL_SCAN is read whole, so the note counts all of its damage
    let m = mpeg::read_with(r, true)?;
    let prog = m.programs.first().map(|p| p.number);
    let mut out = Media { container: m.container().into(), note: m.note(), ..Default::default() };
    let (mut video_seen, mut sound_seen) = (false, false);
    for (si, s) in m.streams.iter().enumerate() {
        let kind = match s.es.kind() {
            mpeg::Kind::Video => Kind::Video,
            mpeg::Kind::Audio => Kind::Sound,
            mpeg::Kind::Other => continue,
        };
        let mine = Some(s.program) == prog;
        if mine {
            out.duration = out.duration.max(m.seconds(s));
        }
        let mut t = TrackInfo::new(kind, s.number());
        t.language = s.language.clone();
        if m.programs.len() > 1 {
            t.name = format!("program {}", s.program);
        }
        t.codec = s.es.name().into();
        if let Some(why) = s.refusal() {
            t.why = why;
        } else if kind == Kind::Video {
            t.fps = if s.period > 0 { mpeg::TICKS as f64 / s.period as f64 } else { 0.0 };
            // the size from the first keyframe's sequence parameter set
            let mut v = mpeg::VideoTrack::open(&m, si);
            match v.next(r)? {
                Some(a) => {
                    t.playable = true;
                    for u in avi::annexb_units(&a.au.data) {
                        match (s.es, u.first()) {
                            (mpeg::Es::H264, Some(b)) if b & 0x1F == 7 => {
                                if let Ok(p) = crate::h264::parse_sps(u) {
                                    (_, _, t.width, t.height) = p.visible();
                                    t.set_look(look::h264(&p).look(Boxed::default()));
                                }
                            }
                            (mpeg::Es::Hevc, Some(b)) if (b >> 1) & 0x3F == 33 => {
                                if let Ok(p) = crate::hevc::parse_sps(u) {
                                    let (l, r, tp, bt) = p.crop;
                                    (t.width, t.height) = (p.width.saturating_sub(l + r), p.height.saturating_sub(tp + bt));
                                    t.set_look(look::hevc(&p).look(Boxed::default()));
                                }
                            }
                            _ => {}
                        }
                    }
                }
                None => t.why = "the stream has no keyframe".into(),
            }
        } else {
            sound_track(path, Some(s.number()), &mut t);
        }
        if kind == Kind::Video {
            t.default = mine && !video_seen && t.playable;
            video_seen |= t.default;
        } else {
            t.default = mine && !sound_seen && t.playable;
            sound_seen |= t.default;
        }
        out.tracks.push(t);
    }
    Ok(out)
}

fn probe_flv<R: Read + Seek>(path: &Path, r: &mut R) -> Result<Media> {
    let f = flv::read(r)?;
    let mut out = Media { container: "FLV".into(), duration: f.duration(), tags: f.meta.tags.clone(), note: f.note(), ..Default::default() };
    out.title = f.meta.tags.iter().find(|(k, _)| k == "TITLE").map(|(_, v)| v.clone()).unwrap_or_default();
    if let Some(v) = &f.video {
        let mut t = TrackInfo::new(Kind::Video, flv::VIDEO_ID);
        t.codec = v.codec.name();
        t.width = f.meta.width.unwrap_or(0.0).round() as u32;
        t.height = f.meta.height.unwrap_or(0.0).round() as u32;
        let fr = f.frame();
        t.fps = if fr > 0.0 { 1.0 / fr } else { 0.0 };
        match f.video_refusal() {
            Some(why) => t.why = why,
            None => {
                // the size the decoder will see (the parameter sets'), as the player opens the track
                if let Ok((_, vi)) = demux::Demuxer::open_choice(&mut open(path)?, Some(flv::VIDEO_ID)) {
                    (t.width, t.height) = (vi.width, vi.height);
                    t.set_look(match vi.codec {
                        demux::Codec::H264 => avc_look(&vi.config, Boxed::default()),
                        demux::Codec::Hevc => hvc_look(&vi.config, Boxed::default()),
                        _ => Look::default(),
                    });
                }
                t.playable = true;
            }
        }
        t.default = t.playable;
        out.tracks.push(t);
    }
    if let Some(a) = &f.audio {
        let mut t = TrackInfo::new(Kind::Sound, flv::SOUND_ID);
        t.codec = flv::sound_name(a.head.format);
        sound_track(path, Some(flv::SOUND_ID), &mut t);
        t.default = t.playable;
        out.tracks.push(t);
    }
    Ok(out)
}

fn probe_mkv<R: Read + Seek>(path: &Path, r: &mut R) -> Result<Media> {
    let m = mkv::read(r)?;
    let mut out = Media {
        container: if m.doc_type == "webm" { "WebM" } else { "Matroska" }.into(),
        duration: m.duration.unwrap_or(0.0),
        title: m.title.clone(),
        tags: m.tags.clone(),
        chapters: m.chapters.clone(),
        tracks: Vec::new(),
        note: String::new(),
    };
    if out.title.is_empty() {
        out.title = m.tags.iter().find(|(k, _)| k == "TITLE").map(|(_, v)| v.clone()).unwrap_or_default();
    }
    for e in &m.tracks {
        let kind = match e.kind {
            1 => Kind::Video,
            2 => Kind::Sound,
            _ => continue,
        };
        let mut t = TrackInfo::new(kind, e.number);
        t.language = e.language.clone();
        t.name = e.name.clone();
        t.default = e.default && e.enabled;
        t.codec = e.codec_id.clone();
        if kind == Kind::Video {
            let v = e.video.clone().unwrap_or_default();
            (t.width, t.height, t.rotation) = (v.width, v.height, v.rotation);
            t.fps = e.default_duration.map_or(0.0, |ns| 1e9 / ns as f64);
            match demux::mkv_codec(&e.codec_id) {
                Some(c) => t.codec = c.name().into(),
                None => t.why = format!("reelport does not decode {}", e.codec_id),
            }
            if !e.encoded {
                t.set_look(mkv_look(r, &m, e, &v));
            }
            if t.why.is_empty() {
                t.why = if !e.enabled {
                    "the track is disabled".into()
                } else if e.encoded {
                    "compressed or encrypted inside the file".into()
                } else if v.interlaced == 1 {
                    "interlaced video is not supported yet".into()
                } else {
                    String::new()
                };
            }
            t.playable = t.why.is_empty();
        } else {
            let a = e.audio.clone().unwrap_or_default();
            (t.rate, t.channels) = (a.rate.round() as u32, a.channels as u32);
            if e.enabled {
                sound_track(path, Some(e.number), &mut t);
            } else {
                t.why = "the track is disabled".into();
            }
        }
        out.tracks.push(t);
    }
    Ok(out)
}

/// How a Matroska video track's pictures are stored (its CodecPrivate, else its first frame) with its Colour.
fn mkv_look<R: Read + Seek>(r: &mut R, m: &mkv::Matroska, e: &mkv::TrackEntry, v: &mkv::VideoInfo) -> Look {
    let b = Boxed::mkv(v.matrix, v.range);
    let first = |r: &mut R| {
        let mut buf = Vec::new();
        let f = mkv::Walker::new(m, e.number).read(r, m, &mut buf).ok()??;
        (f.size as usize <= FIRST_SAMPLE).then_some(buf)
    };
    match demux::mkv_codec(&e.codec_id) {
        Some(demux::Codec::H264) => avc_look(&e.private, b),
        Some(demux::Codec::Hevc) => hvc_look(&e.private, b),
        Some(demux::Codec::Av1) => av1_look(&e.private, first(r), b),
        Some(demux::Codec::Vp9) => vp9_look(first(r), b),
        None if e.codec_id == "V_MPEG4/ISO/ASP" || e.codec_id == "V_MPEG4/ISO/SP" => {
            let frame = first(r).unwrap_or_default();
            look::mpeg4_part2(&[&e.private, &frame])
        }
        None => Look::default(),
    }
}

/// How an MP4 video track's pictures are stored: its decoder configuration (or first sample) with its colr box
/// (and VP9's vpcC); PNG and QuickTime RLE by their first picture and depth.
fn mp4_look<R: Read + Seek>(r: &mut R, tr: &mp4::Track) -> Look {
    // vpcC version 1 (VP codec ISO media binding 2.2): profile, level, bitDepth (4) chromaSubsampling (3)
    // videoFullRangeFlag (1), colourPrimaries, transferCharacteristics, matrixCoefficients
    let vpcc = match &tr.config {
        Some((k, d)) if k == b"vpcC" && d.len() >= 10 && d[0] == 1 => Some((d[9], d[6] & 1 != 0)),
        _ => None,
    };
    let b = Boxed::mp4(tr.colr, vpcc);
    let mut first = |most: usize| tr.samples.first().and_then(|s| read_part(r, s.offset, s.size, most));
    match tr.config.as_ref().map(|(k, d)| (k, d.as_slice())) {
        Some((b"avcC", d)) => avc_look(d, b),
        Some((b"hvcC", d)) => hvc_look(d, b),
        Some((b"av1C", d)) => {
            let s = if matches!(crate::av1::parse_av1c(d), Ok(Some(_))) { None } else { first(FIRST_SAMPLE) };
            av1_look(d, s, b)
        }
        Some((b"vpcC", _)) => vp9_look(first(FIRST_SAMPLE), b),
        _ => match &tr.codec {
            b"png " => first(64).map(|d| look::png(&d)).unwrap_or_default(),
            b"rle " => look::qtrle(tr.depth),
            _ => Look::default(),
        },
    }
}

fn probe_mp4<R: Read + Seek>(path: &Path, r: &mut R) -> Result<Media> {
    let movie = mp4::read(r)?;
    let mut out = Media { container: "MP4".into(), duration: movie.duration, tags: movie.tags.clone(), chapters: movie.chapters.clone(), ..Default::default() };
    out.title = movie.tags.iter().find(|(k, _)| k == "TITLE").map(|(_, v)| v.clone()).unwrap_or_default();
    let (mut video_seen, mut sound_seen) = (false, false);
    for tr in &movie.tracks {
        let kind = match &tr.handler {
            b"vide" => Kind::Video,
            b"soun" => Kind::Sound,
            _ => continue,
        };
        let mut t = TrackInfo::new(kind, tr.id as u64);
        t.language = tr.language.clone();
        t.name = tr.name.clone();
        t.codec = fourcc(&tr.codec);
        if kind == Kind::Video {
            (t.width, t.height, t.rotation) = (tr.width as u32, tr.height as u32, tr.rotation);
            t.set_look(mp4_look(r, tr));
            let fs = tr.frame_seconds();
            t.fps = if fs > 0.0 { 1.0 / fs } else { 0.0 };
            match &tr.config {
                Some((k, _)) if !tr.samples.is_empty() => {
                    t.codec = demux::mp4_codec(k).name().into();
                    t.playable = true;
                }
                _ => t.why = format!("reelport does not decode {}", t.codec),
            }
            t.default = !video_seen;
            video_seen = true;
        } else {
            (t.rate, t.channels) = (tr.sample_rate, tr.channels as u32);
            // the movie read above: a long file's index is not read a second time
            sound_info(open(path).and_then(|f| sound::Track::open_mp4_movie(Box::new(f), &movie, Some(tr.id as u64))), &mut t);
            if !t.playable {
                // the sample entry's rate is 16.16 fixed point (96 kHz does not fit): AAC's own configuration says
                if let Some(rate) = tr.config.as_ref().filter(|(k, _)| k == b"esds").and_then(|(_, d)| aac_rate(d)) {
                    t.rate = rate;
                }
            }
            t.default = !sound_seen;
            sound_seen = true;
        }
        if out.duration == 0.0 {
            out.duration = out.duration.max(tr.seconds(tr.edit_end.unwrap_or(tr.media_end)));
        }
        out.tracks.push(t);
    }
    Ok(out)
}

/// The sampling rate in an esds box's AAC configuration (after SBR when the configuration signals it).
fn aac_rate(esds: &[u8]) -> Option<u32> {
    let (oti, dsi) = sound::aac::esds(esds).ok()?;
    if oti != 0x40 && !(0x66..=0x68).contains(&oti) {
        return None;
    }
    let c = sound::aac::parse_config(&dsi).ok()?;
    Some(if c.sbr { c.sbr_rate } else { c.rate })
}

/// An Ogg file: its Theora video track (reelport does not decode Theora; its identification header gives the
/// size, frame rate and format) and its sound track.
fn probe_ogg(path: &Path) -> Result<Media> {
    let theora = sound::ogg::Stream::open(open(path)?, |d| d.starts_with(b"\x80theora")).ok().and_then(|mut s| {
        let head = s.packet().ok()??;
        let th = look::theora(&head.data)?;
        Some((s.serial, th))
    });
    let sound = sound::Track::open(Box::new(open(path)?));
    let mut out = Media { container: "Ogg".into(), ..Default::default() };
    if let Some((serial, th)) = &theora {
        let mut t = TrackInfo::new(Kind::Video, *serial as u64);
        (t.codec, t.width, t.height, t.fps) = ("Theora".into(), th.width, th.height, th.fps);
        t.why = "reelport does not decode Theora".into();
        t.set_look(th.look.clone());
        out.tracks.push(t);
        out.duration = theora_end(path, *serial, th).unwrap_or(0.0);
    }
    match sound {
        Ok(s) => {
            let mut t = TrackInfo::new(Kind::Sound, 0);
            (t.codec, t.rate, t.channels, t.playable, t.default) = (s.info.codec.to_string(), s.info.rate, s.info.channels, true, true);
            out.container = s.info.container.to_string();
            out.duration = out.duration.max(s.info.duration);
            out.tags = s.info.tags.clone();
            out.title = out.tags.iter().find(|(k, _)| k == "TITLE").map(|(_, v)| v.clone()).unwrap_or_default();
            out.tracks.push(t);
        }
        Err(e) if theora.is_none() => return Err(e),
        Err(_) => {}
    }
    Ok(out)
}

/// The end of a Theora stream in seconds, from the granule position of its last page in the file's last 256 kB
/// (Theora I specification A.2.3: the keyframe's number shifted up by KFGSHIFT plus the frames since it).
fn theora_end(path: &Path, serial: u32, th: &look::Theora) -> Option<f64> {
    let mut pages = sound::ogg::Pages::new(open(path).ok()?).ok()?;
    pages.pos = pages.len.saturating_sub(256 << 10);
    let mut last = None;
    while let Some((p, _)) = pages.next_page().ok()? {
        if p.serial == serial && p.granule >= 0 {
            last = Some(p.granule);
        }
    }
    let g = last?;
    let frames = (g >> th.shift) + (g & ((1i64 << th.shift) - 1)) + if th.from_one { 0 } else { 1 };
    (th.fps > 0.0).then(|| frames as f64 / th.fps)
}

/// A JSON string literal.
pub fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// A JSON number (null for NaN and the infinities, which JSON has no form for).
fn json_num(x: f64) -> String {
    if x.is_finite() { format!("{}", (x * 1e6).round() / 1e6) } else { "null".into() }
}

impl Media {
    /// The media info as one JSON object (the C interface's rp_media_json and the Python package read it).
    pub fn to_json(&self) -> String {
        let tags: Vec<String> = self.tags.iter().map(|(k, v)| format!("[{},{}]", json_str(k), json_str(v))).collect();
        let chapters: Vec<String> = self.chapters.iter().map(|c| format!("{{\"start\":{},\"end\":{},\"title\":{}}}", json_num(c.start), json_num(c.end), json_str(&c.title))).collect();
        let tracks: Vec<String> = self.tracks.iter().map(|t| t.to_json(false)).collect();
        format!(
            "{{\"container\":{},\"duration\":{},\"title\":{},\"tags\":[{}],\"chapters\":[{}],\"tracks\":[{}],\"note\":{}}}",
            json_str(&self.container),
            json_num(self.duration),
            json_str(&self.title),
            tags.join(","),
            chapters.join(","),
            tracks.join(","),
            json_str(&self.note)
        )
    }
}

impl TrackInfo {
    pub fn to_json(&self, selected: bool) -> String {
        format!(
            "{{\"kind\":{},\"id\":{},\"codec\":{},\"language\":{},\"name\":{},\"default\":{},\"playable\":{},\"why\":{},\"rate\":{},\"channels\":{},\"width\":{},\"height\":{},\"fps\":{},\"rotation\":{},\"pix_fmt\":{},\"color_space\":{},\"selected\":{}}}",
            json_str(if self.kind == Kind::Video { "video" } else { "sound" }),
            self.id,
            json_str(&self.codec),
            json_str(&self.language),
            json_str(&self.name),
            self.default,
            self.playable,
            json_str(&self.why),
            self.rate,
            self.channels,
            self.width,
            self.height,
            json_num(self.fps),
            self.rotation,
            json_str(&self.pix_fmt),
            json_str(&self.color_space),
            selected
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").join(name)
    }

    fn chapters(m: &Media) -> Vec<(f64, f64, &str)> {
        m.chapters.iter().map(|c| ((c.start * 1000.0).round() / 1000.0, (c.end * 1000.0).round() / 1000.0, c.title.as_str())).collect()
    }

    /// t64.mkv and t64.mp4 (FFmpeg, black box): 1.5 s of H.264, two FLAC tracks (eng "Main tone", fra "Second
    /// tone"), three chapters, title "Test Card" and artist "Pure Tech".
    #[test]
    fn tracks_chapters_and_tags_of_both_containers() {
        let want = vec![(0.0, 0.5, "Opening"), (0.5, 1.0, "Middle part"), (1.0, 1.5, "End")];
        for name in ["t64.mkv", "t64.mp4"] {
            let m = probe(&fixture(name)).unwrap();
            assert_eq!(chapters(&m), want, "{name}");
            assert_eq!(m.title, "Test Card", "{name}");
            assert!(m.tags.iter().any(|(k, v)| k == "ARTIST" && v == "Pure Tech"), "{name}: {:?}", m.tags);
            assert!((m.duration - 1.5).abs() < 0.05, "{name}: {}", m.duration);
            let v: Vec<&TrackInfo> = m.tracks.iter().filter(|t| t.kind == Kind::Video).collect();
            assert_eq!(v.len(), 1, "{name}");
            assert_eq!((v[0].codec.as_str(), v[0].width, v[0].height, v[0].playable), ("H.264", 64, 48, true), "{name}");
            assert!((v[0].fps - 30.0).abs() < 0.01, "{name}: {}", v[0].fps);
            let s: Vec<(&str, &str, &str, u32, u32, bool)> = m.tracks.iter().filter(|t| t.kind == Kind::Sound).map(|t| (t.codec.as_str(), t.language.as_str(), t.name.as_str(), t.rate, t.channels, t.playable)).collect();
            assert_eq!(s, vec![("FLAC", "eng", "Main tone", 16000, 1, true), ("FLAC", "fra", "Second tone", 16000, 1, true)], "{name}");
            let j = m.to_json();
            assert!(j.contains("\"title\":\"Middle part\"") && j.contains("\"name\":\"Second tone\""), "{j}");
        }
    }

    /// b64-r90.mp4, b64-r180.mp4, b64-r270.mkv: b64.mp4's streams copied by FFmpeg with -display_rotation 90, 180
    /// and 270 (ffprobe reads 90, -180 and -90); work/fixturegen/make-turned.ps1.
    #[test]
    fn the_turn_comes_from_the_track_header_or_the_projection() {
        for (name, want) in [("b64.mp4", 0), ("b64-r90.mp4", 90), ("b64-r180.mp4", 180), ("b64-r270.mkv", -90), ("b64.mkv", 0)] {
            let m = probe(&fixture(name)).unwrap();
            let v = m.tracks.iter().find(|t| t.kind == Kind::Video).unwrap();
            assert_eq!((v.rotation, v.width, v.height), (want, 64, 48), "{name}");
            assert!(m.to_json().contains(&format!("\"rotation\":{want},")), "{name}");
        }
        // the matrix: FFmpeg's 90 is (0, -1, 1, 0); the control: its mirror is not a turn
        let one = 1 << 16;
        assert_eq!((crate::mp4::matrix_rotation(0, -one, one, 0), crate::mp4::matrix_rotation(0, one, -one, 0)), (90, -90));
        assert_eq!(crate::mp4::matrix_rotation(-one, 0, 0, -one), 180);
        assert_eq!(crate::mp4::matrix_rotation(-one, 0, 0, one), 0);
        assert_eq!([90.0, -90.0, 270.0, 180.0, -180.0, 45.0, f64::NAN].map(crate::mp4::quarter_turn), [90, -90, -90, 180, 180, 0, 0]);
    }

    #[test]
    fn sound_files_and_their_comments() {
        // s64.flac's comment block holds only the vendor string; s64-6ch.flac's holds the channel mask
        let m = probe(&fixture("s64.flac")).unwrap();
        assert_eq!((m.container.as_str(), m.tracks.len(), m.tracks[0].codec.as_str(), m.tracks[0].playable, m.tags.len()), ("FLAC", 1, "FLAC", true, 0));
        let m = probe(&fixture("s64-6ch.flac")).unwrap();
        assert_eq!(m.tags, vec![("WAVEFORMATEXTENSIBLE_CHANNEL_MASK".to_string(), "0x3f".to_string())]);
        assert_eq!(m.tracks[0].channels, 6);
        for (name, codec, enc) in [("s64.ogg", "Vorbis", "Lavc libvorbis"), ("s64.opus", "Opus", "Lavc libopus")] {
            let o = probe(&fixture(name)).unwrap();
            assert_eq!((o.container.as_str(), o.tracks[0].codec.as_str()), ("Ogg", codec));
            assert_eq!(o.tags, vec![("ENCODER".to_string(), enc.to_string())], "{name}");
        }
        // a field whose length runs past the block ends the list; one without '=' is left out
        let mut d = vec![1, 0, 0, 0, b'v', 3, 0, 0, 0, 3, 0, 0, 0, b'a', b'=', b'b', 2, 0, 0, 0, b'n', b'o', 200, 0, 0, 0, b'x'];
        assert_eq!(sound::flac::comments(&d), vec![("A".to_string(), "b".to_string())]);
        d.truncate(3);
        assert!(sound::flac::comments(&d).is_empty());
        let w = probe(&fixture("s64.wav")).unwrap();
        assert_eq!((w.container.as_str(), w.tracks.len(), w.chapters.len()), ("WAV", 1, 0));
        assert!(probe(&fixture("does-not-exist.mkv")).is_err());
    }

    fn video(name: &str) -> TrackInfo {
        let m = probe(&fixture(name)).unwrap();
        m.tracks.into_iter().find(|t| t.kind == Kind::Video).unwrap_or_else(|| panic!("{name}: no video track"))
    }

    fn look_of(name: &str) -> (String, String) {
        let v = video(name);
        (v.pix_fmt, v.color_space)
    }

    /// k64-*: work/fixturegen/make-looks.py (FFmpeg, black box; the expected values are ffprobe's for each file).
    /// The container's matrix wins over the codec's VUI; where the container says unspecified (MP4 2, Matroska 3)
    /// the codec's stands: the controls.
    #[test]
    fn the_matrix_the_container_names_wins_over_the_codecs() {
        for (name, want) in [
            ("k64-colr6-vui709.mp4", "smpte170m"),
            ("k64-nclc6-vui709.mov", "smpte170m"),
            ("k64-col6-vui709.mkv", "smpte170m"),
            ("k64-vp9-709.mp4", "bt709"),
            ("k64-h264.avi", "bt709"),
            ("k64-h264.ts", "smpte170m"),
            // controls: the container's colour is "unspecified", so the VUI's BT.709 shows
            ("k64-colr2-vui709.mp4", "bt709"),
            ("k64-col3-vui709.mkv", "bt709"),
            // nothing named anywhere
            ("b64.mp4", "unknown"),
            ("h64.mkv", "unknown"),
        ] {
            assert_eq!(look_of(name), ("yuv420p".to_string(), want.to_string()), "{name}");
        }
    }

    /// ffprobe's pix_fmt of each fixture: chroma, bit depth, full range (yuvj only for 8-bit H.264 and HEVC),
    /// identity matrix (gbrp), grey; and RGB pictures in codecs reelport doesn't decode.
    #[test]
    fn pixel_formats_as_ffprobe_names_them() {
        for (name, pix, space) in [
            ("k64-pc.mp4", "yuvj420p", "unknown"),
            ("k64-hevc10.mkv", "yuv420p10le", "unknown"),
            ("k64-hevc444.mp4", "yuv444p", "unknown"),
            ("k64-rgb.mkv", "gbrp", "gbr"),
            ("k64-vp9-444.webm", "yuv444p", "unknown"),
            ("k64-av1-gray.mkv", "gray", "unknown"),
            ("a64-10.mkv", "yuv420p10le", "unknown"),
            ("k64-png.mov", "rgb24", "gbr"),
            ("k64-qtrle.mov", "argb", "unknown"),
            ("k64-raw.avi", "bgr24", "unknown"),
            ("k64-mpeg4.avi", "yuv420p", "unknown"),
            ("k64-mpeg4-709.avi", "yuv420p", "bt709"),
        ] {
            assert_eq!(look_of(name), (pix.to_string(), space.to_string()), "{name}");
        }
        // control: a codec whose headers reelport doesn't read says so (empty), not a guess
        assert_eq!(look_of("k64-prores.mov"), (String::new(), String::new()));
        let j = probe(&fixture("k64-rgb.mkv")).unwrap().to_json();
        assert!(j.contains("\"pix_fmt\":\"gbrp\",\"color_space\":\"gbr\""), "{j}");
    }

    /// Codecs reelport doesn't decode: their stored size from the sample description (it said 0x0), still not
    /// playable. Control: an H.264 track's size and playable as before.
    #[test]
    fn the_size_of_codecs_not_decoded() {
        for name in ["k64-prores.mov", "k64-png.mov", "k64-qtrle.mov"] {
            let v = video(name);
            assert_eq!((v.width, v.height, v.playable), (64, 48, false), "{name}");
            assert!(!v.why.is_empty(), "{name}");
        }
        let v = video("b64.mp4");
        assert_eq!((v.width, v.height, v.playable), (64, 48, true));
    }

    /// Theora in Ogg: its video track from the identification header (it had none), not playable; the sound track
    /// as before; without sound, the length from the last granule position. Control: a sound-only Ogg has no
    /// video track.
    #[test]
    fn theora_has_its_video_track() {
        let m = probe(&fixture("k64.ogv")).unwrap();
        let v: Vec<(&str, u32, u32, bool, &str)> = m.tracks.iter().filter(|t| t.kind == Kind::Video).map(|t| (t.codec.as_str(), t.width, t.height, t.playable, t.pix_fmt.as_str())).collect();
        assert_eq!(v, vec![("Theora", 64, 48, false, "yuv420p")]);
        assert!((m.tracks[0].fps - 10.0).abs() < 1e-9);
        let s: Vec<(&str, u32, bool)> = m.tracks.iter().filter(|t| t.kind == Kind::Sound).map(|t| (t.codec.as_str(), t.rate, t.playable)).collect();
        assert_eq!(s, vec![("Vorbis", 48000, true)]);
        let only = probe(&fixture("k64-theora.ogv")).unwrap();
        assert_eq!(only.tracks.len(), 1);
        assert!((only.duration - 0.3).abs() < 1e-6, "{}", only.duration);
        let sound = probe(&fixture("s64.ogg")).unwrap();
        assert!(sound.tracks.iter().all(|t| t.kind == Kind::Sound));
        // the identification header's fields; control: another first packet is not Theora
        let mut h = vec![0x80];
        h.extend_from_slice(b"theora");
        h.extend_from_slice(&[3, 2, 1, 0, 4, 0, 3, 0, 0, 64, 0, 0, 48, 0, 0, 0, 0, 0, 25, 0, 0, 0, 1, 0, 0, 1, 0, 0, 1, 2, 0, 0, 0, 0x00, 0xD8]);
        let t = look::theora(&h).unwrap();
        assert_eq!((t.width, t.height, t.fps, t.look.pix_fmt.as_str(), t.look.color_space.as_str(), t.shift, t.from_one), (64, 48, 25.0, "yuv444p", "bt470bg", 6, true));
        h[1] = b'T';
        assert!(look::theora(&h).is_none());
    }

    /// AAC at 96 kHz in MP4: Windows' decoder doesn't take it (not playable), and the sample entry's 16.16 rate can't
    /// hold it: the rate comes from the AAC configuration (it said 48000). Control: AAC at 44.1 kHz plays, its rate
    /// the decoder's.
    #[test]
    fn the_true_rate_of_sound_not_decoded() {
        let m = probe(&fixture("k64-aac96.m4a")).unwrap();
        assert_eq!((m.tracks[0].rate, m.tracks[0].playable), (96000, false));
        let c = probe(&fixture("s64-aac.m4a")).unwrap();
        assert!(c.tracks[0].playable);
        assert_eq!(c.tracks[0].rate, 48000);
    }

    /// Chapters on the file's clock are counted from its start: one that began before it begins at 0, one that ended
    /// by then is left out; when none would be left (FFmpeg's -output_ts_offset writes them on the content's clock)
    /// they stay as written. Control: a start of 0 changes nothing.
    #[test]
    fn chapters_count_from_the_files_start() {
        let ch = |v: &[(f64, f64, &str)]| v.iter().map(|&(s, e, t)| Chapter { start: s, end: e, title: t.into() }).collect::<Vec<_>>();
        let times = |v: Vec<Chapter>| v.into_iter().map(|c| (c.start, c.end, c.title)).collect::<Vec<_>>();
        let on_clock = ch(&[(90.0, 100.0, "before"), (99.0, 103.0, "One"), (103.0, 110.0, "Two")]);
        assert_eq!(times(Chapter::count_from(on_clock.clone(), 100.0)), vec![(0.0, 3.0, "One".to_string()), (3.0, 10.0, "Two".to_string())]);
        let content = ch(&[(0.0, 3.0, "One"), (3.0, 10.0, "Two")]);
        assert_eq!(times(Chapter::count_from(content.clone(), 100.0)), times(content.clone()));
        assert_eq!(times(Chapter::count_from(on_clock.clone(), 0.0)), times(on_clock));
        // a start before 0 (pictures shown before the clock's 0) moves them on
        assert_eq!(times(Chapter::count_from(content, -0.5)), vec![(0.5, 3.5, "One".to_string()), (3.5, 10.5, "Two".to_string())]);
    }

    /// o64-100.mkv: b64's frames copied by FFmpeg with -output_ts_offset 100: its length is the content's, 1 s
    /// (ffprobe reports Matroska's Duration element, 101 s, which counts from 0). Control: b64.mkv, 1 s.
    #[test]
    fn the_length_is_counted_from_the_start() {
        for name in ["b64.mkv", "o64-100.mkv", "o64-100.mp4", "o64-100.flv"] {
            let m = probe(&fixture(name)).unwrap();
            assert!((m.duration - 1.0).abs() < 0.07, "{name}: {}", m.duration);
        }
    }

    #[test]
    fn chapter_ends_are_closed() {
        let c = Chapter::close_ends(vec![(2.0, None, "b".into()), (0.0, Some(1.0), "a".into()), (f64::NAN, None, "x".into()), (5.0, None, "c".into())], 4.0);
        let got: Vec<(f64, f64, &str)> = c.iter().map(|c| (c.start, c.end, c.title.as_str())).collect();
        assert_eq!(got, vec![(0.0, 1.0, "a"), (2.0, 5.0, "b"), (5.0, 5.0, "c")]);
        assert_eq!(json_str("a\"b\\\u{1}"), "\"a\\\"b\\\\\\u0001\"");
    }
}
