//! One video track of an MP4 (F4V included), Matroska/WebM, AVI, MPEG (transport stream, program stream) or FLV
//! file, read in decoding order: the codec and its decoder configuration, then each frame's data with its
//! presentation time (nanoseconds) and keyframe flag, and seeking to the keyframe at or before a time. Portable:
//! no Windows types.

use crate::{avi, flv, mkv, mp4, mpeg};
use std::io::{Read, Seek, SeekFrom};

pub type Result<T> = std::result::Result<T, String>;

/// An AVI video chunk larger than this is taken for damage and skipped.
const MAX_FRAME: usize = 64 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
    Vp9,
    Av1,
    /// VP8 (RFC 6386), decoded on the processor (soft::vp8) when that is turned on, else by FFmpeg.
    Vp8,
    /// MPEG-2 video (H.262), and MPEG-1's.
    Mpeg2,
    /// Motion JPEG: every picture a JPEG of its own (or two, one for each field).
    Mjpeg,
    /// Apple ProRes (SMPTE RDD 36): every picture stands alone.
    Prores,
    /// Pictures decoded by FFmpeg (the fallback decoder) and passed on uncompressed (planar 4:2:0, 8 or 10 bits).
    Raw,
}

impl Codec {
    pub fn name(&self) -> &'static str {
        match self {
            Codec::H264 => "H.264",
            Codec::Hevc => "HEVC",
            Codec::Vp9 => "VP9",
            Codec::Vp8 => "VP8",
            Codec::Av1 => "AV1",
            Codec::Mpeg2 => "MPEG-2 video",
            Codec::Mjpeg => "Motion JPEG",
            Codec::Prores => "ProRes",
            Codec::Raw => "decoded by FFmpeg",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Video {
    pub codec: Codec,
    /// The codec as the file names it: an MP4 sample entry (`hvc1`) or a Matroska codec ID.
    pub tag: String,
    /// The decoder configuration: the avcC, hvcC, vpcC or av1C box's contents in MP4, CodecPrivate in Matroska.
    pub config: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// Seconds per frame (0 when unknown) and the length of the track.
    pub frame: f64,
    pub duration: f64,
    /// Colour as the container says it (Matroska's Colour element): matrix coefficients and full range.
    pub matrix: Option<u8>,
    pub full_range: Option<bool>,
    /// Its transfer characteristics (ITU-T H.273), which tell HDR from ordinary video.
    pub transfer: Option<u8>,
    /// How far the picture is turned for showing: counter-clockwise degrees (0, 90, 180, -90), from the MP4
    /// track header's matrix or Matroska's ProjectionPoseRoll.
    pub rotation: i32,
    pub container: &'static str,
    /// The shape of a stored pixel as the container says it (MP4 pasp, Matroska's display size; FFmpeg's pipe
    /// carries the shape FFmpeg chose); None when the container says nothing (the stream's VUI then decides).
    pub sar: Option<crate::shape::Sar>,
    /// The file gives decoding times only (AVI): presentation times come from the pictures' order (H.264 POC).
    pub derive_pts: bool,
    /// Seconds per chunk: in AVI the time scale, finer than `frame` when empty chunks fill the steps between
    /// pictures; `frame` in the other containers.
    pub chunk: f64,
}

/// An AVI H.264 stream's decoder configuration as an avcC, and whether its chunks are already length-prefixed
/// (avc1 with an avcC in the extra data) rather than Annex B: the parameter sets from the extra data, else from the
/// first chunks.
pub fn avi_avcc<R: Read + Seek>(r: &mut R, s: &avi::Stream) -> Result<(Vec<u8>, bool)> {
    let extra = s.video_extra();
    if mp4::parse_avcc(extra).is_ok() && extra.first() == Some(&1) {
        return Ok((extra.to_vec(), true));
    }
    let (mut sps, mut pps): (Vec<Vec<u8>>, Vec<Vec<u8>>) = (Vec::new(), Vec::new());
    let take = |d: &[u8], sps: &mut Vec<Vec<u8>>, pps: &mut Vec<Vec<u8>>| {
        for u in avi::annexb_units(d) {
            match u.first().map(|b| b & 0x1F) {
                Some(7) if !sps.iter().any(|x| x == u) => sps.push(u.to_vec()),
                Some(8) if !pps.iter().any(|x| x == u) => pps.push(u.to_vec()),
                _ => {}
            }
        }
    };
    take(extra, &mut sps, &mut pps);
    for c in s.chunks.iter().filter(|c| c.size > 0).take(8) {
        if !sps.is_empty() && !pps.is_empty() {
            break;
        }
        let mut d = vec![0u8; (c.size as usize).min(MAX_FRAME)];
        r.seek(SeekFrom::Start(c.offset)).map_err(|e| format!("can't read the file: {e}"))?;
        r.read_exact(&mut d).map_err(|e| format!("can't read the file: {e}"))?;
        take(&d, &mut sps, &mut pps);
    }
    let sr: Vec<&[u8]> = sps.iter().map(|x| x.as_slice()).collect();
    let pr: Vec<&[u8]> = pps.iter().map(|x| x.as_slice()).collect();
    Ok((avi::make_avcc(&sr, &pr).ok_or("the H.264 stream has no sequence and picture parameter sets at its start")?, false))
}

/// How long after its decoding time an AVI H.264 picture shows, seconds (`frame`: seconds per picture). AVI gives
/// decoding times only: a picture shows when the decoder hands it out, as many pictures after it went in as the
/// stream reorders (its SPS's max_num_reorder_frames; x264 with B-frames writes 2), so the first keyframe shows that
/// late, where FFmpeg places it. 0 when the SPS does not say.
pub fn avi_delay(avcc: &[u8], frame: f64) -> f64 {
    let reorder = mp4::parse_avcc(avcc).ok().and_then(|c| crate::h264::parse_sps(c.sps.first()?).ok()).and_then(|p| p.vui.max_num_reorder_frames);
    reorder.unwrap_or(0).min(16) as f64 * frame
}

/// Octets read from the start of a file to tell an MPEG stream (junk before its first packet allowed).
pub const SNIFF: usize = 64 << 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Packet {
    /// Presentation time, nanoseconds.
    pub pts: i64,
    pub key: bool,
    /// The time is the file's own for this frame; false when it is a decoding time (AVI) or an estimate (an MPEG
    /// access unit without a PTS): with `Video::derive_pts` the player places the picture by its order.
    pub exact: bool,
}

pub enum Demuxer {
    Mp4 { track: Box<mp4::Track>, next: usize },
    Mkv { m: Box<mkv::Matroska>, walker: Box<mkv::Walker> },
    /// `stream`: index into `avi.streams`; `next`: the next chunk; `lengths`: the chunks are already length-prefixed
    /// (avc1 with an avcC), else Annex B (start codes, turned into 4-octet lengths); `frame_ns`: one chunk;
    /// `delay_ns`: how long after its decoding time a picture shows (the stream's reordering).
    Avi { avi: Box<avi::Avi>, stream: usize, next: usize, lengths: bool, frame_ns: f64, delay_ns: f64 },
    /// `pending`: the first keyframe, read at open for its parameter sets.
    Mpeg { m: Box<mpeg::Mpeg>, v: Box<mpeg::VideoTrack>, pending: Option<mpeg::VideoAu> },
    Flv { f: Box<flv::Flv>, v: Box<flv::VideoTrack> },
    /// FFmpeg decoding the file into a pipe (`r` is not read): pictures uncompressed in Matroska.
    Ffmpeg(Box<crate::ffmpeg::VideoPipe>),
    /// An HLS address (`r` is not read): its segments read one after another on one time line.
    Hls(Box<crate::hls::Video>),
}

/// Matroska codec IDs of the video codecs played, as the files carry them.
pub fn mkv_codec(id: &str) -> Option<Codec> {
    match id {
        "V_MPEG4/ISO/AVC" => Some(Codec::H264),
        "V_MPEGH/ISO/HEVC" => Some(Codec::Hevc),
        "V_VP9" => Some(Codec::Vp9),
        "V_VP8" => Some(Codec::Vp8),
        "V_AV1" => Some(Codec::Av1),
        "V_MPEG2" | "V_MPEG1" => Some(Codec::Mpeg2),
        "V_MJPEG" => Some(Codec::Mjpeg),
        "V_PRORES" => Some(Codec::Prores),
        _ => None,
    }
}

pub fn mp4_codec(config: &[u8; 4]) -> Codec {
    match config {
        b"hvcC" => Codec::Hevc,
        b"vpcC" => Codec::Vp9,
        b"av1C" => Codec::Av1,
        &mp4::MPEG2 => Codec::Mpeg2,
        &mp4::MJPEG => Codec::Mjpeg,
        &mp4::PRORES => Codec::Prores,
        _ => Codec::H264,
    }
}

fn fourcc(k: &[u8; 4]) -> String {
    k.iter().map(|&c| if c.is_ascii_graphic() { c as char } else { '?' }).collect()
}

impl Demuxer {
    /// Opens the first video track of a file, MP4 or Matroska/WebM by its first octets.
    pub fn open<R: Read + Seek>(r: &mut R) -> Result<(Demuxer, Video)> {
        Self::open_choice(r, None)
    }

    /// As open, with the video track chosen by its number (MP4 track ID, Matroska TrackNumber; None: the first).
    pub fn open_choice<R: Read + Seek>(r: &mut R, choice: Option<u64>) -> Result<(Demuxer, Video)> {
        let mut magic = [0u8; 8];
        r.seek(SeekFrom::Start(0)).map_err(|e| format!("can't read the file: {e}"))?;
        let n = r.read(&mut magic).map_err(|e| format!("can't read the file: {e}"))?;
        if n >= 4 && u32::from_be_bytes(magic[..4].try_into().unwrap()) == mkv::id::EBML {
            return Self::open_mkv(r, choice);
        }
        if n >= 4 && &magic[..4] == b"RIFF" {
            return Self::open_avi(r, choice);
        }
        if flv::sniff(&magic[..n]) {
            return Self::open_flv(r, choice);
        }
        if !(n == 8 && &magic[4..8] == b"ftyp") && is_mpeg(r)? {
            return Self::open_mpeg(r, choice);
        }
        Self::from_movie(mp4::read(r)?, choice)
    }

    /// The video track `choice` (None: the first) of an MP4 movie read already (an HLS segment's, with its own clock).
    pub fn from_movie(movie: mp4::Movie, choice: Option<u64>) -> Result<(Demuxer, Video)> {
        let pick = match choice {
            Some(c) => movie.tracks.iter().find(|t| &t.handler == b"vide" && t.config.is_some() && !t.samples.is_empty() && t.id as u64 == c),
            None => movie.video_track(),
        };
        let Some(track) = pick.cloned() else {
            let what = movie.tracks.iter().filter(|t| &t.handler == b"vide").map(|t| fourcc(&t.codec)).collect::<Vec<_>>();
            return Err(if what.is_empty() { "no video track".into() } else { format!("no video track in a codec reelport plays ({} found)", what.join(", ")) });
        };
        let (kind, config) = track.config.clone().unwrap_or_default();
        let video = Video {
            codec: mp4_codec(&kind),
            tag: fourcc(&track.codec),
            config,
            width: track.width as u32,
            height: track.height as u32,
            frame: track.frame_seconds(),
            duration: track.duration_seconds(),
            matrix: track.colr.and_then(|c| u8::try_from(c.0).ok()).filter(|&m| m != 2),
            full_range: None,
            transfer: track.transfer,
            rotation: track.rotation,
            sar: track.pasp,
            container: "MP4",
            derive_pts: false,
            chunk: track.frame_seconds(),
        };
        Ok((Demuxer::Mp4 { track: Box::new(track), next: 0 }, video))
    }

    fn open_mpeg<R: Read + Seek>(r: &mut R, choice: Option<u64>) -> Result<(Demuxer, Video)> {
        let m = mpeg::read(r)?;
        let first = m.programs.first().map(|p| p.number);
        let video = |s: &&mpeg::Stream| s.es.kind() == mpeg::Kind::Video;
        let pick = match choice {
            Some(c) => m.streams.iter().position(|s| video(&s) && s.number() == c),
            None => m.streams.iter().position(|s| video(&s) && Some(s.program) == first).or_else(|| m.streams.iter().position(|s| video(&s))),
        };
        let Some(si) = pick else { return Err("no video track".into()) };
        let s = m.streams[si].clone();
        if let Some(why) = s.refusal() {
            return Err(why);
        }
        let codec = match s.es {
            mpeg::Es::Hevc => Codec::Hevc,
            mpeg::Es::Mpeg2Video => Codec::Mpeg2,
            _ => Codec::H264,
        };
        let mut v = mpeg::VideoTrack::open(&m, si);
        let first = v.next(r)?.ok_or("the video stream has no keyframe")?;
        let units = avi::annexb_units(&first.au.data);
        let (config, (width, height)) = match codec {
            Codec::Mpeg2 => {
                // the configuration is the first keyframe's sequence header and its extensions
                let seq = crate::mpeg2::sequence_in(&first.au.data).ok_or("the MPEG-2 stream's first keyframe has no sequence header")?;
                (first.au.data.clone(), (seq.width(), seq.height()))
            }
            Codec::H264 => {
                let of = |t: u8| units.iter().filter(|u| u.first().is_some_and(|b| b & 0x1F == t)).copied().collect::<Vec<&[u8]>>();
                let (sps, pps) = (of(7), of(8));
                let config = avi::make_avcc(&sps, &pps).ok_or("the H.264 stream's first keyframe has no sequence and picture parameter sets")?;
                let size = crate::h264::parse_sps(sps[0]).map(|p| {
                    let (_, _, w, h) = p.visible();
                    (w, h)
                });
                (config, size.unwrap_or((0, 0)))
            }
            _ => {
                let of = |t: u8| units.iter().filter(|u| u.first().is_some_and(|b| (b >> 1) & 0x3F == t)).copied().collect::<Vec<&[u8]>>();
                let (vps, sps, pps) = (of(32), of(33), of(34));
                let config = mpeg::make_hvcc(&vps, &sps, &pps).ok_or("the HEVC stream's first keyframe has no parameter sets")?;
                let size = crate::hevc::parse_sps(sps[0]).map(|p| {
                    let (l, r, t, b) = p.crop;
                    (p.width.saturating_sub(l + r), p.height.saturating_sub(t + b))
                });
                (config, size.unwrap_or((0, 0)))
            }
        };
        let frame = s.period as f64 / mpeg::TICKS as f64;
        let video = Video {
            codec,
            tag: format!("{} (stream type 0x{:02x})", s.es.name(), s.stream_type),
            config,
            width,
            height,
            frame,
            duration: m.seconds(&s),
            matrix: None,
            full_range: None,
            transfer: None,
            rotation: 0,
            sar: None,
            container: m.container(),
            derive_pts: true,
            chunk: frame,
        };
        Ok((Demuxer::Mpeg { m: Box::new(m), v: Box::new(v), pending: Some(first) }, video))
    }

    /// An MPEG-TS piece that goes on from the one before it (a live MPEG-TS cut by tslive.rs: a piece need not start
    /// on a keyframe): its first video stream read from its first picture on, the stream's settings those of `prev`.
    pub fn open_mpeg_after<R: Read + Seek>(r: &mut R, prev: &Video) -> Result<(Demuxer, Video)> {
        let m = mpeg::read(r)?;
        let first = m.programs.first().map(|p| p.number);
        let video = |s: &&mpeg::Stream| s.es.kind() == mpeg::Kind::Video;
        let si = m.streams.iter().position(|s| video(&s) && Some(s.program) == first).or_else(|| m.streams.iter().position(|s| video(&s))).ok_or("no video track")?;
        let mut v = mpeg::VideoTrack::open(&m, si);
        v.go_on();
        let mut info = prev.clone();
        info.container = m.container();
        Ok((Demuxer::Mpeg { m: Box::new(m), v: Box::new(v), pending: None }, info))
    }

    fn open_flv<R: Read + Seek>(r: &mut R, choice: Option<u64>) -> Result<(Demuxer, Video)> {
        let f = flv::read(r)?;
        if choice.is_some_and(|c| c != flv::VIDEO_ID) {
            return Err("no such video track".into());
        }
        let Some(vi) = f.video.as_ref() else { return Err("no video track".into()) };
        if let Some(why) = f.video_refusal() {
            return Err(why);
        }
        let codec = vi.codec.codec().ok_or("no video track in a codec reelport plays")?;
        let config = vi.config.clone().unwrap_or_default();
        // the size from the parameter sets, else as onMetaData gives it
        let from_sps = match codec {
            Codec::H264 => mp4::parse_avcc(&config).ok().and_then(|c| crate::h264::parse_sps(c.sps.first()?).ok()).map(|p| {
                let (_, _, w, h) = p.visible();
                (w, h)
            }),
            Codec::Hevc => crate::hevc::parse_hvcc(&config).ok().and_then(|c| {
                let sps = c.nals.iter().find(|n| n.first().is_some_and(|b| (b >> 1) & 0x3F == 33))?;
                let p = crate::hevc::parse_sps(sps).ok()?;
                let (l, r, t, b) = p.crop;
                Some((p.width.saturating_sub(l + r), p.height.saturating_sub(t + b)))
            }),
            _ => None,
        };
        let meta = (f.meta.width.unwrap_or(0.0).round() as u32, f.meta.height.unwrap_or(0.0).round() as u32);
        let (width, height) = from_sps.unwrap_or(meta);
        let frame = f.frame();
        let video = Video {
            codec,
            tag: vi.codec.tag(),
            config,
            width,
            height,
            frame,
            duration: f.duration(),
            matrix: None,
            full_range: None,
            transfer: None,
            rotation: 0,
            sar: None,
            container: "FLV",
            derive_pts: false,
            chunk: frame,
        };
        let v = flv::VideoTrack::open(&f);
        Ok((Demuxer::Flv { f: Box::new(f), v: Box::new(v) }, video))
    }

    fn open_mkv<R: Read + Seek>(r: &mut R, choice: Option<u64>) -> Result<(Demuxer, Video)> {
        let m = mkv::read(r)?;
        Self::from_mkv(r, m, choice)
    }

    /// The video track `choice` (None: the first) of Matroska headers read already (a DASH WebM segment's, read with
    /// mkv::read_live on its own clock).
    pub fn from_mkv<R: Read + Seek>(r: &mut R, m: mkv::Matroska, choice: Option<u64>) -> Result<(Demuxer, Video)> {
        let pick = match choice {
            Some(c) => m.tracks.iter().find(|t| t.kind == 1 && t.enabled && t.number == c),
            None => m.video_track(),
        };
        let t = pick.ok_or("no video track")?.clone();
        let codec = mkv_codec(&t.codec_id).ok_or_else(|| format!("no video track in a codec reelport plays ({} found)", t.codec_id))?;
        if t.encoded {
            return Err("the video track is compressed or encrypted inside the file (Matroska ContentEncoding is not supported)".into());
        }
        let v = t.video.clone().unwrap_or_default();
        // the player deinterlaces MPEG-2, Motion JPEG and ProRes itself
        if v.interlaced == 1 && !matches!(codec, Codec::Mpeg2 | Codec::Mjpeg | Codec::Prores) {
            return Err("interlaced video is not supported yet".into());
        }
        let mut walker = mkv::Walker::new(&m, t.number);
        // seconds per frame: DefaultDuration, or the commonest step between the first frames' times
        let frame = match t.default_duration {
            Some(ns) => ns as f64 / 1e9,
            None => {
                let mut times = Vec::new();
                let mut probe = walker.clone();
                while times.len() < 17 {
                    match probe.next(r, &m)? {
                        Some(f) => times.push(f.time),
                        None => break,
                    }
                }
                times.sort_unstable();
                let mut d: Vec<i64> = times.windows(2).map(|w| w[1] - w[0]).filter(|&d| d > 0).collect();
                d.sort_unstable();
                d.get(d.len() / 2).map_or(0.0, |&ns| ns as f64 / 1e9)
            }
        };
        let duration = m.duration.or_else(|| m.cues.last().map(|c| m.cue_ns(c) as f64 / 1e9 + frame)).unwrap_or(0.0);
        let video = Video {
            codec,
            tag: t.codec_id.clone(),
            config: t.private.clone(),
            width: v.width,
            height: v.height,
            frame,
            duration,
            matrix: v.matrix.filter(|&x| x != 2),
            transfer: v.transfer.filter(|&x| x != 2),
            full_range: match v.range {
                Some(1) => Some(false),
                Some(2) => Some(true),
                _ => None,
            },
            rotation: v.rotation,
            sar: v.sar(),
            container: if m.doc_type == "webm" { "WebM" } else { "Matroska" },
            derive_pts: false,
            chunk: frame,
        };
        walker.keys.clear();
        Ok((Demuxer::Mkv { m: Box::new(m), walker: Box::new(walker) }, video))
    }

    fn open_avi<R: Read + Seek>(r: &mut R, choice: Option<u64>) -> Result<(Demuxer, Video)> {
        let a = avi::read(r)?;
        let pick = match choice {
            Some(c) => a.video().position(|s| s.number as u64 == c),
            None => a.video().position(|s| !s.disabled()).or_else(|| a.video().position(|_| true)),
        };
        let Some(vi) = pick else { return Err("no video track".into()) };
        let s = a.video().nth(vi).unwrap();
        let stream = a.streams.iter().position(|x| x.number == s.number).unwrap();
        let code = s.compression();
        let mjpeg = avi::is_mjpeg(&code);
        if !avi::is_h264(&code) && !mjpeg {
            if let Some(name) = avi::mpeg4_part2(&code) {
                return Err(format!(
                    "{name} video (MPEG-4 Part 2, {}) is recognised but not decoded yet: its software decoder comes with milestone M12",
                    avi::fourcc(&code)
                ));
            }
            return Err(format!("no video track in a codec reelport plays ({} found)", avi::fourcc(&code)));
        }
        // seconds per chunk: the stream's time scale, else the main header's, else 25 a second; seconds per
        // picture: that times the step between the chunks holding pictures (empty chunks fill a finer scale)
        let unit = s
            .unit()
            .filter(|u| (1e-5..=10.0).contains(u))
            .or_else(|| Some(a.main.usec_per_frame as f64 / 1e6).filter(|u| (1e-5..=10.0).contains(u)))
            .unwrap_or(0.04);
        let frame = (unit * s.picture_units() as f64).min(10.0);
        // (`lengths`: the chunks are handed on as they are)
        let (config, lengths) = if mjpeg { (Vec::new(), true) } else { avi_avcc(r, s)? };
        let (width, height) = s.picture_size();
        let delay = avi_delay(&config, frame);
        let video = Video {
            codec: if mjpeg { Codec::Mjpeg } else { Codec::H264 },
            tag: avi::fourcc(&code),
            config,
            width,
            height,
            frame,
            duration: (s.start as f64 + s.chunks.len() as f64) * unit + delay,
            matrix: None,
            full_range: None,
            transfer: None,
            rotation: 0,
            sar: None,
            container: "AVI",
            derive_pts: !mjpeg,
            chunk: unit,
        };
        Ok((Demuxer::Avi { avi: Box::new(a), stream, next: 0, lengths, frame_ns: unit * 1e9, delay_ns: delay * 1e9 }, video))
    }

    /// Appends the next frame's data (in decoding order) to `buf`; None at the end of the track.
    pub fn next<R: Read + Seek>(&mut self, r: &mut R, buf: &mut Vec<u8>) -> Result<Option<Packet>> {
        match self {
            Demuxer::Mp4 { track, next } => {
                let Some(s) = track.samples.get(*next).copied() else { return Ok(None) };
                *next += 1;
                if buf.is_empty() {
                    mp4::read_sample(r, &s, buf)?;
                } else {
                    let mut tmp = Vec::new();
                    mp4::read_sample(r, &s, &mut tmp)?;
                    buf.extend_from_slice(&tmp);
                }
                Ok(Some(Packet { pts: (s.pts as i128 * 1_000_000_000 / track.timescale.max(1) as i128) as i64, key: s.key, exact: true }))
            }
            Demuxer::Mkv { m, walker } => Ok(walker.read(r, m, buf)?.map(|f| Packet { pts: f.time, key: f.key, exact: true })),
            Demuxer::Avi { avi, stream, next, lengths, frame_ns, delay_ns } => {
                let s = &avi.streams[*stream];
                let mut tmp = Vec::new();
                loop {
                    let Some(c) = s.chunks.get(*next).copied() else { return Ok(None) };
                    let at = *next;
                    *next += 1;
                    // an empty chunk is a frame left out (its time passes); a chunk too large, or whose header names
                    // another stream or size (an index entry pointing at the wrong chunk), is skipped
                    if c.size == 0 || c.size as usize > MAX_FRAME || c.offset < 8 {
                        continue;
                    }
                    tmp.resize(c.size as usize + 8, 0);
                    r.seek(SeekFrom::Start(c.offset - 8)).map_err(|e| format!("can't read the file: {e}"))?;
                    r.read_exact(&mut tmp).map_err(|e| format!("can't read the file: {e}"))?;
                    let id = [tmp[0], tmp[1], tmp[2], tmp[3]];
                    if avi::stream_of(&id) != Some(s.number) || u32::from_le_bytes(tmp[4..8].try_into().unwrap()) != c.size {
                        continue;
                    }
                    if *lengths {
                        buf.extend_from_slice(&tmp[8..]);
                    } else {
                        avi::annexb_to_lengths(&tmp[8..], buf);
                    }
                    let pts = ((s.start as f64 + at as f64) * *frame_ns + *delay_ns).round() as i64;
                    return Ok(Some(Packet { pts, key: c.key, exact: false }));
                }
            }
            Demuxer::Mpeg { v, pending, .. } => {
                let a = match pending.take() {
                    Some(a) => a,
                    None => match v.next(r)? {
                        Some(a) => a,
                        None => return Ok(None),
                    },
                };
                if v.stream.es == mpeg::Es::Mpeg2Video {
                    buf.extend_from_slice(&a.au.data);
                } else {
                    avi::annexb_to_lengths(&a.au.data, buf);
                }
                Ok(Some(Packet { pts: (a.pts as i128 * 1_000_000_000 / mpeg::TICKS as i128) as i64, key: a.au.key, exact: a.exact }))
            }
            Demuxer::Flv { v, .. } => Ok(v.next(r, buf)?.map(|x| Packet { pts: x.pts * 1_000_000, key: x.key, exact: true })),
            Demuxer::Ffmpeg(p) => p.next(buf),
            Demuxer::Hls(h) => h.next(buf),
        }
    }

    /// Positions the track so that the next frame is the keyframe at or before `seconds` (the first keyframe
    /// when there is none before); returns that keyframe's presentation time in seconds.
    /// An MPEG stream's seek index (a DVD title's time map: see mpeg::VideoTrack::index).
    pub fn set_index(&mut self, index: Vec<(i64, u64)>) {
        if let Demuxer::Mpeg { v, .. } = self {
            v.index = index;
        }
    }

    pub fn seek<R: Read + Seek>(&mut self, r: &mut R, seconds: f64) -> Result<f64> {
        match self {
            Demuxer::Mp4 { track, next } => {
                let key = track.keyframe_at_or_before(seconds).unwrap_or(0);
                *next = key;
                Ok(track.samples.get(key).map_or(0.0, |s| track.seconds(s.pts)))
            }
            Demuxer::Mkv { m, walker } => {
                let t = (seconds * 1e9) as i64;
                match walker.seek(r, m, t)? {
                    Some(ns) => Ok(ns as f64 / 1e9),
                    None => Err("the video track has no keyframe".into()),
                }
            }
            Demuxer::Avi { avi, stream, next, frame_ns, delay_ns, .. } => {
                let s = &avi.streams[*stream];
                let time = |k: usize| ((s.start as f64 + k as f64) * *frame_ns + *delay_ns) / 1e9;
                let key = |c: &avi::Chunk| c.key && c.size > 0;
                // the last keyframe at or before the time (a closed group's keyframe shows at its own decoding time),
                // else the first one
                let at = (0..s.chunks.len()).rev().find(|&k| key(&s.chunks[k]) && time(k) <= seconds + 1e-9).or_else(|| s.chunks.iter().position(key));
                let Some(k) = at else { return Err("the video track has no keyframe".into()) };
                *next = k;
                Ok(time(k))
            }
            Demuxer::Mpeg { v, pending, .. } => {
                *pending = None;
                match v.seek(r, (seconds * mpeg::TICKS as f64).round() as i64)? {
                    Some(t) => Ok(t as f64 / mpeg::TICKS as f64),
                    None => Err("the video track has no keyframe".into()),
                }
            }
            Demuxer::Flv { v, .. } => match v.seek(r, (seconds * 1000.0 + 1e-6).floor() as i64)? {
                Some(t) => Ok(t as f64 / 1000.0),
                None => Err("the video track has no keyframe".into()),
            },
            // FFmpeg starts again there: its first picture is the one for `seconds`, not a keyframe before it
            Demuxer::Ffmpeg(p) => p.seek(seconds),
            Demuxer::Hls(h) => h.seek(seconds),
        }
    }

    /// The playback check's control (flags::TEST_MPEG_DTS): an MPEG or FLV file's pictures timed by their
    /// decoding times (out of order where there are B-pictures, so pictures are dropped).
    pub fn test_decode_times(&mut self) {
        match self {
            Demuxer::Mpeg { v, .. } => v.decode_times = true,
            Demuxer::Flv { v, .. } => v.decode_times = true,
            _ => {}
        }
    }

    /// How seeking works in this file, for the decoder label.
    pub fn describe(&self) -> String {
        match self {
            Demuxer::Mp4 { track, .. } => format!("MP4, {} samples, {} keyframes", track.samples.len(), track.keys.len()),
            Demuxer::Mkv { m, walker } => {
                let cues = m.cues.iter().filter(|c| c.track == walker.track).count();
                if cues > 0 {
                    format!("{}, seeking by its {cues} cue points", if m.doc_type == "webm" { "WebM" } else { "Matroska" })
                } else {
                    format!("{} without cues: seeking scans the clusters from the nearest keyframe seen", if m.doc_type == "webm" { "WebM" } else { "Matroska" })
                }
            }
            Demuxer::Avi { avi, stream, .. } => {
                let s = &avi.streams[*stream];
                format!("{}, {} frames, {} keyframes", avi.describe(), s.chunks.len(), s.chunks.iter().filter(|c| c.key && c.size > 0).count())
            }
            Demuxer::Mpeg { m, .. } => {
                let note = m.note();
                let base = format!("{}, seeking by bisection on the time stamps (no index)", m.container());
                if note.is_empty() {
                    base
                } else {
                    format!("{base}; {note}")
                }
            }
            Demuxer::Flv { f, v } => {
                let base = match &f.index {
                    flv::Index::Keyframes(ix) if !v.index_failed => format!("FLV, seeking by its keyframes index ({} entries)", ix.len()),
                    flv::Index::Keyframes(_) => "FLV, seeking by bisection on the tag times (the keyframes index stopped matching the file)".into(),
                    _ => "FLV, seeking by bisection on the tag times (no keyframes index)".into(),
                };
                let note = f.note();
                if note.is_empty() {
                    base
                } else {
                    format!("{base}; {note}")
                }
            }
            Demuxer::Ffmpeg(p) => p.describe(),
            Demuxer::Hls(h) => h.describe(),
        }
    }

    /// An HLS reader stopped at a boundary (another variant or discontinuity run follows).
    pub fn hls_boundary(&self) -> bool {
        matches!(self, Demuxer::Hls(h) if h.at_boundary())
    }

    /// An RTSP camera (read through the HLS reader).
    pub fn rtsp(&self) -> bool {
        matches!(self, Demuxer::Hls(h) if h.is_rtsp())
    }

    /// Whether playing may start: a live stream has its start cushion in hand (every other stream always may).
    pub fn cushioned(&self) -> bool {
        !matches!(self, Demuxer::Hls(h) if !h.cushioned())
    }

    /// A live stream that may lose data on the way (RTSP, live MPEG-TS): pictures with parts lost are concealed and
    /// shown (the nearest picture shows through where data is missing), not waited past to the next keyframe.
    pub fn lossy(&self) -> bool {
        matches!(self, Demuxer::Hls(h) if h.is_lossy())
    }

    /// The picture read last lost data on the way (MPEG-TS: mpeg::VideoTrack::last_damaged; through HLS, its segment's).
    pub fn last_damaged(&self) -> bool {
        match self {
            Demuxer::Mpeg { v, .. } => v.last_damaged,
            Demuxer::Hls(h) => h.last_damaged(),
            _ => false,
        }
    }

    /// MPEG-TS read as a stream that loses data (mpeg::VideoTrack::conceal): set for each live segment, and by tests
    /// on a file.
    pub fn set_conceal(&mut self, on: bool) {
        if let Demuxer::Mpeg { v, .. } = self {
            v.conceal = on;
        }
    }

    /// Whether a seek to `t` lands in another HLS discontinuity run or DASH Period than the one read now.
    pub fn hls_other_run(&self, t: f64) -> bool {
        matches!(self, Demuxer::Hls(h) if h.other_run_at(t))
    }

    /// The length now: an HLS live window's end grows; None for the rest (the track's length holds).
    pub fn live_duration(&self) -> Option<f64> {
        match self {
            Demuxer::Hls(h) => h.live_window().map(|w| w.1),
            _ => None,
        }
    }
}

/// Whether the file is an MPEG transport stream or program stream (by its first `SNIFF` octets).
pub fn is_mpeg<R: Read + Seek>(r: &mut R) -> Result<bool> {
    let mut head = vec![0u8; SNIFF];
    r.seek(SeekFrom::Start(0)).map_err(|e| format!("can't read the file: {e}"))?;
    let mut n = 0;
    while n < head.len() {
        match r.read(&mut head[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("can't read the file: {e}")),
        }
    }
    head.truncate(n);
    r.seek(SeekFrom::Start(0)).map_err(|e| format!("can't read the file: {e}"))?;
    Ok(mpeg::sniff(&head))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mkv::tests as mt;
    use crate::mkv::id;
    use std::io::Cursor;

    /// The Matroska test file with its video codec ID ("V_TEST") replaced by one of the same length.
    fn mkv_as(codec: &[u8; 6], cues: bool) -> Vec<u8> {
        let mut d = mt::file(3, cues, false);
        let at = d.windows(6).position(|w| w == b"V_TEST").unwrap();
        d[at..at + 6].copy_from_slice(codec);
        d
    }

    #[test]
    fn a_matroska_video_track_opens_reads_and_seeks() {
        for cues in [true, false] {
            let d = mkv_as(b"V_AV1\0", cues);
            let mut r = Cursor::new(&d);
            let (mut dm, v) = Demuxer::open(&mut r).unwrap();
            assert_eq!((v.codec, v.tag.as_str(), v.config.as_slice(), v.width, v.height), (Codec::Av1, "V_AV1", &[9u8, 8, 7][..], 64, 48));
            assert!((v.frame - 0.04).abs() < 1e-9 && (v.duration - 0.6).abs() < 1e-9);
            let mut buf = Vec::new();
            let p = dm.next(&mut r, &mut buf).unwrap().unwrap();
            assert_eq!((p.pts, p.key, buf.as_slice()), (0, true, &[0u8, 0, 0xAA][..]));
            assert_eq!(dm.seek(&mut r, 0.45).unwrap(), 0.4);
            buf.clear();
            let p = dm.next(&mut r, &mut buf).unwrap().unwrap();
            assert_eq!((p.pts, p.key, buf.as_slice()), (400_000_000, true, &[2u8, 0, 0xAA][..]));
            let mut n = 1;
            while dm.next(&mut r, &mut buf).unwrap().is_some() {
                n += 1;
            }
            assert_eq!(n, 5, "cues {cues}");
            assert!(dm.describe().contains(if cues { "cue points" } else { "without cues" }));
        }
    }

    #[test]
    fn unknown_codecs_and_encoded_tracks_are_named() {
        let e = Demuxer::open(&mut Cursor::new(mt::file(1, false, false))).err().unwrap();
        assert!(e.contains("V_TEST"), "{e}");
        assert_eq!(mkv_codec("V_MPEGH/ISO/HEVC"), Some(Codec::Hevc));
        assert_eq!(mkv_codec("V_VP9"), Some(Codec::Vp9));
        assert!(Demuxer::open(&mut Cursor::new(b"not a video file at all".to_vec())).is_err());
        let _ = id::CONTENT_ENCODINGS;
    }

    /// A fixture's video packets (presentation times in ns, keyframe flags), its length, and where seeks to 0, 0.45
    /// and 0.9 s land.
    fn packets(name: &str) -> (Vec<(i64, bool)>, f64, Vec<f64>) {
        let d = std::fs::read(format!("{}/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap();
        let mut r = Cursor::new(&d);
        let (mut dm, v) = Demuxer::open(&mut r).unwrap();
        let (mut out, mut buf) = (Vec::new(), Vec::new());
        while let Some(p) = dm.next(&mut r, &mut buf).unwrap() {
            buf.clear();
            out.push((p.pts, p.key));
        }
        let seeks = [0.0, 0.45, 0.9].iter().map(|&t| dm.seek(&mut r, t).unwrap()).collect();
        (out, v.duration, seeks)
    }

    /// o64-100.mp4, .mkv, .flv: b64.mp4's frames copied by FFmpeg with -output_ts_offset 100 (ffprobe start_time
    /// 100; work/fixturegen/make-offset.py). Their pictures' times, seek landings and length are counted from the
    /// file's start: the same as the b64 file in that container (the controls, which start at 0), the first picture
    /// where ffprobe puts it (its first frame's time minus the start time: 0, and for b64.flv, whose sound starts the
    /// file at 46 ms, 21 ms).
    #[test]
    fn a_files_times_count_from_its_start_in_mp4_matroska_and_flv() {
        for (plain, offset, first_ms) in [("b64.mp4", "o64-100.mp4", 0), ("b64.mkv", "o64-100.mkv", 0), ("b64.flv", "o64-100.flv", 21)] {
            let (a, da, sa) = packets(plain);
            let (b, db, sb) = packets(offset);
            let first = |v: &[(i64, bool)]| v.iter().map(|p| p.0).min().unwrap();
            assert_eq!((first(&a), first(&b)), (first_ms * 1_000_000, 0), "{plain} {offset}");
            // the same pictures in the same order, each the same time after the first
            let rel = |v: &[(i64, bool)]| v.iter().map(|&(t, k)| (t - first(v), k)).collect::<Vec<_>>();
            assert_eq!(rel(&a), rel(&b), "{plain} {offset}");
            assert!(b.iter().all(|p| p.0 < 2_000_000_000), "{offset}: {:?}", &b[..3]);
            assert!((da - db).abs() < 0.07, "{plain} {da} {offset} {db}");
            let shift = first_ms as f64 / 1000.0;
            for (x, y) in sa.iter().zip(&sb) {
                assert!((x - shift - y).abs() < 1e-6, "{plain} {sa:?} {offset} {sb:?}");
            }
        }
    }

    /// AVI gives decoding times only: b64.avi (b64.mp4's frames copied into AVI by FFmpeg; x264's SPS says it
    /// reorders 2 pictures) shows its first picture 2 frames after its chunk, where ffprobe puts it (0.066667 s);
    /// the last picture, the length and the seek landings move with it. Control: k64-h264.avi, without B-frames,
    /// shows its first picture at its chunk's time (ffprobe 0.000000).
    #[test]
    fn avi_pictures_show_as_late_as_the_stream_reorders() {
        let (b, db, sb) = packets("b64.avi");
        assert_eq!(b[0], (66_666_667, true));
        assert!((db - (1.0 + 2.0 / 30.0)).abs() < 1e-6, "{db}");
        assert!((sb[0] - 2.0 / 30.0).abs() < 1e-9, "{sb:?}");
        let (k, _, _) = packets("k64-h264.avi");
        assert_eq!(k[0].0, 0);
        let f = std::fs::read(format!("{}/fixtures/k64-h264.avi", env!("CARGO_MANIFEST_DIR"))).unwrap();
        let (_, v) = Demuxer::open(&mut Cursor::new(&f)).unwrap();
        assert_eq!(avi_delay(&v.config, v.frame), 0.0);
    }
}
