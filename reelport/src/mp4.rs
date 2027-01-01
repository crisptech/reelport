//! ISO base media file format (ISO/IEC 14496-12, "MP4") reader, as far as playing a file needs: the movie's
//! tracks, their sample tables (stsd, stts, ctts, stsc, stsz/stz2, stco/co64, stss), edit lists and timescales,
//! and in a fragmented file (mvex in the movie box: CMAF, HLS and DASH segments) the movie fragments (moof: tfhd,
//! tfdt, trun, with the trex defaults). Gives each track's samples with decoding and presentation times, keyframe
//! flags and byte ranges, and finds the keyframe at or before a time.
//!
//! Portable: no Windows types. Everything read from the file is bounds-checked, and no count read from the
//! file sizes an allocation unless the bytes that back it are there: a damaged or hostile file gives an
//! error, never a panic or a huge allocation.

use std::io::{Read, Seek, SeekFrom};

pub type Result<T> = std::result::Result<T, String>;

/// The largest moov box read into memory.
const MAX_MOOV: u64 = 256 << 20;
/// The most samples one track may have (about 4.6 hours at 60 frames a second).
const MAX_SAMPLES: u64 = 1 << 20;
/// Box nesting deeper than this is refused.
const MAX_DEPTH: u32 = 16;
/// The largest movie fragment box (moof) read into memory.
const MAX_MOOF: u64 = 16 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sample {
    /// Byte offset in the file.
    pub offset: u64,
    pub size: u32,
    /// Decoding time, track timescale.
    pub dts: i64,
    /// Presentation time after the edit list, track timescale (may be negative before the edit's start).
    pub pts: i64,
    /// A sync sample (stss), where decoding can start.
    pub key: bool,
}

/// The avcC box (AVCDecoderConfigurationRecord, ISO/IEC 14496-15).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AvcConfig {
    pub profile: u8,
    pub compatibility: u8,
    pub level: u8,
    /// Bytes in each NAL unit's length prefix (1, 2 or 4).
    pub length_size: u8,
    pub sps: Vec<Vec<u8>>,
    pub pps: Vec<Vec<u8>>,
}

#[derive(Clone, Debug, Default)]
pub struct Track {
    pub id: u32,
    /// The handler type: `vide`, `soun`, ...
    pub handler: [u8; 4],
    /// The first sample entry's format: `avc1`, `avc3`, `mp4a`, ...
    pub codec: [u8; 4],
    pub timescale: u32,
    /// From the sample entry (video only, any codec): the stored size and the depth (24, 32, 16, ...).
    pub width: u16,
    pub height: u16,
    pub depth: u16,
    /// The video sample entry's colour box (14496-12 12.1.5 'nclx', QuickTime 'nclc'): matrix coefficients and,
    /// for nclx, the full-range flag. None without one (or for an ICC profile).
    pub colr: Option<(u16, Option<bool>)>,
    /// The transfer characteristics its colour boxes name (colr's nclx or nclc, VP9's vpcC); None for none.
    pub transfer: Option<u8>,
    /// The video sample entry's pixel aspect ratio box (pasp: hSpacing : vSpacing), None without one.
    pub pasp: Option<crate::shape::Sar>,
    pub avc: Option<AvcConfig>,
    /// The decoder configuration box of a video sample entry (avcC, hvcC, vpcC or av1C) or a sound sample
    /// entry (dfLa, dOps) and its contents.
    pub config: Option<([u8; 4], Vec<u8>)>,
    /// From a sound sample entry: channels, bits per sample and the sample rate (its integer part).
    pub channels: u16,
    pub sample_bits: u16,
    pub sample_rate: u32,
    pub samples: Vec<Sample>,
    /// Indexes into `samples` of the sync samples, ascending.
    pub keys: Vec<u32>,
    /// Indexes into `samples` in presentation order.
    pub display_order: Vec<u32>,
    /// Where the first real edit of the edit list ends (presentation time, track timescale): sound after it is
    /// not played (the encoder's padding at the end of an Opus or FLAC track).
    pub edit_end: Option<i64>,
    /// The end of the last sample (its decoding time plus its duration) on the presentation time line: the
    /// implicit end of a track whose edit has no duration (14496-12 8.6.6; Opus in ISOBMFF 4.4: the last
    /// sample's duration counts only the valid samples).
    pub media_end: i64,
    /// The roll distance of the track's 'roll' sample group (AudioRollRecoveryEntry, as a positive number of
    /// samples): how many samples before a seek target decoding starts. 0 without one.
    pub roll: u32,
    /// The media header's language (ISO 639-2/T, three letters; empty when unset) and the track's name
    /// (udta/name, as QuickTime and FFmpeg write it; empty without one).
    pub language: String,
    pub name: String,
    /// The tracks this one's tref/chap points to: the chapter titles' text track.
    pub chapter_refs: Vec<u32>,
    /// How far the track header's matrix turns the picture for showing, in degrees counter-clockwise (0, 90,
    /// 180 or -90, as FFmpeg's display matrix reports it), 0 for any other matrix.
    pub rotation: i32,
    /// Where the track's presentation starts (track timescale): its earliest sample's presentation time, and with
    /// an edit list not before the edit.
    pub start: i64,
    /// The edit list as read (track timescale): where the media starts, how late the track starts (empty edits),
    /// whether there is one. Fragments' samples are timed with it as the sample tables' are.
    pub(crate) edit: Edit,
    /// A fragmented track: the trex defaults (sample duration, size, flags) and the decoding time the next
    /// fragment goes on from when it has no tfdt.
    pub(crate) trex: Option<(u32, u32, u32)>,
    pub(crate) next_dts: i64,
}

/// The quarter turn of a track header's matrix (14496-12 8.3.2: a, b, c, d in 16.16 fixed point; a picture
/// point (x, y) is shown at (a x + c y, b x + d y)): counter-clockwise degrees (0, 90, 180, -90), or 0 when it
/// is no quarter turn. FFmpeg writes (0, -1, 1, 0) for 90 (checked on a file it made with -display_rotation).
pub fn matrix_rotation(a: i32, b: i32, c: i32, d: i32) -> i32 {
    let one = 1 << 16;
    match (a, b, c, d) {
        (x, 0, 0, y) if x == -one && y == -one => 180,
        (0, x, y, 0) if x == one && y == -one => -90,
        (0, x, y, 0) if x == -one && y == one => 90,
        _ => 0,
    }
}

/// A counter-clockwise turn in degrees as a quarter turn in (-180, 180] (0 for one that is not a quarter turn).
pub fn quarter_turn(degrees: f64) -> i32 {
    if !degrees.is_finite() {
        return 0;
    }
    let q = degrees / 90.0;
    if (q - q.round()).abs() > 1e-3 {
        return 0;
    }
    match (q.round() as i64).rem_euclid(4) {
        1 => 90,
        2 => 180,
        3 => -90,
        _ => 0,
    }
}

#[derive(Clone, Debug, Default)]
pub struct Movie {
    pub timescale: u32,
    pub tracks: Vec<Track>,
    /// The movie header's duration, seconds (0 when unset).
    pub duration: f64,
    /// The iTunes-style metadata list (moov/udta/meta/ilst): text items under common names (TITLE, ARTIST,
    /// ...), others under their four characters.
    pub tags: Vec<(String, String)>,
    /// Chapters: from the chapter text track (tref/chap, QuickTime) when there is one, otherwise from the
    /// Nero chpl box in moov/udta. Ends are the next chapter's start, the last one's the movie's end.
    pub chapters: Vec<crate::media::Chapter>,
    /// Where the movie starts on its own clock, seconds: the earliest presentation time of its video and sound
    /// tracks (what ffprobe calls the start time). Every time in the movie (samples, lengths, chapters) is
    /// counted from it once read, so the first sound or picture is at 0 or just after.
    pub start: f64,
    /// A fragmented file (mvex): the samples come from its movie fragments.
    pub fragmented: bool,
    /// A fragmented file cut off in a movie fragment (a recording stopped by a crash or a power cut): read up to
    /// the last whole fragment; the octets from here on are left out.
    pub cut_at: Option<u64>,
}

impl Track {
    pub fn is_mjpeg(&self) -> bool {
        self.config.as_ref().is_some_and(|c| c.0 == MJPEG)
    }

    pub fn seconds(&self, t: i64) -> f64 {
        t as f64 / self.timescale.max(1) as f64
    }

    pub fn to_units(&self, seconds: f64) -> i64 {
        (seconds * self.timescale as f64).round() as i64
    }

    /// The decode-order index of the keyframe to start from to show time `seconds`: the last sync sample
    /// whose presentation time is at or before it (the first sync sample when there is none).
    pub fn keyframe_at_or_before(&self, seconds: f64) -> Option<usize> {
        let t = self.to_units(seconds);
        let mut best: Option<usize> = None;
        for &k in &self.keys {
            let k = k as usize;
            if self.samples[k].pts <= t && best.is_none_or(|b| self.samples[k].pts >= self.samples[b].pts) {
                best = Some(k);
            }
        }
        best.or_else(|| self.keys.first().map(|&k| k as usize))
    }

    /// Length of one frame in seconds (the most common sample duration; 0 when unknown).
    pub fn frame_seconds(&self) -> f64 {
        if self.samples.len() < 2 {
            return 0.0;
        }
        let mut d: Vec<i64> = self.samples.windows(2).map(|w| w[1].dts - w[0].dts).take(64).collect();
        d.sort_unstable();
        self.seconds(d[d.len() / 2])
    }

    /// Presentation time of the end of the last sample, in seconds.
    pub fn duration_seconds(&self) -> f64 {
        let end = self.display_order.last().map(|&i| self.samples[i as usize].pts).unwrap_or(0);
        self.seconds(end) + self.frame_seconds()
    }
}

impl Movie {
    /// The first video track whose samples are H.264 (avc1 or avc3 with an avcC box).
    pub fn h264_track(&self) -> Option<&Track> {
        self.tracks.iter().find(|t| &t.handler == b"vide" && t.avc.is_some() && !t.samples.is_empty())
    }

    /// The first video track whose sample entry is one reelport knows; one of JPEG pictures only when there is no other (it
    /// is a movie's poster or its chapters' pictures more often than the movie).
    pub fn video_track(&self) -> Option<&Track> {
        let mut known = self.tracks.iter().filter(|t| &t.handler == b"vide" && t.config.is_some() && !t.samples.is_empty() && !self.is_chapters(t));
        let first = known.next()?;
        Some(if first.is_mjpeg() { known.find(|t| !t.is_mjpeg()).unwrap_or(first) } else { first })
    }

    /// Whether a track holds another's chapters (tref/chap points to it): their titles, or a picture of each.
    pub fn is_chapters(&self, t: &Track) -> bool {
        self.tracks.iter().any(|o| o.chapter_refs.contains(&t.id))
    }

    /// The first sound track whose sample entry is one reelport decodes (FLAC).
    pub fn sound_track(&self) -> Option<&Track> {
        self.tracks.iter().find(|t| &t.handler == b"soun" && t.config.is_some() && !t.samples.is_empty())
    }

    /// The movie's start (the earliest presentation start of its video and sound tracks) as a time in one of their
    /// timescales: (time, timescale). None without such a track.
    fn earliest(&self) -> Option<(i64, u32)> {
        let mut best: Option<(i64, u32)> = None;
        for t in self.tracks.iter().filter(|t| matches!(&t.handler, b"vide" | b"soun") && !t.samples.is_empty()) {
            let earlier = best.is_none_or(|(b, s)| (t.start as i128) * (s as i128) < (b as i128) * (t.timescale as i128));
            if earlier {
                best = Some((t.start, t.timescale.max(1)));
            }
        }
        best
    }

    /// Counts every time in the movie from its start (`earliest`): each track's samples (decoding and presentation
    /// times), ends and start move back by it in their own timescale (to the nearest unit), the length and the
    /// chapters too. Done once, by `read`: everything that reads an MP4 file shares it.
    fn count_from_start(&mut self) {
        let Some((at, scale)) = self.earliest() else { return };
        if at == 0 {
            return;
        }
        for t in &mut self.tracks {
            // at / scale seconds in this track's units, rounded to the nearest
            let num = 2 * at as i128 * t.timescale.max(1) as i128 + scale as i128;
            let k = num.div_euclid(2 * scale as i128) as i64;
            for s in &mut t.samples {
                s.pts -= k;
                s.dts -= k;
            }
            t.start -= k;
            t.media_end -= k;
            t.edit_end = t.edit_end.map(|e| e - k);
        }
        self.start = at as f64 / scale as f64;
        if self.duration > 0.0 {
            self.duration = (self.duration - self.start).max(0.0);
        }
        self.chapters = crate::media::Chapter::count_from(std::mem::take(&mut self.chapters), self.start);
    }
}

// ---- reading the file ----------------------------------------------------------------------------------------
/// Reads the movie box of a file (it may come before or after the media data) and builds the sample tables.
/// What a file that is no MP4 (nor any other kind reelport reads) is told: the MP4 reader is the last one tried.
pub const NOT_KNOWN: &str = "reelport doesn't know this kind of file";

/// Whether four octets can be an ISO BMFF box type (letters, digits, spaces and the like; QuickTime's (c) sign).
pub fn box_type_like(t: &[u8]) -> bool {
    t.len() == 4 && t.iter().all(|&b| b.is_ascii_graphic() || b == b' ' || b == 0xA9)
}

pub fn read<R: Read + Seek>(r: &mut R) -> Result<Movie> {
    let mut movie = read_raw(r)?;
    movie.count_from_start();
    Ok(movie)
}

/// As `read`, with every time as the file gives it (not counted from the movie's start): an HLS or DASH segment's
/// samples on the stream's own clock (its tfdt), `start` 0.
pub fn read_raw<R: Read + Seek>(r: &mut R) -> Result<Movie> {
    let len = r.seek(SeekFrom::End(0)).map_err(|e| format!("can't read the file: {e}"))?;
    let mut pos = 0u64;
    let mut seen_ftyp = false;
    let mut fragmented: Option<Movie> = None;
    while pos < len {
        let mut head = [0u8; 16];
        let n = read_at(r, pos, &mut head)?;
        if n < 8 {
            if let Some(movie) = fragmented.as_mut() {
                movie.cut_at = Some(pos);
            }
            break;
        }
        if pos == 0 && !box_type_like(&head[4..8]) {
            // not an MP4 file (its first box would have a type there): DV, ASF and the like
            return Err(NOT_KNOWN.into());
        }
        let size32 = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as u64;
        let kind = [head[4], head[5], head[6], head[7]];
        let (size, header) = match size32 {
            0 => (len - pos, 8),
            1 if n >= 16 => (u64::from_be_bytes(head[8..16].try_into().unwrap()), 16),
            1 => return Err("damaged file: a box's 64-bit size is cut off".into()),
            s => (s, 8),
        };
        if size < header || size > len - pos {
            if let Some(movie) = fragmented.as_mut().filter(|m| m.tracks.iter().any(|t| !t.samples.is_empty())) {
                // the end of a fragmented file cut off: what came before plays
                movie.cut_at = Some(pos);
                break;
            }
            return Err(format!("damaged file: box {} at {pos} claims {size} bytes, {} are left", fourcc(&kind), len - pos));
        }
        match &kind {
            b"ftyp" => seen_ftyp = true,
            b"moov" if fragmented.is_none() => {
                let body = size - header;
                if body > MAX_MOOV {
                    return Err(format!("the movie box is {body} bytes, more than {MAX_MOOV} are not read"));
                }
                let mut moov = vec![0u8; body as usize];
                if read_at(r, pos + header, &mut moov)? != moov.len() {
                    return Err("damaged file: the movie box is cut off".into());
                }
                let mut movie = parse_moov(&moov, len)?;
                if movie.fragmented {
                    // the samples are in the movie fragments that follow
                    fragmented = Some(movie);
                } else {
                    // titles from the chapter text track; a damaged one leaves the chpl chapters (or none)
                    if let Some(ch) = text_chapters(r, &movie) {
                        movie.chapters = ch;
                    }
                    return Ok(movie);
                }
            }
            b"moof" => {
                let Some(movie) = fragmented.as_mut() else { return Err("damaged file: a movie fragment before the movie box".into()) };
                let body = size - header;
                if body > MAX_MOOF {
                    return Err(format!("a movie fragment box is {body} bytes, more than {MAX_MOOF} are not read"));
                }
                let mut moof = vec![0u8; body as usize];
                if read_at(r, pos + header, &mut moof)? != moof.len() {
                    return Err("damaged file: a movie fragment box is cut off".into());
                }
                // a fragment whose media data the file's end cuts off is left out whole (a recording stopped by a
                // crash), once an earlier fragment gave samples
                let had: Vec<(usize, i64)> = movie.tracks.iter().map(|t| (t.samples.len(), t.next_dts)).collect();
                if let Err(e) = parse_moof(&moof, pos, movie, len) {
                    if !(e.starts_with(CUT_OFF) && had.iter().any(|&(n, _)| n > 0)) {
                        return Err(e);
                    }
                    for (t, &(n, dts)) in movie.tracks.iter_mut().zip(&had) {
                        t.samples.truncate(n);
                        t.next_dts = dts;
                    }
                    movie.cut_at = Some(pos);
                    break;
                }
            }
            _ => {}
        }
        if !seen_ftyp && pos == 0 && !matches!(&kind, b"ftyp" | b"free" | b"skip" | b"mdat" | b"wide" | b"pnot") {
            return Err("not an MP4 file (no ftyp box)".into());
        }
        pos += size;
    }
    match fragmented {
        Some(mut movie) => {
            for t in &mut movie.tracks {
                finish_fragmented(t)?;
            }
            if movie.cut_at.is_some() {
                // the header's length was written for the whole file: the samples left say how long it is now
                movie.duration = 0.0;
            }
            Ok(movie)
        }
        None => Err("not a playable MP4 file (no movie box)".into()),
    }
}

/// The samples of one movie fragment (moof at file offset `moof_pos`): each track fragment's runs appended to its
/// track, timed from its tfdt (else on from the last fragment), with the tfhd and trex defaults (14496-12 8.8).
fn parse_moof(moof: &[u8], moof_pos: u64, movie: &mut Movie, file_len: u64) -> Result<()> {
    check_tree(moof, 0)?;
    let mut c = Cur::new(moof);
    while let Some((k, traf)) = c.child()? {
        if &k != b"traf" {
            continue;
        }
        let mut h = Cur::new(need(traf, b"tfhd", "a track fragment")?);
        let (_, flags) = h.full()?;
        let id = h.u32()?;
        let Some(t) = movie.tracks.iter_mut().find(|t| t.id == id) else { continue };
        let (trex_dur, trex_size, trex_flags) = t.trex.unwrap_or((0, 0, 0));
        // without a base offset the data is counted from the moof (default-base-is-moof, or the first fragment)
        let base = if flags & 0x1 != 0 { h.u64()? } else { moof_pos };
        if flags & 0x2 != 0 {
            h.skip(4)?; // the sample description index: one sample entry is read
        }
        let def_dur = if flags & 0x8 != 0 { h.u32()? } else { trex_dur };
        let def_size = if flags & 0x10 != 0 { h.u32()? } else { trex_size };
        let def_flags = if flags & 0x20 != 0 { h.u32()? } else { trex_flags };
        if let Some(tfdt) = first(traf, b"tfdt")? {
            let mut d = Cur::new(tfdt);
            let (v, _) = d.full()?;
            let at = if v == 1 { d.u64()? } else { d.u32()? as u64 };
            t.next_dts = at.min(i64::MAX as u64 / 4) as i64;
        }
        let mut end = base;
        for trun in children(traf, b"trun")? {
            let mut r = Cur::new(trun);
            let (v, fl) = r.full()?;
            let n = r.u32()? as u64;
            let data_offset = if fl & 0x1 != 0 { Some(r.u32()? as i32 as i64) } else { None };
            let first_flags = if fl & 0x4 != 0 { Some(r.u32()?) } else { None };
            let per = 4 * (fl & 0xF00).count_ones() as u64;
            if n.saturating_mul(per) > r.left() as u64 || t.samples.len() as u64 + n > MAX_SAMPLES {
                return Err("damaged file: a track run is shorter than its sample count".into());
            }
            let mut off = match data_offset {
                Some(d) => (base as i64).checked_add(d).filter(|&o| o >= 0).ok_or("damaged file: a track run's data offset is before the file")? as u64,
                None => end,
            };
            for i in 0..n {
                let dur = if fl & 0x100 != 0 { r.u32()? } else { def_dur };
                let size = if fl & 0x200 != 0 { r.u32()? } else { def_size };
                let sflags = if fl & 0x400 != 0 { r.u32()? } else if i == 0 { first_flags.unwrap_or(def_flags) } else { def_flags };
                // signed in version 1; version 0 read as signed too (as ctts is)
                let cts = if fl & 0x800 != 0 { r.u32()? as i32 as i64 } else { 0 };
                let _ = v;
                let stop = off.checked_add(size as u64).ok_or("damaged file: a sample offset overflows")?;
                if stop > file_len {
                    return Err(format!("{CUT_OFF}: sample {} lies past the end of the file", t.samples.len() + 1));
                }
                let dts = t.next_dts;
                t.next_dts = dts.saturating_add(dur as i64);
                // sample_is_non_sync_sample (bit 16): set on every picture but the keyframes
                let key = sflags & 0x1_0000 == 0;
                let pts = dts.saturating_add(cts).saturating_sub(t.edit.start).saturating_add(t.edit.delay);
                t.samples.push(Sample { offset: off, size, dts, pts, key });
                off = stop;
            }
            end = off;
        }
    }
    Ok(())
}

/// How parse_moof's error for a fragment whose data runs past the file's end starts.
const CUT_OFF: &str = "damaged or cut-off file";

/// A fragmented track's keyframes, presentation order, start and end once every fragment is in.
fn finish_fragmented(t: &mut Track) -> Result<()> {
    t.media_end = t.next_dts.saturating_sub(t.edit.start).saturating_add(t.edit.delay);
    if t.samples.is_empty() {
        return Ok(());
    }
    let first = t.samples.iter().map(|s| s.pts).min().unwrap_or(0);
    t.start = if t.edit.listed { first.max(t.edit.delay) } else { first };
    t.keys = t.samples.iter().enumerate().filter(|(_, s)| s.key).map(|(i, _)| i as u32).collect();
    if t.keys.is_empty() {
        return Err("damaged file: no sample is a keyframe".into());
    }
    let mut order: Vec<u32> = (0..t.samples.len() as u32).collect();
    order.sort_by_key(|&i| (t.samples[i as usize].pts, i));
    t.display_order = order;
    Ok(())
}

fn read_at<R: Read + Seek>(r: &mut R, pos: u64, buf: &mut [u8]) -> Result<usize> {
    r.seek(SeekFrom::Start(pos)).map_err(|e| format!("can't read the file: {e}"))?;
    let mut got = 0;
    while got < buf.len() {
        match r.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(format!("can't read the file: {e}")),
        }
    }
    Ok(got)
}

fn fourcc(k: &[u8; 4]) -> String {
    k.iter().map(|&c| if c.is_ascii_graphic() { c as char } else { '?' }).collect()
}

// ---- a cursor over box contents --------------------------------------------------------------------------------
struct Cur<'a> {
    d: &'a [u8],
    p: usize,
}

impl<'a> Cur<'a> {
    fn new(d: &'a [u8]) -> Self {
        Cur { d, p: 0 }
    }
    fn left(&self) -> usize {
        self.d.len() - self.p
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.left() {
            return Err("damaged file: a box is shorter than its contents".into());
        }
        let s = &self.d[self.p..self.p + n];
        self.p += n;
        Ok(s)
    }
    fn skip(&mut self, n: usize) -> Result<()> {
        self.take(n).map(|_| ())
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn u64(&mut self) -> Result<u64> {
        let b = self.take(8)?;
        Ok(u64::from_be_bytes(b.try_into().unwrap()))
    }
    /// version and flags of a full box
    fn full(&mut self) -> Result<(u8, u32)> {
        let v = self.u32()?;
        Ok(((v >> 24) as u8, v & 0xff_ffff))
    }
    /// The next child box: (type, contents).
    fn child(&mut self) -> Result<Option<([u8; 4], &'a [u8])>> {
        if self.left() == 0 {
            return Ok(None);
        }
        if self.left() < 8 {
            return Err("damaged file: a box header is cut off".into());
        }
        let size = self.u32()? as u64;
        let kind: [u8; 4] = self.take(4)?.try_into().unwrap();
        let (size, header) = match size {
            0 => (self.left() as u64 + 8, 8),
            1 => (self.u64()?, 16),
            s => (s, 8),
        };
        if size < header || size - header > self.left() as u64 {
            return Err(format!("damaged file: box {} claims {size} bytes, {} are left", fourcc(&kind), self.left() + header as usize));
        }
        Ok(Some((kind, self.take((size - header) as usize)?)))
    }
}

/// Every child of a container box with this type.
fn children<'a>(d: &'a [u8], kind: &[u8; 4]) -> Result<Vec<&'a [u8]>> {
    let mut c = Cur::new(d);
    let mut out = Vec::new();
    while let Some((k, body)) = c.child()? {
        if &k == kind {
            out.push(body);
        }
    }
    Ok(out)
}

fn first<'a>(d: &'a [u8], kind: &[u8; 4]) -> Result<Option<&'a [u8]>> {
    let mut c = Cur::new(d);
    while let Some((k, body)) = c.child()? {
        if &k == kind {
            return Ok(Some(body));
        }
    }
    Ok(None)
}

fn need<'a>(d: &'a [u8], kind: &[u8; 4], within: &str) -> Result<&'a [u8]> {
    first(d, kind)?.ok_or_else(|| format!("damaged file: no {} box in {within}", fourcc(kind)))
}

/// Checks the box tree is well formed down to MAX_DEPTH (only containers are walked).
fn check_tree(d: &[u8], depth: u32) -> Result<()> {
    if depth > MAX_DEPTH {
        return Err("damaged file: boxes nested too deep".into());
    }
    let mut c = Cur::new(d);
    while let Some((k, body)) = c.child()? {
        if matches!(&k, b"trak" | b"mdia" | b"minf" | b"stbl" | b"edts" | b"dinf" | b"mvex" | b"traf") {
            check_tree(body, depth + 1)?;
        }
    }
    Ok(())
}

// ---- moov ------------------------------------------------------------------------------------------------------
/// Parses the contents of a moov box; `file_len` bounds the sample byte ranges.
pub fn parse_moov(moov: &[u8], file_len: u64) -> Result<Movie> {
    check_tree(moov, 0)?;
    let mvex = first(moov, b"mvex")?;
    let mvhd = need(moov, b"mvhd", "the movie")?;
    let mut c = Cur::new(mvhd);
    let (v, _) = c.full()?;
    c.skip(if v == 1 { 16 } else { 8 })?;
    let timescale = c.u32()?;
    let duration = if v == 1 { c.u64()? } else { c.u32()? as u64 };
    let mut movie = Movie { timescale, tracks: Vec::new(), ..Default::default() };
    if timescale > 0 && duration != u64::MAX && (v == 1 || duration != u32::MAX as u64) {
        movie.duration = duration as f64 / timescale as f64;
    }
    for trak in children(moov, b"trak")? {
        movie.tracks.push(parse_trak(trak, timescale, file_len)?);
    }
    if let Some(mvex) = mvex {
        movie.fragmented = true;
        for t in &mut movie.tracks {
            t.trex = Some((0, 0, 0));
        }
        for trex in children(mvex, b"trex")? {
            let mut c = Cur::new(trex);
            c.full()?;
            let id = c.u32()?;
            c.skip(4)?; // the default sample description index
            let d = (c.u32()?, c.u32()?, c.u32()?);
            if let Some(t) = movie.tracks.iter_mut().find(|t| t.id == id) {
                t.trex = Some(d);
            }
        }
    }
    // optional boxes: a damaged one gives no tags or chapters, it does not refuse the movie
    if let Ok(Some(udta)) = first(moov, b"udta") {
        movie.tags = ilst_tags(udta).unwrap_or_default();
        movie.chapters = chpl_chapters(udta, movie.duration).unwrap_or_default();
    }
    Ok(movie)
}

/// The language code packed in a media header: three 5-bit letters, each plus 0x60 (14496-12 8.4.2.3).
fn language(code: u16) -> String {
    let s: String = [(code >> 10) & 31, (code >> 5) & 31, code & 31].iter().map(|&c| (c as u8 + 0x60) as char).collect();
    if s.bytes().all(|b| b.is_ascii_lowercase()) { s } else { String::new() }
}

/// Common names of the iTunes-style items (as Vorbis comments and Matroska tags name them).
fn ilst_name(k: &[u8; 4]) -> String {
    match k {
        b"\xa9nam" => "TITLE",
        b"\xa9ART" => "ARTIST",
        b"aART" => "ALBUM_ARTIST",
        b"\xa9alb" => "ALBUM",
        b"\xa9day" => "DATE",
        b"\xa9cmt" => "COMMENT",
        b"\xa9gen" => "GENRE",
        b"\xa9wrt" => "COMPOSER",
        b"\xa9too" => "ENCODER",
        b"desc" => "DESCRIPTION",
        b"cprt" => "COPYRIGHT",
        _ => return k.iter().map(|&c| if c == 0xA9 { '\u{a9}' } else if c.is_ascii_graphic() { c as char } else { '?' }).collect(),
    }
    .to_string()
}

/// The text items of moov/udta/meta/ilst. The meta box is a full box in ISO files and a plain one in
/// QuickTime files (its first child, hdlr, starts right away).
fn ilst_tags(udta: &[u8]) -> Result<Vec<(String, String)>> {
    let mut out = Vec::new();
    let Some(meta) = first(udta, b"meta")? else { return Ok(out) };
    let meta = if meta.get(4..8) == Some(b"hdlr") { meta } else { meta.get(4..).unwrap_or_default() };
    let Some(ilst) = first(meta, b"ilst")? else { return Ok(out) };
    let mut c = Cur::new(ilst);
    while let Some((k, item)) = c.child()? {
        if out.len() >= 1000 {
            break;
        }
        let mut name = ilst_name(&k);
        let mut ic = Cur::new(item);
        while let Some((ik, body)) = ic.child()? {
            match &ik {
                // a freeform item ('----'): its name box names it
                b"name" if &k == b"----" => name = String::from_utf8_lossy(body.get(4..).unwrap_or_default()).to_uppercase(),
                b"data" => {
                    let mut d = Cur::new(body);
                    let (_, kind) = d.full()?;
                    d.skip(4)?;
                    // well-known types 1 (UTF-8) and 2 (UTF-16), the text items
                    let text = match kind {
                        1 => String::from_utf8_lossy(&body[d.p..]).into_owned(),
                        2 => String::from_utf16_lossy(&body[d.p..].as_chunks::<2>().0.iter().map(|&b| u16::from_be_bytes(b)).collect::<Vec<_>>()),
                        _ => continue,
                    };
                    out.push((name.clone(), text));
                }
                _ => {}
            }
        }
    }
    Ok(out)
}

/// The Nero chapter list (moov/udta/chpl): a count, then each chapter's start in 100 ns units and its title.
fn chpl_chapters(udta: &[u8], duration: f64) -> Result<Vec<crate::media::Chapter>> {
    let Some(chpl) = first(udta, b"chpl")? else { return Ok(Vec::new()) };
    let mut c = Cur::new(chpl);
    let (v, _) = c.full()?;
    if v == 1 {
        c.skip(4)?;
    }
    let n = c.u8()?;
    let mut starts = Vec::new();
    for _ in 0..n {
        let start = c.u64()? as f64 / 1e7;
        let len = c.u8()? as usize;
        starts.push((start, String::from_utf8_lossy(c.take(len)?).into_owned()));
    }
    Ok(crate::media::Chapter::from_starts(starts, duration))
}

/// The chapter titles of the text track a track's tref/chap points to (QuickTime chapters, which FFmpeg also
/// writes): each sample is a 16-bit length and the title in UTF-8 (or UTF-16 with a byte-order mark). None
/// without such a track or when its samples can't be read.
fn text_chapters<R: Read + Seek>(r: &mut R, movie: &Movie) -> Option<Vec<crate::media::Chapter>> {
    let id = movie.tracks.iter().flat_map(|t| t.chapter_refs.iter()).next()?;
    let t = movie.tracks.iter().find(|t| t.id == *id && matches!(&t.handler, b"text" | b"sbtl"))?;
    let mut starts = Vec::new();
    let mut buf = Vec::new();
    for &i in t.display_order.iter().take(1000) {
        let s = t.samples[i as usize];
        if s.size > 4096 {
            return None;
        }
        read_sample(r, &s, &mut buf).ok()?;
        let len = u16::from_be_bytes([*buf.first()?, *buf.get(1)?]) as usize;
        let text = buf.get(2..2 + len)?;
        let title = match text {
            [0xFE, 0xFF, rest @ ..] => String::from_utf16_lossy(&rest.as_chunks::<2>().0.iter().map(|&b| u16::from_be_bytes(b)).collect::<Vec<_>>()),
            _ => String::from_utf8_lossy(text).into_owned(),
        };
        starts.push((t.seconds(s.pts).max(0.0), title));
    }
    if starts.is_empty() {
        return None;
    }
    let end = if movie.duration > 0.0 { movie.duration } else { t.seconds(t.media_end) };
    Some(crate::media::Chapter::from_starts(starts, end))
}

fn parse_trak(trak: &[u8], movie_scale: u32, file_len: u64) -> Result<Track> {
    let mut t = Track::default();
    let tkhd = need(trak, b"tkhd", "a track")?;
    let mut c = Cur::new(tkhd);
    let (v, _) = c.full()?;
    c.skip(if v == 1 { 16 } else { 8 })?;
    t.id = c.u32()?;
    // reserved, duration, reserved[2], layer, alternate_group, volume, reserved, then the matrix (a header cut
    // short leaves it unturned)
    let duration = if v == 1 { 8 } else { 4 };
    if c.skip(4 + duration + 16).is_ok() {
        let mut m = [0i32; 4];
        let mut ok = true;
        for (i, x) in m.iter_mut().enumerate() {
            match c.u32() {
                Ok(u) => *x = u as i32,
                Err(_) => ok = false,
            }
            if i == 1 {
                // u (2.30) sits between b and c
                ok &= c.skip(4).is_ok();
            }
        }
        if ok {
            t.rotation = matrix_rotation(m[0], m[1], m[2], m[3]);
        }
    }
    let mdia = need(trak, b"mdia", "a track")?;
    let mdhd = need(mdia, b"mdhd", "a track's media")?;
    let mut c = Cur::new(mdhd);
    let (v, _) = c.full()?;
    c.skip(if v == 1 { 16 } else { 8 })?;
    t.timescale = c.u32()?;
    if t.timescale == 0 {
        return Err("damaged file: a track's timescale is 0".into());
    }
    c.skip(if v == 1 { 8 } else { 4 })?;
    // the language is optional to the player: a short header leaves it unset
    t.language = c.u16().map(language).unwrap_or_default();
    if let Ok(Some(tref)) = first(trak, b"tref") {
        if let Ok(Some(chap)) = first(tref, b"chap") {
            t.chapter_refs = chap.as_chunks::<4>().0.iter().take(16).map(|&b| u32::from_be_bytes(b)).collect();
        }
    }
    if let Ok(Some(udta)) = first(trak, b"udta") {
        if let Ok(Some(name)) = first(udta, b"name") {
            t.name = String::from_utf8_lossy(name).trim_end_matches('\0').to_string();
        }
    }
    let hdlr = need(mdia, b"hdlr", "a track's media")?;
    let mut c = Cur::new(hdlr);
    c.full()?;
    c.skip(4)?;
    t.handler = c.take(4)?.try_into().unwrap();
    let minf = need(mdia, b"minf", "a track's media")?;
    let stbl = need(minf, b"stbl", "a track's media")?;
    parse_stsd(need(stbl, b"stsd", "a sample table")?, &mut t)?;
    let edit = match first(trak, b"edts")? {
        Some(edts) => match first(edts, b"elst")? {
            Some(elst) => parse_elst(elst, movie_scale, t.timescale)?,
            None => Edit::default(),
        },
        None => Edit::default(),
    };
    t.edit = edit;
    build_samples(stbl, &mut t, edit, file_len)?;
    t.edit_end = edit.len.map(|l| edit.delay.saturating_add(l));
    // an optional box: a damaged one does not refuse the track
    t.roll = roll_distance(stbl).unwrap_or(0);
    Ok(t)
}

fn parse_stsd(stsd: &[u8], t: &mut Track) -> Result<()> {
    let mut c = Cur::new(stsd);
    c.full()?;
    let count = c.u32()?;
    if count == 0 {
        return Err("damaged file: a track has no sample description".into());
    }
    let Some((kind, entry)) = c.child()? else {
        return Err("damaged file: a sample description is missing".into());
    };
    t.codec = kind;
    if &t.handler == b"soun" {
        return parse_sound_entry(kind, entry, t);
    }
    if &t.handler != b"vide" {
        return Ok(());
    }
    // VisualSampleEntry: 8 bytes of SampleEntry, 16 reserved, width, height, resolutions (8), reserved (4), frame
    // count (2), compressor name (32), depth (2), pre-defined (2); the same in QuickTime's video sample description
    let mut e = Cur::new(entry);
    let size = e.skip(24).and_then(|_| Ok((e.u16()?, e.u16()?)));
    let depth = e.skip(46).and_then(|_| e.u16());
    // the video sample entries played, and the box that configures each one's decoder
    let config: &[u8; 4] = match &kind {
        k if mpeg2_entry(k, entry) => {
            (t.width, t.height) = size?;
            t.depth = depth?;
            let rest = e.skip(2).ok().and_then(|_| entry.get(e.p..)).unwrap_or_default();
            (t.colr, t.transfer, t.pasp) = (colour_box(rest), transfer_box(rest), pasp_box(rest));
            // (the settings are in the pictures themselves: each keyframe has its sequence header)
            t.config = Some((MPEG2, Vec::new()));
            return Ok(());
        }
        k if mjpeg_entry(k, entry) || prores_entry(k) => {
            (t.width, t.height) = size?;
            t.depth = depth?;
            let rest = e.skip(2).ok().and_then(|_| entry.get(e.p..)).unwrap_or_default();
            (t.colr, t.transfer, t.pasp) = (colour_box(rest), transfer_box(rest), pasp_box(rest));
            t.config = Some((if prores_entry(k) { PRORES } else { MJPEG }, Vec::new()));
            return Ok(());
        }
        b"avc1" | b"avc3" => b"avcC",
        b"hvc1" | b"hev1" => b"hvcC",
        b"vp09" => b"vpcC",
        b"av01" => b"av1C",
        _ => {
            // another codec: its size and depth for the probe, if the entry holds them
            if let (Ok((w, h)), Ok(d)) = (size, depth) {
                (t.width, t.height, t.depth) = (w, h, d);
                t.colr = e.skip(2).ok().and_then(|_| colour_box(&entry[e.p..]));
                t.pasp = pasp_box(entry.get(e.p..).unwrap_or_default());
            }
            return Ok(());
        }
    };
    (t.width, t.height) = size?;
    t.depth = depth?;
    e.skip(2)?;
    let rest = &entry[e.p..];
    t.colr = colour_box(rest);
    t.transfer = transfer_box(rest);
    t.pasp = pasp_box(rest);
    let Some(body) = first(rest, config)? else {
        return Err(format!("damaged file: a {} track has no {} box", fourcc(&kind), fourcc(config)));
    };
    if config == b"avcC" {
        t.avc = Some(parse_avcc(body)?);
    }
    t.config = Some((*config, body.to_vec()));
    Ok(())
}

/// What stands for the configuration box of MPEG-2 and MPEG-1 video, which have none of their own.
pub const MPEG2: [u8; 4] = *b"mp2v";

/// The same for Motion JPEG.
pub const MJPEG: [u8; 4] = *b"jpeg";

/// The same for ProRes.
pub const PRORES: [u8; 4] = *b"apcn";

/// Whether a video sample entry is of ProRes: 422 Proxy, LT, 422 and HQ, 4444 and 4444 XQ.
fn prores_entry(kind: &[u8; 4]) -> bool {
    matches!(kind, b"apco" | b"apcs" | b"apcn" | b"apch" | b"ap4h" | b"ap4x")
}

/// Whether a video sample entry is of Motion JPEG: QuickTime's Photo-JPEG and Motion JPEG format A (each field a whole
/// JPEG; format B, whose pictures have no markers, isn't), the names cameras and Avid use, and MPEG-4 Systems' entry with
/// JPEG's object type (0x6C).
fn mjpeg_entry(kind: &[u8; 4], entry: &[u8]) -> bool {
    match kind {
        b"jpeg" | b"mjpa" | b"mjpg" | b"MJPG" | b"AVDJ" | b"dmb1" => true,
        b"mp4v" => systems_type(entry) == Some(0x6C),
        _ => false,
    }
}

/// The object type an MPEG-4 Systems sample entry's esds box names.
fn systems_type(entry: &[u8]) -> Option<u8> {
    let d = entry.get(78..).and_then(|rest| first(rest, b"esds").ok().flatten())?;
    crate::sound::aac::esds(d).ok().map(|e| e.0)
}

/// Whether a video sample entry is of MPEG-2 or MPEG-1 video: QuickTime's names for it (by camera: HDV, XDCAM, IMX), or
/// MPEG-4 Systems' entry with one of their object types (14496-1 Table 5: 0x60 to 0x65 MPEG-2's profiles, 0x6A MPEG-1).
fn mpeg2_entry(kind: &[u8; 4], entry: &[u8]) -> bool {
    match kind {
        b"m2v1" | b"mpg2" | b"mp2v" | b"mpg1" | b"mp1v" | b"m1v " | b"m2v " | b"xdhd" => true,
        b"mp4v" => systems_type(entry).is_some_and(|k| matches!(k, 0x60..=0x65 | 0x6A)),
        [b'h', b'd', b'v', n] => matches!(n, b'1'..=b'9' | b'a'),
        [b'x', b'd', b'v', n] => matches!(n, b'1'..=b'9' | b'a'..=b'f'),
        [b'x', b'd', b'5', n] => matches!(n, b'1'..=b'9' | b'a'..=b'f'),
        [b'm', b'x', b'3'..=b'5', n] => matches!(n, b'n' | b'p'),
        _ => false,
    }
}

/// The transfer characteristics (ITU-T H.273) a video sample entry's colour box names, or else its vpcC box (VP9).
fn transfer_box(boxes: &[u8]) -> Option<u8> {
    let colr = first(boxes, b"colr").ok().flatten().filter(|b| matches!(b.get(..4), Some(b"nclx" | b"nclc")));
    let colr = colr.and_then(|b| Some(u16::from_be_bytes([*b.get(6)?, *b.get(7)?]) as u8));
    let vpcc = || first(boxes, b"vpcC").ok().flatten().filter(|b| b.first() == Some(&1)).and_then(|b| b.get(8).copied());
    colr.filter(|&t| t != 2).or_else(vpcc).filter(|&t| t != 2)
}

/// The colour box among a video sample entry's boxes: (matrix coefficients, full range) of an 'nclx' (14496-12
/// 12.1.5) or QuickTime 'nclc' (no range flag) box; None without one, for an ICC profile ('prof', 'rICC') or
/// for a damaged one. Damage here never refuses the track.
fn colour_box(boxes: &[u8]) -> Option<(u16, Option<bool>)> {
    let body = first(boxes, b"colr").ok()??;
    let mut c = Cur::new(body);
    let kind: [u8; 4] = c.take(4).ok()?.try_into().ok()?;
    c.skip(4).ok()?; // colour primaries, transfer characteristics
    let matrix = c.u16().ok()?;
    match &kind {
        b"nclx" => Some((matrix, Some(c.u8().ok()? & 0x80 != 0))),
        b"nclc" => Some((matrix, None)),
        _ => None,
    }
}

/// The pixel aspect ratio box among a video sample entry's boxes (14496-12 12.1.4: hSpacing and vSpacing, the
/// shape of a pixel); None without one or with a zero or absurd one. Damage here never refuses the track.
fn pasp_box(boxes: &[u8]) -> Option<crate::shape::Sar> {
    let body = first(boxes, b"pasp").ok()??;
    let mut c = Cur::new(body);
    crate::shape::reduce(c.u32().ok()? as u64, c.u32().ok()? as u64)
}

/// An AudioSampleEntry (ISO/IEC 14496-12 12.2.3; QuickTime versions 1 and 2 add fields after it).
fn parse_sound_entry(kind: [u8; 4], entry: &[u8], t: &mut Track) -> Result<()> {
    let config: &[u8; 4] = match &kind {
        b"fLaC" => b"dfLa",
        b"Opus" => b"dOps",
        // AAC and MP3 (and other MPEG-4 Systems audio): the object type in the esds box
        b"mp4a" => b"esds",
        // AC-3 and E-AC-3 (ETSI TS 102 366 Annex F); DTS (ETSI TS 102 114 Annex E)
        b"ac-3" => b"dac3",
        b"ec-3" => b"dec3",
        b"dtsc" | b"dtsh" | b"dtsl" | b"dtse" => b"ddts",
        // ALAC: its magic cookie in an 'alac' box (QuickTime: inside 'wave')
        b"alac" => b"alac",
        _ => return Ok(()),
    };
    let mut e = Cur::new(entry);
    e.skip(8)?;
    let version = e.u16()?;
    e.skip(6)?;
    t.channels = e.u16()?;
    t.sample_bits = e.u16()?;
    e.skip(4)?;
    t.sample_rate = e.u32()? >> 16;
    e.skip(match version {
        1 => 16,
        2 => 36,
        _ => 0,
    })?;
    let rest = &entry[e.p..];
    // QuickTime files put esds inside a 'wave' box
    let body = match first(rest, config)? {
        Some(b) => Some(b),
        None => match first(rest, b"wave")? {
            Some(w) => first(w, config)?,
            None => None,
        },
    };
    let Some(body) = body else {
        if matches!(config, b"dac3" | b"dec3" | b"ddts") {
            // the stream describes itself: the box is only informative here
            t.config = Some((*config, Vec::new()));
            return Ok(());
        }
        return Err(format!("damaged file: a {} track has no {} box", fourcc(&kind), fourcc(config)));
    };
    t.config = Some((*config, body.to_vec()));
    Ok(())
}

/// The AVCDecoderConfigurationRecord.
pub fn parse_avcc(d: &[u8]) -> Result<AvcConfig> {
    let mut c = Cur::new(d);
    if c.u8()? != 1 {
        return Err("unsupported avcC version".into());
    }
    let mut a = AvcConfig { profile: c.u8()?, compatibility: c.u8()?, level: c.u8()?, ..Default::default() };
    a.length_size = (c.u8()? & 3) + 1;
    if a.length_size == 3 {
        return Err("damaged file: avcC NAL length size 3".into());
    }
    let n = c.u8()? & 0x1f;
    for _ in 0..n {
        let len = c.u16()? as usize;
        a.sps.push(c.take(len)?.to_vec());
    }
    let n = c.u8()?;
    for _ in 0..n {
        let len = c.u16()? as usize;
        a.pps.push(c.take(len)?.to_vec());
    }
    if a.sps.is_empty() || a.pps.is_empty() {
        return Err("damaged file: avcC without SPS or PPS".into());
    }
    Ok(a)
}

/// The part of an edit list this reader applies: a leading empty edit (a delay) and the media time where
/// the first real edit starts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Edit {
    /// Track timescale.
    delay: i64,
    start: i64,
    /// The first real edit's duration (track timescale).
    len: Option<i64>,
    /// The track has an edit list: its presentation starts where the list says (media before the edit's start
    /// is not shown), not at its first sample.
    listed: bool,
}

fn parse_elst(elst: &[u8], movie_scale: u32, track_scale: u32) -> Result<Edit> {
    let mut c = Cur::new(elst);
    let (v, _) = c.full()?;
    let n = c.u32()? as usize;
    let entry = if v == 1 { 20 } else { 12 };
    if n > c.left() / entry {
        return Err("damaged file: the edit list is shorter than its entry count".into());
    }
    let mut e = Edit { listed: n > 0, ..Edit::default() };
    for _ in 0..n {
        let (dur, media) = if v == 1 { (c.u64()?, c.u64()? as i64) } else { (c.u32()? as u64, c.u32()? as i32 as i64) };
        c.skip(4)?;
        if media == -1 {
            // an empty edit: the track starts later (movie timescale)
            let d = (dur as u128 * track_scale as u128 / movie_scale.max(1) as u128).min(i64::MAX as u128 / 4) as i64;
            e.delay = e.delay.saturating_add(d);
        } else {
            e.start = media;
            if dur > 0 {
                e.len = Some((dur as u128 * track_scale as u128 / movie_scale.max(1) as u128).min(i64::MAX as u128 / 4) as i64);
            }
            break;
        }
    }
    Ok(e)
}

/// The largest pre-roll of a 'roll' sample group description (sgpd, 14496-12 8.9.3; AudioRollRecoveryEntry
/// 10.1: a signed 16-bit roll_distance, negative for pre-roll), as a positive sample count.
fn roll_distance(stbl: &[u8]) -> Result<u32> {
    let mut best = 0u32;
    for sgpd in children(stbl, b"sgpd")? {
        let mut c = Cur::new(sgpd);
        let (v, _) = c.full()?;
        if c.take(4)? != b"roll" {
            continue;
        }
        let fixed = if v >= 1 { c.u32()? } else { 2 };
        if v >= 2 {
            c.skip(4)?;
        }
        let n = c.u32()?;
        for _ in 0..n.min(1024) {
            let len = if v >= 1 && fixed == 0 { c.u32()? } else { fixed };
            if len < 2 {
                return Err("damaged file: a roll sample group entry is short".into());
            }
            let d = c.u16()? as i16;
            c.skip(len as usize - 2)?;
            if d < 0 {
                best = best.max(d.unsigned_abs() as u32);
            }
        }
    }
    Ok(best)
}

fn table<'a>(stbl: &'a [u8], kind: &[u8; 4], entry: usize) -> Result<Option<(u8, usize, Cur<'a>)>> {
    let Some(b) = first(stbl, kind)? else { return Ok(None) };
    let mut c = Cur::new(b);
    let (v, _) = c.full()?;
    let n = c.u32()? as usize;
    if entry > 0 && n > c.left() / entry {
        return Err(format!("damaged file: the {} table is shorter than its entry count", fourcc(kind)));
    }
    Ok(Some((v, n, c)))
}

fn build_samples(stbl: &[u8], t: &mut Track, edit: Edit, file_len: u64) -> Result<()> {
    // sizes
    let mut sizes: Vec<u32> = Vec::new();
    let count;
    if let Some(stsz) = first(stbl, b"stsz")? {
        let mut c = Cur::new(stsz);
        c.full()?;
        let fixed = c.u32()?;
        let n = c.u32()? as u64;
        if n > MAX_SAMPLES {
            return Err(format!("{n} samples in one track is more than this reader takes"));
        }
        if fixed == 0 {
            if n > (c.left() / 4) as u64 {
                return Err("damaged file: the sample size table is shorter than its count".into());
            }
            sizes.reserve(n as usize);
            for _ in 0..n {
                sizes.push(c.u32()?);
            }
        } else if n.saturating_mul(fixed as u64) > file_len {
            return Err("damaged file: the samples are larger than the file".into());
        } else {
            sizes = vec![fixed; n as usize];
        }
        count = n as usize;
    } else if let Some(stz2) = first(stbl, b"stz2")? {
        let mut c = Cur::new(stz2);
        c.full()?;
        c.skip(3)?;
        let bits = c.u8()? as u64;
        let n = c.u32()? as u64;
        if !matches!(bits, 4 | 8 | 16) || n > MAX_SAMPLES || (n * bits).div_ceil(8) > c.left() as u64 {
            return Err("damaged file: bad compact sample size table".into());
        }
        for i in 0..n {
            let s = match bits {
                4 => {
                    let b = c.d[c.p + (i / 2) as usize];
                    (if i % 2 == 0 { b >> 4 } else { b & 15 }) as u32
                }
                8 => c.u8()? as u32,
                _ => c.u16()? as u32,
            };
            sizes.push(s);
        }
        count = n as usize;
    } else {
        return Err("damaged file: no sample size table".into());
    }
    if count == 0 {
        return Ok(());
    }
    // chunk offsets
    let mut chunks: Vec<u64> = Vec::new();
    if let Some((_, n, mut c)) = table(stbl, b"stco", 4)? {
        chunks.reserve(n);
        for _ in 0..n {
            chunks.push(c.u32()? as u64);
        }
    } else if let Some((_, n, mut c)) = table(stbl, b"co64", 8)? {
        chunks.reserve(n);
        for _ in 0..n {
            chunks.push(c.u64()?);
        }
    } else {
        return Err("damaged file: no chunk offset table".into());
    }
    // samples per chunk
    let (_, n, mut c) = table(stbl, b"stsc", 12)?.ok_or("damaged file: no sample-to-chunk table")?;
    let mut runs = Vec::with_capacity(n);
    for _ in 0..n {
        let first_chunk = c.u32()?;
        let per = c.u32()?;
        c.skip(4)?;
        if first_chunk == 0 || runs.last().is_some_and(|&(f, _)| first_chunk <= f) {
            return Err("damaged file: the sample-to-chunk table is out of order".into());
        }
        runs.push((first_chunk, per));
    }
    let mut samples = Vec::with_capacity(count);
    // the run each chunk is in, walked along with the chunks (the runs are in order): an interleaved sound track
    // has a run for nearly every chunk (15,749 runs over 17,999 chunks in a 10 min file), and searching the runs
    // from the end for each chunk was most of that file's 94 ms probe (3.8 ms with this and the index read once)
    let mut run = 0usize;
    'chunks: for (ci, &chunk_off) in chunks.iter().enumerate() {
        let chunk = ci as u32 + 1;
        while run + 1 < runs.len() && runs[run + 1].0 <= chunk {
            run += 1;
        }
        let per = match runs.get(run) {
            Some(&(f, p)) if f <= chunk => p,
            _ => return Err("damaged file: the sample-to-chunk table does not start at chunk 1".into()),
        };
        let mut off = chunk_off;
        for _ in 0..per {
            if samples.len() == count {
                break 'chunks;
            }
            let size = sizes[samples.len()];
            let end = off.checked_add(size as u64).ok_or("damaged file: a sample offset overflows")?;
            if end > file_len {
                return Err(format!("damaged or cut-off file: sample {} lies past the end of the file", samples.len() + 1));
            }
            samples.push(Sample { offset: off, size, dts: 0, pts: 0, key: false });
            off = end;
        }
    }
    if samples.len() < count {
        return Err(format!("damaged file: the chunk tables hold {} of {count} samples", samples.len()));
    }
    // decoding times
    let (_, n, mut c) = table(stbl, b"stts", 8)?.ok_or("damaged file: no time-to-sample table")?;
    let mut i = 0usize;
    let mut dts = 0i64;
    for _ in 0..n {
        let k = c.u32()? as usize;
        let delta = c.u32()? as i64;
        for _ in 0..k {
            if i == count {
                break;
            }
            samples[i].dts = dts;
            dts += delta;
            i += 1;
        }
    }
    if i < count {
        return Err(format!("damaged file: the time-to-sample table covers {i} of {count} samples"));
    }
    t.media_end = dts.saturating_sub(edit.start).saturating_add(edit.delay);
    // composition offsets
    let mut cts: Vec<i64> = samples.iter().map(|s| s.dts).collect();
    if let Some((_version, n, mut c)) = table(stbl, b"ctts", 8)? {
        let mut i = 0usize;
        for _ in 0..n {
            let k = c.u32()? as usize;
            let raw = c.u32()?;
            // version 1 is signed; version 0 is unsigned on paper, but writers put negative offsets there too,
            // so both are read as signed
            let off = raw as i32 as i64;
            for _ in 0..k {
                if i == count {
                    break;
                }
                cts[i] += off;
                i += 1;
            }
        }
    }
    for (s, c) in samples.iter_mut().zip(&cts) {
        s.pts = c - edit.start + edit.delay;
    }
    // where the presentation starts: the earliest sample shown, and with an edit list not before the edit (sound
    // before it, the encoder's priming, is decoded but not played)
    let first = samples.iter().map(|s| s.pts).min().unwrap_or(0);
    t.start = if edit.listed { first.max(edit.delay) } else { first };
    // sync samples
    if let Some((_, n, mut c)) = table(stbl, b"stss", 4)? {
        for _ in 0..n {
            let k = c.u32()? as usize;
            if k == 0 || k > count {
                return Err("damaged file: the sync sample table names a sample that does not exist".into());
            }
            samples[k - 1].key = true;
        }
    } else {
        for s in &mut samples {
            s.key = true;
        }
    }
    t.keys = samples.iter().enumerate().filter(|(_, s)| s.key).map(|(i, _)| i as u32).collect();
    if t.keys.is_empty() {
        return Err("damaged file: no sample is a keyframe".into());
    }
    let mut order: Vec<u32> = (0..count as u32).collect();
    order.sort_by_key(|&i| (samples[i as usize].pts, i));
    t.display_order = order;
    t.samples = samples;
    Ok(())
}

// ---- reading samples -------------------------------------------------------------------------------------------
/// Reads one sample's bytes into `buf` (resized to fit).
pub fn read_sample<R: Read + Seek>(r: &mut R, s: &Sample, buf: &mut Vec<u8>) -> Result<()> {
    buf.resize(s.size as usize, 0);
    if read_at(r, s.offset, buf)? != buf.len() {
        return Err("the file ended inside a sample".into());
    }
    Ok(())
}

/// Splits a sample of length-prefixed NAL units (the MP4 form) into the units.
pub fn nal_units(sample: &[u8], length_size: u8) -> Result<Vec<&[u8]>> {
    let n = length_size as usize;
    if !matches!(n, 1 | 2 | 4) {
        return Err("bad NAL length size".into());
    }
    let mut out = Vec::new();
    let mut p = 0usize;
    while p < sample.len() {
        if sample.len() - p < n {
            return Err("damaged sample: a NAL length is cut off".into());
        }
        let len = sample[p..p + n].iter().fold(0usize, |a, &b| (a << 8) | b as usize);
        p += n;
        if len > sample.len() - p {
            return Err("damaged sample: a NAL unit runs past the sample's end".into());
        }
        if len > 0 {
            out.push(&sample[p..p + len]);
        }
        p += len;
    }
    Ok(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Cursor;

    pub static B64: &[u8] = include_bytes!("../fixtures/b64.mp4");
    pub static P64: &[u8] = include_bytes!("../fixtures/p64.mp4");

    // ffprobe -show_entries packet=pts,dts,flags,size,pos fixtures/b64.mp4 (timescale 15360)
    const B64_PACKETS: &[(i64, i64, u32, u64, bool)] = &[
        (0, -1024, 842, 48, true),
        (2048, -512, 58, 890, false),
        (1024, 0, 28, 948, false),
        (512, 512, 12, 976, false),
        (1536, 1024, 34, 988, false),
        (4096, 1536, 28, 1022, false),
        (3072, 2048, 14, 1050, false),
        (2560, 2560, 12, 1064, false),
        (3584, 3072, 12, 1076, false),
        (5632, 3584, 16, 1088, false),
        (4608, 4096, 14, 1104, false),
        (5120, 4608, 12, 1118, false),
        (6144, 5120, 949, 1130, true),
    ];

    #[test]
    fn b64_samples_match_ffprobe() {
        let m = read(&mut Cursor::new(B64)).unwrap();
        let t = m.h264_track().unwrap();
        assert_eq!(t.timescale, 15360);
        assert_eq!((t.width, t.height), (64, 48));
        assert_eq!(t.samples.len(), 30);
        for (i, &(pts, dts, size, pos, key)) in B64_PACKETS.iter().enumerate() {
            let s = t.samples[i];
            // ffprobe shows dts shifted by the edit list's start the same way as pts
            assert_eq!((s.pts, s.dts - 1024, s.size, s.offset, s.key), (pts, dts, size, pos, key), "sample {i}");
        }
        assert_eq!(t.keys, vec![0, 12, 24]);
        let avc = t.avc.as_ref().unwrap();
        assert_eq!((avc.profile, avc.length_size, avc.sps.len(), avc.pps.len()), (100, 4, 1, 1));
        // display order is pts order
        let pts: Vec<i64> = t.display_order.iter().map(|&i| t.samples[i as usize].pts).collect();
        assert_eq!(pts, (0..30).map(|k| k * 512).collect::<Vec<_>>());
        assert!((t.frame_seconds() - 1.0 / 30.0).abs() < 1e-9);
    }

    pub static O64_100: &[u8] = include_bytes!("../fixtures/o64-100.mp4");

    /// o64-100.mp4: b64.mp4's frames copied by FFmpeg with -output_ts_offset 100 (an empty edit of 100 s; ffprobe
    /// start_time 100; work/fixturegen/make-offset.py). Read, its times are b64's: counted from its start. Control:
    /// b64.mp4 starts at 0 and is left as it was (the sample table test above).
    #[test]
    fn times_count_from_the_movies_start() {
        let b = read(&mut Cursor::new(B64)).unwrap();
        let o = read(&mut Cursor::new(O64_100)).unwrap();
        let (bt, ot) = (b.h264_track().unwrap(), o.h264_track().unwrap());
        assert_eq!((b.start, o.start), (0.0, 100.0));
        let times = |t: &Track| t.samples.iter().map(|s| ((t.seconds(s.pts) * 1e6).round() as i64, s.key)).collect::<Vec<_>>();
        assert_eq!(times(ot), times(bt));
        assert_eq!(ot.seconds(ot.start), 0.0);
        assert!((ot.duration_seconds() - bt.duration_seconds()).abs() < 1e-9);
        assert!((o.duration - b.duration).abs() < 1e-6, "{} {}", o.duration, b.duration);
        for t in [0.0, 0.4, 0.5, 0.99] {
            assert_eq!(ot.keyframe_at_or_before(t), bt.keyframe_at_or_before(t), "{t}");
        }
    }

    fn timed(handler: &[u8; 4], timescale: u32, pts: &[i64]) -> Track {
        let samples: Vec<Sample> = pts.iter().map(|&p| Sample { offset: 0, size: 1, dts: p, pts: p, key: true }).collect();
        let start = pts.iter().copied().min().unwrap_or(0);
        let end = pts.iter().copied().max().unwrap_or(0) + 1;
        Track { handler: *handler, timescale, start, media_end: end, edit_end: Some(end), samples, ..Default::default() }
    }

    /// The earliest start of the video and sound tracks is the movie's (a text track's does not count), taken off
    /// every track in its own timescale to the nearest unit, and off the length and the chapters; a negative start
    /// (pictures before 0, as an edit list may give) moves everything on. Control: a movie that starts at 0 is left
    /// as it was.
    #[test]
    fn the_earliest_track_start_is_taken_off_every_track() {
        use crate::media::Chapter;
        let ch = |s: f64, e: f64, t: &str| Chapter { start: s, end: e, title: t.into() };
        // video at 100 s (1/15360), sound 1024 samples earlier (1/48000), as FFmpeg writes AAC with -output_ts_offset
        let mut m = Movie {
            timescale: 1000,
            duration: 110.0,
            tracks: vec![timed(b"vide", 15360, &[1_536_000, 1_536_512]), timed(b"soun", 48000, &[4_798_976, 4_800_000]), timed(b"text", 1000, &[0])],
            chapters: vec![ch(0.0, 103.0, "One"), ch(103.0, 110.0, "Two")],
            ..Default::default()
        };
        m.count_from_start();
        assert!((m.start - 4_798_976.0 / 48000.0).abs() < 1e-12, "{}", m.start);
        assert_eq!(m.tracks[1].samples.iter().map(|s| (s.pts, s.dts)).collect::<Vec<_>>(), vec![(0, 0), (1024, 1024)]);
        // 1024 / 48000 s is 327.68 units of 1/15360: 328
        assert_eq!(m.tracks[0].samples.iter().map(|s| s.pts).collect::<Vec<_>>(), vec![328, 840]);
        assert_eq!((m.tracks[0].start, m.tracks[0].media_end, m.tracks[0].edit_end), (328, 841, Some(841)));
        assert_eq!(m.tracks[2].samples[0].pts, -99_979);
        assert!((m.duration - (110.0 - m.start)).abs() < 1e-9);
        let got: Vec<(i64, i64, &str)> = m.chapters.iter().map(|c| ((c.start * 1e6).round() as i64, (c.end * 1e6).round() as i64, c.title.as_str())).collect();
        assert_eq!(got, vec![(0, 3_021_333, "One"), (3_021_333, 10_021_333, "Two")]);
        // a negative start: the video shows from -1024/15360 s
        let mut n = Movie { tracks: vec![timed(b"vide", 15360, &[-1024, 0]), timed(b"soun", 48000, &[0])], ..Default::default() };
        n.count_from_start();
        assert!((n.start + 1024.0 / 15360.0).abs() < 1e-12);
        assert_eq!((n.tracks[0].samples[0].pts, n.tracks[0].samples[1].pts, n.tracks[1].samples[0].pts), (0, 1024, 3200));
        // control: starting at 0, nothing moves
        let mut z = Movie { duration: 2.0, tracks: vec![timed(b"vide", 15360, &[0, 512]), timed(b"soun", 48000, &[1024])], chapters: vec![ch(0.0, 1.0, "A")], ..Default::default() };
        z.count_from_start();
        assert_eq!((z.start, z.duration, z.tracks[0].samples[1].pts, z.tracks[1].samples[0].pts, z.chapters[0].end), (0.0, 2.0, 512, 1024, 1.0));
    }

    /// A track's start: with an edit list not before the edit (sound before it, the encoder's priming, is decoded but
    /// not played), its earliest sample otherwise (control: the same samples without the list start at that sample).
    #[test]
    fn a_tracks_start_follows_its_edit_list() {
        // B64's sample tables with an edit list that starts at media time 1024 (b64 itself), then without one
        let m = read(&mut Cursor::new(B64)).unwrap();
        assert_eq!(m.h264_track().unwrap().start, 0);
        let mut f = B64.to_vec();
        let at = f.windows(4).position(|w| w == b"edts").unwrap() - 4;
        // 'edts' renamed: an unknown box, so the track has no edit list
        f[at + 4..at + 8].copy_from_slice(b"free");
        let m = read(&mut Cursor::new(&f)).unwrap();
        let t = m.h264_track().unwrap();
        // without the list the first picture is at its composition time, 1024 (and the movie counts from there)
        assert_eq!((t.start, t.samples[0].pts, m.start), (0, 0, 1024.0 / 15360.0));
    }

    #[test]
    fn faststart_file_reads_too() {
        let m = read(&mut Cursor::new(P64)).unwrap();
        let t = m.h264_track().unwrap();
        assert_eq!(t.samples.len(), 10);
        assert_eq!(t.samples[0].offset, 892);
        assert_eq!(t.keys, vec![0, 5]);
        assert!(t.samples.iter().enumerate().all(|(i, s)| s.pts == i as i64 * 512 && s.dts == s.pts));
    }

    #[test]
    fn keyframe_at_or_before() {
        let m = read(&mut Cursor::new(B64)).unwrap();
        let t = m.h264_track().unwrap();
        assert_eq!(t.keyframe_at_or_before(0.0), Some(0));
        assert_eq!(t.keyframe_at_or_before(0.39), Some(0));
        assert_eq!(t.keyframe_at_or_before(0.4), Some(12));
        assert_eq!(t.keyframe_at_or_before(0.79), Some(12));
        assert_eq!(t.keyframe_at_or_before(0.8), Some(24));
        assert_eq!(t.keyframe_at_or_before(99.0), Some(24));
        assert_eq!(t.keyframe_at_or_before(-5.0), Some(0));
    }

    #[test]
    fn nal_units_split_and_refuse_overruns() {
        let s = [0, 0, 0, 2, 0x65, 1, 0, 0, 0, 1, 0x41];
        assert_eq!(nal_units(&s, 4).unwrap(), vec![&[0x65, 1][..], &[0x41][..]]);
        assert!(nal_units(&s[..10], 4).is_err());
        assert!(nal_units(&[0, 0, 0, 9, 1], 4).is_err());
        assert!(nal_units(&[0, 0], 4).is_err());
        assert!(nal_units(&[1, 2], 3).is_err());
    }

    #[test]
    fn a_fragmented_file_cut_off_plays_up_to_its_last_whole_fragment() {
        // init + two segments of the HLS fixture: one fragmented file of 2 x 30 pictures (a recording's layout)
        let mut f = include_bytes!("../fixtures/hls/f/init.mp4").to_vec();
        let first_end = f.len() + include_bytes!("../fixtures/hls/f/seg0.m4s").len();
        f.extend_from_slice(include_bytes!("../fixtures/hls/f/seg0.m4s"));
        f.extend_from_slice(include_bytes!("../fixtures/hls/f/seg1.m4s"));
        let whole = read(&mut Cursor::new(&f[..])).unwrap();
        assert_eq!((whole.h264_track().unwrap().samples.len(), whole.cut_at), (60, None));
        let mut partial = 0;
        for cut in (1350..f.len()).step_by(7) {
            let m = read(&mut Cursor::new(&f[..cut]));
            if cut < first_end {
                // the first fragment isn't whole yet: nothing plays (refused, or the header alone with no samples)
                assert!(m.is_err() || m.as_ref().unwrap().h264_track().map_or(0, |t| t.samples.len()) == 0, "cut {cut}");
                continue;
            }
            let m = m.unwrap_or_else(|e| panic!("cut {cut}: {e}"));
            let n = m.h264_track().unwrap().samples.len();
            // the first fragment whole; the second only when it is whole too
            assert_eq!(n, if cut >= f.len() { 60 } else { 30 }, "cut {cut}");
            assert!(m.cut_at.is_some() || cut == first_end, "cut {cut}");
            partial += 1;
        }
        assert!(partial > 1000, "{partial}");
        // the control: a plain (unfragmented) file cut anywhere is still refused
        assert!(read(&mut Cursor::new(&P64[..P64.len() - 1])).is_err());
    }

    #[test]
    fn every_truncation_is_an_error() {
        // moov is at the end of b64: every cut loses it or part of it
        let mut errors = 0;
        for cut in 0..B64.len() {
            let r = read(&mut Cursor::new(&B64[..cut]));
            assert!(r.is_err() || r.as_ref().unwrap().h264_track().is_none(), "cut at {cut} parsed");
            errors += 1;
        }
        assert_eq!(errors, B64.len());
        // faststart: cutting the media data must be caught by the sample ranges
        for cut in [P64.len() - 1, P64.len() - 500, 1000, 893] {
            let e = read(&mut Cursor::new(&P64[..cut])).unwrap_err();
            assert!(e.contains("past the end") || e.contains("larger than the file"), "cut {cut}: {e}");
        }
    }

    /// A box: size, kind, then a full box's version and flags (0) and the body.
    fn full_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut b = ((body.len() + 12) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(&[0; 4]);
        b.extend_from_slice(body);
        b
    }

    #[test]
    fn a_run_for_nearly_every_chunk_puts_each_sample_in_its_chunk() {
        // 4000 chunks of 1 to 3 samples, a new sample-to-chunk run wherever the count changes (as an interleaved
        // sound track has), every chunk 10,000 octets after the last
        let chunks = 4000u32;
        let per = |c: u32| 1 + (c * 7 / 5) % 3;
        let mut runs = Vec::new();
        for c in 1..=chunks {
            if c == 1 || per(c) != per(c - 1) {
                runs.push((c, per(c)));
            }
        }
        assert!(runs.len() > 3000, "{} runs", runs.len());
        let count: u32 = (1..=chunks).map(per).sum();
        let size = |i: u32| 10 + i % 7;
        let be = |v: &[u32]| v.iter().flat_map(|x| x.to_be_bytes()).collect::<Vec<u8>>();
        let mut stsz = be(&[0, count]);
        stsz.extend(be(&(0..count).map(size).collect::<Vec<_>>()));
        let mut stco = be(&[chunks]);
        stco.extend(be(&(0..chunks).map(|c| 1000 + c * 10_000).collect::<Vec<_>>()));
        let mut stsc = be(&[runs.len() as u32]);
        stsc.extend(be(&runs.iter().flat_map(|&(f, p)| [f, p, 1]).collect::<Vec<_>>()));
        let stts = be(&[1, count, 1024]);
        let stbl = [full_box(b"stsz", &stsz), full_box(b"stco", &stco), full_box(b"stsc", &stsc), full_box(b"stts", &stts)].concat();
        let mut t = Track::default();
        build_samples(&stbl, &mut t, Edit::default(), 1 << 40).unwrap();
        // where each sample should be, chunk by chunk; and the control, each chunk counted as its neighbour's
        let lay = |per_of: &dyn Fn(u32) -> u32| {
            let mut out = Vec::new();
            for c in 1..=chunks {
                let mut off = 1000 + (c as u64 - 1) * 10_000;
                for _ in 0..per_of(c) {
                    let i = out.len() as u32;
                    if i == count {
                        return out;
                    }
                    out.push(off);
                    off += size(i) as u64;
                }
            }
            out
        };
        let got: Vec<u64> = t.samples.iter().map(|s| s.offset).collect();
        assert_eq!(got.len(), count as usize);
        assert_eq!(got, lay(&per));
        assert_ne!(got, lay(&|c: u32| per(c.max(2) - 1)), "the control must not match");
        // a table that starts after chunk 1 is still refused
        let mut late = be(&[1]);
        late.extend(be(&[2, 1, 1]));
        let bad = [full_box(b"stsz", &stsz), full_box(b"stco", &stco), full_box(b"stsc", &late), full_box(b"stts", &stts)].concat();
        let e = build_samples(&bad, &mut Track::default(), Edit::default(), 1 << 40).unwrap_err();
        assert!(e.contains("does not start at chunk 1"), "{e}");
    }

    #[test]
    fn not_mp4_is_an_error() {
        assert!(read(&mut Cursor::new(b"")).is_err());
        assert!(read(&mut Cursor::new(b"hello world, not a movie")).is_err());
        assert!(read(&mut Cursor::new(&[0u8; 64][..])).is_err());
    }

    #[test]
    fn hostile_counts_do_not_allocate() {
        // a moov with an stsz claiming 2^32-1 samples of variable size must fail fast
        let moov_at = B64.windows(4).position(|w| w == b"moov").unwrap() - 4;
        let mut f = B64.to_vec();
        let stsz = f.windows(4).position(|w| w == b"stsz").unwrap();
        f[stsz + 12..stsz + 16].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(read(&mut Cursor::new(&f)).unwrap_err().contains("samples"));
        // a box size larger than the file
        let mut f = B64.to_vec();
        f[moov_at..moov_at + 4].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(read(&mut Cursor::new(&f)).is_err());
    }

    #[test]
    fn the_pasp_box_gives_the_pixels_shape() {
        let pasp = |h: u32, v: u32| [&24u32.to_be_bytes()[..], b"colr", &[0u8; 16], &16u32.to_be_bytes(), b"pasp", &h.to_be_bytes(), &v.to_be_bytes()].concat();
        assert_eq!(pasp_box(&pasp(64, 45)), Some((64, 45)));
        assert_eq!(pasp_box(&pasp(128, 90)), Some((64, 45)));
        assert_eq!(pasp_box(&pasp(0, 1)), None);
        assert_eq!(pasp_box(&pasp(1, 0)), None);
        assert_eq!(pasp_box(&[&24u32.to_be_bytes()[..], b"colr", &[0u8; 16]].concat()), None);
    }

}
