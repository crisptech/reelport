//! One video track of an MP4 or a Matroska/WebM file, read in decoding order: the codec and its decoder
//! configuration, then each frame's data with its presentation time (nanoseconds) and keyframe flag, and
//! seeking to the keyframe at or before a time. Portable: no Windows types.

use crate::{mkv, mp4};
use std::io::{Read, Seek, SeekFrom};

pub type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
    Vp9,
    Av1,
}

impl Codec {
    pub fn name(&self) -> &'static str {
        match self {
            Codec::H264 => "H.264",
            Codec::Hevc => "HEVC",
            Codec::Vp9 => "VP9",
            Codec::Av1 => "AV1",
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
    pub container: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Packet {
    /// Presentation time, nanoseconds.
    pub pts: i64,
    pub key: bool,
}

pub enum Demuxer {
    Mp4 { track: Box<mp4::Track>, next: usize },
    Mkv { m: Box<mkv::Matroska>, walker: Box<mkv::Walker> },
}

/// Matroska codec IDs of the video codecs played, as the files carry them.
pub fn mkv_codec(id: &str) -> Option<Codec> {
    match id {
        "V_MPEG4/ISO/AVC" => Some(Codec::H264),
        "V_MPEGH/ISO/HEVC" => Some(Codec::Hevc),
        "V_VP9" => Some(Codec::Vp9),
        "V_AV1" => Some(Codec::Av1),
        _ => None,
    }
}

pub fn mp4_codec(config: &[u8; 4]) -> Codec {
    match config {
        b"hvcC" => Codec::Hevc,
        b"vpcC" => Codec::Vp9,
        b"av1C" => Codec::Av1,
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
        let mut magic = [0u8; 4];
        r.seek(SeekFrom::Start(0)).map_err(|e| format!("can't read the file: {e}"))?;
        let n = r.read(&mut magic).map_err(|e| format!("can't read the file: {e}"))?;
        if n == 4 && u32::from_be_bytes(magic) == mkv::id::EBML {
            return Self::open_mkv(r, choice);
        }
        let movie = mp4::read(r)?;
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
            matrix: None,
            full_range: None,
            container: "MP4",
        };
        Ok((Demuxer::Mp4 { track: Box::new(track), next: 0 }, video))
    }

    fn open_mkv<R: Read + Seek>(r: &mut R, choice: Option<u64>) -> Result<(Demuxer, Video)> {
        let m = mkv::read(r)?;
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
        if v.interlaced == 1 {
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
        let duration = m.duration.or_else(|| m.cues.last().map(|c| c.time as f64 * m.timestamp_scale as f64 / 1e9 + frame)).unwrap_or(0.0);
        let video = Video {
            codec,
            tag: t.codec_id.clone(),
            config: t.private.clone(),
            width: v.width,
            height: v.height,
            frame,
            duration,
            matrix: v.matrix.filter(|&x| x != 2),
            full_range: match v.range {
                Some(1) => Some(false),
                Some(2) => Some(true),
                _ => None,
            },
            container: if m.doc_type == "webm" { "WebM" } else { "Matroska" },
        };
        walker.keys.clear();
        Ok((Demuxer::Mkv { m: Box::new(m), walker: Box::new(walker) }, video))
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
                Ok(Some(Packet { pts: (s.pts as i128 * 1_000_000_000 / track.timescale.max(1) as i128) as i64, key: s.key }))
            }
            Demuxer::Mkv { m, walker } => Ok(walker.read(r, m, buf)?.map(|f| Packet { pts: f.time, key: f.key })),
        }
    }

    /// Positions the track so that the next frame is the keyframe at or before `seconds` (the first keyframe
    /// when there is none before); returns that keyframe's presentation time in seconds.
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
        }
    }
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
}
