//! Picture subtitles (M11 stage 11g): Blu-ray PGS, DVD subpictures (VobSub), DVB subtitles and DivX XSUB, read
//! from their containers as timed packets, decoded into timed bitmaps, and drawn like any other subtitle overlay.

use crate::near::Near;
use crate::{avi, mkv, mpeg};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    /// Blu-ray Presentation Graphic Stream.
    Pgs,
    /// DVD subpictures (VobSub).
    Dvd,
    /// DVB subtitles (ETSI EN 300 743).
    Dvb,
    /// DivX XSUB (DXSB; DXSA with alpha).
    Xsub { alpha: bool },
}

/// One packet of a picture subtitle stream: its time (ms from the file's start), how long the container says it
/// lasts (Matroska's BlockDuration), and its data.
#[derive(Clone, Debug)]
pub struct Packet {
    pub ms: f64,
    pub dur_ms: Option<f64>,
    pub data: Vec<u8>,
}

/// A picture subtitle track's packets, with what the decoder needs from the container: Matroska's CodecPrivate
/// (a VobSub .idx text, DVB page ids) and the video's size (the space pictures are placed in when the stream says
/// nothing of it).
pub struct Packets {
    pub codec: Codec,
    pub packets: Vec<Packet>,
    pub private: Vec<u8>,
    pub video_size: Option<(u32, u32)>,
}

/// A decoded picture: straight RGBA (`w` x `h`, 4 octets a pixel) placed at (`x`, `y`) of the stream's space.
#[derive(Clone, Debug, PartialEq)]
pub struct Bitmap {
    pub x: i32,
    pub y: i32,
    pub w: u32,
    pub h: u32,
    pub rgba: Vec<u8>,
}

/// Pictures shown together from `start_ms` until `end_ms`.
#[derive(Clone, Debug, PartialEq)]
pub struct Shown {
    pub start_ms: f64,
    pub end_ms: f64,
    pub bitmaps: Vec<Bitmap>,
}

/// A decoded picture subtitle track: what is shown when, and the size of the space the pictures are placed in
/// (they are scaled with it to the picture as shown).
#[derive(Clone, Debug, PartialEq)]
pub struct Pictures {
    pub size: (u32, u32),
    pub shown: Vec<Shown>,
}

/// Decodes a track's packets.
pub fn decode(p: &Packets) -> Pictures {
    let fallback = p.video_size.unwrap_or((720, 576));
    match p.codec {
        Codec::Pgs => {
            let segs: Vec<super::pgs::Segment> = p.packets.iter().flat_map(|k| super::pgs::packet_segments(k.ms, &k.data)).collect();
            let (shown, size) = super::pgs::decode(&segs);
            Pictures { size: size.unwrap_or(fallback), shown }
        }
        Codec::Dvd => {
            let (size, palette) = super::spu::idx_header(&String::from_utf8_lossy(&p.private));
            let palette = palette.unwrap_or(DVD_DEFAULT);
            let mut shown: Vec<Shown> = Vec::new();
            for k in &p.packets {
                if let Some(mut s) = super::spu::decode(&k.data, k.ms, &palette) {
                    if !s.end_ms.is_finite() {
                        s.end_ms = k.dur_ms.map_or(f64::INFINITY, |d| k.ms + d);
                    }
                    shown.push(s);
                }
            }
            end_open(&mut shown);
            Pictures { size: size.or(p.video_size).unwrap_or(fallback), shown }
        }
        Codec::Xsub { alpha } => {
            let mut shown: Vec<Shown> = p.packets.iter().filter_map(|k| super::spu::decode_xsub(&k.data, alpha)).collect();
            shown.sort_by(|a, b| a.start_ms.total_cmp(&b.start_ms));
            Pictures { size: fallback, shown }
        }
        Codec::Dvb => {
            let mut dec = super::dvb::Decoder::default();
            let mut shown: Vec<Shown> = Vec::new();
            for k in &p.packets {
                let Some(s) = dec.packet(k.ms, &k.data) else { continue };
                // a new page replaces what was shown
                if let Some(last) = shown.last_mut() {
                    if last.end_ms > s.start_ms {
                        last.end_ms = s.start_ms;
                    }
                }
                if !s.bitmaps.is_empty() {
                    shown.push(s);
                }
            }
            Pictures { size: dec.size(), shown }
        }
    }
}

/// The 16 colours a DVD subpicture without a palette (one read from a disc's stream, whose palette is in the
/// disc's IFO files) is shown with: black, white, the primaries and greys.
pub const DVD_DEFAULT: [[u8; 3]; 16] = [
    [0, 0, 0], [255, 255, 255], [255, 255, 0], [0, 255, 255], [128, 128, 128], [64, 64, 64], [192, 192, 192], [255, 0, 0],
    [0, 255, 0], [0, 0, 255], [255, 0, 255], [128, 0, 0], [0, 128, 0], [0, 0, 128], [128, 128, 0], [0, 128, 128],
];

/// Pictures without an end of their own stop when the next ones start.
fn end_open(shown: &mut [Shown]) {
    for i in 1..shown.len() {
        let next = shown[i].start_ms;
        if shown[i - 1].end_ms > next {
            shown[i - 1].end_ms = next;
        }
    }
}

/// A .sup file (PGS with its "PG" headers).
pub fn read_sup(file: &[u8]) -> Pictures {
    let (shown, size) = super::pgs::decode(&super::pgs::sup_segments(file));
    Pictures { size: size.unwrap_or((1920, 1080)), shown }
}

fn io<T>(r: std::io::Result<T>) -> Result<T, String> {
    r.map_err(|e| format!("can't read the file: {e}"))
}

/// Picture subtitle track `id` (its number in the track list) of the media file at `path`.
pub fn read_track(path: &Path, id: u64) -> Result<Packets, String> {
    if crate::disc::dvd::is_disc(path) {
        // a DVD title or part: its stream through the disc, its colours from its PGC
        let mut r = io(crate::net::open(path))?;
        let mut p = read_mpeg(&mut r, id)?;
        let pal = crate::disc::dvd::open_reader(path)?.palette();
        let text: Vec<String> = pal.iter().map(|c| format!("{:02x}{:02x}{:02x}", c[0], c[1], c[2])).collect();
        p.private = format!("palette: {}\n", text.join(", ")).into_bytes();
        p.video_size = crate::media::probe(path).ok().and_then(|m| {
            m.tracks.iter().find(|t| t.kind == crate::media::Kind::Video && t.width > 0 && t.height > 0).map(|t| (t.width, t.height))
        });
        return Ok(p);
    }
    let mut r = Near::with_capacity(1 << 16, io(std::fs::File::open(path))?);
    let mut head = [0u8; 12];
    let n = io(r.read(&mut head))?;
    io(r.seek(SeekFrom::Start(0)))?;
    if n >= 4 && head[..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        return read_mkv(&mut r, id);
    }
    if n >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"AVI " {
        return read_avi(&mut r, id);
    }
    let mut p = read_mpeg(&mut r, id)?;
    // the video's size from its headers (a program stream's subpictures say nothing of their frame)
    p.video_size = crate::media::probe(path).ok().and_then(|m| {
        m.tracks.iter().find(|t| t.kind == crate::media::Kind::Video && t.width > 0 && t.height > 0).map(|t| (t.width, t.height))
    });
    Ok(p)
}

fn read_mkv<R: Read + Seek>(r: &mut R, id: u64) -> Result<Packets, String> {
    let m = mkv::read(r)?;
    let e = m.tracks.iter().find(|t| t.number == id && t.kind == 17).ok_or("no such subtitle track")?;
    let codec = match e.codec_id.as_str() {
        "S_HDMV/PGS" => Codec::Pgs,
        "S_VOBSUB" => Codec::Dvd,
        "S_DVBSUB" => Codec::Dvb,
        c => return Err(format!("{c} is not a picture subtitle track reelport reads")),
    };
    let video_size = m.tracks.iter().find_map(|t| t.video.as_ref()).map(|v| (v.width, v.height)).filter(|s| s.0 > 0 && s.1 > 0);
    let mut packets = Vec::new();
    let mut w = mkv::Walker::new(&m, id);
    let mut buf = Vec::new();
    while let Some(f) = w.read(r, &m, &mut buf)? {
        if packets.len() >= 1_000_000 {
            return Err("damaged file: more than a million subtitle frames".into());
        }
        let dur = f.duration.or(e.default_duration.map(|d| d as i64)).map(|ns| ns as f64 / 1e6);
        packets.push(Packet { ms: f.time as f64 / 1e6, dur_ms: dur, data: std::mem::take(&mut buf) });
    }
    Ok(Packets { codec, packets, private: e.private.clone(), video_size })
}

fn read_mpeg<R: Read + Seek>(r: &mut R, id: u64) -> Result<Packets, String> {
    let m = mpeg::read_with(r, true)?;
    let s = m.streams.iter().find(|s| s.number() == id).ok_or("no such subtitle track")?;
    let codec = match s.es {
        mpeg::Es::Pgs => Codec::Pgs,
        mpeg::Es::DvdSub => Codec::Dvd,
        mpeg::Es::DvbSub => Codec::Dvb,
        _ => return Err("not a picture subtitle track reelport reads".into()),
    };
    let t0 = m.program(s.program).map_or(0, |p| p.t0);
    let mut pes = mpeg::PesReader::new(&m, &[s]);
    let mut packets: Vec<Packet> = Vec::new();
    let mut last = t0;
    while let Some(p) = pes.next(r)? {
        if packets.len() >= 1_000_000 {
            return Err("damaged file: more than a million subtitle packets".into());
        }
        match p.pts {
            Some(raw) => {
                last = mpeg::unwrap(raw, last);
                packets.push(Packet { ms: (last - t0) as f64 / 90.0, dur_ms: None, data: p.data });
            }
            // a packet without a time continues the one before (a DVD subpicture split over several packets)
            None => match packets.last_mut() {
                Some(prev) => prev.data.extend_from_slice(&p.data),
                None => continue,
            },
        }
    }
    Ok(Packets { codec, packets, private: Vec::new(), video_size: None })
}

fn read_avi<R: Read + Seek>(r: &mut R, id: u64) -> Result<Packets, String> {
    let a = avi::read(r)?;
    let s = a.streams.iter().find(|s| s.number as u64 == id && s.kind == avi::Kind::Subtitle).ok_or("no such subtitle track")?;
    if !matches!(&s.handler, b"DXSB" | b"DXSA" | b"dxsb" | b"dxsa") {
        return Err("only DivX XSUB subtitle streams are read in AVI".into());
    }
    let alpha = matches!(&s.handler, b"DXSA" | b"dxsa");
    let video_size = a.video().next().map(|v| v.picture_size()).filter(|s| s.0 > 0 && s.1 > 0);
    let mut packets = Vec::new();
    for c in s.chunks.iter().filter(|c| c.size > 0) {
        if packets.len() >= 1_000_000 {
            return Err("damaged file: more than a million subtitle chunks".into());
        }
        let mut data = vec![0u8; c.size as usize];
        io(r.seek(SeekFrom::Start(c.offset)))?;
        io(r.read_exact(&mut data))?;
        // XSUB chunks carry their own times (the text at their start); the decoder reads them
        packets.push(Packet { ms: 0.0, dur_ms: None, data });
    }
    Ok(Packets { codec: Codec::Xsub { alpha }, packets, private: Vec::new(), video_size })
}

/// A VobSub pair: the .idx at `path` (frame size, palette, each subpicture's time and place in the .sub) and the
/// .sub beside it (an MPEG program stream of the subpictures).
pub fn read_vobsub(path: &Path) -> Result<Pictures, String> {
    let idx = String::from_utf8_lossy(&io(std::fs::read(path))?).into_owned();
    let sub = io(std::fs::read(path.with_extension("sub")))?;
    let (size, palette) = super::spu::idx_header(&idx);
    let palette = palette.unwrap_or(DVD_DEFAULT);
    let mut shown = Vec::new();
    // the first track's cues (a second "id:" line starts the next track)
    let mut tracks = 0;
    for line in idx.lines() {
        let line = line.trim();
        if line.starts_with("id:") {
            tracks += 1;
            if tracks > 1 {
                break;
            }
        }
        let Some(rest) = line.strip_prefix("timestamp:") else { continue };
        let mut parts = rest.split(',');
        let t = parts.next().unwrap_or("").trim();
        let pos = parts.next().and_then(|p| p.trim().strip_prefix("filepos:")).and_then(|v| u64::from_str_radix(v.trim(), 16).ok());
        let f: Vec<f64> = t.split(':').filter_map(|v| v.trim().parse().ok()).collect();
        let (Some(pos), [h, m, s, ms]) = (pos, f.as_slice()) else { continue };
        let at = ((h * 60.0 + m) * 60.0 + s) * 1000.0 + ms;
        if let Some(spu) = spu_at(&sub, pos as usize) {
            shown.extend(super::spu::decode(&spu, at, &palette));
        }
    }
    end_open(&mut shown);
    Ok(Pictures { size: size.unwrap_or((720, 576)), shown })
}

/// The subpicture starting at `pos` of a VobSub .sub: the payloads of the private stream 1 packets from there on
/// (their sub-stream octet dropped), until the size its first two octets give is gathered.
fn spu_at(sub: &[u8], mut pos: usize) -> Option<Vec<u8>> {
    let mut out: Vec<u8> = Vec::new();
    let mut want = None;
    let mut guard = 0;
    while pos + 4 <= sub.len() && guard < 4096 {
        guard += 1;
        if sub[pos..pos + 3] != [0, 0, 1] {
            pos += 1;
            continue;
        }
        let id = sub[pos + 3];
        match id {
            // pack header: MPEG-2 (14 octets plus stuffing) or MPEG-1 (12)
            0xBA => {
                if pos + 14 > sub.len() {
                    break;
                }
                pos += if sub[pos + 4] & 0xC0 == 0x40 { 14 + (sub[pos + 13] & 7) as usize } else { 12 };
            }
            _ => {
                if pos + 9 > sub.len() {
                    break;
                }
                let len = u16::from_be_bytes([sub[pos + 4], sub[pos + 5]]) as usize;
                let end = (pos + 6 + len).min(sub.len());
                if id == 0xBD {
                    let body = (pos + 9 + sub[pos + 8] as usize).min(end);
                    if body < end && (0x20..0x40).contains(&sub[body]) {
                        out.extend_from_slice(&sub[body + 1..end]);
                        if want.is_none() && out.len() >= 2 {
                            want = Some(u16::from_be_bytes([out[0], out[1]]) as usize);
                        }
                        if want.is_some_and(|w| out.len() >= w) {
                            out.truncate(want.unwrap_or(out.len()));
                            return Some(out);
                        }
                    }
                }
                pos = end;
            }
        }
    }
    (!out.is_empty()).then_some(out)
}

/// The times the pictures at `t` stay the same: the last start or end at or before it to the next after it.
pub fn span(p: &Pictures, t: f64) -> (f64, f64) {
    let (mut from, mut to) = (f64::NEG_INFINITY, f64::INFINITY);
    for s in &p.shown {
        for edge in [s.start_ms, s.end_ms] {
            if edge <= t {
                from = from.max(edge);
            } else {
                to = to.min(edge);
            }
        }
    }
    (from, to)
}

/// Draws the pictures shown at `t` onto `canvas`, scaled from the stream's space to the canvas (bilinear on
/// premultiplied colour, so edges stay clean).
pub fn draw_at(p: &Pictures, t: f64, canvas: &mut super::draw::Canvas) {
    let (sx, sy) = (canvas.w as f64 / p.size.0.max(1) as f64, canvas.h as f64 / p.size.1.max(1) as f64);
    for s in p.shown.iter().filter(|s| s.start_ms <= t && t < s.end_ms) {
        for b in &s.bitmaps {
            draw_bitmap(b, sx, sy, canvas);
        }
    }
}

fn draw_bitmap(b: &Bitmap, sx: f64, sy: f64, c: &mut super::draw::Canvas) {
    let (bw, bh) = (b.w as usize, b.h as usize);
    if bw == 0 || bh == 0 || b.rgba.len() < bw * bh * 4 {
        return;
    }
    let x0 = ((b.x as f64 * sx).floor() as i32).max(0);
    let y0 = ((b.y as f64 * sy).floor() as i32).max(0);
    let x1 = (((b.x as f64 + bw as f64) * sx).ceil() as i32).min(c.w as i32);
    let y1 = (((b.y as f64 + bh as f64) * sy).ceil() as i32).min(c.h as i32);
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    // a source pixel premultiplied (outside the bitmap: clear)
    let at = |x: isize, y: isize| -> [f32; 4] {
        if x < 0 || y < 0 || x >= bw as isize || y >= bh as isize {
            return [0.0; 4];
        }
        let p = &b.rgba[(y as usize * bw + x as usize) * 4..][..4];
        let a = p[3] as f32 / 255.0;
        [p[0] as f32 * a, p[1] as f32 * a, p[2] as f32 * a, p[3] as f32]
    };
    let exact = (sx - 1.0).abs() < 1e-9 && (sy - 1.0).abs() < 1e-9;
    let mut touched = false;
    for dy in y0..y1 {
        let v = (dy as f64 + 0.5) / sy - b.y as f64 - 0.5;
        let (vy, fy) = (v.floor() as isize, (v - v.floor()) as f32);
        for dx in x0..x1 {
            let s = if exact {
                at(dx as isize - b.x as isize, dy as isize - b.y as isize)
            } else {
                let u = (dx as f64 + 0.5) / sx - b.x as f64 - 0.5;
                let (ux, fx) = (u.floor() as isize, (u - u.floor()) as f32);
                let (p00, p10, p01, p11) = (at(ux, vy), at(ux + 1, vy), at(ux, vy + 1), at(ux + 1, vy + 1));
                std::array::from_fn(|k| (p00[k] * (1.0 - fx) + p10[k] * fx) * (1.0 - fy) + (p01[k] * (1.0 - fx) + p11[k] * fx) * fy)
            };
            if s[3] <= 0.0 {
                continue;
            }
            touched = true;
            // premultiplied "over"
            let keep = 1.0 - s[3] / 255.0;
            let i = dy as usize * c.w + dx as usize;
            if c.overlay {
                let px = &mut c.px[i * 4..i * 4 + 4];
                let src = [s[2], s[1], s[0], s[3]];
                for k in 0..4 {
                    px[k] = (src[k] + px[k] as f32 * keep).round().clamp(0.0, 255.0) as u8;
                }
            } else {
                let px = &mut c.px[i * 3..i * 3 + 3];
                for k in 0..3 {
                    px[k] = (s[k] + px[k] as f32 * keep).round().clamp(0.0, 255.0) as u8;
                }
            }
        }
    }
    if touched {
        c.touch([x0, y0, x1, y1]);
    }
}
