//! Playback on the render thread: frames read by the MP4 or Matroska reader (demux) go through the codec's
//! bookkeeping (h264, hevc, av1, vp9) to the graphics card's decoder (dxva); decoded pictures wait in display order in
//! a short queue and are presented on the vertical blank once the clock (the sound device's) reaches them.
//! Pictures never leave the graphics card. When the graphics card cannot decode an H.264 stream (or software
//! decoding is asked for), reelport's own decoder (soft) decodes on the processor and each picture shown is
//! copied to a texture. HEVC, AV1 and VP9 have no software decoder: a graphics card that cannot decode them stops the
//! file.

use crate::clock::{Clock, Sound};
use crate::demux::{Codec, Demuxer, Video};
use crate::session::{RP_E_DEVICE, RP_E_UNSUPPORTED, RP_EVENT_DEVICE, RP_EVENT_TRACKS};
use crate::{av1, dxva, flags, h264, hevc, mp4, render, soft, vp9, Command, Shared, Snapshot, SoundCmd};
use std::collections::VecDeque;
use std::fs::File;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Decoded pictures kept ready ahead of the clock.
const AHEAD: usize = 3;
/// Decode surfaces beyond the decoded picture buffer: the current picture, the queue, the one on screen and
/// a seek's first picture.
const EXTRA_SURFACES: u32 = 1 + AHEAD as u32 + 1 + 1 + 1;

/// The codec's bookkeeping: parameter sets and the decoded picture buffer.
pub enum Book {
    H264 { params: h264::Params, sps: Box<h264::Sps>, dpb: h264::Dpb, length_size: u8 },
    Hevc { params: hevc::Params, sps: Box<hevc::Sps>, dpb: hevc::Dpb, length_size: u8 },
    /// AV1: the header state and the surface in each of the eight reference slots (each slot holds its surface
    /// once). Frames come out in decoding order, so nothing waits for output.
    Av1 { av1: Box<av1::Av1>, seq: Box<av1::SequenceHeader>, slots: [Option<u32>; 8] },
    /// VP9: the header state, the surface in each of the eight reference slots (held once each) and the first
    /// key frame's header (size, bit depth and colour). Frames come out in decoding order.
    Vp9 { vp9: Box<vp9::Vp9>, slots: [Option<u32>; 8], key: Box<vp9::FrameHeader> },
}

/// H.273 matrix coefficients for a VP9 color_space (7.2.2); CS_UNKNOWN is unspecified (2).
fn vp9_matrix(color_space: u8) -> u8 {
    match color_space {
        1 | 3 => 6,
        2 => 1,
        4 => 7,
        5 => 9,
        _ => 2,
    }
}

impl Book {
    /// Colour as the stream says it (matrix coefficients, full range) and the bits per sample.
    fn colour(&self) -> (u8, bool, u32) {
        match self {
            Book::H264 { sps, .. } => (sps.vui.matrix, sps.vui.full_range, 8),
            Book::Hevc { sps, .. } => (sps.matrix, sps.full_range, sps.bit_depth_luma as u32),
            Book::Av1 { seq, .. } => (seq.matrix_coefficients, seq.color_range, seq.bit_depth),
            Book::Vp9 { key, .. } => (vp9_matrix(key.color_space), key.color_range, key.bit_depth),
        }
    }

    /// Forgets the decoded pictures (a seek); returns the surfaces they held.
    fn clear(&mut self) -> Vec<u32> {
        match self {
            Book::H264 { dpb, .. } => dpb.clear(),
            Book::Hevc { dpb, .. } => dpb.clear(),
            Book::Av1 { av1, slots, .. } => {
                av1.reset();
                slots.iter_mut().filter_map(|s| s.take()).collect()
            }
            Book::Vp9 { vp9, slots, .. } => {
                vp9.reset();
                slots.iter_mut().filter_map(|s| s.take()).collect()
            }
        }
    }

    /// End of stream: every waiting picture in output order as (surface, tag), and the surfaces let go.
    fn flush(&mut self) -> (Vec<(u32, i64)>, Vec<u32>) {
        match self {
            Book::H264 { dpb, .. } => {
                let d = dpb.flush();
                (d.output.iter().map(|f| (f.id, f.tag)).collect(), d.released)
            }
            Book::Hevc { dpb, .. } => {
                let d = dpb.flush();
                (d.output.iter().map(|f| (f.id, f.tag)).collect(), d.released)
            }
            Book::Av1 { .. } | Book::Vp9 { .. } => (Vec::new(), Vec::new()),
        }
    }
}

/// An opened file: the reader, the video track, the codec's parameter sets and the first frame, read on the
/// loader thread.
pub struct Source {
    pub file: File,
    pub demux: Demuxer,
    pub video: Video,
    pub book: Book,
    pub first: Option<(Vec<u8>, i64)>,
}

/// Parameter sets from the configuration record, then from the first frame (streams that carry them in-band).
fn hevc_book(config: &[u8], first: &[u8]) -> Result<Book, String> {
    let c = hevc::parse_hvcc(config)?;
    let mut params = hevc::Params::default();
    for nal in &c.nals {
        params.add(nal)?;
    }
    for nal in mp4::nal_units(first, c.length_size)? {
        if matches!(hevc::nal_header(nal)?.kind, hevc::SPS_NUT | hevc::PPS_NUT) {
            params.add(nal)?;
        }
    }
    let sps = params.sps.iter().flatten().next().cloned().ok_or("the HEVC stream has no sequence parameter set")?;
    hevc::check_supported(&sps)?;
    Ok(Book::Hevc { params, sps: Box::new(sps), dpb: hevc::Dpb::new(), length_size: c.length_size })
}

/// The sequence header from the configuration record (av1C, or Matroska's CodecPrivate), else from the first
/// temporal unit.
fn av1_book(config: &[u8], first: &[u8]) -> Result<Book, String> {
    let from_config = if config.is_empty() { None } else { av1::parse_av1c(config)? };
    let seq = match from_config {
        Some(s) => s,
        None => av1::sequence_header_in(first)?.ok_or("the AV1 stream has no sequence header")?,
    };
    av1::check_supported(&seq)?;
    let state = av1::Av1 { seq: Some(seq.clone()), ..Default::default() };
    Ok(Book::Av1 { av1: Box::new(state), seq: Box::new(seq), slots: [None; 8] })
}

/// The first sample must start with a key frame (the size, bit depth and colour come from it).
fn vp9_book(first: &[u8]) -> Result<Book, String> {
    let key = vp9::key_frame_in(first)?.ok_or("the VP9 stream does not start with a key frame")?;
    Ok(Book::Vp9 { vp9: Box::default(), slots: [None; 8], key: Box::new(key) })
}

/// Opens a file's video track (`choice`: its number; None: the first) and reads its first frame.
pub fn open(path: &Path, choice: Option<u64>, mark: &dyn Fn(&str)) -> Result<Source, String> {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut file = File::open(path).map_err(|e| format!("can't open {name}: {e}"))?;
    mark("file opened");
    let (mut demux, video) = Demuxer::open_choice(&mut file, choice).map_err(|e| format!("{name}: {e}"))?;
    mark("movie read");
    let mut first = Vec::new();
    let packet = demux.next(&mut file, &mut first).map_err(|e| format!("{name}: {e}"))?.ok_or_else(|| format!("{name}: the video track is empty"))?;
    mark("first sample demuxed");
    let book = match video.codec {
        Codec::H264 => {
            let avc = mp4::parse_avcc(&video.config).map_err(|e| format!("{name}: {e}"))?;
            let mut params = h264::Params::default();
            for nal in avc.sps.iter().chain(&avc.pps) {
                params.add(nal)?;
            }
            let sps = h264::parse_sps(&avc.sps[0])?;
            Book::H264 { params, sps: Box::new(sps), dpb: h264::Dpb::new(), length_size: avc.length_size }
        }
        Codec::Hevc => hevc_book(&video.config, &first).map_err(|e| format!("{name}: {e}"))?,
        Codec::Vp9 => vp9_book(&first).map_err(|e| format!("{name}: {e}"))?,
        Codec::Av1 => av1_book(&video.config, &first).map_err(|e| format!("{name}: {e}"))?,
    };
    Ok(Source { file, demux, video, book, first: Some((first, packet.pts)) })
}

/// The decoder in use: the graphics card's, or reelport's own on the processor (with the texture its
/// pictures are copied into for drawing).
pub enum Dec {
    Hw(dxva::Decoder),
    Sw(Box<soft::Decoder>, render::Upload),
}

impl Dec {
    pub fn acquire(&mut self) -> Option<u32> {
        match self {
            Dec::Hw(d) => d.acquire(),
            Dec::Sw(d, _) => d.acquire(),
        }
    }
    pub fn retain(&mut self, id: u32) {
        match self {
            Dec::Hw(d) => d.retain(id),
            Dec::Sw(d, _) => d.retain(id),
        }
    }
    pub fn release(&mut self, id: u32) {
        match self {
            Dec::Hw(d) => d.release(id),
            Dec::Sw(d, _) => d.release(id),
        }
    }
    pub fn free_surfaces(&self) -> usize {
        match self {
            Dec::Hw(d) => d.free_surfaces(),
            Dec::Sw(d, _) => d.free_surfaces(),
        }
    }
    pub fn decode(&mut self, pic: &h264::Picture, cur: &h264::Current, id: u32) -> Result<(), String> {
        match self {
            Dec::Hw(d) => d.decode(pic, cur, id),
            Dec::Sw(d, _) => d.decode(pic, cur, id),
        }
    }
    pub fn decode_hevc(&mut self, pic: &hevc::Picture, cur: &hevc::Current, id: u32) -> Result<(), String> {
        match self {
            Dec::Hw(d) => d.decode_hevc(pic, cur, id),
            Dec::Sw(..) => Err("reelport has no software HEVC decoder".into()),
        }
    }
    pub fn decode_av1(&mut self, seq: &av1::SequenceHeader, frame: &av1::Frame, sample: &[u8], id: u32, slots: &[Option<u32>; 8]) -> Result<(), String> {
        match self {
            Dec::Hw(d) => d.decode_av1(seq, frame, sample, id, slots),
            Dec::Sw(..) => Err("reelport has no software AV1 decoder".into()),
        }
    }
    pub fn decode_vp9(&mut self, frame: &vp9::Frame, data: &[u8], id: u32, slots: &[Option<u32>; 8]) -> Result<(), String> {
        match self {
            Dec::Hw(d) => d.decode_vp9(frame, data, id, slots),
            Dec::Sw(..) => Err("reelport has no software VP9 decoder".into()),
        }
    }
    pub fn made_for(&self) -> (u32, u32, u32) {
        match self {
            Dec::Hw(d) => d.made_for,
            Dec::Sw(d, _) => d.made_for,
        }
    }
    pub fn visible(&self) -> (u32, u32, u32, u32) {
        match self {
            Dec::Hw(d) => d.visible,
            Dec::Sw(d, _) => d.visible,
        }
    }
    pub fn coded(&self) -> (u32, u32) {
        match self {
            Dec::Hw(d) => d.coded,
            Dec::Sw(d, _) => d.coded,
        }
    }
    /// The surface format (NV12 or P010).
    pub fn format(&self) -> u32 {
        match self {
            Dec::Hw(d) => d.format,
            Dec::Sw(..) => crate::sys::DXGI_FORMAT_NV12,
        }
    }
    pub fn label(&self) -> String {
        match self {
            Dec::Hw(d) => d.label.clone(),
            Dec::Sw(d, _) => format!("{}, {} thread{}", d.label, d.threads(), if d.threads() == 1 { "" } else { "s" }),
        }
    }
    /// The texture the renderer samples and how many slices of it hold pictures.
    pub fn source(&self) -> (&crate::sys::Com, u32) {
        match self {
            Dec::Hw(d) => (&d.texture, d.surfaces()),
            Dec::Sw(_, t) => (&t.texture, 1),
        }
    }
    /// Gets picture `id` ready for drawing and returns the texture slice that holds it (the software
    /// decoder's picture is copied to the texture here, waiting for it if it is still being decoded).
    pub fn present(&mut self, context: &crate::sys::Com, id: u32) -> Result<u32, String> {
        match self {
            Dec::Hw(_) => Ok(id),
            Dec::Sw(d, t) => {
                let frame = d.frame(id).ok_or("the picture to show is missing")?;
                let f = frame.get().ok_or("the picture to show is missing")?;
                t.write(context, |y| &f.y[f.yo(0, y)..][..f.width], |y| (&f.u[f.co(0, y)..][..f.width / 2], &f.v[f.co(0, y)..][..f.width / 2]))?;
                Ok(0)
            }
        }
    }
    /// The slice a picture already made ready is in.
    pub fn slice(&self, id: u32) -> u32 {
        match self {
            Dec::Hw(_) => id,
            Dec::Sw(..) => 0,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Pic {
    pub surface: u32,
    pub pts: f64,
    /// The picture's size (VP9 may change it from frame to frame; the top left of the surface holds it).
    pub size: (u32, u32),
}

fn seconds(ns: i64) -> f64 {
    ns as f64 / 1e9
}

/// How many pictures at the front of `queue` the render loop takes now (the last one taken is shown, those
/// before it are dropped): the ones due by `due`, except that a picture is still shown, and the next one left for
/// the next refresh, when that next one would then be less than a frame past its time (a wait for the vertical
/// blank that overran by a refresh leaves two due at once; the next refresh is `refresh` media seconds on). When
/// the screen cannot keep up (or after a stall), pictures give way to the next. All times in media seconds;
/// `newest`: every due picture but the newest is dropped (the stage 8b way, a test switch).
fn due_count(queue: &VecDeque<Pic>, now: f64, due: f64, frame: f64, refresh: f64, newest: bool) -> usize {
    let mut n = 0;
    while queue.get(n).is_some_and(|p| p.pts <= due) {
        if n > 0 && !newest && queue[n].pts > now + refresh - frame {
            break;
        }
        n += 1;
    }
    n
}

/// A command of a batch as the render thread runs it. `stamp`: the newest seek asked by then (Shared::asked's
/// count), which the frames drawn from it on are for; `may_give_up`: nothing after it in the batch reads the
/// position, so a seek it makes may give up to a newer one asked meanwhile.
pub struct Planned {
    pub c: Command,
    pub stamp: u64,
    pub may_give_up: bool,
}

/// One batch of commands, taken with `asked` (the seeks asked up to its last): a Seek, SeekFast or Stop that a
/// later one in the batch replaces, with nothing but Pause and PauseAt between (neither reads the position), is left
/// out (a Stop leaves its pause behind). Also how many were left out.
pub fn plan(commands: Vec<Command>, asked: u64) -> (Vec<Planned>, u64) {
    let seeks = commands.iter().filter(|c| c.seeks()).count() as u64;
    let mut stamp = asked.saturating_sub(seeks);
    let mut out: Vec<Option<Planned>> = commands
        .into_iter()
        .map(|c| {
            stamp += c.seeks() as u64;
            Some(Planned { c, stamp, may_give_up: false })
        })
        .collect();
    // from the end: whether a later seek replaces this one, and whether anything after it reads the position
    let (mut replaced, mut free, mut dropped) = (false, true, 0);
    for slot in out.iter_mut().rev() {
        let Some(p) = slot.as_mut() else { continue };
        p.may_give_up = free;
        let gone = match p.c {
            Command::Pause | Command::PauseAt(_) => false,
            Command::Seek(..) | Command::SeekFast(..) | Command::Stop if replaced => true,
            Command::Seek(..) | Command::SeekFast(..) | Command::Stop => {
                replaced = true;
                false
            }
            _ => {
                (replaced, free) = (false, false);
                false
            }
        };
        if gone {
            dropped += 1;
            if matches!(p.c, Command::Stop) {
                p.c = Command::Pause;
            } else {
                *slot = None;
            }
        }
    }
    (out.into_iter().flatten().collect(), dropped)
}

/// Decoding state: the reader's position, the codec's bookkeeping, the decoder and the display queue.
pub struct Stream {
    pub src: Source,
    pub dec: Dec,
    buf: Vec<u8>,
    /// Decoded pictures in display order, each holding its surface once.
    pub queue: VecDeque<Pic>,
    /// Pictures that come out earlier than this are not shown (a seek's way to the exact frame).
    pub skip_before: f64,
    pub eos: bool,
    started: bool,
    last_out: f64,
    /// The latest picture time decoded since the last restart, shown or not (a seek past the last picture goes back
    /// to it).
    pub last_seen: f64,
    pub order_errors: u64,
    pub decoded: u64,
    /// Pictures before a seek's target that nothing refers to, not decoded.
    pub skipped: u64,
    pub frame: f64,
    /// The size of the picture in each surface, when it is not the decoder's visible size (VP9).
    sizes: Vec<(u32, u32)>,
    /// Files with decoding times only (AVI) or with presentation times on some pictures only (MPEG): the last IDR
    /// picture's decoding time, or the last picture's own presentation time, and its picture order count, which
    /// the later pictures' presentation times count from (H.264: two counts a frame; HEVC: one).
    anchor: Option<(i64, i32)>,
    /// The frame being decoded came with its own presentation time (`demux::Packet::exact`).
    exact: bool,
}

impl Stream {
    pub fn new(src: Source, dec: Dec) -> Stream {
        let frame = src.video.frame.max(1e-3);
        Stream {
            src,
            dec,
            buf: Vec::new(),
            queue: VecDeque::new(),
            skip_before: f64::NEG_INFINITY,
            eos: false,
            started: false,
            last_out: f64::NEG_INFINITY,
            last_seen: f64::NEG_INFINITY,
            order_errors: 0,
            decoded: 0,
            skipped: 0,
            frame,
            sizes: Vec::new(),
            anchor: None,
            exact: false,
        }
    }

    /// The size of the picture in surface `id`.
    pub fn size_of(&self, id: u32) -> (u32, u32) {
        let (_, _, w, h) = self.dec.visible();
        self.sizes.get(id as usize).copied().filter(|s| s.0 > 0).unwrap_or((w, h))
    }

    pub fn duration(&self) -> f64 {
        self.src.video.duration
    }

    /// Starts decoding again at the keyframe at or before `t`; returns that keyframe's presentation time.
    pub fn restart_at(&mut self, t: f64) -> Result<f64, String> {
        for id in self.src.book.clear() {
            self.dec.release(id);
        }
        while let Some(p) = self.queue.pop_front() {
            self.dec.release(p.surface);
        }
        self.eos = false;
        self.last_out = f64::NEG_INFINITY;
        self.last_seen = f64::NEG_INFINITY;
        self.anchor = None;
        // the first frame read at open is the first keyframe: keep it when starting from there
        if !self.started {
            if let Some((_, pts)) = &self.src.first {
                if t <= seconds(*pts) {
                    self.started = true;
                    return Ok(seconds(*pts));
                }
            }
        }
        self.started = true;
        self.src.first = None;
        self.src.demux.seek(&mut self.src.file, t)
    }

    /// Output frames (surface, tag) go to the display queue; released surfaces back to the decoder.
    fn take(&mut self, output: Vec<(u32, i64)>, released: Vec<u32>) {
        for (id, tag) in output {
            let pts = seconds(tag);
            self.last_seen = self.last_seen.max(pts);
            if pts < self.skip_before {
                continue;
            }
            if pts <= self.last_out {
                self.order_errors += 1;
            }
            self.last_out = pts;
            self.dec.retain(id);
            let size = self.size_of(id);
            self.queue.push_back(Pic { surface: id, pts, size });
        }
        for id in released {
            self.dec.release(id);
        }
    }

    /// Decodes the next frame; returns the surface it went to (None at the end, where the remaining
    /// pictures are output, or when the frame gave no picture).
    pub fn decode_next(&mut self) -> Result<Option<Pic>, String> {
        loop {
            let (mut buf, tag) = match self.src.first.take() {
                Some(f) => {
                    self.exact = false;
                    f
                }
                None => {
                    let mut buf = std::mem::take(&mut self.buf);
                    buf.clear();
                    match self.src.demux.next(&mut self.src.file, &mut buf)? {
                        Some(p) => {
                            self.exact = p.exact;
                            (buf, p.pts)
                        }
                        None => {
                            self.buf = buf;
                            if !self.eos {
                                let (out, released) = self.src.book.flush();
                                self.take(out, released);
                                self.eos = true;
                            }
                            return Ok(None);
                        }
                    }
                }
            };
            let r = self.decode_sample(&buf, tag);
            buf.clear();
            self.buf = buf;
            if let Some(p) = r? {
                return Ok(Some(p));
            }
        }
    }

    fn decode_sample(&mut self, data: &[u8], tag: i64) -> Result<Option<Pic>, String> {
        let mut tag = tag;
        let pts = seconds(tag);
        let surface;
        match &mut self.src.book {
            Book::H264 { params, dpb, length_size, .. } => {
                let nals = mp4::nal_units(data, *length_size)?;
                let Some(pic) = h264::access_unit(params, &nals)? else { return Ok(None) };
                if pic.nal.ref_idc == 0 && pts < self.skip_before {
                    // on the way to a seek's target: nothing refers to this picture and it is not shown
                    self.skipped += 1;
                    return Ok(None);
                }
                if dxva::shape(&pic.sps) != self.dec.made_for() {
                    return Err("the picture size changes inside the stream (not supported yet)".into());
                }
                let mut done = h264::Done::default();
                let cur = dpb.begin(&pic.sps, pic.nal, &pic.header, &mut done)?;
                let (out, rel) = (done.output.iter().map(|f| (f.id, f.tag)).collect(), done.released);
                self.take(out, rel);
                if self.src.video.derive_pts {
                    // the decoding time of the IDR picture is its presentation time (a picture with its own
                    // presentation time likewise); the others are placed by their picture order count from it
                    let poc = cur.top_poc.min(cur.bottom_poc);
                    if self.exact || cur.idr || self.anchor.is_none() {
                        self.anchor = Some((tag, poc));
                    }
                    let (t0, p0) = self.anchor.unwrap_or((tag, poc));
                    tag = t0 + ((poc - p0) as f64 * 0.5 * self.frame * 1e9).round() as i64;
                }
                let id = self.dec.acquire().ok_or("no free decode surface")?;
                if let Err(e) = self.dec.decode(&pic, &cur, id) {
                    self.dec.release(id);
                    return Err(e);
                }
                self.decoded += 1;
                surface = id;
                let Book::H264 { dpb, .. } = &mut self.src.book else { unreachable!() };
                let done = dpb.finish(&cur, id, tag);
                self.take(done.output.iter().map(|f| (f.id, f.tag)).collect(), done.released);
            }
            Book::Hevc { params, dpb, length_size, .. } => {
                let nals = mp4::nal_units(data, *length_size)?;
                let Some(pic) = hevc::access_unit(params, &nals)? else { return Ok(None) };
                if pic.nal.is_slnr() && pic.sps.max_sub_layers_minus1 == 0 && pts < self.skip_before {
                    // a sub-layer non-reference picture in a single-layer stream: nothing refers to it
                    self.skipped += 1;
                    return Ok(None);
                }
                if hevc_shape(&pic.sps) != self.dec.made_for() {
                    return Err(format!(
                        "the picture size changes inside the stream to {}x{} (not supported yet)",
                        pic.sps.width, pic.sps.height
                    ));
                }
                let mut done = hevc::Done::default();
                let begun = dpb.begin(&pic, &mut done)?;
                let (out, rel) = (done.output.iter().map(|f| (f.id, f.tag)).collect(), done.released);
                self.take(out, rel);
                let Some(cur) = begun else {
                    // a leading picture that cannot be decoded after a seek (RASL), or one before the first keyframe
                    self.skipped += 1;
                    return Ok(None);
                };
                if self.src.video.derive_pts {
                    // as for H.264, with one picture order count a frame
                    if self.exact || pic.nal.is_irap() || self.anchor.is_none() {
                        self.anchor = Some((tag, cur.poc));
                    }
                    let (t0, p0) = self.anchor.unwrap_or((tag, cur.poc));
                    tag = t0 + ((cur.poc - p0) as f64 * self.frame * 1e9).round() as i64;
                }
                let id = self.dec.acquire().ok_or("no free decode surface")?;
                if let Err(e) = self.dec.decode_hevc(&pic, &cur, id) {
                    self.dec.release(id);
                    return Err(e);
                }
                self.decoded += 1;
                surface = id;
                let Book::Hevc { dpb, .. } = &mut self.src.book else { unreachable!() };
                let done = dpb.finish(&cur, id, tag);
                self.take(done.output.iter().map(|f| (f.id, f.tag)).collect(), done.released);
            }
            Book::Av1 { .. } => return self.decode_av1(data, tag),
            Book::Vp9 { .. } => return self.decode_vp9(data, tag),
        }
        Ok(Some(Pic { surface, pts: seconds(tag), size: self.size_of(surface) }))
    }

    /// One AV1 temporal unit: its frames decoded in order, each refreshing the slots it names; the frame it shows
    /// goes out with the sample's time. Returns the picture shown (None when the unit gave none: frames before
    /// the first key frame, or skipped on the way to a seek's target).
    fn decode_av1(&mut self, data: &[u8], tag: i64) -> Result<Option<Pic>, String> {
        let pts = seconds(tag);
        let Book::Av1 { av1, seq, slots } = &mut self.src.book else { unreachable!() };
        let jobs = av1.temporal_unit(data)?;
        if let Some(s) = &av1.seq {
            **seq = s.clone();
        }
        let skip_before = self.skip_before;
        // on the way to a seek's target: a frame nothing refers to is not decoded (it is not shown either)
        let skip = |h: &av1::FrameHeader| h.refresh_frame_flags == 0 && pts < skip_before;
        let (done, result) = av1::play(jobs, slots, &mut Av1Target { dec: &mut self.dec, seq, data }, &skip);
        self.decoded += done.decoded;
        self.skipped += done.skipped;
        let shown = done.shown.filter(|_| result.is_ok());
        self.take(shown.map(|id| (id, tag)).into_iter().collect(), done.held);
        result?;
        Ok(shown.map(|surface| Pic { surface, pts, size: self.size_of(surface) }))
    }

    /// One VP9 sample: its frames (a superframe's one by one) decoded in order, each refreshing the slots it
    /// names; the frame it shows goes out with the sample's time.
    fn decode_vp9(&mut self, data: &[u8], tag: i64) -> Result<Option<Pic>, String> {
        let pts = seconds(tag);
        let Book::Vp9 { vp9, slots, key } = &mut self.src.book else { unreachable!() };
        let jobs = vp9.sample(data)?;
        let skip_before = self.skip_before;
        // on the way to a seek's target: a frame nothing refers to is not decoded (it is not shown either)
        let skip = |h: &vp9::FrameHeader| h.refresh_frame_flags == 0 && pts < skip_before;
        let mut t = Vp9Target { dec: &mut self.dec, data, key, sizes: &mut self.sizes };
        let (done, result) = vp9::play(jobs, slots, &mut t, &skip);
        self.decoded += done.decoded;
        self.skipped += done.skipped;
        let shown = done.shown.filter(|_| result.is_ok());
        self.take(shown.map(|id| (id, tag)).into_iter().collect(), done.held);
        result?;
        Ok(shown.map(|surface| Pic { surface, pts, size: self.size_of(surface) }))
    }
}

/// The decoder as the VP9 reference bookkeeping (vp9::play) uses it.
struct Vp9Target<'a> {
    dec: &'a mut Dec,
    data: &'a [u8],
    key: &'a vp9::FrameHeader,
    sizes: &'a mut Vec<(u32, u32)>,
}

impl vp9::Target for Vp9Target<'_> {
    fn acquire(&mut self) -> Option<u32> {
        self.dec.acquire()
    }
    fn retain(&mut self, id: u32) {
        self.dec.retain(id);
    }
    fn release(&mut self, id: u32) {
        self.dec.release(id);
    }
    fn decode(&mut self, frame: &vp9::Frame, id: u32, slots: &[Option<u32>; vp9::NUM_REF_FRAMES]) -> Result<(), String> {
        let h = &frame.header;
        if h.bit_depth != self.key.bit_depth {
            return Err(format!("the bit depth changes inside the stream to {} (not supported)", h.bit_depth));
        }
        let data = self.data.get(frame.offset..frame.offset + frame.size).ok_or("damaged stream: a frame is outside its sample")?;
        self.dec.decode_vp9(frame, data, id, slots)?;
        let i = id as usize;
        if self.sizes.len() <= i {
            self.sizes.resize(i + 1, (0, 0));
        }
        self.sizes[i] = (h.width, h.height);
        Ok(())
    }
}

/// The decoder as the AV1 reference bookkeeping (av1::play) uses it.
struct Av1Target<'a> {
    dec: &'a mut Dec,
    seq: &'a av1::SequenceHeader,
    data: &'a [u8],
}

impl av1::Target for Av1Target<'_> {
    fn acquire(&mut self) -> Option<u32> {
        self.dec.acquire()
    }
    fn retain(&mut self, id: u32) {
        self.dec.retain(id);
    }
    fn release(&mut self, id: u32) {
        self.dec.release(id);
    }
    fn decode(&mut self, frame: &av1::Frame, id: u32, slots: &[Option<u32>; av1::NUM_REF_FRAMES]) -> Result<(), String> {
        let h = &frame.header;
        let (_, _, vw, vh) = self.dec.visible();
        if (h.upscaled_width, h.frame_height) != (vw, vh) {
            return Err(format!("the picture size changes inside the stream to {}x{} (not supported yet)", h.upscaled_width, h.frame_height));
        }
        self.dec.decode_av1(self.seq, frame, self.data, id, slots)
    }
}

/// Picture size and DPB need of an HEVC SPS, compared to decide whether a decoder still fits.
fn hevc_shape(sps: &hevc::Sps) -> (u32, u32, u32) {
    (sps.width, sps.height, sps.dpb_frames())
}

/// Makes the decoder and the stream for an opened source on a device.
pub fn stream_for(dev: &render::Device, mut src: Source, f: u32) -> Result<Stream, String> {
    if f & flags::TEST_AVI_CHUNK_PERIOD != 0 && src.video.derive_pts {
        src.video.frame = src.video.chunk;
    }
    if f & flags::TEST_MPEG_DTS != 0 {
        src.demux.test_decode_times();
    }
    let mut why = String::new();
    let sps = match &src.book {
        Book::H264 { sps, .. } => (**sps).clone(),
        Book::Hevc { sps, .. } => {
            if f & flags::SOFTWARE != 0 {
                return Err("reelport has no software HEVC decoder (the graphics card decodes HEVC)".into());
            }
            let profile = if sps.bit_depth_luma == 10 { dxva::HEVC_MAIN10 } else { dxva::HEVC_MAIN };
            let coded = (sps.width.next_multiple_of(16), sps.height.next_multiple_of(16));
            let dec = dxva::Decoder::new_for(&dev.device, &dev.context, &profile, coded, sps.visible(), sps.dpb_frames() + EXTRA_SURFACES, hevc_shape(sps), &dev.adapter)
                .map_err(|e| format!("{e} (reelport has no software HEVC decoder)"))?;
            return Ok(Stream::new(src, Dec::Hw(dec)));
        }
        Book::Vp9 { key, .. } => {
            if f & flags::SOFTWARE != 0 {
                return Err("reelport has no software VP9 decoder (the graphics card decodes VP9)".into());
            }
            let profile = if key.bit_depth == 10 { dxva::VP9_PROFILE2 } else { dxva::VP9_PROFILE0 };
            // surfaces as large as the largest picture the container or the first key frame names
            let (w, h) = (key.width.max(src.video.width), key.height.max(src.video.height));
            let coded = (w.next_multiple_of(16), h.next_multiple_of(16));
            let visible = (0, 0, key.width, key.height);
            let surfaces = vp9::NUM_REF_FRAMES as u32 + EXTRA_SURFACES;
            let dec = dxva::Decoder::new_for(&dev.device, &dev.context, &profile, coded, visible, surfaces, (w, h, key.bit_depth), &dev.adapter)
                .map_err(|e| format!("{e} (reelport has no software VP9 decoder)"))?;
            return Ok(Stream::new(src, Dec::Hw(dec)));
        }
        Book::Av1 { seq, .. } => {
            if f & flags::SOFTWARE != 0 {
                return Err("reelport has no software AV1 decoder (the graphics card decodes AV1)".into());
            }
            let profile = if seq.bit_depth == 10 { dxva::AV1_MAIN10 } else { dxva::AV1_MAIN };
            let coded = (seq.max_width.next_multiple_of(16), seq.max_height.next_multiple_of(16));
            let visible = (0, 0, seq.max_width, seq.max_height);
            let surfaces = av1::NUM_REF_FRAMES as u32 + EXTRA_SURFACES;
            let dec = dxva::Decoder::new_for(&dev.device, &dev.context, &profile, coded, visible, surfaces, (seq.max_width, seq.max_height, seq.bit_depth), &dev.adapter)
                .map_err(|e| format!("{e} (reelport has no software AV1 decoder)"))?;
            return Ok(Stream::new(src, Dec::Hw(dec)));
        }
    };
    if f & flags::SOFTWARE == 0 {
        match dxva::Decoder::new(&dev.device, &dev.context, &sps, EXTRA_SURFACES, &dev.adapter) {
            Ok(dec) => return Ok(Stream::new(src, Dec::Hw(dec))),
            Err(e) => why = e,
        }
    }
    // reelport's own decoder: asked for, or the graphics card cannot decode this stream
    let mut dec = soft::Decoder::new(&sps, sps.dpb_frames() + EXTRA_SURFACES).map_err(|e| if why.is_empty() { e } else { format!("{why}; {e}") })?;
    // enough threads to keep up with the picture rate, no more (each one costs a little)
    let rate = (sps.width_mbs * sps.height_mbs()) as f64 / src.video.frame.max(1e-3);
    dec.set_threads(if rate > 1.0e6 {
        4
    } else if rate > 4.0e5 {
        2
    } else {
        1
    });
    let upload = render::Upload::new(&dev.device, dec.coded)?;
    Ok(Stream::new(src, Dec::Sw(Box::new(dec), upload)))
}

fn ms_since(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

/// The render thread: device, decoder, first picture, then playback until the window closes.
pub fn run(shared: &Shared) -> Result<(), String> {
    let f = shared.flags;
    if f & flags::TEST_PANIC != 0 {
        panic!("the fuzz's control: a panic on the render thread");
    }
    if f & flags::SEQUENTIAL != 0 {
        drop(shared.wait_for(|s| s.shown));
    }
    // SAFETY: joins this thread to the multithreaded apartment (the sound clock is called from here)
    unsafe { crate::sys::CoInitializeEx(std::ptr::null_mut(), crate::sys::COINIT_MULTITHREADED) };
    shared.mark("device start");
    let dev = render::create_device(f, &|m| shared.mark(m));
    shared.update(|s| s.device_ready = true);
    let mut r = render::Renderer::new(dev?)?;
    if f & flags::TEST_LEAK_TEXTURE != 0 {
        // the memory check's control: a 1 MB texture nobody releases (it keeps the device alive too)
        std::mem::forget(render::test_texture(&r.device().device)?);
    }
    shared.mark("device ready");
    let (hwnd, src) = {
        let mut s = shared.wait_for(|s| s.window_done && s.source.is_some());
        if s.closing {
            return Ok(());
        }
        (s.hwnd, s.source.take())
    };
    let src = src.ok_or("no source")?.map_err(|e| format!("open failed: {e}"))?;
    let (matrix, full_range, bits) = src.book.colour();
    // the container says what the stream leaves unspecified (matrix coefficients 2)
    let matrix = if matrix == 2 { src.video.matrix.unwrap_or(2) } else { matrix };
    let full_range = full_range || src.video.full_range == Some(true);
    let reader = src.demux.describe();
    let rotation = src.video.rotation;
    let mut st = stream_for(r.device(), src, f)?;
    shared.mark("decoder ready");
    let visible = st.dec.visible();
    let colour = render::colour_bits(matrix, full_range, visible, st.dec.coded(), if st.dec.format() == crate::sys::DXGI_FORMAT_P010 { bits.max(10) } else { 8 });
    {
        let (texture, slices) = st.dec.source();
        r.set_source(texture, slices, st.dec.format(), &colour, (visible.2, visible.3))?;
    }
    let host = shared.win.frames.clone();
    if host.is_some() && rotation != 0 {
        // frames for the host come turned as the file says (a phone's upright video stands up)
        r.set_turn(rotation)?;
    }
    let black = f & flags::BLACK != 0;
    if let Ok(mut s) = shared.stats.lock() {
        s.decoder = format!("{}; {} {}", st.dec.label(), st.src.video.codec.name(), reader);
        s.duration = st.duration();
        s.size = (visible.2, visible.3);
    }
    // the first picture: the keyframe at or before the start, shown as soon as it is decoded
    let start = st.restart_at(shared.start)?;
    let first = loop {
        match st.decode_next()? {
            Some(p) => break p,
            None if st.eos => return Err("the video track has no picture".into()),
            None => {}
        }
    };
    st.skip_before = first.pts + st.frame / 2.0;
    // a stream with no reordering outputs its picture as it decodes it, so the first picture is also queued
    // (before skip_before rose): it is the one on screen, not the next, or the first step on showed it again
    while st.queue.front().is_some_and(|q| q.pts < st.skip_before) {
        if let Some(q) = st.queue.pop_front() {
            st.dec.release(q.surface);
        }
    }
    st.dec.retain(first.surface);
    shared.mark("first frame decoded");
    match host {
        Some(out) => {
            r.attach_host(out);
            shared.mark("frames for the host");
        }
        None => {
            let (w, h) = render::client_size(hwnd);
            r.attach(hwnd, w, h)?;
            shared.mark("swap chain ready");
        }
    }
    // a start after the keyframe: the keyframe is a preview, the exact frame follows
    let to_exact = shared.start > first.pts + st.frame / 2.0;
    r.preview = to_exact;
    let slice = st.dec.present(&r.device().context, first.surface)?;
    r.draw(if black { None } else { Some(slice) }, 0, first.pts)?;
    shared.trace.mark("first present returned");
    // paused or not from the first look on (the state is read as soon as the picture is up)
    if let Ok(mut s) = shared.stats.lock() {
        s.paused = f & flags::START_PAUSED != 0;
    }
    shared.presented.store(true, Ordering::Release);
    shared.write_trace();
    if f & flags::SHOW_AFTER_PRESENT != 0 {
        // SAFETY: posting to a window this library made; a closed window just drops the message
        unsafe { crate::sys::PostMessageW(hwnd, render::MSG_SHOW, 0, 0) };
    }
    let look = (matrix, full_range, bits, (visible.2, visible.3));
    let mut p = Playback {
        st,
        clock: Clock::new(),
        shown: first,
        black,
        vsync: 1.0 / 60.0,
        last_wait: None,
        timer: crate::sys::Timer::new(),
        look,
        sound_gen: 0,
        held_counted: false,
        pause_at: None,
        seen: 0,
        may_give_up: true,
    };
    p.calibrate(&mut r);
    shared.mark(&format!("vertical blank every {:.2} ms", p.vsync * 1000.0));
    if let Ok(mut s) = shared.stats.lock() {
        s.shown += 1;
    }
    // a sound device already open: the clock is the sound's from the first picture on (sound and picture start
    // together); else the counter's until the device is ready
    let (ready, gen) = shared.state.lock().map(|s| (s.sound.clone(), s.sound_gen)).unwrap_or((None, 0));
    p.sound_gen = gen;
    let sound_pending = ready.is_none();
    if let Some(found) = ready {
        if let Some(snd) = found {
            p.clock.use_sound(snd);
        }
        if let Ok(mut s) = shared.stats.lock() {
            s.clock = p.clock.source();
        }
    }
    p.clock.set_speed(shared.get_controls().speed);
    let from = start.max(first.pts);
    if shared.flags & flags::START_PAUSED != 0 {
        p.clock.set(from);
    } else {
        p.clock.play_from(from);
    }
    // a start after the keyframe: on from it (it is decoded and on show already) to the exact frame
    if to_exact {
        let t = shared.start.min((p.st.duration() - p.st.frame).max(0.0));
        p.st.skip_before = t - p.st.frame / 2.0;
        p.land(shared, &mut r, t, Instant::now(), true, Key { pts: first.pts, pic: first, shown: true, ms: 0.0 })?;
    }
    p.run(shared, &mut r, sound_pending)
}

/// NV12 or P010 (tightly packed, as dxva::read_back_at gives them) to BGRA with the stream's matrix and range.
pub fn to_bgra(data: &[u8], w: u32, h: u32, p010: bool, matrix: u8, full_range: bool) -> Vec<u8> {
    // the renderer's rule (unspecified: by the stored size)
    let (kr, kb) = render::luma_weights(matrix, w, h);
    let (w, h) = (w as usize, h as usize);
    let kg = 1.0 - kr - kb;
    let bytes = if p010 { 2 } else { 1 };
    let sample = |i: usize| -> f64 {
        if p010 {
            let v = u16::from_le_bytes([data.get(2 * i).copied().unwrap_or(0), data.get(2 * i + 1).copied().unwrap_or(0)]);
            (v >> 6) as f64 / 1023.0 * 255.0
        } else {
            data.get(i).copied().unwrap_or(0) as f64
        }
    };
    let _ = bytes;
    let (y_off, y_scale, c_scale) = if full_range { (0.0, 1.0 / 255.0, 1.0 / 255.0) } else { (16.0, 1.0 / 219.0, 1.0 / 224.0) };
    let mut out = vec![0u8; w * h * 4];
    let chroma = w * h;
    for y in 0..h {
        for x in 0..w {
            let yy = (sample(y * w + x) - y_off) * y_scale;
            let ci = chroma + (y / 2) * w + (x / 2) * 2;
            let cb = (sample(ci) - 128.0) * c_scale;
            let cr = (sample(ci + 1) - 128.0) * c_scale;
            let r = yy + 2.0 * (1.0 - kr) * cr;
            let b = yy + 2.0 * (1.0 - kb) * cb;
            let g = (yy - kr * r - kb * b) / kg;
            let o = (y * w + x) * 4;
            let q = |v: f64| (v * 255.0).round().clamp(0.0, 255.0) as u8;
            out[o] = q(b);
            out[o + 1] = q(g);
            out[o + 2] = q(r);
            out[o + 3] = 255;
        }
    }
    out
}

struct Playback {
    st: Stream,
    clock: Clock,
    shown: Pic,
    black: bool,
    /// Estimated time between vertical blanks.
    vsync: f64,
    last_wait: Option<Instant>,
    timer: crate::sys::Timer,
    /// Matrix coefficients, full range, bits per sample and the picture size the renderer is set up for.
    look: (u8, bool, u32, (u32, u32)),
    /// The sound device hand-over count last seen (another device: the clock moves to it).
    sound_gen: u64,
    /// The picture on screen was counted as held (shown on past the next one's time).
    held_counted: bool,
    /// Pause on the first picture at or after this time (Command::PauseAt).
    pause_at: Option<f64>,
    /// Shared::asked when the commands being run were taken: once it moves on, a newer seek (or closing) waits.
    seen: u64,
    /// Nothing after the command being run (in its batch) reads the position: a seek it makes may give up.
    may_give_up: bool,
}

/// A seek's keyframe: its time, the picture it was decoded into, whether that is on show, and when it was (ms
/// after the seek was asked).
struct Key {
    pts: f64,
    pic: Pic,
    shown: bool,
    ms: f64,
}

/// A picture this close before the pause-at time counts as at it (times read from a file are rounded).
const PAUSE_AT_SLACK: f64 = 1e-3;

impl Playback {
    /// A newer seek, a stop or closing was asked after the commands being run were taken.
    fn superseded(&self, shared: &Shared) -> bool {
        shared.asked.load(Ordering::Acquire) != self.seen
    }

    /// A seek on its way to its frame stops here: a newer one was asked and nothing between needs this one's.
    fn give_up(&self, shared: &Shared) -> bool {
        self.may_give_up && self.superseded(shared)
    }

    /// Shows `pic` (`preview`: a seek's keyframe on the way to its frame; frames for the host say so).
    fn show(&mut self, r: &mut render::Renderer, pic: Pic, preview: bool) -> Result<(), String> {
        r.preview = preview;
        if pic.size != self.look.3 {
            // a VP9 picture of another size: the renderer samples the part of the surface it fills
            let (matrix, full_range, bits, _) = self.look;
            let p010 = self.st.dec.format() == crate::sys::DXGI_FORMAT_P010;
            let colour = render::colour_bits(matrix, full_range, (0, 0, pic.size.0, pic.size.1), self.st.dec.coded(), if p010 { bits.max(10) } else { 8 });
            let (texture, slices) = self.st.dec.source();
            r.set_source(texture, slices, self.st.dec.format(), &colour, pic.size)?;
            self.look.3 = pic.size;
        }
        let slice = self.st.dec.present(&r.device().context, pic.surface)?;
        r.draw(if self.black { None } else { Some(slice) }, 0, pic.pts)?;
        let old = std::mem::replace(&mut self.shown, pic);
        self.st.dec.release(old.surface);
        self.held_counted = false;
        Ok(())
    }

    fn set_stopped(&self, shared: &Shared, stopped: bool) {
        if let Ok(mut s) = shared.stats.lock() {
            s.stopped = stopped;
        }
    }

    /// Played to the end (nothing more to show).
    fn at_end(&self) -> bool {
        self.st.eos && self.st.queue.is_empty() && self.clock.now() >= self.st.duration() - self.st.frame
    }

    /// The picture on screen read back from the graphics card (or the software decoder) as BGRA.
    fn snapshot(&self, r: &render::Renderer) -> Result<Snapshot, String> {
        let pic = self.shown;
        let (w, h) = pic.size;
        let (data, p010) = match &self.st.dec {
            Dec::Hw(d) => (dxva::read_back_at(&r.device().device, &r.device().context, d, pic.surface, (0, 0, w, h))?, d.format == crate::sys::DXGI_FORMAT_P010),
            Dec::Sw(d, _) => {
                let frame = d.frame(pic.surface).ok_or("the picture on screen is missing")?;
                let mut v = Vec::new();
                frame.get().ok_or("the picture on screen is missing")?.write_nv12(self.st.dec.visible(), &mut v);
                (v, false)
            }
        };
        let (matrix, full_range, _, _) = self.look;
        Ok(Snapshot { width: w, height: h, pts: pic.pts, bgra: to_bgra(&data, w, h, p010, matrix, full_range) })
    }

    /// One frame on (paused), or back (an exact seek to the frame before, showing nothing on the way: the
    /// keyframe a seek shows first would flash an earlier picture between the two frames).
    fn step(&mut self, shared: &Shared, r: &mut render::Renderer, n: i32) -> Result<(), String> {
        self.clock.pause();
        self.set_stopped(shared, false);
        if n < 0 {
            let t = (self.shown.pts - self.st.frame).max(0.0);
            return self.seek(shared, r, t, Instant::now(), true, false);
        }
        while self.st.queue.is_empty() && !self.st.eos {
            self.st.decode_next()?;
        }
        if let Some(p) = self.st.queue.pop_front() {
            self.show(r, p, false)?;
            self.clock.set(p.pts);
            if let Ok(mut s) = shared.stats.lock() {
                s.shown += 1;
            }
        }
        Ok(())
    }

    fn run(&mut self, shared: &Shared, r: &mut render::Renderer, mut sound_pending: bool) -> Result<(), String> {
        let mut vblanks = 0u32;
        loop {
            let (commands, resize, closing, sound) = {
                let mut s = shared.state.lock().unwrap_or_else(|e| e.into_inner());
                // the sound device once it is ready, and any device the sound thread moves to later
                let sound = if (sound_pending && s.sound.is_some()) || (!sound_pending && s.sound_gen != self.sound_gen) {
                    self.sound_gen = s.sound_gen;
                    s.sound.clone()
                } else {
                    None
                };
                self.seen = shared.asked.load(Ordering::Acquire);
                (std::mem::take(&mut s.commands), s.resize.take(), s.closing, sound)
            };
            shared.taken.fetch_add(commands.len() as u64, Ordering::Relaxed);
            self.clock.set_speed(shared.get_controls().speed);
            if closing {
                return Ok(());
            }
            if let Some(found) = sound {
                sound_pending = false;
                if let Some(snd) = found {
                    self.clock.use_sound(snd);
                }
                if let Ok(mut s) = shared.stats.lock() {
                    s.clock = self.clock.source();
                }
            }
            let (commands, dropped) = plan(commands, self.seen);
            if dropped > 0 {
                if let Ok(mut s) = shared.stats.lock() {
                    s.superseded += dropped;
                }
            }
            for Planned { c, stamp, may_give_up } in commands {
                r.stamp = stamp;
                self.may_give_up = may_give_up;
                if matches!(c, Command::Pause | Command::Seek(..) | Command::SeekFast(..) | Command::Step(_) | Command::Stop) {
                    self.pause_at = None;
                }
                match c {
                    Command::PauseAt(t) => self.pause_at = t,
                    Command::Pause => self.clock.pause(),
                    Command::Toggle if self.clock.running() => self.clock.pause(),
                    Command::Play | Command::Toggle => {
                        // at the end, playing again starts from the start
                        if self.at_end() {
                            self.seek(shared, r, 0.0, Instant::now(), true, true)?;
                        }
                        self.clock.resume();
                        self.set_stopped(shared, false);
                    }
                    Command::Seek(t, at) => {
                        self.seek(shared, r, t, at, true, true)?;
                        self.set_stopped(shared, false);
                    }
                    Command::SeekFast(t, at) => {
                        self.seek(shared, r, t, at, false, true)?;
                        self.set_stopped(shared, false);
                    }
                    Command::Step(n) => self.step(shared, r, n)?,
                    Command::Stop => {
                        self.clock.pause();
                        self.seek(shared, r, 0.0, Instant::now(), true, true)?;
                        self.set_stopped(shared, true);
                    }
                    Command::Snapshot(tx) => {
                        let _ = tx.send(self.snapshot(r));
                    }
                }
            }
            if let Some((w, h)) = resize {
                // frames for the host: 0 is the video's own size
                if (r.hosted() || (w > 0 && h > 0)) && r.resize(w, h)? {
                    let slice = self.st.dec.slice(self.shown.surface);
                    r.draw(if self.black { None } else { Some(slice) }, 0, self.shown.pts)?;
                    shared.mark(&format!("redrawn {w}x{h}"));
                }
            }
            if self.superseded(shared) {
                // a newer seek (or closing) came while these ran: to it at once, nothing decoded or shown first
                continue;
            }
            // far behind the clock (a decoder slower than the speed asks for): pictures nothing refers to are
            // not decoded on the way, and what comes out before the clock is not shown
            if self.clock.running() && !self.st.eos {
                let now = self.clock.now();
                let newest = self.st.queue.back().map_or(self.shown.pts, |p| p.pts);
                if newest < now - 3.0 * self.st.frame {
                    self.st.skip_before = self.st.skip_before.max(now);
                }
            }
            // decode ahead
            while self.st.queue.len() < AHEAD && !self.st.eos && self.st.dec.free_surfaces() > 1 {
                if shared.flags & flags::TEST_SLOW_SEEK != 0 && !self.clock.running() {
                    std::thread::sleep(Duration::from_millis(20));
                }
                self.st.decode_next()?;
            }
            let now = self.clock.now();
            // media seconds a second: the waits below are in wall time (a picture due 33 ms of media ahead is due
            // in 8 ms at 4x)
            let speed = shared.get_controls().speed.max(0.01);
            let pace = if shared.flags & flags::TEST_MEDIA_PACING != 0 { 1.0 } else { speed };
            let mut presented = false;
            if self.clock.running() {
                let due = now + self.vsync * 0.5 * pace;
                let mut pick: Option<Pic> = None;
                let mut dropped = 0;
                let newest = shared.flags & flags::TEST_SHOW_NEWEST != 0;
                let take = due_count(&self.st.queue, now, due, self.st.frame, self.vsync * pace, newest);
                let mut stop = false;
                for _ in 0..take {
                    let next = self.st.queue.pop_front().unwrap();
                    // the pause-at picture is shown whatever came due after it, and nothing after it
                    stop = self.pause_at.is_some_and(|t| next.pts >= t - PAUSE_AT_SLACK);
                    if let Some(old) = pick.replace(next) {
                        self.st.dec.release(old.surface);
                        dropped += 1;
                    }
                    if stop {
                        break;
                    }
                }
                if let Some(pic) = pick {
                    self.show(r, pic, false)?;
                    presented = true;
                    let late = now - pic.pts > self.st.frame;
                    if let Ok(mut s) = shared.stats.lock() {
                        s.shown += 1;
                        s.dropped += dropped;
                        s.late += late as u64;
                    }
                    if stop {
                        self.clock.pause();
                        self.clock.set(pic.pts);
                        self.pause_at = None;
                        shared.mark(&format!("paused at {:.3} s (asked)", pic.pts));
                    }
                }
            }
            let ended = self.st.eos && self.st.queue.is_empty();
            // the next picture was due and the decoder has not got it out: the one on screen is held
            let overdue = now - self.shown.pts > 1.5 * self.st.frame + self.vsync * speed;
            let held = self.clock.running() && !presented && !self.held_counted && self.st.queue.is_empty() && !self.st.eos && overdue;
            self.held_counted |= held;
            if let Ok(mut s) = shared.stats.lock() {
                s.held += held as u64;
                s.position = now.clamp(0.0, s.duration.max(0.0));
                s.decoded = self.st.decoded;
                s.skipped = self.st.skipped;
                s.order_errors = self.st.order_errors;
                s.paused = !self.clock.running();
                s.ended = ended && now >= s.duration;
                s.shown_pts = self.shown.pts;
            }
            crate::session::publish(shared);
            // seconds (wall time) until the next picture is due
            let until_due = self.st.queue.front().map(|p| (p.pts - (now + self.vsync * 0.5 * pace)) / pace);
            if presented {
                self.last_wait = None;
            } else if !self.clock.running() || ended {
                self.timer.wait_or(0.25, &shared.kick);
            } else if until_due.is_some_and(|w| w > 1.5 * self.vsync) {
                // far from due: sleep (a command wakes it at once), then meet the vertical blank before it
                self.timer.wait_or((until_due.unwrap_or(0.0) - self.vsync).min(0.25), &shared.kick);
                self.last_wait = None;
            } else {
                if r.wait_vblank() {
                    vblanks += 1;
                    if shared.flags & flags::TEST_LATE_WAKE != 0 && vblanks.is_multiple_of(40) {
                        r.wait_vblank();
                        self.last_wait = None;
                    }
                    let t = Instant::now();
                    if let Some(prev) = self.last_wait {
                        let d = (t - prev).as_secs_f64();
                        if (0.004..0.05).contains(&d) {
                            self.vsync = self.vsync * 0.9 + d * 0.1;
                        }
                    }
                    self.last_wait = Some(t);
                } else {
                    self.timer.wait_or(0.004, &shared.kick);
                }
            }
        }
    }

    /// The time between vertical blanks, from a few waits in a row (playback paces itself with it).
    fn calibrate(&mut self, r: &mut render::Renderer) {
        let mut times = Vec::new();
        for _ in 0..4 {
            if !r.wait_vblank() {
                return;
            }
            times.push(Instant::now());
        }
        let mut d: Vec<f64> = times.windows(2).map(|w| (w[1] - w[0]).as_secs_f64()).collect();
        d.sort_by(f64::total_cmp);
        if (0.004..0.05).contains(&d[1]) {
            self.vsync = d[1];
        }
    }

    /// Shows the keyframe at or before `t` at once, then (`exact`) decodes on to the frame for `t` and shows that.
    /// `show_preview`: show the keyframe the decoding starts from at once (a seek feels quick); without it only the
    /// exact frame is shown (a step back).
    fn seek(&mut self, shared: &Shared, r: &mut render::Renderer, t: f64, at: Instant, exact: bool, show_preview: bool) -> Result<(), String> {
        let t = t.clamp(0.0, (self.st.duration() - self.st.frame).max(0.0));
        let key = self.st.restart_at(t)?;
        self.st.skip_before = if exact { t } else { key } - self.st.frame / 2.0;
        let decoded = loop {
            match self.st.decode_next()? {
                Some(p) => break p,
                None if self.st.eos => return Err("seek found no picture".into()),
                None => {}
            }
        };
        let pic = Pic { surface: decoded.surface, pts: key, size: decoded.size };
        let shown = show_preview || !exact;
        if shown {
            self.st.dec.retain(pic.surface);
            // a preview, unless it is the frame for `t` itself
            self.show(r, pic, exact && key < self.st.skip_before)?;
            if let Ok(mut s) = shared.stats.lock() {
                s.shown += 1;
            }
        }
        let ms = ms_since(at);
        self.land(shared, r, t, at, exact, Key { pts: key, pic, shown, ms })
    }

    /// A seek after its keyframe: (`exact`) on to the frame for `t`, earlier pictures decoded but not shown, then a
    /// few pictures ready and the clock there. A newer seek asked meanwhile (or closing) ends it on the way when
    /// nothing waits on this one (`may_give_up`): the keyframe stays on show and the clock where it was, and the
    /// newer seek starts the decoding again from its own keyframe.
    fn land(&mut self, shared: &Shared, r: &mut render::Renderer, t: f64, at: Instant, exact: bool, key: Key) -> Result<(), String> {
        while exact && self.st.queue.is_empty() && !self.st.eos {
            if self.give_up(shared) {
                shared.mark(&format!("seek {t:.3}: given up for a newer one after {:.1} ms", ms_since(at)));
                if let Ok(mut s) = shared.stats.lock() {
                    s.superseded += 1;
                }
                return Ok(());
            }
            if shared.flags & flags::TEST_SLOW_SEEK != 0 {
                std::thread::sleep(Duration::from_millis(20));
            }
            self.st.decode_next()?;
        }
        let found = if exact { self.st.queue.pop_front() } else { None };
        if exact && found.is_none() && self.st.eos && self.st.last_seen > key.pts + 1e-9 && self.st.last_seen < t - self.st.frame / 2.0 {
            // past the last picture (the sound runs on after it and the length is the sound's): that picture is the
            // nearest; once more from the keyframe, to it
            let last = self.st.last_seen;
            return self.seek(shared, r, last, at, true, false);
        }
        let mut shows = 0;
        let exact_ms = match found {
            Some(p) if key.shown && p.surface == key.pic.surface && p.pts == key.pts => {
                self.st.dec.release(p.surface);
                key.ms
            }
            Some(p) => {
                self.show(r, p, false)?;
                shows += 1;
                ms_since(at)
            }
            None => {
                if !key.shown {
                    // nothing came out after it: the keyframe is the picture after all
                    self.st.dec.retain(key.pic.surface);
                    self.show(r, key.pic, false)?;
                    shows += 1;
                } else if r.preview {
                    // shown as a preview and nothing came out after it: it is the picture after all (the host is told)
                    r.preview = false;
                    if r.hosted() {
                        let slice = self.st.dec.slice(self.shown.surface);
                        r.draw(if self.black { None } else { Some(slice) }, 0, self.shown.pts)?;
                    }
                }
                key.ms
            }
        };
        // a few pictures ready before the clock runs on, so playback does not start by dropping
        while self.st.queue.len() < AHEAD && !self.st.eos && self.st.dec.free_surfaces() > 1 && !self.give_up(shared) {
            self.st.decode_next()?;
        }
        self.clock.set(self.shown.pts);
        shared.mark(&format!("seek {t:.3}: first picture {:.1} ms ({:.3} s), exact {exact_ms:.1} ms ({:.3} s)", key.ms, key.pts, self.shown.pts));
        if let Ok(mut s) = shared.stats.lock() {
            s.seeks += 1;
            s.seek_first_ms = key.ms;
            s.seek_exact_ms = exact_ms;
            s.seek_landed = self.shown.pts;
            s.shown += shows;
        }
        Ok(())
    }
}

/// Decodes `count` frames from time `start` (in display order, the first at or after `start`) without a
/// window and hands each to `each` as tightly packed NV12 (tests: compare with a reference decoder).
pub fn decode_frames(path: &Path, start: f64, count: u32, f: u32, mut each: impl FnMut(u32, f64, &[u8], u32, u32) -> bool) -> Result<u32, String> {
    // SAFETY: joins this thread to the multithreaded apartment
    unsafe { crate::sys::CoInitializeEx(std::ptr::null_mut(), crate::sys::COINIT_MULTITHREADED) };
    let dev = render::create_device(f, &|_| {})?;
    let src = open(path, None, &|_| {})?;
    let mut st = stream_for(&dev, src, f)?;
    st.restart_at(start)?;
    st.skip_before = start - 1e-6;
    let vis = st.dec.visible();
    let (w, h) = (vis.2, vis.3);
    let mut n = 0;
    let mut data = Vec::new();
    while n < count {
        if let Some(p) = st.queue.pop_front() {
            match &st.dec {
                Dec::Hw(d) => data = dxva::read_back_at(&dev.device, &dev.context, d, p.surface, (0, 0, p.size.0, p.size.1))?,
                Dec::Sw(d, _) => {
                    let frame = d.frame(p.surface).ok_or("a decoded picture is missing")?;
                    frame.get().ok_or("a decoded picture is missing")?.write_nv12(vis, &mut data);
                }
            }
            st.dec.release(p.surface);
            let (w, h) = if matches!(st.dec, Dec::Hw(_)) { p.size } else { (w, h) };
            if !each(n, p.pts, &data, w, h) {
                break;
            }
            n += 1;
        } else if st.eos {
            break;
        } else {
            st.decode_next()?;
        }
    }
    Ok(n)
}

/// Videos longer than this (seconds) have their strip of pictures read by keyframes only.
pub const STRIP_KEYFRAMES_ONLY: f64 = 60.0;

/// A strip picture is drawn up to this many times its size each way, then averaged down.
const STRIP_OVERDRAW: u32 = 4;

/// Averages each `k` x `k` block of the BGRA picture `big` (rows `pitch` bytes apart) into one pixel of `out`
/// (`width` x `height`, rows packed), rounding to nearest.
fn shrink(big: &[u8], pitch: usize, k: usize, width: usize, height: usize, out: &mut [u8]) {
    let n = (k * k) as u32;
    for y in 0..height {
        for x in 0..width {
            let mut sum = [0u32; 4];
            for dy in 0..k {
                let at = (y * k + dy) * pitch + x * k * 4;
                for px in big[at..at + k * 4].as_chunks::<4>().0 {
                    for c in 0..4 {
                        sum[c] += px[c] as u32;
                    }
                }
            }
            let o = (y * width + x) * 4;
            for c in 0..4 {
                out[o + c] = ((sum[c] + n / 2) / n) as u8;
            }
        }
    }
}

/// The picture at `t` for a strip: the frame nearest `t` (decoded from the keyframe before it), or with
/// `keys_only` the keyframe nearest `t` (the one before it or the one after, whichever is closer). The surface is
/// retained for the caller.
fn strip_picture(st: &mut Stream, t: f64, keys_only: bool) -> Result<Option<Pic>, String> {
    if keys_only {
        let mut key = st.restart_at(t)?;
        let ahead = t + (t - key);
        if t - key > st.frame && ahead < st.duration() {
            // the next keyframe may be nearer: it is the one at or before a time as far past t as this one is before
            let next = st.restart_at(ahead)?;
            if next > t && next - t < t - key {
                key = next;
            } else {
                key = st.restart_at(t)?;
            }
        }
        st.skip_before = f64::INFINITY;
        loop {
            match st.decode_next()? {
                Some(p) => {
                    st.dec.retain(p.surface);
                    return Ok(Some(Pic { surface: p.surface, pts: key, size: p.size }));
                }
                None if st.eos => return Ok(None),
                None => {}
            }
        }
    }
    st.restart_at(t)?;
    st.skip_before = t - st.frame / 2.0;
    loop {
        if let Some(p) = st.queue.pop_front() {
            // the queue's hold on the surface passes to the caller
            return Ok(Some(p));
        }
        if st.eos {
            return Ok(None);
        }
        st.decode_next()?;
    }
}

/// `count` pictures spread along a video with no window, `height` pixels tall (as wide as the picture's aspect
/// gives, turned as the file says, made even), for a timeline: picture i is the frame nearest the middle of the
/// i-th share of the length (videos over STRIP_KEYFRAMES_ONLY seconds: the keyframe nearest it). Each goes to
/// `each` as BGRA (rows top down, no padding) with its time; returns how many were made.
pub fn strip(path: &Path, count: u32, height: u32, f: u32, mut each: impl FnMut(u32, f64, &[u8], u32, u32) -> bool) -> Result<u32, String> {
    // SAFETY: joins this thread to the multithreaded apartment (an error for a thread already in another one is
    // harmless: nothing here needs an apartment)
    unsafe { crate::sys::CoInitializeEx(std::ptr::null_mut(), crate::sys::COINIT_MULTITHREADED) };
    let src = open(path, None, &|_| {})?;
    let (matrix, full_range, bits) = src.book.colour();
    let matrix = if matrix == 2 { src.video.matrix.unwrap_or(2) } else { matrix };
    let full_range = full_range || src.video.full_range == Some(true);
    let rotation = src.video.rotation;
    let mut r = render::Renderer::new(render::create_device(f, &|_| {})?)?;
    let mut st = stream_for(r.device(), src, f)?;
    let visible = st.dec.visible();
    let colour = render::colour_bits(matrix, full_range, visible, st.dec.coded(), if st.dec.format() == crate::sys::DXGI_FORMAT_P010 { bits.max(10) } else { 8 });
    {
        let (texture, slices) = st.dec.source();
        r.set_source(texture, slices, st.dec.format(), &colour, (visible.2, visible.3))?;
    }
    if rotation != 0 {
        r.set_turn(rotation)?;
    }
    let (sw, sh) = r.shown_size();
    let width = (((height as f64 * sw as f64 / sh.max(1) as f64).round() as u32) / 2 * 2).max(2);
    // drawn STRIP_OVERDRAW times as big (as far as the video has the pixels) and averaged down: one bilinear tap
    // per pixel over a 15x shrink aliases (22-25 dB against FFmpeg's area scaling; 4x and averaged: 39-41 dB)
    let k = (sh / height.max(1)).clamp(1, STRIP_OVERDRAW);
    let size = (width * k, height * k);
    let staging = render::staging(&r.device().device, size)?;
    let mut keep = (crate::sys::Com::null(), crate::sys::Com::null(), (0, 0));
    let duration = st.duration();
    let keys_only = duration > STRIP_KEYFRAMES_ONLY;
    let row = width as usize * 4;
    let mut data = vec![0u8; row * height as usize];
    let mut n = 0;
    for i in 0..count {
        let t = (i as f64 + 0.5) * duration / count as f64;
        let Some(pic) = strip_picture(&mut st, t, keys_only)? else { continue };
        let drawn = st.dec.present(&r.device().context, pic.surface).and_then(|slice| r.draw_off_screen(Some(slice), size, &staging, &mut keep));
        st.dec.release(pic.surface);
        drawn?;
        // SAFETY: the staging texture was just copied into; it is unmapped again before the next draw
        unsafe {
            let ctx = &r.device().context;
            let (p, pitch) = render::map_read(ctx, &staging)?;
            let big = std::slice::from_raw_parts(p, pitch * (size.1 as usize - 1) + size.0 as usize * 4);
            shrink(big, pitch, k as usize, width as usize, height as usize, &mut data);
            render::unmap(ctx, &staging);
        }
        if !each(n, pic.pts, &data, width, height) {
            break;
        }
        n += 1;
    }
    Ok(n)
}

/// The sound thread: opens the file's sound track and the sound device, hands the device to the clock and keeps
/// it fed with the decoded sound (silence when the file has none reelport decodes), applying the speed, the
/// equalizer and the volume. It changes the sound track and the sound device when asked. For a sound-only
/// file it also owns the clock and answers the commands (there is no render thread).
pub fn sound_thread(shared: Arc<Shared>) {
    let sound_only = shared.sound_only;
    let path = shared.path.clone();
    let open_track = |choice: Option<u64>| -> Result<crate::sound::Track, String> {
        let f = File::open(&path).map_err(|e| format!("can't open the file for sound: {e}"))?;
        crate::sound::Track::open_choice(Box::new(std::io::BufReader::with_capacity(1 << 16, f)), choice)
    };
    let track = match open_track(shared.sound_choice) {
        Ok(t) => {
            shared.mark("sound track opened");
            Some(t)
        }
        Err(e) => {
            shared.mark(&format!("no sound played: {e}"));
            if let Ok(mut s) = shared.stats.lock() {
                s.sound = format!("none ({e})");
            }
            if sound_only {
                shared.fail(&e);
            }
            None
        }
    };
    if let (Some(t), Ok(mut s)) = (&track, shared.stats.lock()) {
        s.sound = t.describe();
        if sound_only {
            s.decoder = t.describe();
            s.duration = t.info.duration;
        }
    }
    let device = shared.device.lock().ok().and_then(|d| d.clone());
    let mut snd = match Sound::open_on(device.as_deref()) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            shared.mark(&format!("no sound device, using the performance counter ({})", e.replace("failed", "gave")));
            shared.update(|st| st.sound = Some(None));
            if sound_only {
                shared.fail(&format!("no sound device ({e})"));
            }
            return;
        }
    };
    let mut f = snd.format;
    shared.set_tap(Some(snd.clone()));
    shared.mark(&format!("sound device ready ({} Hz, {} channels, {})", f.rate, f.channels, if f.float { "float" } else { "integer" }));
    let mut pipe = crate::sound::Pipeline::new(track, f.rate, f.channels, f.mask);
    pipe.stretch.start_onset = shared.flags & flags::TEST_START_ONSET != 0;
    let mut gen = shared.controls_gen.load(Ordering::Acquire);
    pipe.start_controls(shared.get_controls());
    if let Ok(mut s) = shared.stats.lock() {
        if let Some(t) = &pipe.track {
            if t.info.rate != f.rate || t.info.channels != f.channels {
                s.sound = format!("{}; to the device's {} Hz, {} channels", t.describe(), f.rate, f.channels);
            }
        }
    }
    let mut clock = Clock::new();
    let paused = shared.flags & flags::START_PAUSED != 0;
    if sound_only {
        clock.use_sound(snd.clone());
        if paused {
            clock.set(shared.start);
        } else {
            clock.play_from(shared.start);
        }
        if let Ok(mut s) = shared.stats.lock() {
            s.clock = clock.source();
        }
    } else {
        shared.update(|st| st.sound = Some(Some(snd.clone())));
    }
    if let Ok(mut s) = shared.stats.lock() {
        s.paused = paused;
    }
    let timer = crate::sys::Timer::new();
    let mut epoch = u64::MAX;
    let mut buf = Vec::new();
    let mut segs = Vec::new();
    // the first sound: written, then played (the frame index of its first sample in its epoch)
    let mut first_sound: Option<(u64, u64)> = None;
    let mut heard = false;
    let mut seek_at: Option<(Instant, f64)> = None;
    let mut ended = false;
    loop {
        if shared.wait_closing(Duration::ZERO) {
            break;
        }
        // speed, equalizer, volume, mute
        let g = shared.controls_gen.load(Ordering::Acquire);
        if g != gen {
            gen = g;
            pipe.set_controls(shared.get_controls());
        }
        for c in shared.take_sound_commands() {
            match c {
                SoundCmd::Track(id) => match open_track(Some(id)) {
                    Ok(t) => {
                        let desc = t.describe();
                        let c = pipe.controls();
                        pipe = crate::sound::Pipeline::new(Some(t), f.rate, f.channels, f.mask);
                        pipe.start_controls(c);
                        // the new track from where the clock is (the device buffer starts again)
                        if sound_only {
                            clock.set(clock.now());
                        } else {
                            snd.seek(snd.now());
                        }
                        epoch = u64::MAX;
                        shared.mark(&format!("sound track {id}: {desc}"));
                        if let Ok(mut s) = shared.stats.lock() {
                            s.sound = desc;
                            s.sound_track = id;
                        }
                        shared.events.emit(RP_EVENT_TRACKS, 0, 0.0, 0.0, "");
                    }
                    Err(e) => shared.events.emit(crate::session::RP_EVENT_ERROR, RP_E_UNSUPPORTED, 0.0, 0.0, &format!("sound track {id}: {e}")),
                },
                SoundCmd::Device(id) => match Sound::open_on(id.as_deref()) {
                    Ok(new) => {
                        let new = Arc::new(new);
                        let t = snd.now();
                        let running = snd.running();
                        snd.pause();
                        f = new.format;
                        let track = pipe.track.take();
                        let c = pipe.controls();
                        pipe = crate::sound::Pipeline::new(track, f.rate, f.channels, f.mask);
                        pipe.start_controls(c);
                        if sound_only {
                            clock.use_sound(new.clone());
                        } else {
                            if running {
                                new.play_from(t);
                            } else {
                                new.seek(t);
                            }
                            shared.update(|st| {
                                st.sound = Some(Some(new.clone()));
                                st.sound_gen += 1;
                            });
                        }
                        snd = new;
                        shared.set_tap(Some(snd.clone()));
                        epoch = u64::MAX;
                        let name = id.clone().unwrap_or_default();
                        shared.mark(&format!("sound device {} ({} Hz, {} channels)", if name.is_empty() { "default" } else { &name }, f.rate, f.channels));
                        if let Ok(mut s) = shared.stats.lock() {
                            s.device = name.clone();
                        }
                        shared.events.emit(RP_EVENT_DEVICE, 0, 0.0, 0.0, &name);
                    }
                    Err(e) => shared.events.emit(crate::session::RP_EVENT_ERROR, RP_E_DEVICE, 0.0, 0.0, &e),
                },
            }
        }
        if sound_only {
            let commands = shared.take_commands();
            let set_stopped = |v: bool| {
                if let Ok(mut s) = shared.stats.lock() {
                    s.stopped = v;
                }
            };
            for c in commands {
                match c {
                    Command::Pause => clock.pause(),
                    Command::Toggle if clock.running() => clock.pause(),
                    Command::Play | Command::Toggle => {
                        if ended {
                            clock.set(0.0);
                            ended = false;
                        }
                        clock.resume();
                        set_stopped(false);
                    }
                    Command::Seek(t, at) | Command::SeekFast(t, at) => {
                        let t = t.clamp(0.0, pipe.track.as_ref().map_or(0.0, |tr| tr.info.duration).max(0.0));
                        clock.set(t);
                        seek_at = Some((at, t));
                        set_stopped(false);
                    }
                    Command::Stop => {
                        clock.pause();
                        clock.set(0.0);
                        set_stopped(true);
                    }
                    Command::Step(_) | Command::PauseAt(_) => {}
                    Command::Snapshot(tx) => {
                        let _ = tx.send(Err("a sound file has no picture".into()));
                    }
                }
            }
        }
        // feed the device
        let (e, free, at) = snd.room();
        if e != epoch {
            pipe.seek(at);
            epoch = e;
        }
        if free > 0 {
            buf.clear();
            segs.clear();
            pipe.keep_pre_gain = snd.tapping.load(Ordering::Acquire);
            pipe.take_timed(free as usize, &mut buf, &mut segs);
            let written_before = snd.line().0;
            let n = snd.write_tapped(e, &buf, &segs, &pipe.pre_gain);
            if n > 0 && first_sound.is_none() && snd.running() {
                if let Some(i) = buf.iter().position(|&v| v != 0.0) {
                    first_sound = Some((e, written_before + (i / f.channels as usize) as u64));
                    shared.mark("first sound written");
                }
            }
            if sound_only && !shared.presented() && (n > 0 || !snd.running()) {
                // a sound file is up once its first sound (silence too: a muted start) is written, or paused, at once
                shared.presented.store(true, Ordering::Release);
                shared.write_trace();
                crate::session::publish(&shared);
            }
            if let Some((at, t)) = seek_at.take() {
                let ms = ms_since(at);
                shared.mark(&format!("seek {t:.3}: sound written {ms:.1} ms"));
                if let Ok(mut s) = shared.stats.lock() {
                    s.seeks += 1;
                    s.seek_first_ms = ms;
                    s.seek_exact_ms = ms;
                    s.seek_landed = t;
                }
            }
        }
        if let (Some((fe, frame)), false) = (first_sound, heard) {
            if snd.played(fe, frame) {
                heard = true;
                shared.mark("first sound played");
            }
        }
        if let Some(err) = pipe.error.take() {
            shared.mark(&format!("sound stopped: {err}"));
        }
        let (written, running, _) = snd.line();
        if sound_only {
            if let Ok(mut s) = shared.stats.lock() {
                let now = clock.now();
                s.position = now.clamp(0.0, s.duration.max(0.0));
                s.paused = !running;
                let played = snd.position().unwrap_or(0.0) * f.rate as f64;
                s.ended = pipe.done() && played + 1.0 >= written as f64 - free as f64;
                s.ended = s.ended && now >= s.duration - 0.05;
                ended = s.ended;
            }
            crate::session::publish(&shared);
        }
        // sleep until the buffer is down to about 60 ms (a command or seek wakes it at once)
        let (_, free2, _) = snd.room();
        let buffered = snd.buffer_frames().saturating_sub(free2) as f64 / f.rate as f64;
        let wait = if first_sound.is_some() && !heard { 0.002 } else { (buffered - 0.06).clamp(0.003, 0.1) };
        if sound_only {
            timer.wait_or(wait, &shared.kick);
        } else {
            timer.wait_or(wait, &snd.wake);
        }
    }
    shared.set_tap(None);
    clock.pause();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue(pts: &[f64]) -> VecDeque<Pic> {
        pts.iter().map(|&pts| Pic { surface: 0, pts, size: (16, 16) }).collect()
    }

    #[test]
    fn a_picture_just_past_its_time_is_shown_not_dropped() {
        let frame = 1.0 / 30.0;
        let refresh = 4.0 / 169.0; // a 169 Hz screen at 4x, in media seconds
        let q = queue(&[1.0, 1.0 + frame, 1.0 + 2.0 * frame]);
        // a wait that overran by a refresh: 1.000 is 27 ms of media late and 1.0333 is due too
        assert_eq!(due_count(&q, 1.0269, 1.0387, frame, refresh, false), 1);
        assert_eq!(due_count(&q, 1.0269, 1.0387, frame, refresh, true), 2, "control: the stage 8b rule drops 1.000");
        // 34 ms late (more than a frame): still shown, 1.0333 is then shown 24 ms late at the next refresh
        assert_eq!(due_count(&q, 1.0342, 1.046, frame, refresh, false), 1);
        // after a stall: 1.000 gives way, 1.0333 is shown and 1.0667 waits for the next refresh
        assert_eq!(due_count(&q, 1.0657, 1.0775, frame, refresh, false), 2);
        // a 60 Hz screen at 4x cannot show 120 pictures a second: 1.000 gives way
        assert_eq!(due_count(&q, 1.0269, 1.0602, frame, 4.0 / 60.0, false), 2);
        // nothing due, one due
        assert_eq!(due_count(&q, 0.9, 0.95, frame, refresh, false), 0);
        assert_eq!(due_count(&q, 0.998, 1.0098, frame, refresh, false), 1);
    }

    /// A batch as letters (S seek, F fast seek, X stop, P pause, A pause-at, Y play, T step, N snapshot) and what
    /// plan() makes of it: the letters run, each with its stamp and whether a seek there may give up.
    fn planned(batch: &str, asked: u64) -> (String, Vec<u64>, Vec<bool>, u64) {
        let (tx, _rx) = std::sync::mpsc::channel();
        let commands = batch
            .chars()
            .map(|c| match c {
                'S' => Command::Seek(1.0, Instant::now()),
                'F' => Command::SeekFast(1.0, Instant::now()),
                'X' => Command::Stop,
                'P' => Command::Pause,
                'A' => Command::PauseAt(Some(1.0)),
                'Y' => Command::Play,
                'T' => Command::Step(1),
                'N' => Command::Snapshot(tx.clone()),
                _ => unreachable!(),
            })
            .collect();
        let (run, dropped) = plan(commands, asked);
        let letters = run
            .iter()
            .map(|p| match p.c {
                Command::Seek(..) => 'S',
                Command::SeekFast(..) => 'F',
                Command::Stop => 'X',
                Command::Pause => 'P',
                Command::PauseAt(_) => 'A',
                Command::Play => 'Y',
                Command::Step(_) => 'T',
                Command::Snapshot(_) => 'N',
                Command::Toggle => 'G',
            })
            .collect();
        (letters, run.iter().map(|p| p.stamp).collect(), run.iter().map(|p| p.may_give_up).collect(), dropped)
    }

    #[test]
    fn a_seek_a_later_one_in_its_batch_replaces_is_left_out_unless_something_between_reads_the_position() {
        // a drag: only the last seek runs, the pauses between stay; it is seek 7 of 7
        assert_eq!(planned("SSPSAS", 7), ("PAS".into(), vec![5, 6, 7], vec![true, true, true], 3));
        // a fast seek and a stop are replaced the same way; a stop leaves its pause (the seek after it does not pause)
        assert_eq!(planned("FXS", 3).0, "PS");
        assert_eq!(planned("FXS", 3).3, 2);
        // the controls: a step, a snapshot or a play between keeps the seek before it (each reads the position),
        // and a seek there may not give up (what comes after it in the batch needs its frame)
        assert_eq!(planned("STS", 2), ("STS".into(), vec![1, 1, 2], vec![false, true, true], 0));
        assert_eq!(planned("SNS", 2).0, "SNS");
        assert_eq!(planned("SYS", 2).0, "SYS");
        assert_eq!(planned("SN", 1), ("SN".into(), vec![1, 1], vec![false, true], 0));
        // nothing to replace: all kept; the stamps count on from the seeks before the batch
        assert_eq!(planned("PYS", 5), ("PYS".into(), vec![4, 4, 5], vec![false, true, true], 0));
        assert_eq!(planned("", 0).0, "");
    }

    #[test]
    fn strip_pictures_average_each_block_and_skip_the_row_padding() {
        // 4 x 2 pixels averaged 2 x 2 into 2 x 1; rows 20 bytes apart (4 bytes of padding, 0xEE, never read)
        let mut big = vec![0xEEu8; 20 * 2];
        let px = [[0, 0, 0, 255], [4, 8, 12, 255], [100, 0, 0, 255], [101, 0, 0, 255], [8, 8, 8, 255], [0, 0, 1, 255], [100, 0, 0, 255], [102, 0, 0, 255]];
        for (i, p) in px.iter().enumerate() {
            let at = (i / 4) * 20 + (i % 4) * 4;
            big[at..at + 4].copy_from_slice(p);
        }
        let mut out = [0u8; 8];
        shrink(&big, 20, 2, 2, 1, &mut out);
        // (0 + 4 + 8 + 0) / 4 = 3, (8 + 8) / 4 = 4, (12 + 8 + 1) / 4 = 5.25 -> 5; (100 + 101 + 100 + 102) / 4 = 100.75 -> 101
        assert_eq!(out, [3, 4, 5, 255, 101, 0, 0, 255]);
        // the control: k = 1 copies the top-left pixels, which differ from the averages
        let mut one = [0u8; 8];
        shrink(&big, 20, 1, 2, 1, &mut one);
        assert_eq!(one, [0, 0, 0, 255, 4, 8, 12, 255]);
        assert_ne!(one, out);
    }

    /// BT.601's red (Y 81, Cb 90, Cr 240) in a picture of w x h naming `matrix`, as the snapshot (to_bgra) and as
    /// the renderer's constant buffer (colour_bits) turn it into RGB.
    fn red_601(w: u32, h: u32, matrix: u8) -> ([u8; 3], [u8; 3]) {
        let (y, cb, cr) = (81u8, 90u8, 240u8);
        let (wu, hu) = (w as usize, h as usize);
        let mut nv12 = vec![y; wu * hu];
        nv12.extend(std::iter::repeat_n([cb, cr], wu * hu / 4).flatten());
        let px = to_bgra(&nv12, w, h, false, matrix, false);
        let c = render::colour_bits(matrix, false, (0, 0, w, h), (w, h), 8);
        let v = [y as f32 / 255.0, cb as f32 / 255.0, cr as f32 / 255.0, 1.0];
        let q = |r: &[f32; 4]| (r.iter().zip(&v).map(|(a, b)| a * b).sum::<f32>() * 255.0).round().clamp(0.0, 255.0) as u8;
        ([px[2], px[1], px[0]], [q(&c.rows[0]), q(&c.rows[1]), q(&c.rows[2])])
    }

    #[test]
    fn untagged_pictures_are_hd_from_1280_wide_or_past_576_lines_in_the_renderer_and_snapshots_alike() {
        // read as BT.601 the sample is red (green 0); read as BT.709 green comes up to about 23
        let hd = [(1280, 544), (1024, 768), (1280, 720), (1920, 1080), (1280, 576), (1024, 578)];
        let sd = [(1024, 576), (720, 480), (640, 360), (1278, 576), (720, 576)];
        for &(w, h) in &hd {
            assert!(render::hd_size(w, h), "{w}x{h}");
            let (snap, shown) = red_601(w, h, 2);
            assert!(snap[1] > 15 && shown[1] > 15, "{w}x{h} untagged: BT.709 expected, got {snap:?} / {shown:?}");
            assert!(snap.iter().zip(&shown).all(|(a, b)| a.abs_diff(*b) <= 1), "{w}x{h}: {snap:?} / {shown:?}");
        }
        for &(w, h) in &sd {
            assert!(!render::hd_size(w, h), "{w}x{h}");
            let (snap, shown) = red_601(w, h, 2);
            assert!(snap[1] < 3 && shown[1] < 3, "{w}x{h} untagged: BT.601 expected, got {snap:?} / {shown:?}");
            assert!(snap.iter().zip(&shown).all(|(a, b)| a.abs_diff(*b) <= 1), "{w}x{h}: {snap:?} / {shown:?}");
        }
        // controls: a named matrix wins over the size (BT.601 named at 1080p is red, BT.709 named at 480 lines
        // is not), and the rules this replaced fail the cases they disagreed on
        let (snap, shown) = red_601(1920, 1080, 6);
        assert!(snap[1] < 3 && shown[1] < 3, "{snap:?} / {shown:?}");
        let (snap, shown) = red_601(720, 480, 1);
        assert!(snap[1] > 15 && shown[1] > 15, "{snap:?} / {shown:?}");
        let renderer_before = |_w: u32, h: u32| h >= 720;
        assert!(!renderer_before(1280, 544) && !renderer_before(1024, 578), "control: the renderer's old rule called these SD");
        let (w, h) = (1280u32, 544u32);
        assert_ne!(render::luma_weights(2, w, h), render::luma_weights(6, w, h), "control: the two readings differ");
    }
}
