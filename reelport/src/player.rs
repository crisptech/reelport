//! Playback on the render thread: frames read by the MP4 or Matroska reader (demux) go through the codec's
//! bookkeeping (h264, hevc, av1, vp9, mpeg2) to the graphics card's decoder (dxva); decoded pictures wait in display order in
//! a short queue and are presented on the vertical blank once the clock (the sound device's) reaches them.
//! Pictures never leave the graphics card; interlaced MPEG-2 is deinterlaced there (deint.rs) into one picture a
//! field. When the graphics card cannot decode an H.264 stream (or software
//! decoding is asked for), reelport's own decoder (soft) decodes on the processor and each picture shown is
//! copied to a texture. VP8 is decoded on the processor by reelport's own decoder; VP9 the graphics card can't decode
//! goes to reelport's own VP9 decoder when it is turned on, else to FFmpeg when it is set, else (the last resort) to
//! reelport's own decoder after all. HEVC and AV1 have no software decoder of reelport's own. A file reelport can't read or
//! decode goes to FFmpeg when the host gave its path (ffmpeg.rs): its pictures come uncompressed through a pipe and
//! are copied to a texture as the software decoder's are; without FFmpeg the file stops with a message saying it
//! needs FFmpeg.

use crate::clock::{Clock, Sound};
use crate::demux::{Codec, Demuxer, Video};
use crate::ffmpeg;
use crate::session::{RP_E_DEVICE, RP_E_UNSUPPORTED, RP_EVENT_DEVICE, RP_EVENT_TRACKS};
use crate::{av1, dxva, flags, h264, hevc, mp4, mpeg2, render, soft, vp9, Command, Shared, Snapshot, SoundCmd};
use std::collections::VecDeque;
#[cfg(test)]
use std::fs::File;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Decoded pictures kept ready ahead of the clock.
const AHEAD: usize = 3;
/// An RTSP camera's run after a reconnect is held this long before the clock goes back to its first picture (as
/// hls.rs's start cushion at the start).
const RTSP_REJOIN: Duration = Duration::from_millis(400);
/// VP8 frames decoded at once (each on a thread of its own).
const VP8_THREADS: usize = 4;
/// VP9 tile columns decoded at once by reelport's decoder while behind (each on a thread of its own).
const VP9_THREADS: usize = 4;
/// AV1 tiles (and loop filter, CDEF and loop restoration rows) decoded at once by reelport's decoder while behind.
const AV1_THREADS: usize = 4;
/// AV1 temporal units on their way to reelport's decoder at once (soft::av1::pipe).
const AV1_DEPTH: usize = 3;
/// Threads reelport's HEVC decoder takes while behind (wavefront rows, tiles, the filters' bands).
const HEVC_THREADS: usize = 4;
/// HEVC samples on their way to reelport's decoder at once (soft::hevc::pipe).
const HEVC_DEPTH: usize = 3;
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
    /// VP8 decoded by reelport on the processor: the decoder (frames on worker threads, several at once; it holds its
    /// own reference frames, and each picture shown is copied to a planar buffer of Dec::Raw).
    Vp8 { vp8: Box<soft::vp8::Pipeline> },
    /// VP9 decoded by reelport on the processor (the graphics card can't, or it is asked for): the decoder (it holds
    /// its own reference frames; each picture shown is copied to a planar buffer of Dec::Raw), the first key frame's
    /// header, and the threads its tile columns take while behind (`fixed`: always, a test switch).
    Vp9Own { vp9: Box<soft::vp9::Decoder>, key: Box<vp9::FrameHeader>, threads: usize, fixed: bool },
    /// AV1 decoded by reelport on the processor (the graphics card can't, or it is asked for): the decoder (it holds
    /// its own reference frames; each picture shown, film grain added, is copied to a planar buffer of Dec::Raw),
    /// the sequence header, and the threads it takes while behind (`fixed`: always, a test switch).
    Av1Own { av1: Box<soft::av1::pipe::Pipeline>, seq: Box<av1::SequenceHeader>, threads: usize, fixed: bool },
    /// HEVC decoded by reelport on the processor (the graphics card can't, or it is asked for): the decoder on a thread
    /// of its own (it holds its own reference pictures; each picture output is copied to a planar buffer of Dec::Raw),
    /// the sequence parameter set, and the threads it takes while behind (`fixed`: always, a test switch).
    HevcOwn { hevc: Box<soft::hevc::pipe::Pipeline>, sps: Box<hevc::Sps>, threads: usize, fixed: bool },
    /// Pictures decoded by FFmpeg: nothing to decode; the last picture's buffer is held until the next comes (as a
    /// decoder holds its reference), and the bits per sample.
    Raw { bits: u32, last: Option<u32>, siting: u8 },
    /// Motion JPEG decoded by reelport: the decoder (it keeps the tables a picture leaves out), the picture it fills before
    /// that is copied to a surface, and which field comes first where each picture is two.
    Mjpeg { jpeg: Box<soft::mjpeg::Decoder>, picture: Box<soft::mjpeg::Frame>, fields: Option<soft::mjpeg::Fields>, limited: bool },
    /// ProRes decoded by reelport: the decoder, what the first picture says it is, the threads its slices take while
    /// behind, and the seconds a picture has taken one thread lately. Progressive pictures go to a planar buffer of
    /// Dec::Raw, two fields to a frame of the deinterlacer's.
    Prores { prores: Box<soft::prores::Decoder>, info: soft::prores::Info, threads: usize, cost: f64 },
    /// MPEG-2: the headers in force, the sequence the decoder was made for and the reference frames.
    Mpeg2 { parser: Box<mpeg2::Parser>, seq: Box<mpeg2::Sequence>, refs: Mpeg2Refs },
}

/// MPEG-2's reference frames and times.
#[derive(Clone, Copy, Debug, Default)]
pub struct Mpeg2Refs {
    /// The two latest I or P frames (surface, time), each held once: the older is a B frame's forward reference,
    /// the newer its backward one and the next P frame's forward one. A reference frame is shown once the next one
    /// is decoded; a B frame at once (H.262 6.1.1.11).
    older: Option<(u32, i64)>,
    newer: Option<(u32, i64)>,
    /// Files with times on some pictures only (MPEG systems streams): the time of temporal_reference 0 in the
    /// current group of pictures, and the largest temporal_reference seen in it.
    base: Option<i64>,
    last_tr: i64,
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
            Book::Hevc { sps, .. } | Book::HevcOwn { sps, .. } => (sps.matrix, sps.full_range, sps.bit_depth_luma as u32),
            Book::Av1 { seq, .. } | Book::Av1Own { seq, .. } => (seq.matrix_coefficients, seq.color_range, seq.bit_depth),
            Book::Vp9 { key, .. } | Book::Vp9Own { key, .. } => (vp9_matrix(key.color_space), key.color_range, key.bit_depth),
            // the container's colour (FFmpeg's output) is the source's
            Book::Raw { bits, .. } => (2, false, *bits),
            Book::Mpeg2 { seq, .. } => (seq.matrix().unwrap_or(2), false, 8),
            Book::Mjpeg { limited, .. } => (5, !limited, 8),
            Book::Prores { info, .. } => (if info.matrix == 0 { 2 } else { info.matrix }, false, if info.interlace == 0 { 10 } else { 8 }),
            // VP8 says no more than "BT.601-like" (its colour space bit): the container's colour, as through FFmpeg
            Book::Vp8 { .. } => (2, false, 8),
        }
    }

    /// Where a colour sample lies, numbered as in H.264 (chroma_sample_loc_type, Figure E-1): 0 in line with the left one of
    /// its pixels and between two rows, which is the rule when the stream says nothing.
    fn siting(&self) -> u8 {
        match self {
            Book::H264 { sps, .. } => sps.vui.siting,
            Book::Hevc { sps, .. } | Book::HevcOwn { sps, .. } => sps.siting,
            Book::Av1 { seq, .. } | Book::Av1Own { seq, .. } => 2 * seq.colocated as u8,
            Book::Mpeg2 { seq, .. } => seq.ext.is_none() as u8, // MPEG-1 has them between two pixels
            Book::Mjpeg { .. } => 1,
            Book::Raw { siting, .. } => *siting,
            Book::Vp9 { .. } | Book::Vp9Own { .. } | Book::Vp8 { .. } | Book::Prores { .. } => 0,
        }
    }

    /// The shape of a stored pixel as the stream says it (H.264 and HEVC VUI); None when it says none.
    fn sar(&self) -> Option<crate::shape::Sar> {
        match self {
            Book::H264 { sps, .. } => sps.vui.sar,
            Book::Hevc { sps, .. } | Book::HevcOwn { sps, .. } => sps.sar,
            Book::Mpeg2 { seq, .. } => seq.sar(),
            Book::Av1 { .. } | Book::Av1Own { .. } | Book::Vp9 { .. } | Book::Vp9Own { .. } | Book::Raw { .. } | Book::Vp8 { .. } | Book::Mjpeg { .. } | Book::Prores { .. } => None,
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
            Book::Raw { last, .. } => last.take().into_iter().collect(),
            Book::Vp8 { vp8 } => {
                vp8.reset();
                Vec::new()
            }
            Book::Mjpeg { .. } | Book::Prores { .. } => Vec::new(), // each picture stands alone
            Book::Vp9Own { vp9, .. } => {
                vp9.reset();
                Vec::new()
            }
            Book::Av1Own { av1, .. } => {
                av1.reset();
                Vec::new()
            }
            Book::HevcOwn { hevc, .. } => {
                hevc.reset();
                Vec::new()
            }
            Book::Mpeg2 { parser, refs, .. } => {
                parser.reset();
                let held = [refs.older.take(), refs.newer.take()];
                refs.base = None;
                held.into_iter().flatten().map(|r| r.0).collect()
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
            Book::Av1 { .. } | Book::Av1Own { .. } | Book::HevcOwn { .. } | Book::Vp9 { .. } | Book::Vp9Own { .. } | Book::Vp8 { .. } | Book::Mjpeg { .. } | Book::Prores { .. } => (Vec::new(), Vec::new()),
            Book::Raw { last, .. } => (Vec::new(), last.take().into_iter().collect()),
            // the newest reference frame is the last to show
            Book::Mpeg2 { refs, .. } => {
                let out: Vec<(u32, i64)> = refs.newer.into_iter().collect();
                let held = [refs.older.take(), refs.newer.take()];
                (out, held.into_iter().flatten().map(|r| r.0).collect())
            }
        }
    }
}

/// An opened file: the reader, the video track, the codec's parameter sets and the first frame, read on the
/// loader thread.
pub struct Source {
    pub file: crate::net::Input,
    pub demux: Demuxer,
    pub video: Video,
    pub book: Book,
    pub first: Option<(Vec<u8>, i64)>,
}

impl Source {
    /// The shape of a stored pixel the pictures are shown with: the container's when it says one, else the
    /// stream's, else square (shape::pick); square with the test switch TEST_SQUARE_PIXELS (flags `f`).
    pub fn sar(&self, f: u32) -> crate::shape::Sar {
        if f & flags::TEST_SQUARE_PIXELS != 0 {
            return crate::shape::SQUARE;
        }
        crate::shape::pick(self.video.sar, self.book.sar())
    }
}

/// Parameter sets from the configuration record, then from the first frame (streams that carry them in-band).
fn hevc_book(config: &[u8], first: &[u8]) -> Result<Book, String> {
    if soft::hevc::forced() == Some("ffmpeg") {
        return Err(soft::hevc::FFMPEG_ONLY.into());
    }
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
/// temporal unit. Profile 0 without spatial layers (monochrome too: reelport's own decoder takes it, the graphics
/// card doesn't, which stream_for checks); the test switch REELPORT_TEST_AV1=ffmpeg refuses it here, so FFmpeg
/// takes it.
fn av1_book(config: &[u8], first: &[u8]) -> Result<Book, String> {
    if soft::av1::forced() == Some("ffmpeg") {
        return Err(soft::av1::FFMPEG_ONLY.into());
    }
    let from_config = if config.is_empty() { None } else { av1::parse_av1c(config)? };
    let seq = match from_config {
        Some(s) => s,
        None => av1::sequence_header_in(first)?.ok_or("the AV1 stream has no sequence header")?,
    };
    av1::check_main(&seq)?;
    let state = av1::Av1 { seq: Some(seq.clone()), ..Default::default() };
    Ok(Book::Av1 { av1: Box::new(state), seq: Box::new(seq), slots: [None; 8] })
}

/// The sequence header from the configuration (Matroska's CodecPrivate, or an MPEG file's first keyframe), else from
/// the first frame. MPEG-1 video comes the same way. What reelport doesn't decode at all (4:4:4) is refused here, so FFmpeg
/// takes it, as is everything with the test switch REELPORT_TEST_MPEG2=ffmpeg.
fn mpeg2_book(config: &[u8], first: &[u8]) -> Result<Book, String> {
    if soft::mpeg2::forced() == Some("ffmpeg") {
        return Err(soft::mpeg2::FFMPEG_ONLY.into());
    }
    let mut parser = mpeg2::Parser::default();
    if parser.configure(config).is_err() {
        parser.configure(first)?;
    }
    let seq = parser.seq.clone().ok_or("the MPEG-2 stream has no sequence header")?;
    if let Some(why) = mpeg2::refusal(&seq) {
        return Err(why);
    }
    parser.reset();
    Ok(Book::Mpeg2 { parser: Box::new(parser), seq: Box::new(seq), refs: Mpeg2Refs::default() })
}

/// What each picture is comes from the first one. What reelport doesn't decode (progressive, 12 bits) is refused here, so
/// FFmpeg takes it, as is everything with the test switch REELPORT_TEST_MJPEG=ffmpeg.
fn mjpeg_book(first: &[u8]) -> Result<Book, String> {
    if soft::mjpeg::forced() == Some("ffmpeg") {
        return Err(soft::mjpeg::FFMPEG_ONLY.into());
    }
    if let Some(why) = soft::mjpeg::refusal_of(first) {
        return Err(why);
    }
    Ok(Book::Mjpeg { jpeg: Box::new(soft::mjpeg::Decoder::new()), picture: Box::default(), fields: soft::mjpeg::fields(first), limited: soft::mjpeg::info(first).is_ok_and(|i| i.limited) })
}

/// What each picture is comes from the first one. The test switch REELPORT_TEST_PRORES=ffmpeg leaves it to FFmpeg.
fn prores_book(first: &[u8]) -> Result<Book, String> {
    if soft::prores::forced() == Some("ffmpeg") {
        return Err(soft::prores::FFMPEG_ONLY.into());
    }
    let info = soft::prores::info(first)?;
    Ok(Book::Prores { prores: Box::new(soft::prores::Decoder::new()), info, threads: vp9_threads().0, cost: 0.0 })
}

/// The threads that keep up with pictures `time` seconds apart, each `cost` seconds of one thread, with half the time to
/// spare: one for most, more for 4K at high quality (62 ms of one thread a picture where they come 33 ms apart).
fn prores_threads(cost: f64, time: f64, most: usize) -> usize {
    if time > 0.0 { ((cost / (0.5 * time)).ceil() as usize).clamp(1, most) } else { 1 }
}

/// The first sample must start with a key frame (the size, bit depth and colour come from it). The test switch
/// REELPORT_TEST_VP9=ffmpeg refuses it here, so FFmpeg takes it.
fn vp9_book(first: &[u8]) -> Result<Book, String> {
    if soft::vp9::forced() == Some("ffmpeg") {
        return Err(soft::vp9::FFMPEG_ONLY.into());
    }
    let key = vp9::key_frame_in(first)?.ok_or("the VP9 stream does not start with a key frame")?;
    Ok(Book::Vp9 { vp9: Box::default(), slots: [None; 8], key: Box::new(key) })
}

/// The most threads reelport's VP9 decoder takes for its tile columns while behind: VP9_THREADS (at most the
/// processor's threads); the test switch REELPORT_TEST_VP9_THREADS=N takes N always, behind or not (`true`).
fn vp9_threads() -> (usize, bool) {
    let max = std::thread::available_parallelism().map_or(1, |n| n.get());
    match std::env::var("REELPORT_TEST_VP9_THREADS").ok().and_then(|v| v.parse::<usize>().ok()) {
        Some(n) => (n.clamp(1, max), true),
        None => (VP9_THREADS.clamp(1, max), false),
    }
}

/// The most threads reelport's AV1 decoder takes while behind: AV1_THREADS (at most the processor's threads); the
/// test switch REELPORT_TEST_AV1_THREADS=N takes N always, behind or not (`true`).
fn av1_threads() -> (usize, bool) {
    let max = std::thread::available_parallelism().map_or(1, |n| n.get());
    match std::env::var("REELPORT_TEST_AV1_THREADS").ok().and_then(|v| v.parse::<usize>().ok()) {
        Some(n) => (n.clamp(1, max), true),
        None => (AV1_THREADS.clamp(1, max), false),
    }
}

/// Worker threads for VP8: VP8_THREADS (at most the processor's threads), or the test switch REELPORT_TEST_VP8_THREADS
/// (1: each frame decoded on the player's decoding thread).
fn vp8_threads() -> usize {
    let max = std::thread::available_parallelism().map_or(1, |n| n.get());
    let asked = std::env::var("REELPORT_TEST_VP8_THREADS").ok().and_then(|v| v.parse().ok());
    asked.unwrap_or(VP8_THREADS).clamp(1, max)
}

/// reelport's own VP8 decoder while it is turned on (soft::vp8::enabled; else FFmpeg takes VP8, refused here); the
/// first sample must start with a key frame (the size comes from it).
fn vp8_book(first: &[u8]) -> Result<Book, String> {
    if !soft::vp8::enabled() {
        return Err(soft::vp8::OFF.into());
    }
    soft::vp8::key_frame_in(first).ok_or("the VP8 stream does not start with a key frame")?;
    Ok(Book::Vp8 { vp8: Box::new(soft::vp8::Pipeline::new(vp8_threads())) })
}

/// Opens a file's video track (`choice`: its number; None: the first) and reads its first frame.
pub fn open(path: &Path, choice: Option<u64>, mark: &dyn Fn(&str)) -> Result<Source, String> {
    let name = crate::net::file_name(path);
    if crate::hls::is_stream(path) {
        let (v, video) = crate::hls::Video::open(path, choice).map_err(|e| format!("{name}: {e}"))?;
        mark(if crate::dash::is_dash(path) { "DASH stream opened" } else { "HLS stream opened" });
        return finish_open(&name, crate::net::Input::Nothing, Demuxer::Hls(Box::new(v)), video, mark);
    }
    let mut file = crate::net::open(path).map_err(|e| format!("can't open {name}: {e}"))?;
    mark("file opened");
    let (mut demux, mut video) = Demuxer::open_choice(&mut file, choice).map_err(|e| format!("{name}: {e}"))?;
    mark("movie read");
    if let crate::net::Input::Title(t) = &mut file {
        // a DVD title: shown at its information file's aspect, sought from its time map
        video.sar = Some(t.dvd.attrs(&t.title).0.sar());
        demux.set_index(t.time_index());
    }
    if let crate::net::Input::Playlist(p) = &mut file {
        // a Blu-ray playlist: sought from its clips' entry-point maps
        demux.set_index(p.time_index());
    }
    finish_open(&name, file, demux, video, mark)
}

/// Which field of interlaced Motion JPEG has the upper lines, by what stands still in the pictures (soft::topfield) at
/// three places in the film; None when they don't say.
fn first_on_top(file: &mut crate::net::Input, demux: &mut Demuxer, start: i64, duration: f64) -> Option<bool> {
    let mut votes = soft::topfield::Votes::default();
    let mut jpeg = soft::mjpeg::Decoder::new();
    let (mut now, mut after) = (soft::mjpeg::Frame::default(), soft::mjpeg::Frame::default());
    let mut data = Vec::new();
    for part in [0.0, 0.35, 0.7] {
        demux.seek(file, seconds(start) + duration * part).ok()?;
        let mut whole = false; // `now` holds the frame before
        for _ in 0..3 {
            data.clear();
            if demux.next(file, &mut data).ok()?.is_none() {
                break;
            }
            let two = soft::mjpeg::fields(&data).map(|f| soft::mjpeg::Fields { top_first: true, ..f });
            let done = two.is_some_and(|f| jpeg.decode_fields(&data, f, &mut after, 1).is_ok());
            if done && whole && (now.width, now.height, now.y.pitch) == (after.width, after.height, after.y.pitch) {
                let of = soft::topfield::Field::both;
                votes.add(of(&now.y.data, now.y.pitch), of(&after.y.data, after.y.pitch), now.width, now.height / 2);
            }
            std::mem::swap(&mut now, &mut after);
            whole = done;
        }
    }
    votes.first_on_top()
}

/// An opened video track's first frame read and its codec's bookkeeping set up from it.
fn finish_open(name: &str, mut file: crate::net::Input, mut demux: Demuxer, video: Video, mark: &dyn Fn(&str)) -> Result<Source, String> {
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
            // refused at open, not at the first picture, so FFmpeg takes such a stream (10-bit, 4:2:2, 4:4:4, gray)
            if let Some(why) = h264::refusal(&sps) {
                return Err(format!("{name}: {why}"));
            }
            Book::H264 { params, sps: Box::new(sps), dpb: h264::Dpb::new(), length_size: avc.length_size }
        }
        Codec::Hevc => hevc_book(&video.config, &first).map_err(|e| format!("{name}: {e}"))?,
        Codec::Vp9 => vp9_book(&first).map_err(|e| format!("{name}: {e}"))?,
        Codec::Vp8 => vp8_book(&first).map_err(|e| format!("{name}: {e}"))?,
        Codec::Av1 => av1_book(&video.config, &first).map_err(|e| format!("{name}: {e}"))?,
        Codec::Mjpeg => {
            let mut book = mjpeg_book(&first).map_err(|e| format!("{name}: {e}"))?;
            if let (Book::Mjpeg { fields: Some(f), .. }, crate::net::Input::File(_)) = (&mut book, &file) {
                if let Some(top) = first_on_top(&mut file, &mut demux, packet.pts, video.duration) {
                    f.top_first = top;
                }
                // (back to where the first sample left it)
                demux.seek(&mut file, seconds(packet.pts)).and_then(|_| demux.next(&mut file, &mut Vec::new())).map_err(|e| format!("{name}: {e}"))?;
            }
            book
        }
        Codec::Prores => prores_book(&first).map_err(|e| format!("{name}: {e}"))?,
        Codec::Mpeg2 => mpeg2_book(&video.config, &first).map_err(|e| format!("{name}: {e}"))?,
        Codec::Raw => return Err(format!("{name}: uncompressed pictures come from FFmpeg only")),
    };
    let first = Some((first, packet.pts));
    Ok(Source { file, demux, video, book, first })
}

/// A file's video track decoded by FFmpeg (the fallback decoder), FFmpeg started for the picture at `start`; None
/// when no FFmpeg path is set.
pub fn open_ffmpeg(path: &Path, choice: Option<u64>, start: f64, mark: &dyn Fn(&str)) -> Option<Result<Source, String>> {
    let v = ffmpeg::VideoPipe::open(path, choice, start)?;
    Some((|| {
        let v = v?;
        mark("FFmpeg's first picture read");
        // FFmpeg reads the file (or the address) itself
        let file = crate::net::Input::Nothing;
        let video = Video {
            codec: Codec::Raw,
            tag: v.codec().to_string(),
            config: Vec::new(),
            width: v.width,
            height: v.height,
            frame: v.frame,
            duration: v.duration(),
            matrix: v.matrix,
            full_range: v.full_range,
            transfer: v.transfer,
            // FFmpeg turns the pictures as the file says
            rotation: 0,
            // the shape FFmpeg chose (the container's, else the stream's), as its Matroska output says it
            sar: v.sar,
            container: "FFmpeg",
            derive_pts: false,
            chunk: v.frame,
        };
        let bits = if v.p010 { 10 } else { 8 };
        let siting = v.siting();
        Ok(Source { file, demux: Demuxer::Ffmpeg(Box::new(v)), video, book: Book::Raw { bits, last: None, siting }, first: None })
    })())
}

/// Opens a file's video track for reelport's own decoding, else (it can't read the file or its video codec) for
/// FFmpeg's, started for the picture at `start`; without FFmpeg the error says the file needs it.
pub fn open_or_ffmpeg(path: &Path, choice: Option<u64>, start: f64, mark: &dyn Fn(&str)) -> Result<Source, String> {
    match open(path, choice, mark) {
        Ok(s) => Ok(s),
        // HLS and DASH are reelport's own (FFmpeg's clients would fetch the stream themselves, past reelport's refusals)
        Err(e) if crate::hls::is_stream(path) => Err(e),
        // a file that isn't there, or an address that can't be read: FFmpeg would not do better; nor for a disc
        Err(e) if !path.is_file() && !crate::net::is_url(path) || crate::net::code_of(&e).is_some() || crate::disc::is_disc(path) => Err(e),
        Err(e) => match open_ffmpeg(path, choice, start, mark) {
            None => Err(ffmpeg::needs(&e)),
            Some(Ok(s)) => {
                mark(&format!("reelport can't play the video ({e}): FFmpeg decodes it"));
                Ok(s)
            }
            Some(Err(fe)) => Err(format!("{e}; FFmpeg can't either: {fe}")),
        },
    }
}

/// The stream for an opened source; when reelport can't decode it here (no decoder on this graphics card and none
/// of its own), FFmpeg's for the same file (or the error saying the file needs FFmpeg).
pub fn stream_or_ffmpeg(dev: &render::Device, src: Source, path: &Path, choice: Option<u64>, start: f64, f: u32, mark: &dyn Fn(&str)) -> Result<Stream, String> {
    let raw = matches!(src.book, Book::Raw { .. }) || matches!(src.demux, Demuxer::Hls(_)) || matches!(src.file, crate::net::Input::Title(_) | crate::net::Input::Playlist(_));
    match stream_for(dev, src, f) {
        Ok(st) => Ok(st),
        Err(e) if raw => Err(e),
        Err(e) => match open_ffmpeg(path, choice, start, mark) {
            None => Err(ffmpeg::needs(&e)),
            Some(Ok(s)) => {
                mark(&format!("reelport can't decode the video here ({e}): FFmpeg decodes it"));
                stream_for(dev, s, f)
            }
            Some(Err(fe)) => Err(format!("{e}; FFmpeg can't either: {fe}")),
        },
    }
}

/// FFmpeg's pictures (Dec::Raw): buffers handed out like decode surfaces, each holding one planar 4:2:0 picture
/// (yuv420p, or yuv420p10le when `p010`) as it came through the pipe.
pub struct Raw {
    frames: Vec<Vec<u8>>,
    refs: Vec<u32>,
    pub width: u32,
    pub height: u32,
    pub p010: bool,
    label: String,
}

impl Raw {
    fn new(width: u32, height: u32, p010: bool, buffers: u32, label: String) -> Raw {
        Raw { frames: vec![Vec::new(); buffers as usize], refs: vec![0; buffers as usize], width, height, p010, label }
    }
    fn acquire(&mut self) -> Option<u32> {
        let i = self.refs.iter().position(|&r| r == 0)?;
        self.refs[i] = 1;
        Some(i as u32)
    }
    fn retain(&mut self, id: u32) {
        if let Some(r) = self.refs.get_mut(id as usize) {
            *r += 1;
        }
    }
    fn release(&mut self, id: u32) {
        if let Some(r) = self.refs.get_mut(id as usize) {
            *r = r.saturating_sub(1);
        }
    }
    fn free_surfaces(&self) -> usize {
        self.refs.iter().filter(|&&r| r == 0).count()
    }
    /// Picture `id` as it came from FFmpeg.
    pub fn picture(&self, id: u32) -> &[u8] {
        self.frames.get(id as usize).map_or(&[], |f| f.as_slice())
    }
    fn coded(&self) -> (u32, u32) {
        (self.width.next_multiple_of(2), self.height.next_multiple_of(2))
    }
}

/// The decoder in use: the graphics card's, or reelport's own on the processor (with the texture its
/// pictures are copied into for drawing).
pub enum Dec {
    Hw(dxva::Decoder),
    Sw(Box<soft::Decoder>, render::Upload),
    /// FFmpeg's pictures, copied to the texture when shown.
    Raw(Box<Raw>, render::Upload),
    /// reelport's own MPEG-2 and MPEG-1 decoder, its pictures (deinterlaced) copied to the texture when shown.
    Mpeg2(Box<soft::mpeg2::Decoder>, render::Upload),
}

impl Dec {
    pub fn acquire(&mut self) -> Option<u32> {
        match self {
            Dec::Hw(d) => d.acquire(),
            Dec::Sw(d, _) => d.acquire(),
            Dec::Raw(d, _) => d.acquire(),
            Dec::Mpeg2(d, _) => d.acquire(),
        }
    }
    pub fn retain(&mut self, id: u32) {
        match self {
            Dec::Hw(d) => d.retain(id),
            Dec::Sw(d, _) => d.retain(id),
            Dec::Raw(d, _) => d.retain(id),
            Dec::Mpeg2(d, _) => d.retain(id),
        }
    }
    pub fn release(&mut self, id: u32) {
        match self {
            Dec::Hw(d) => d.release(id),
            Dec::Sw(d, _) => d.release(id),
            Dec::Raw(d, _) => d.release(id),
            Dec::Mpeg2(d, _) => d.release(id),
        }
    }
    pub fn free_surfaces(&self) -> usize {
        match self {
            Dec::Hw(d) => d.free_surfaces(),
            Dec::Sw(d, _) => d.free_surfaces(),
            Dec::Raw(d, _) => d.free_surfaces(),
            Dec::Mpeg2(d, _) => d.free_surfaces(),
        }
    }
    pub fn decode(&mut self, pic: &h264::Picture, cur: &h264::Current, id: u32) -> Result<(), String> {
        match self {
            Dec::Hw(d) => d.decode(pic, cur, id),
            Dec::Sw(d, _) => d.decode(pic, cur, id),
            Dec::Raw(..) | Dec::Mpeg2(..) => Err("these pictures are not decoded here".into()),
        }
    }
    pub fn decode_hevc(&mut self, pic: &hevc::Picture, cur: &hevc::Current, id: u32) -> Result<(), String> {
        match self {
            Dec::Hw(d) => d.decode_hevc(pic, cur, id),
            _ => Err("HEVC is not decoded here".into()),
        }
    }
    pub fn decode_av1(&mut self, seq: &av1::SequenceHeader, frame: &av1::Frame, sample: &[u8], id: u32, slots: &[Option<u32>; 8]) -> Result<(), String> {
        match self {
            Dec::Hw(d) => d.decode_av1(seq, frame, sample, id, slots),
            _ => Err("AV1 is not decoded here".into()),
        }
    }
    pub fn decode_vp9(&mut self, frame: &vp9::Frame, data: &[u8], id: u32, slots: &[Option<u32>; 8]) -> Result<(), String> {
        match self {
            Dec::Hw(d) => d.decode_vp9(frame, data, id, slots),
            _ => Err("VP9 is not decoded here".into()),
        }
    }
    /// How the frame in surface `id` is shown (interlaced MPEG-2: deinterlaced, else as it is).
    pub fn set_scan(&mut self, id: u32, scan: crate::deint::Scan) {
        match self {
            Dec::Hw(d) => {
                if let Some(s) = d.out.as_mut().and_then(|o| o.scan.get_mut(id as usize)) {
                    *s = scan;
                }
            }
            Dec::Mpeg2(d, _) => d.set_scan(id, scan),
            _ => {}
        }
    }
    /// Whether the frame in surface `id` is shown as two fields.
    pub fn interlaced(&self, id: u32) -> bool {
        match self {
            Dec::Hw(d) => d.out.as_ref().is_some_and(|o| o.scan.get(id as usize).is_some_and(|s| s.interlaced)),
            Dec::Mpeg2(d, _) => d.interlaced(id),
            _ => false,
        }
    }
    /// A seek: the deinterlacer lets go of the frames it held.
    pub fn forget_shown(&mut self) {
        match self {
            Dec::Hw(d) => d.forget_shown(),
            Dec::Mpeg2(d, _) => d.forget_shown(),
            _ => {}
        }
    }
    /// The frames before the one shown that the deinterlacer looks back on.
    fn history(&self) -> f64 {
        match self {
            Dec::Hw(d) => d.out.as_ref().map_or(1.0, |o| o.past_frames.max(1) as f64),
            _ => 1.0,
        }
    }
    /// A frame decoded on the way to a seek's target, not shown: the deinterlacer may still want it.
    pub fn passed(&mut self, id: u32) {
        match self {
            Dec::Hw(d) => d.passed(id),
            Dec::Mpeg2(d, _) => d.passed(id),
            _ => {}
        }
    }
    pub fn made_for(&self) -> (u32, u32, u32) {
        match self {
            Dec::Hw(d) => d.made_for,
            Dec::Sw(d, _) => d.made_for,
            Dec::Raw(d, _) => (d.width, d.height, 0),
            Dec::Mpeg2(d, _) => d.made_for,
        }
    }
    pub fn visible(&self) -> (u32, u32, u32, u32) {
        match self {
            Dec::Hw(d) => d.visible,
            Dec::Sw(d, _) => d.visible,
            Dec::Raw(d, _) => (0, 0, d.width, d.height),
            Dec::Mpeg2(d, _) => d.visible,
        }
    }
    pub fn coded(&self) -> (u32, u32) {
        match self {
            Dec::Hw(d) => d.coded,
            Dec::Sw(d, _) => d.coded,
            Dec::Raw(d, _) => d.coded(),
            // (what is shown is copied to a texture of the size shown)
            Dec::Mpeg2(_, t) => t.coded,
        }
    }
    /// The surface format (NV12 or P010).
    pub fn format(&self) -> u32 {
        match self {
            Dec::Hw(d) => d.format,
            Dec::Sw(..) => crate::sys::DXGI_FORMAT_NV12,
            Dec::Raw(_, t) | Dec::Mpeg2(_, t) => t.format,
        }
    }
    pub fn label(&self) -> String {
        match self {
            Dec::Hw(d) => match &d.out {
                Some(o) => format!("{}; {}", d.label, o.label),
                None => d.label.clone(),
            },
            Dec::Sw(d, _) => format!("{}, {} thread{}", d.label, d.threads(), if d.threads() == 1 { "" } else { "s" }),
            Dec::Raw(d, _) => d.label.clone(),
            Dec::Mpeg2(d, _) => d.label.clone(),
        }
    }
    /// The texture the renderer samples and how many slices of it hold pictures.
    pub fn source(&self) -> (&crate::sys::Com, u32) {
        match self {
            Dec::Hw(d) => d.shown_texture(),
            Dec::Sw(_, t) | Dec::Raw(_, t) | Dec::Mpeg2(_, t) => (&t.texture, 1),
        }
    }
    /// Gets picture `id` (field `field` of it: deinterlaced MPEG-2) ready for drawing and returns the texture slice
    /// that holds it (the software decoder's picture is copied to the texture here, waiting for it if it is still
    /// being decoded).
    pub fn present(&mut self, context: &crate::sys::Com, id: u32, field: u8, future: Option<u32>) -> Result<u32, String> {
        match self {
            Dec::Hw(d) => d.present(context, id, field, future),
            Dec::Sw(d, t) => {
                let frame = d.frame(id).ok_or("the picture to show is missing")?;
                let f = frame.get().ok_or("the picture to show is missing")?;
                t.write(context, |y| &f.y[f.yo(0, y)..][..f.width], |y| (&f.u[f.co(0, y)..][..f.width / 2], &f.v[f.co(0, y)..][..f.width / 2]))?;
                Ok(0)
            }
            Dec::Raw(d, t) => {
                t.write_planar(context, d.picture(id), d.width, d.height)?;
                Ok(0)
            }
            Dec::Mpeg2(d, t) => {
                let o = d.shown(id, field, future)?;
                t.write_planar(context, &o.data, o.width as u32, o.height as u32)?;
                Ok(0)
            }
        }
    }
    /// The slice a picture already made ready is in.
    pub fn slice(&self, id: u32) -> u32 {
        match self {
            Dec::Hw(d) if d.out.is_some() => 0,
            Dec::Hw(_) => id,
            Dec::Sw(..) | Dec::Raw(..) | Dec::Mpeg2(..) => 0,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Pic {
    pub surface: u32,
    pub pts: f64,
    /// The picture's size (VP9 may change it from frame to frame; the top left of the surface holds it).
    pub size: (u32, u32),
    /// Which field of an interlaced frame is shown (0: the first, or the whole frame; 1: the second).
    pub field: u8,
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
/// Pictures are asked for at `at` and every `step` from there (seconds); one is on show for `span` at most.
#[derive(Clone, Copy, Debug)]
pub struct Rhythm {
    pub at: f64,
    pub step: f64,
    pub span: f64,
}

/// Whether a picture at `pts` is not going to be shown: it comes before a seek's target or at none of a rhythm's times.
fn left_out(pts: f64, before: f64, rhythm: Option<Rhythm>) -> bool {
    pts < before || rhythm.is_some_and(|r| r.at + ((pts - r.at) / r.step).ceil() * r.step >= pts + r.span)
}

pub struct Stream {
    pub src: Source,
    pub dec: Dec,
    buf: Vec<u8>,
    /// Decoded pictures in display order, each holding its surface once.
    pub queue: VecDeque<Pic>,
    /// Pictures that come out earlier than this are not shown (a seek's way to the exact frame).
    pub skip_before: f64,
    /// The stage asks for pictures in a steady rhythm: pictures on show at none of its times are left out too.
    pub rhythm: Option<Rhythm>,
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
    /// Interlaced frames are shown a field at a time (`frame` is then a field's time).
    pub fields: bool,
    /// The render loop's decoding ahead: with pictures waiting to be shown, decode_next need not wait for a decoder
    /// on a thread of its own (AV1) and returns None before the end when nothing is done yet.
    pub patient: bool,
    /// A live stream that loses data on the way (`Demuxer::lossy`): an H.264 or HEVC picture that lost data shows the
    /// nearest picture where it lacks it (on the graphics card a copy of that picture into its surface, before and,
    /// H.264, after decoding; reelport's own decoder conceals likewise by itself), damaged pictures are handed on
    /// rather than waited past, and one damaged past decoding is left out instead of ending the playing.
    conceal: bool,
    /// The surface of the picture decoded last (what a keyframe with parts lost is concealed with).
    last_decoded: Option<u32>,
    /// Pictures of a stream that loses data left out as damaged past decoding.
    pub left_out: u64,
    /// The picture being decoded lost data on the way (`Demuxer::last_damaged`, with `conceal`).
    damaged_now: bool,
    /// H.264: where the slices of the last picture that came whole start (`h264::missing_mbs`).
    layout: Vec<u32>,
    /// Pictures decoded with parts lost on the way, what they lost filled from the nearest picture (`rp_stats`'s
    /// "concealed").
    pub concealed: u64,
}

/// The concealment's control (REELPORT_TEST_RTSP=noconceal): pictures with parts lost are not concealed.
pub fn no_conceal() -> bool {
    std::env::var("REELPORT_TEST_RTSP").is_ok_and(|v| v.split(',').any(|x| x.trim() == "noconceal"))
}

/// Whether H.264 frames a lost picture left (a frame_num gap) are decoded from the nearest real picture: for reelport's
/// own decoder only, while concealing. A graphics card is given them as non-existing frames, as before: it decodes
/// against the gap by itself (as near the source as a stand-in in the tests), and a stand-in sharing a real
/// reference's surface put two entries of one surface in its reference list, where the card took the wrong one for
/// pictures that never used the lost picture (exact before, damaged with it).
fn stand_ins(conceal: bool, dec: &Dec) -> bool {
    conceal && !matches!(dec, Dec::Hw(_))
}

impl Stream {
    pub fn new(mut src: Source, dec: Dec) -> Stream {
        let frame = src.video.frame.max(1e-3);
        let conceal = src.demux.lossy() && !no_conceal();
        if let Book::H264 { dpb, .. } = &mut src.book {
            dpb.stand_ins = stand_ins(conceal, &dec);
        }
        Stream {
            src,
            dec,
            buf: Vec::new(),
            queue: VecDeque::new(),
            skip_before: f64::NEG_INFINITY,
            rhythm: None,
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
            fields: false,
            patient: false,
            conceal,
            last_decoded: None,
            left_out: 0,
            damaged_now: false,
            layout: Vec::new(),
            concealed: 0,
        }
    }

    /// Reads the stream as one that loses data (tests on a file; live streams are so from the start): `true`, pictures
    /// with parts lost concealed and damaged MPEG-TS pictures handed on with what came of them, as live streams play;
    /// `false`, the way before (no concealment, no stand-ins for lost pictures, a damaged MPEG-TS picture waits for the
    /// next keyframe): the control.
    pub fn set_loss(&mut self, conceal: bool) {
        self.conceal = conceal;
        self.src.demux.set_conceal(conceal);
        if let Book::H264 { dpb, .. } = &mut self.src.book {
            dpb.stand_ins = stand_ins(conceal, &self.dec);
        }
    }

    /// The next frame after the one in surface `id` among the decoded pictures waiting (the deinterlacer's future
    /// frame).
    pub fn after(&self, id: u32) -> Option<u32> {
        self.queue.iter().map(|p| p.surface).find(|&s| s != id)
    }

    /// The size of the picture in surface `id`.
    pub fn size_of(&self, id: u32) -> (u32, u32) {
        let (_, _, w, h) = self.dec.visible();
        self.sizes.get(id as usize).copied().filter(|s| s.0 > 0).unwrap_or((w, h))
    }

    /// How its numbers stand for light (light::of_transfer), as the stream says or else the container.
    pub fn light(&self) -> u8 {
        let t = match &self.src.book {
            Book::H264 { sps, .. } if sps.vui.colour_described => sps.vui.transfer,
            Book::Hevc { sps, .. } | Book::HevcOwn { sps, .. } => sps.transfer,
            Book::Av1 { seq, .. } | Book::Av1Own { seq, .. } => seq.transfer_characteristics,
            Book::Prores { info, .. } if info.transfer != 0 => info.transfer,
            _ => 2,
        };
        crate::light::of_transfer(if t == 2 { self.src.video.transfer.unwrap_or(2) } else { t })
    }

    /// Where its colour samples lie (H.264's chroma_sample_loc_type).
    pub fn siting(&self) -> u8 {
        self.src.book.siting()
    }

    /// Its colours, as the stream says or else the container: matrix coefficients, full range, bits a sample.
    pub fn look(&self) -> (u8, bool, u32) {
        let (matrix, full_range, bits) = self.src.book.colour();
        let matrix = if matrix == 2 { self.src.video.matrix.unwrap_or(2) } else { matrix };
        (matrix, full_range || self.src.video.full_range == Some(true), bits)
    }

    /// The length (a live HLS window's end, which grows).
    pub fn duration(&self) -> f64 {
        self.src.demux.live_duration().unwrap_or(self.src.video.duration)
    }

    /// Where to start decoding for the exact picture at `t`: early by the frames the deinterlacer looks back on (what stands
    /// still takes its other lines from them). Most seeks come by them anyway; those to a keyframe or just after
    /// it, and all of Motion JPEG's, don't.
    fn lead(&self, t: f64) -> f64 {
        let near = !matches!(self.src.file, crate::net::Input::Web(_) | crate::net::Input::Nothing);
        if self.fields && near { (t - 2.0 * self.dec.history() * self.frame).max(0.0) } else { t }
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
        self.dec.forget_shown();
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
            // an interlaced frame shown a field at a time: its second field a field's time after the first
            let n = if self.fields && self.dec.interlaced(id) { 2 } else { 1 };
            if n == 2 && seconds(tag) + self.frame < self.skip_before {
                self.dec.passed(id);
            }
            for field in 0..n {
                let pts = seconds(tag) + field as f64 * self.frame;
                self.last_seen = self.last_seen.max(pts);
                if left_out(pts, self.skip_before, self.rhythm) {
                    continue;
                }
                if pts <= self.last_out {
                    self.order_errors += 1;
                }
                self.last_out = pts;
                self.dec.retain(id);
                let size = self.size_of(id);
                self.queue.push_back(Pic { surface: id, pts, size, field });
            }
        }
        for id in released {
            self.dec.release(id);
        }
    }

    /// Decodes the next frame; returns the surface it went to (None when the frame gave no picture). At the end the
    /// remaining pictures are output and the first of them is returned (None when there were none).
    pub fn decode_next(&mut self) -> Result<Option<Pic>, String> {
        loop {
            // reelport's AV1 decoder on its own thread: the oldest unit when it is done (waiting for it when as many
            // are on their way as may be, unless patient with pictures waiting: then None, nothing done yet)
            let behind = self.queue.len() < AHEAD;
            if let Book::Av1Own { av1, threads, fixed, .. } = &mut self.src.book {
                av1.set_threads(if behind || *fixed { *threads } else { 1 });
                let full = av1.pending() >= AV1_DEPTH;
                let wait = full && !(self.patient && !self.queue.is_empty());
                match av1.take(wait)? {
                    Some((tag, pics)) => {
                        if let Some(p) = self.show_av1(tag, pics)? {
                            return Ok(Some(p));
                        }
                        continue;
                    }
                    None if full => return Ok(None),
                    None => {}
                }
            }
            // reelport's HEVC decoder on its own thread, likewise
            if let Book::HevcOwn { hevc, threads, fixed, .. } = &mut self.src.book {
                hevc.set_threads(if behind || *fixed { *threads } else { 1 });
                let full = hevc.pending() >= HEVC_DEPTH;
                let wait = full && !(self.patient && !self.queue.is_empty());
                match hevc.take(wait)? {
                    Some((_, pics)) => {
                        if let Some(p) = self.show_hevc(pics)? {
                            return Ok(Some(p));
                        }
                        continue;
                    }
                    None if full => return Ok(None),
                    None => {}
                }
            }
            let (mut buf, tag) = match self.src.first.take() {
                Some(f) => {
                    self.exact = false;
                    self.damaged_now = false;
                    f
                }
                None => {
                    let mut buf = std::mem::take(&mut self.buf);
                    // FFmpeg's pictures fill the buffer handed back as it is (a picture's length: not zeroed first)
                    if !matches!(self.src.book, Book::Raw { .. }) {
                        buf.clear();
                    }
                    match self.src.demux.next(&mut self.src.file, &mut buf)? {
                        Some(p) => {
                            self.exact = p.exact;
                            self.damaged_now = self.conceal && self.src.demux.last_damaged();
                            (buf, p.pts)
                        }
                        None => {
                            self.buf = buf;
                            if !self.eos {
                                let before = self.queue.len();
                                self.drain_vp8()?;
                                self.drain_av1()?;
                                self.drain_hevc()?;
                                let (out, released) = self.src.book.flush();
                                self.take(out, released);
                                self.eos = true;
                                // the first picture the end let out (a file shorter than the decoder's thread holds
                                // gives every picture only here), so a first picture or a seek still finds it
                                if let Some(p) = self.queue.get(before) {
                                    return Ok(Some(*p));
                                }
                            }
                            return Ok(None);
                        }
                    }
                }
            };
            let raw = matches!(self.src.book, Book::Raw { .. });
            let r = match if raw { self.decode_raw(&mut buf, tag) } else { self.decode_sample(&buf, tag) } {
                // a stream that loses data: a picture damaged past decoding is left out, and playing goes on (the
                // pictures after it are decoded against the nearest picture there is)
                Err(e) if self.conceal && e.starts_with("damaged") => {
                    self.left_out += 1;
                    Ok(None)
                }
                r => r,
            };
            if !raw {
                buf.clear();
            }
            self.buf = buf;
            if let Some(p) = r? {
                return Ok(Some(p));
            }
        }
    }

    /// One of FFmpeg's pictures: its octets go to a free buffer (swapped, not copied; `buf` gets the buffer's old
    /// octets back), which goes on the display queue at once; the previous picture's hold is let go.
    fn decode_raw(&mut self, buf: &mut Vec<u8>, tag: i64) -> Result<Option<Pic>, String> {
        let Dec::Raw(d, _) = &mut self.dec else { return Err("FFmpeg's pictures need their own decoder".into()) };
        let id = d.acquire().ok_or("no free picture buffer")?;
        std::mem::swap(&mut d.frames[id as usize], buf);
        let size = (d.width, d.height);
        self.decoded += 1;
        let Book::Raw { last, .. } = &mut self.src.book else { unreachable!() };
        let old = last.replace(id);
        self.take(vec![(id, tag)], old.into_iter().collect());
        Ok(Some(Pic { surface: id, pts: seconds(tag), size, field: 0 }))
    }

    /// A surface to decode into that is not the picture decoded last while pictures may be concealed: that one is
    /// what a damaged picture with no reference picture (an IDR that lost a slice) is concealed with, so it is kept
    /// from being written over when it was let go.
    fn acquire_keeping_last(&mut self) -> Option<u32> {
        let id = self.dec.acquire()?;
        if self.conceal && Some(id) == self.last_decoded {
            if let Some(other) = self.dec.acquire() {
                self.dec.release(id);
                return Some(other);
            }
        }
        Some(id)
    }

    fn decode_sample(&mut self, data: &[u8], tag: i64) -> Result<Option<Pic>, String> {
        let mut tag = tag;
        let pts = seconds(tag);
        let surface;
        match &mut self.src.book {
            Book::H264 { params, dpb, length_size, .. } => {
                let nals = mp4::nal_units(data, *length_size)?;
                let Some(mut pic) = h264::access_unit_with(params, &nals, self.conceal)? else { return Ok(None) };
                if pic.nal.ref_idc == 0 && left_out(pts, self.skip_before, self.rhythm) {
                    // on the way to a seek's target: nothing refers to this picture and it is not shown
                    self.skipped += 1;
                    return Ok(None);
                }
                if dxva::shape(&pic.sps) != self.dec.made_for() {
                    return Err("the picture size changes inside the stream (not supported yet)".into());
                }
                let mut done = h264::Done::default();
                let cur = dpb.begin(&pic.sps, pic.nal, &pic.header, &mut done)?;
                // stand-ins for lost pictures are held before anything is let go
                for &id in &done.retained {
                    self.dec.retain(id);
                }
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
                let id = self.acquire_keeping_last().ok_or("no free decode surface")?;
                // a picture that lost data on the way: what it lacks shows the nearest picture (an IDR: the one
                // decoded last), put in before decoding (cards that leave what no slice covers alone) and after it
                // where the lost macroblocks are known (cards that fill them with grey)
                let from = cur.nearest().or(self.last_decoded);
                let damaged = self.damaged_now;
                // a lost picture left frames with no surface (a frame_num gap): the card decodes what refers to
                // one from the picture's own surface, so that is given the nearest picture first (left to chance,
                // the surface held whatever was decoded into it last)
                let gap = self.conceal && cur.refs.iter().any(|f| f.non_existing && f.id == h264::NO_SURFACE);
                if let (true, Dec::Hw(d), Some(f)) = (damaged || gap, &self.dec, from) {
                    if f != id {
                        d.conceal(f, id);
                    }
                }
                let starts: Vec<u32> = if self.conceal { pic.slices.iter().filter_map(|n| h264::first_mb(n)).collect() } else { Vec::new() };
                if damaged && matches!(self.dec, Dec::Hw(_)) && starts.first().is_some_and(|&m| m != 0) {
                    // the picture lost its first slice: an NVIDIA card decodes nothing of the first slice handed to
                    // it when that does not start the picture, so it is handed that slice twice
                    let first = pic.slices[0];
                    pic.slices.insert(0, first);
                }
                if let Err(e) = self.dec.decode(&pic, &cur, id) {
                    self.dec.release(id);
                    return Err(e);
                }
                if self.conceal {
                    let total = pic.sps.width_mbs * pic.sps.height_mbs();
                    if !damaged {
                        let mut l = starts;
                        l.sort_unstable();
                        l.dedup();
                        self.layout = l;
                    } else if let (Dec::Hw(d), Some(f)) = (&self.dec, from) {
                        let runs = h264::missing_mbs(&starts, &self.layout, total);
                        d.conceal_mbs(f, id, &runs, pic.sps.width_mbs);
                    }
                    self.concealed += damaged as u64;
                }
                self.decoded += 1;
                self.last_decoded = Some(id);
                surface = id;
                let Book::H264 { dpb, .. } = &mut self.src.book else { unreachable!() };
                let done = dpb.finish(&cur, id, tag);
                self.take(done.output.iter().map(|f| (f.id, f.tag)).collect(), done.released);
            }
            Book::Hevc { params, dpb, length_size, .. } => {
                let nals = mp4::nal_units(data, *length_size)?;
                let Some(pic) = hevc::access_unit_with(params, &nals, self.conceal)? else { return Ok(None) };
                if pic.nal.is_slnr() && pic.sps.max_sub_layers_minus1 == 0 && left_out(pts, self.skip_before, self.rhythm) {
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
                let id = self.acquire_keeping_last().ok_or("no free decode surface")?;
                if self.damaged_now {
                    // a picture that lost data on the way: what it lacks shows the nearest picture (the card leaves
                    // what no slice segment covers alone)
                    let poc = cur.poc as i64;
                    let nearest = cur.refs.iter().enumerate().min_by_key(|(i, f)| ((f.poc as i64 - poc).abs(), std::cmp::Reverse(*i))).map(|(_, f)| f.id);
                    if let (Dec::Hw(d), Some(from)) = (&self.dec, nearest.or(self.last_decoded)) {
                        d.conceal(from, id);
                    }
                    self.concealed += 1;
                }
                if let Err(e) = self.dec.decode_hevc(&pic, &cur, id) {
                    self.dec.release(id);
                    return Err(e);
                }
                self.decoded += 1;
                self.last_decoded = Some(id);
                surface = id;
                let Book::Hevc { dpb, .. } = &mut self.src.book else { unreachable!() };
                let done = dpb.finish(&cur, id, tag);
                self.take(done.output.iter().map(|f| (f.id, f.tag)).collect(), done.released);
            }
            Book::Av1 { .. } => return self.decode_av1(data, tag),
            Book::Vp9 { .. } => return self.decode_vp9(data, tag),
            Book::Vp9Own { .. } => return self.decode_vp9_own(data, tag),
            Book::Prores { .. } => return self.decode_prores(data, tag),
            Book::Av1Own { .. } => return self.decode_av1_own(data, tag),
            Book::HevcOwn { .. } => return self.decode_hevc_own(data, tag),
            Book::Mpeg2 { .. } => return self.decode_mpeg2(data, tag),
            Book::Mjpeg { .. } => return self.decode_mjpeg(data, tag),
            Book::Vp8 { .. } => return self.decode_vp8(data, tag),
            Book::Raw { .. } => return Err("FFmpeg's pictures are not decoded here".into()),
        }
        Ok(Some(Pic { surface, pts: seconds(tag), size: self.size_of(surface), field: 0 }))
    }

    /// One MPEG-2 frame (a frame picture or a field pair): decoded into one surface from the reference frames it
    /// needs; a B frame goes out at once, an I or P frame when the next one comes. Returns the picture decoded (None
    /// when the frame is not decoded: a B frame nothing refers to on the way to a seek's target, or one whose
    /// references are missing after a seek into an open group of pictures).
    fn decode_mpeg2(&mut self, data: &[u8], tag: i64) -> Result<Option<Pic>, String> {
        let Book::Mpeg2 { parser, seq, refs } = &mut self.src.book else { unreachable!() };
        let frame = parser.frame(data)?;
        if frame.sequence {
            if let Some(s) = &parser.seq {
                if (s.mb_width(), s.mb_height(), s.progressive()) != (seq.mb_width(), seq.mb_height(), seq.progressive()) || mpeg2::refusal(s).is_some() {
                    return Err(format!("the MPEG-2 sequence changes inside the stream to {}x{} (not supported yet)", s.width(), s.height()));
                }
                **seq = s.clone();
            }
        }
        let Some(first) = frame.pictures.first() else { return Ok(None) };
        if first.second_field {
            // a second field whose first is not here (damage, or a seek between the two)
            self.skipped += 1;
            return Ok(None);
        }
        let kind = frame.coding_type();
        let coding = first.coding;
        let period = seq.frame_rate().map_or(self.src.video.frame, |(n, d)| d as f64 / n as f64);
        let mut tag = tag;
        if self.src.video.derive_pts {
            // pictures without their own time are placed by temporal_reference from the last one that had one
            let step = (period * 1e9).round() as i64;
            let tr = first.header.temporal_reference as i64;
            if frame.gop.is_some() {
                refs.base = refs.base.map(|b| b + (refs.last_tr + 1) * step);
                refs.last_tr = -1;
            }
            match refs.base {
                Some(b) if !self.exact => tag = b + tr * step,
                _ => refs.base = Some(tag - tr * step),
            }
            refs.last_tr = refs.last_tr.max(tr);
        }
        let pts = seconds(tag);
        let older = refs.older.map(|r| r.0);
        let newer = refs.newer.map(|r| r.0);
        let ready = match kind {
            mpeg2::I => true,
            mpeg2::P => newer.is_some(),
            _ => older.is_some() && newer.is_some(),
        };
        // a B frame shows its last field a field's time after its first, and the frames before a seek's target are wanted too (`lead`)
        let span = if self.fields && !coding.progressive_frame { (2.0 * self.dec.history() + 1.0) * self.frame } else { 0.0 };
        if !ready || (kind == mpeg2::B && left_out(pts + span, self.skip_before, self.rhythm.filter(|_| span == 0.0))) {
            self.skipped += 1;
            return Ok(None);
        }
        let id = self.dec.acquire().ok_or("no free decode surface")?;
        // reelport's own decoder shares the rows out to threads while behind (on the way to a seek's target, or with fewer
        // than two pictures waiting to be shown); else one is the cheapest way to keep up
        let behind = pts < self.skip_before || self.queue.len() < 2;
        for pic in &frame.pictures {
            let (forward, backward) = match pic.header.coding_type {
                mpeg2::I => (None, None),
                // the second field of a frame whose first is an I field: with no frame before, its own first field
                mpeg2::P => (newer.or(Some(id)), None),
                _ => (older, newer),
            };
            let done = match &mut self.dec {
                Dec::Hw(d) => d.decode_mpeg2(seq, pic, data, id, forward, backward),
                Dec::Mpeg2(d, _) => {
                    d.behind(behind);
                    d.decode(seq, pic, data, id, forward, backward)
                }
                _ => Err("MPEG-2 is not decoded here".into()),
            };
            if let Err(e) = done {
                self.dec.release(id);
                return Err(e);
            }
        }
        let top_first = if first.is_field() { coding.picture_structure == mpeg2::TOP_FIELD } else { coding.top_field_first };
        self.dec.set_scan(id, crate::deint::Scan { interlaced: !seq.progressive() && !coding.progressive_frame, top_field_first: top_first });
        self.decoded += 1;
        if kind == mpeg2::B {
            self.take(vec![(id, tag)], vec![id]);
        } else {
            let prev = refs.newer.replace((id, tag));
            let gone = std::mem::replace(&mut refs.older, prev);
            self.take(prev.into_iter().collect(), gone.map(|g| g.0).into_iter().collect());
        }
        Ok(Some(Pic { surface: id, pts, size: self.size_of(id), field: 0 }))
    }

    /// One Motion JPEG picture (or two fields): decoded, copied to a surface and shown in its turn. One that isn't going to be
    /// shown isn't decoded, as no other needs it; one too damaged to say what it is is left out.
    fn decode_mjpeg(&mut self, data: &[u8], tag: i64) -> Result<Option<Pic>, String> {
        let pts = seconds(tag);
        // (the frames before a seek's target are wanted too: `lead`)
        let span = if self.fields { (2.0 * self.dec.history() + 1.0) * self.frame } else { 0.0 };
        if left_out(pts + span, self.skip_before, self.rhythm.filter(|_| span == 0.0)) {
            self.last_seen = self.last_seen.max(pts);
            self.skipped += 1;
            return Ok(None);
        }
        let behind = self.queue.len() < 2;
        let Book::Mjpeg { jpeg, picture, fields, .. } = &mut self.src.book else { unreachable!() };
        let Dec::Mpeg2(d, _) = &mut self.dec else { return Err("Motion JPEG is not decoded here".into()) };
        d.behind(behind);
        // the two fields are looked for in each picture, as each has a length of its own
        let two = fields.and_then(|f| soft::mjpeg::fields(data).map(|n| soft::mjpeg::Fields { top_first: f.top_first, ..n }));
        let done = match two {
            Some(f) => jpeg.decode_fields(data, f, picture, d.threads),
            None => jpeg.decode(data, picture, d.threads),
        };
        if done.is_err() {
            d.damaged += 1;
            self.skipped += 1;
            return Ok(None);
        }
        let shown = (d.visible.2 as usize, d.visible.3 as usize);
        if (picture.width, picture.height) != shown {
            if fields.is_some() && two.is_none() {
                // one field where the others are pairs
                d.damaged += 1;
                self.skipped += 1;
                return Ok(None);
            }
            return Err(format!("the picture size changes inside the stream to {}x{} (not supported yet)", picture.width, picture.height));
        }
        let id = self.dec.acquire().ok_or("no free decode surface")?;
        let Dec::Mpeg2(d, _) = &mut self.dec else { unreachable!() };
        if let Err(e) = d.frame(id).ok_or("no free decode surface".into()).and_then(|f| f.take_jpeg(picture)) {
            self.dec.release(id);
            return Err(e);
        }
        // (a picture cut short after its first field still stands among fields)
        let scan = crate::deint::Scan { interlaced: fields.is_some() && picture.interlaced, top_field_first: fields.is_some_and(|f| f.top_first) };
        self.dec.set_scan(id, scan);
        self.decoded += 1;
        let size = self.size_of(id);
        self.take(vec![(id, tag)], vec![id]);
        Ok(Some(Pic { surface: id, pts, size, field: 0 }))
    }

    /// One ProRes picture: decoded into a planar buffer (or, two fields, a frame of the deinterlacer's) and shown in its
    /// turn, on up to the book's threads while behind (a jump to it, or fewer than two pictures waiting), else on this one
    /// alone. One that isn't going to be shown isn't decoded, as no other needs it.
    fn decode_prores(&mut self, data: &[u8], tag: i64) -> Result<Option<Pic>, String> {
        let pts = seconds(tag);
        let span = if self.fields { (2.0 * self.dec.history() + 1.0) * self.frame } else { 0.0 };
        if left_out(pts + span, self.skip_before, self.rhythm.filter(|_| span == 0.0)) {
            self.last_seen = self.last_seen.max(pts);
            self.skipped += 1;
            return Ok(None);
        }
        let behind = pts < self.skip_before || self.queue.len() < 2;
        let time = if self.fields { 2.0 * self.frame } else { self.frame };
        let Book::Prores { prores, info, threads, cost } = &mut self.src.book else { unreachable!() };
        let threads = if behind { *threads } else { prores_threads(*cost, time, *threads) };
        let Ok(now) = soft::prores::info(data) else {
            // too damaged to say what it is: left out
            self.skipped += 1;
            return Ok(None);
        };
        if (now.width, now.height) != (info.width, info.height) || (now.interlace == 0) != (info.interlace == 0) {
            return Err(format!("the picture changes inside the stream to {} x {}{} (not supported yet)", now.width, now.height, if now.interlace == 0 { "" } else { ", interlaced" }));
        }
        let id = self.dec.acquire().ok_or("no free picture buffer")?;
        let start = Instant::now();
        let done = match &mut self.dec {
            Dec::Raw(d, _) => prores.decode(data, &mut d.frames[id as usize], threads),
            Dec::Mpeg2(d, _) => d.frame(id).ok_or("no free decode surface".into()).and_then(|f| {
                let (w, n) = (f.width, f.width / 2);
                let [y, u, v] = f.planes_mut();
                prores.decode_fields(data, [(y, w), (u, n), (v, n)], threads)
            }),
            _ => Err("ProRes is not decoded here".into()),
        };
        if done.is_err() {
            self.dec.release(id);
            self.skipped += 1;
            return Ok(None);
        }
        let took = start.elapsed().as_secs_f64() * threads as f64;
        *cost = if *cost == 0.0 { took } else { *cost + (took - *cost) / 8.0 };
        self.dec.set_scan(id, crate::deint::Scan { interlaced: now.interlace != 0, top_field_first: now.interlace == 1 });
        self.decoded += 1;
        let size = self.size_of(id);
        self.take(vec![(id, tag)], vec![id]);
        Ok(Some(Pic { surface: id, pts, size, field: 0 }))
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
        let (skip_before, rhythm) = (self.skip_before, self.rhythm);
        // on the way to a seek's target: a frame nothing refers to is not decoded (it is not shown either)
        let skip = |h: &av1::FrameHeader| h.refresh_frame_flags == 0 && left_out(pts, skip_before, rhythm);
        let (done, result) = av1::play(jobs, slots, &mut Av1Target { dec: &mut self.dec, seq, data }, &skip);
        self.decoded += done.decoded;
        self.skipped += done.skipped;
        let shown = done.shown.filter(|_| result.is_ok());
        self.take(shown.map(|id| (id, tag)).into_iter().collect(), done.held);
        result?;
        Ok(shown.map(|surface| Pic { surface, pts, size: self.size_of(surface), field: 0 }))
    }

    /// One VP8 frame goes to reelport's decoder. Behind (on the way to a seek's target, or with fewer than two
    /// pictures waiting to be shown) the frames go to worker threads, several at once; else each is decoded here,
    /// one at a time (the cheapest way to keep up). The frames decoded by now come out in order, waiting for the
    /// oldest when as many are in flight as may be. Returns the first picture that went on the display queue.
    fn decode_vp8(&mut self, data: &[u8], tag: i64) -> Result<Option<Pic>, String> {
        let behind = seconds(tag) < self.skip_before || self.queue.len() < 2;
        let Book::Vp8 { vp8 } = &mut self.src.book else { unreachable!() };
        vp8.submit(data, tag, !behind)?;
        let depth = if behind { vp8.threads() } else { 1 };
        let mut first = None;
        loop {
            let Book::Vp8 { vp8 } = &mut self.src.book else { unreachable!() };
            let wait = vp8.pending() >= depth;
            let Some((frame, tag)) = vp8.take(wait) else { break };
            let size = vp8.size();
            if let Some(p) = self.show_vp8(frame, tag, size)? {
                first = first.or(Some(p));
            }
        }
        Ok(first)
    }

    /// The end of the stream: the VP8 frames still in flight come out.
    fn drain_vp8(&mut self) -> Result<(), String> {
        loop {
            let Book::Vp8 { vp8 } = &mut self.src.book else { return Ok(()) };
            let Some((frame, tag)) = vp8.take(true) else { return Ok(()) };
            let size = vp8.size();
            self.show_vp8(frame, tag, size)?;
        }
    }

    /// A decoded VP8 frame: a picture shown is copied to a free planar buffer, which goes on the display queue (an
    /// altref frame is decoded but not shown; on the way to a seek's target the copy is left out).
    fn show_vp8(&mut self, frame: Option<Arc<soft::vp8::Frame>>, tag: i64, (w, h): (usize, usize)) -> Result<Option<Pic>, String> {
        self.decoded += 1;
        let Some(frame) = frame else { return Ok(None) };
        let pts = seconds(tag);
        let Dec::Raw(d, _) = &mut self.dec else { return Err("reelport's VP8 pictures need a planar buffer".into()) };
        // the picture's visible size is the decoder's (the buffer is whole macroblocks)
        if (w, h) != (d.width as usize, d.height as usize) {
            return Err(format!("the picture size changes inside the stream to {w}x{h} (not supported yet)"));
        }
        if left_out(pts, self.skip_before, self.rhythm) {
            self.last_seen = self.last_seen.max(pts);
            return Ok(None);
        }
        let id = d.acquire().ok_or("no free picture buffer")?;
        let size = (d.width, d.height);
        let buf = &mut d.frames[id as usize];
        buf.clear();
        frame.picture().write_i420(w, h, buf);
        // the buffer's own hold goes at once: the decoder keeps its references itself
        self.take(vec![(id, tag)], vec![id]);
        Ok(Some(Pic { surface: id, pts, size, field: 0 }))
    }

    /// One VP9 sample: its frames (a superframe's one by one) decoded in order, each refreshing the slots it
    /// names; the frame it shows goes out with the sample's time.
    fn decode_vp9(&mut self, data: &[u8], tag: i64) -> Result<Option<Pic>, String> {
        let pts = seconds(tag);
        let Book::Vp9 { vp9, slots, key } = &mut self.src.book else { unreachable!() };
        let jobs = vp9.sample(data)?;
        let (skip_before, rhythm) = (self.skip_before, self.rhythm);
        // on the way to a seek's target: a frame nothing refers to is not decoded (it is not shown either)
        let skip = |h: &vp9::FrameHeader| h.refresh_frame_flags == 0 && left_out(pts, skip_before, rhythm);
        let mut t = Vp9Target { dec: &mut self.dec, data, key, sizes: &mut self.sizes };
        let (done, result) = vp9::play(jobs, slots, &mut t, &skip);
        self.decoded += done.decoded;
        self.skipped += done.skipped;
        let shown = done.shown.filter(|_| result.is_ok());
        self.take(shown.map(|id| (id, tag)).into_iter().collect(), done.held);
        result?;
        Ok(shown.map(|surface| Pic { surface, pts, size: self.size_of(surface), field: 0 }))
    }

    /// One VP9 sample to reelport's decoder, on this thread: its tile columns on up to the book's threads while
    /// behind (on the way to a seek's target, or with fewer than two pictures waiting to be shown), else on this
    /// thread alone (the cheapest way to keep up). The picture it shows is copied to a free planar buffer, which goes
    /// on the display queue (on the way to a seek's target the copy is left out).
    fn decode_vp9_own(&mut self, data: &[u8], tag: i64) -> Result<Option<Pic>, String> {
        let pts = seconds(tag);
        let behind = pts < self.skip_before || self.queue.len() < 2;
        let Book::Vp9Own { vp9, threads, fixed, .. } = &mut self.src.book else { unreachable!() };
        vp9.set_threads(if behind || *fixed { *threads } else { 1 });
        let shown = vp9.decode(data)?;
        self.decoded += 1;
        // a sample shows one picture (a superframe's hidden frames show none)
        let Some(pic) = shown.last() else { return Ok(None) };
        let Dec::Raw(d, _) = &mut self.dec else { return Err("reelport's VP9 pictures need a planar buffer".into()) };
        if (pic.width(), pic.height()) != (d.width as usize, d.height as usize) {
            return Err(format!("the picture size changes inside the stream to {}x{} (not supported yet)", pic.width(), pic.height()));
        }
        if (pic.bit_depth() > 8) != d.p010 {
            return Err(format!("the bit depth changes inside the stream to {} (not supported)", pic.bit_depth()));
        }
        if left_out(pts, self.skip_before, self.rhythm) {
            self.last_seen = self.last_seen.max(pts);
            return Ok(None);
        }
        let id = d.acquire().ok_or("no free picture buffer")?;
        let size = (d.width, d.height);
        pic.write_i420(&mut d.frames[id as usize]);
        // the buffer's own hold goes at once: the decoder keeps its references itself
        self.take(vec![(id, tag)], vec![id]);
        Ok(Some(Pic { surface: id, pts, size, field: 0 }))
    }
}

impl Stream {
    /// One AV1 temporal unit to reelport's decoder, which decodes it on a thread of its own (soft::av1::pipe): on up
    /// to the book's threads while behind (on the way to a seek's target, or with fewer than AHEAD pictures waiting to
    /// be shown: with two, 10-bit 1080p dropped 10 to 11 frames in 10 s, with three none), else on one. On the way to a seek's target, frames nothing refers to are not decoded and shown
    /// frames get no film grain (they are not shown). Its pictures come out in decode_next, in order.
    fn decode_av1_own(&mut self, data: &[u8], tag: i64) -> Result<Option<Pic>, String> {
        let hurry = left_out(seconds(tag), self.skip_before, self.rhythm);
        let behind = hurry || self.queue.len() < AHEAD;
        let Book::Av1Own { av1, threads, fixed, .. } = &mut self.src.book else { unreachable!() };
        av1.set_threads(if behind || *fixed { *threads } else { 1 });
        av1.submit(data, tag, hurry)?;
        Ok(None)
    }

    /// A decoded AV1 temporal unit: the picture it shows (hidden frames show none) is copied to a free planar buffer,
    /// which goes on the display queue (on the way to a seek's target the copy is left out).
    fn show_av1(&mut self, tag: i64, shown: Vec<Arc<soft::av1::Picture>>) -> Result<Option<Pic>, String> {
        let pts = seconds(tag);
        self.decoded += 1;
        let Some(pic) = shown.last() else { return Ok(None) };
        let Dec::Raw(d, _) = &mut self.dec else { return Err("reelport's AV1 pictures need a planar buffer".into()) };
        if (pic.width(), pic.height()) != (d.width as usize, d.height as usize) {
            return Err(format!("the picture size changes inside the stream to {}x{} (not supported yet)", pic.width(), pic.height()));
        }
        if (pic.bit_depth() > 8) != d.p010 {
            return Err(format!("the bit depth changes inside the stream to {} (not supported)", pic.bit_depth()));
        }
        if left_out(pts, self.skip_before, self.rhythm) {
            self.last_seen = self.last_seen.max(pts);
            return Ok(None);
        }
        let id = d.acquire().ok_or("no free picture buffer")?;
        let size = (d.width, d.height);
        pic.write_i420(&mut d.frames[id as usize]);
        // the buffer's own hold goes at once: the decoder keeps its references itself
        self.take(vec![(id, tag)], vec![id]);
        Ok(Some(Pic { surface: id, pts, size, field: 0 }))
    }

    /// The end of the stream: the AV1 units still on their way come out.
    fn drain_av1(&mut self) -> Result<(), String> {
        loop {
            let Book::Av1Own { av1, .. } = &mut self.src.book else { return Ok(()) };
            let Some((tag, pics)) = av1.take(true)? else { return Ok(()) };
            self.show_av1(tag, pics)?;
        }
    }

    /// One HEVC sample to reelport's decoder, which decodes it on a thread of its own (soft::hevc::pipe): on up to the
    /// book's threads while behind (on the way to a seek's target, or with fewer than AHEAD pictures waiting to be
    /// shown), else on one. On the way to a seek's target, pictures nothing refers to are not decoded. The pictures
    /// come out in decode_next, in output order.
    fn decode_hevc_own(&mut self, data: &[u8], tag: i64) -> Result<Option<Pic>, String> {
        let hurry = left_out(seconds(tag), self.skip_before, self.rhythm);
        let behind = hurry || self.queue.len() < AHEAD;
        let exact = self.exact;
        let Book::HevcOwn { hevc, threads, fixed, .. } = &mut self.src.book else { unreachable!() };
        hevc.set_threads(if behind || *fixed { *threads } else { 1 });
        hevc.submit(data, tag, exact, hurry)?;
        Ok(None)
    }

    /// The pictures a decoded HEVC sample let out (output order, each with its time): each is copied to a free planar
    /// buffer, which goes on the display queue (on the way to a seek's target the copy is left out).
    fn show_hevc(&mut self, pics: Vec<Arc<soft::hevc::picture::Frame>>) -> Result<Option<Pic>, String> {
        let mut last = None;
        for pic in pics {
            self.decoded += 1;
            let pts = seconds(pic.tag);
            let Dec::Raw(d, _) = &mut self.dec else { return Err("reelport's HEVC pictures need a planar buffer".into()) };
            let (w, h) = pic.visible();
            if (w, h) != (d.width as usize, d.height as usize) {
                return Err(format!("the picture size changes inside the stream to {w}x{h} (not supported yet)"));
            }
            if (pic.bit_depth_y > 8 || pic.bit_depth_c > 8) != d.p010 {
                return Err(format!("the bit depth changes inside the stream to {} (not supported)", pic.bit_depth_y));
            }
            if left_out(pts, self.skip_before, self.rhythm) {
                self.last_seen = self.last_seen.max(pts);
                continue;
            }
            let id = d.acquire().ok_or("no free picture buffer")?;
            let size = (d.width, d.height);
            pic.write_i420(&mut d.frames[id as usize]);
            // the buffer's own hold goes at once: the decoder keeps its references itself
            self.take(vec![(id, pic.tag)], vec![id]);
            last = Some(Pic { surface: id, pts, size, field: 0 });
        }
        Ok(last)
    }

    /// The end of the stream: the HEVC samples still on their way come out, then every picture still waiting.
    fn drain_hevc(&mut self) -> Result<(), String> {
        let Book::HevcOwn { hevc, .. } = &mut self.src.book else { return Ok(()) };
        hevc.submit_end()?;
        loop {
            let Book::HevcOwn { hevc, .. } = &mut self.src.book else { return Ok(()) };
            let Some((_, pics)) = hevc.take(true)? else { return Ok(()) };
            self.show_hevc(pics)?;
        }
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
            // the graphics card first (unless reelport's own decoder is asked for: SOFTWARE, REELPORT_TEST_HEVC=own)
            let forced = soft::hevc::forced();
            if f & flags::SOFTWARE == 0 && forced != Some("own") {
                if soft::hevc::card_left_out() {
                    why = "the graphics card's HEVC decoder is left out (test switch)".into();
                } else {
                    let profile = if sps.bit_depth_luma == 10 { dxva::HEVC_MAIN10 } else { dxva::HEVC_MAIN };
                    let coded = (sps.width.next_multiple_of(16), sps.height.next_multiple_of(16));
                    match dxva::Decoder::new_for(&dev.device, &dev.context, &profile, coded, sps.visible(), sps.dpb_frames() + EXTRA_SURFACES, hevc_shape(sps), &dev.adapter) {
                        Ok(dec) => return Ok(Stream::new(src, Dec::Hw(dec))),
                        Err(e) => why = e,
                    }
                }
            }
            // then reelport's own decoder when it is turned on (or asked for); else FFmpeg when it is set (the error
            // sends the file there); else reelport's own decoder as the last resort, so the file still plays
            let own = f & flags::SOFTWARE != 0 || soft::hevc::enabled() || (forced.is_none() && ffmpeg::path().is_none());
            if !own {
                let off = if forced == Some("gpu") { "reelport's own HEVC decoder is left out (test switch REELPORT_TEST_HEVC=gpu)" } else { soft::hevc::OFF };
                return Err(if why.is_empty() { off.to_string() } else { format!("{why}; {off}") });
            }
            if let Err(e) = soft::hevc::check_sps(sps) {
                return Err(if why.is_empty() { e } else { format!("{why}; {e}") });
            }
            return hevc_own(dev, src);
        }
        Book::Vp9 { key, .. } => {
            // the graphics card first (unless reelport's own decoder is asked for: SOFTWARE, REELPORT_TEST_VP9=own)
            let forced = soft::vp9::forced();
            if f & flags::SOFTWARE == 0 && forced != Some("own") {
                if soft::vp9::card_left_out() {
                    why = "the graphics card's VP9 decoder is left out (test switch)".into();
                } else {
                    let profile = if key.bit_depth == 10 { dxva::VP9_PROFILE2 } else { dxva::VP9_PROFILE0 };
                    // surfaces as large as the largest picture the container or the first key frame names
                    let (w, h) = (key.width.max(src.video.width), key.height.max(src.video.height));
                    let coded = (w.next_multiple_of(16), h.next_multiple_of(16));
                    let visible = (0, 0, key.width, key.height);
                    let surfaces = vp9::NUM_REF_FRAMES as u32 + EXTRA_SURFACES;
                    match dxva::Decoder::new_for(&dev.device, &dev.context, &profile, coded, visible, surfaces, (w, h, key.bit_depth), &dev.adapter) {
                        Ok(dec) => return Ok(Stream::new(src, Dec::Hw(dec))),
                        Err(e) => why = e,
                    }
                }
            }
            // then reelport's own decoder when it is turned on (or asked for); else FFmpeg when it is set (the error
            // sends the file there); else reelport's own decoder as the last resort, so the file still plays
            let own = f & flags::SOFTWARE != 0 || soft::vp9::enabled() || (forced.is_none() && ffmpeg::path().is_none());
            if !own {
                let off = if forced == Some("gpu") { "reelport's own VP9 decoder is left out (test switch REELPORT_TEST_VP9=gpu)" } else { soft::vp9::OFF };
                return Err(if why.is_empty() { off.to_string() } else { format!("{why}; {off}") });
            }
            return vp9_own(dev, src);
        }
        Book::Av1 { seq, .. } => {
            // the graphics card first (unless reelport's own decoder is asked for: SOFTWARE, REELPORT_TEST_AV1=own)
            let forced = soft::av1::forced();
            if f & flags::SOFTWARE == 0 && forced != Some("own") {
                if soft::av1::card_left_out() {
                    why = "the graphics card's AV1 decoder is left out (test switch)".into();
                } else if let Err(e) = av1::check_supported(seq) {
                    // monochrome: the card's decoders take 4:2:0 only
                    why = e;
                } else {
                    let profile = if seq.bit_depth == 10 { dxva::AV1_MAIN10 } else { dxva::AV1_MAIN };
                    let coded = (seq.max_width.next_multiple_of(16), seq.max_height.next_multiple_of(16));
                    let visible = (0, 0, seq.max_width, seq.max_height);
                    let surfaces = av1::NUM_REF_FRAMES as u32 + EXTRA_SURFACES;
                    match dxva::Decoder::new_for(&dev.device, &dev.context, &profile, coded, visible, surfaces, (seq.max_width, seq.max_height, seq.bit_depth), &dev.adapter) {
                        Ok(dec) => return Ok(Stream::new(src, Dec::Hw(dec))),
                        Err(e) => why = e,
                    }
                }
            }
            // then reelport's own decoder when it is turned on (or asked for); else FFmpeg when it is set (the error
            // sends the file there); else reelport's own decoder as the last resort, so the file still plays
            let own = f & flags::SOFTWARE != 0 || soft::av1::enabled() || (forced.is_none() && ffmpeg::path().is_none());
            if !own {
                let off = if forced == Some("gpu") { "reelport's own AV1 decoder is left out (test switch REELPORT_TEST_AV1=gpu)" } else { soft::av1::OFF };
                return Err(if why.is_empty() { off.to_string() } else { format!("{why}; {off}") });
            }
            if let Err(e) = soft::av1::check_sequence(seq) {
                return Err(if why.is_empty() { e } else { format!("{why}; {e}") });
            }
            return av1_own(dev, src);
        }
        Book::Mpeg2 { seq, .. } => {
            // the graphics card first, for what it decodes (unless reelport's own decoder is asked for: SOFTWARE,
            // REELPORT_TEST_MPEG2=own), then reelport's own
            let forced = soft::mpeg2::forced();
            let why = if f & flags::SOFTWARE != 0 || forced == Some("own") {
                String::new()
            } else if f & flags::TEST_NO_MPEG2_DECODER != 0 {
                "the graphics card's MPEG-2 decoder is hidden (test switch)".into()
            } else if let Some(e) = mpeg2::card_refusal(seq) {
                e.into()
            } else {
                match mpeg2_on_card(dev, seq) {
                    Ok(dec) => {
                        let interlaced = !seq.progressive();
                        return Ok(mpeg2_stream(src, Dec::Hw(dec), interlaced));
                    }
                    Err(e) => e,
                }
            };
            if forced == Some("gpu") {
                return Err(format!("{why}; reelport's own MPEG-2 decoder is left out (test switch REELPORT_TEST_MPEG2=gpu)"));
            }
            let interlaced = !seq.progressive();
            let dec = soft::mpeg2::Decoder::new(seq, mpeg2_surfaces(interlaced)).map_err(|e| if why.is_empty() { e } else { format!("{why}; {e}") })?;
            let upload = render::Upload::with_format(&dev.device, (seq.width().next_multiple_of(2), seq.height().next_multiple_of(2)), crate::sys::DXGI_FORMAT_NV12)?;
            return Ok(mpeg2_stream(src, Dec::Mpeg2(Box::new(dec), upload), interlaced));
        }
        Book::Mjpeg { fields, .. } => {
            let info = src.first.as_ref().and_then(|(f, _)| soft::mjpeg::info(f).ok()).ok_or("the Motion JPEG stream does not start with a picture")?;
            let interlaced = fields.is_some();
            let size = (info.width as u32, info.height as u32 * if interlaced { 2 } else { 1 });
            let coded = (size.0.next_multiple_of(16), size.1.next_multiple_of(if interlaced { 32 } else { 16 }));
            let tall = info.layout == soft::mjpeg::Layout::Yuv422;
            let dec = soft::mpeg2::Decoder::store(size, coded, tall, mpeg2_surfaces(interlaced), "reelport's Motion JPEG decoder".into());
            let upload = render::Upload::with_format(&dev.device, (size.0.next_multiple_of(2), size.1.next_multiple_of(2)), crate::sys::DXGI_FORMAT_NV12)?;
            return Ok(mpeg2_stream(src, Dec::Mpeg2(Box::new(dec), upload), interlaced));
        }
        Book::Prores { info, threads, .. } => {
            let size = (info.width as u32, info.height as u32);
            let label = format!("reelport's ProRes decoder, {threads} thread{}", if *threads == 1 { "" } else { "s" });
            if info.interlace == 0 {
                let raw = Raw::new(size.0, size.1, true, EXTRA_SURFACES, label);
                let upload = render::Upload::with_format(&dev.device, raw.coded(), crate::sys::DXGI_FORMAT_P010)?;
                return Ok(Stream::new(src, Dec::Raw(Box::new(raw), upload)));
            }
            let coded = (size.0.next_multiple_of(16), size.1.next_multiple_of(32));
            let dec = soft::mpeg2::Decoder::store(size, coded, true, mpeg2_surfaces(true), label);
            let upload = render::Upload::with_format(&dev.device, (size.0.next_multiple_of(2), size.1.next_multiple_of(2)), crate::sys::DXGI_FORMAT_NV12)?;
            return Ok(mpeg2_stream(src, Dec::Mpeg2(Box::new(dec), upload), true));
        }
        Book::Vp8 { .. } => {
            // the size of the first key frame (the stream's, as FFmpeg's pictures have it)
            let t = src.first.as_ref().and_then(|(f, _)| soft::vp8::key_frame_in(f)).ok_or("the VP8 stream does not start with a key frame")?;
            let n = match &src.book {
                Book::Vp8 { vp8 } => vp8.threads(),
                _ => 1,
            };
            let label = format!("reelport's VP8 decoder, {n} thread{}", if n == 1 { "" } else { "s" });
            let raw = Raw::new(t.width as u32, t.height as u32, false, EXTRA_SURFACES, label);
            let upload = render::Upload::with_format(&dev.device, raw.coded(), crate::sys::DXGI_FORMAT_NV12)?;
            return Ok(Stream::new(src, Dec::Raw(Box::new(raw), upload)));
        }
        Book::Vp9Own { .. } => return Err("the VP9 stream is already on reelport's decoder".into()),
        Book::Av1Own { .. } => return Err("the AV1 stream is already on reelport's decoder".into()),
        Book::HevcOwn { .. } => return Err("the HEVC stream is already on reelport's decoder".into()),
        Book::Raw { bits, .. } => {
            let (w, h, p010) = (src.video.width, src.video.height, *bits > 8);
            let label = match &src.demux {
                Demuxer::Ffmpeg(v) => format!("FFmpeg's {} decoder, {} thread{}", v.codec(), v.threads, if v.threads == 1 { "" } else { "s" }),
                _ => "FFmpeg".into(),
            };
            let raw = Raw::new(w, h, p010, EXTRA_SURFACES, label);
            let upload = render::Upload::with_format(&dev.device, raw.coded(), if p010 { crate::sys::DXGI_FORMAT_P010 } else { crate::sys::DXGI_FORMAT_NV12 })?;
            return Ok(Stream::new(src, Dec::Raw(Box::new(raw), upload)));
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

/// Surfaces for MPEG-2: two reference frames, the one being decoded and, when deinterlacing, the past frames the
/// deinterlacer holds.
fn mpeg2_surfaces(interlaced: bool) -> u32 {
    3 + EXTRA_SURFACES + if interlaced { 3 } else { 0 }
}

/// The graphics card's MPEG-2 decoder for a sequence, with its deinterlacer when that is interlaced.
fn mpeg2_on_card(dev: &render::Device, seq: &mpeg2::Sequence) -> Result<dxva::Decoder, String> {
    let coded = (seq.mb_width() * 16, seq.mb_height() * 16);
    let visible = (0, 0, seq.width(), seq.height());
    let interlaced = !seq.progressive();
    let mut dec = dxva::Decoder::new_for(&dev.device, &dev.context, &dxva::MPEG2, coded, visible, mpeg2_surfaces(interlaced), (seq.width(), seq.height(), 8), &dev.adapter)?;
    if interlaced {
        let rate = seq.frame_rate().unwrap_or((25, 1));
        let bt709 = match seq.matrix() {
            Some(1) => true,
            Some(m) if m != 2 => false,
            _ => render::hd_size(seq.width(), seq.height()),
        };
        dec.out = Some(Box::new(crate::deint::Out::new(&dev.device, &dev.context, dec.surfaces(), coded, visible, rate, bt709)?));
    }
    Ok(dec)
}

/// An MPEG-2 stream on its decoder: an interlaced one shows a picture a field, so the player's step is a field's time.
fn mpeg2_stream(src: Source, dec: Dec, interlaced: bool) -> Stream {
    let mut st = Stream::new(src, dec);
    if interlaced {
        st.frame /= 2.0;
        st.fields = true;
    }
    st
}

/// The stream for a VP9 source on reelport's own decoder: pictures the size of the first key frame, copied to a
/// planar buffer each (Dec::Raw, NV12 or P010 for 10 bits).
fn vp9_own(dev: &render::Device, mut src: Source) -> Result<Stream, String> {
    let Book::Vp9 { key, .. } = std::mem::replace(&mut src.book, Book::Raw { bits: 8, last: None, siting: 0 }) else { unreachable!() };
    let (threads, fixed) = vp9_threads();
    let label = format!("reelport's VP9 decoder, {threads} thread{}", if threads == 1 { "" } else { "s" });
    let p010 = key.bit_depth > 8;
    let raw = Raw::new(key.width, key.height, p010, EXTRA_SURFACES, label);
    let upload = render::Upload::with_format(&dev.device, raw.coded(), if p010 { crate::sys::DXGI_FORMAT_P010 } else { crate::sys::DXGI_FORMAT_NV12 })?;
    src.book = Book::Vp9Own { vp9: Box::new(soft::vp9::Decoder::new(threads)), key, threads, fixed };
    Ok(Stream::new(src, Dec::Raw(Box::new(raw), upload)))
}

/// The stream for an AV1 source on reelport's own decoder: pictures the size the sequence header names (as the
/// graphics card's), copied to a planar buffer each (Dec::Raw, NV12 or P010 for 10 bits; monochrome with grey
/// chroma).
fn av1_own(dev: &render::Device, mut src: Source) -> Result<Stream, String> {
    let Book::Av1 { seq, .. } = std::mem::replace(&mut src.book, Book::Raw { bits: 8, last: None, siting: 0 }) else { unreachable!() };
    let (threads, fixed) = av1_threads();
    let label = format!("reelport's AV1 decoder, {threads} thread{}", if threads == 1 { "" } else { "s" });
    let p010 = seq.bit_depth > 8;
    let raw = Raw::new(seq.max_width, seq.max_height, p010, EXTRA_SURFACES, label);
    let upload = render::Upload::with_format(&dev.device, raw.coded(), if p010 { crate::sys::DXGI_FORMAT_P010 } else { crate::sys::DXGI_FORMAT_NV12 })?;
    src.book = Book::Av1Own { av1: Box::new(soft::av1::pipe::Pipeline::new(threads)?), seq, threads, fixed };
    Ok(Stream::new(src, Dec::Raw(Box::new(raw), upload)))
}

/// The stream for an HEVC source on reelport's own decoder: pictures the size of the conformance window, copied to a
/// planar buffer each (Dec::Raw, NV12 or P010 for 10 bits).
fn hevc_own(dev: &render::Device, mut src: Source) -> Result<Stream, String> {
    let Book::Hevc { params, sps, length_size, .. } = std::mem::replace(&mut src.book, Book::Raw { bits: 8, last: None, siting: 0 }) else { unreachable!() };
    let (threads, fixed) = hevc_threads();
    let label = format!("reelport's HEVC decoder, {threads} thread{}", if threads == 1 { "" } else { "s" });
    let (_, _, w, h) = sps.visible();
    let p010 = sps.bit_depth_luma > 8 || sps.bit_depth_chroma > 8;
    let raw = Raw::new(w, h, p010, EXTRA_SURFACES, label);
    let upload = render::Upload::with_format(&dev.device, raw.coded(), if p010 { crate::sys::DXGI_FORMAT_P010 } else { crate::sys::DXGI_FORMAT_NV12 })?;
    // decoding times (AVI, MPEG access units without a time): the decoder places pictures by their order count
    let frame = if src.video.derive_pts { src.video.frame } else { 0.0 };
    let pipe = soft::hevc::pipe::Pipeline::new(threads, length_size as usize, params, frame)?;
    src.book = Book::HevcOwn { hevc: Box::new(pipe), sps, threads, fixed };
    Ok(Stream::new(src, Dec::Raw(Box::new(raw), upload)))
}

/// The most threads reelport's HEVC decoder takes while behind: HEVC_THREADS (at most the processor's threads); the
/// test switch REELPORT_TEST_HEVC_THREADS=N takes N always, behind or not (`true`).
fn hevc_threads() -> (usize, bool) {
    let max = std::thread::available_parallelism().map_or(1, |n| n.get());
    match std::env::var("REELPORT_TEST_HEVC_THREADS").ok().and_then(|v| v.parse::<usize>().ok()) {
        Some(n) => (n.clamp(1, max), true),
        None => (HEVC_THREADS.clamp(1, max), false),
    }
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
    r.subs = Some(shared.subs.clone());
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
    let mut st = stream_or_ffmpeg(r.device(), src, &shared.path, shared.video_choice, shared.start, f, &|m| shared.mark(m))?;
    let (matrix, full_range, bits) = st.src.book.colour();
    // the container says what the stream leaves unspecified (matrix coefficients 2)
    let matrix = if matrix == 2 { st.src.video.matrix.unwrap_or(2) } else { matrix };
    let full_range = full_range || st.src.video.full_range == Some(true);
    let reader = st.src.demux.describe();
    let rotation = st.src.video.rotation;
    shared.mark("decoder ready");
    let visible = st.dec.visible();
    let colour = render::colour_bits(matrix, full_range, visible, st.dec.coded(), if st.dec.format() == crate::sys::DXGI_FORMAT_P010 { bits.max(10) } else { 8 }).lit(st.light()).sited(st.siting(), st.dec.coded());
    {
        let (texture, slices) = st.dec.source();
        r.set_source(texture, slices, st.dec.format(), &colour, (visible.2, visible.3))?;
    }
    let sar = st.src.sar(f);
    r.set_sar(sar);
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
        s.display = crate::shape::display_size(visible.2, visible.3, sar);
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
    let future = st.after(first.surface);
    let slice = st.dec.present(&r.device().context, first.surface, first.field, future)?;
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
        next: None,
        orphan: false,
        rejoin: None,
    };
    p.calibrate(&mut r);
    shared.mark(&format!("vertical blank every {:.2} ms", p.vsync * 1000.0));
    if let Ok(mut s) = shared.stats.lock() {
        s.shown += 1;
    }
    // a live stream: its first picture is on show; playing starts once the start cushion and the sound (or that there is
    // none) have come, so the picture doesn't start on its own clock and stop for the sound's
    let since = Instant::now();
    let waits = |p: &Playback| !p.st.src.demux.cushioned() || p.st.src.demux.lossy() && shared.state.lock().is_ok_and(|s| s.sound.is_none());
    while f & flags::START_PAUSED == 0 && waits(&p) && since.elapsed() < crate::hls::START_WAIT && !shared.wait_closing(Duration::from_millis(5)) {}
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

/// NV12 or P010 (tightly packed, as dxva::read_back_at gives them) to BGRA with the stream's matrix, range and
/// light (light::of_transfer), the colours interpolated between their samples as the graphics card does it.
pub fn to_bgra(data: &[u8], w: u32, h: u32, p010: bool, look: (u8, bool), light: u8, siting: u8) -> Vec<u8> {
    let (matrix, full_range) = look;
    // the renderer's rule (unspecified: by the stored size)
    let (kr, kb) = render::luma_weights(matrix, w, h);
    let (w, h) = (w as usize, h as usize);
    let kg = 1.0 - kr - kb;
    let sample = |i: usize| -> f64 {
        if p010 {
            let v = u16::from_le_bytes([data.get(2 * i).copied().unwrap_or(0), data.get(2 * i + 1).copied().unwrap_or(0)]);
            // 8-bit steps: the limits of the range are four times as high in 10 bits, the top of a full range isn't
            (v >> 6) as f64 * if full_range { 255.0 / 1023.0 } else { 0.25 }
        } else {
            data.get(i).copied().unwrap_or(0) as f64
        }
    };
    let (y_off, y_scale, c_scale) = if full_range { (0.0, 1.0 / 255.0, 1.0 / 255.0) } else { (16.0, 1.0 / 219.0, 1.0 / 224.0) };
    let hdr = crate::light::Shown::new(light);
    let mut out = vec![0u8; w * h * 4];
    // (an odd size's last column and row have colours of their own)
    let (chroma, cw, ch) = (w * h, w.div_ceil(2), h.div_ceil(2));
    let (across, down) = render::aside(siting);
    // the two samples a pixel's colour lies between, and how near it is to the second
    let between = |at: usize, aside: f32, count: usize| {
        let t = ((at as f64 + 0.5 + aside as f64) / 2.0 - 0.5).clamp(0.0, count.max(1) as f64 - 1.0);
        (t as usize, (t as usize + 1).min(count.max(1) - 1), t.fract())
    };
    let columns: Vec<_> = (0..w).map(|x| between(x, across, cw)).collect();
    let mut colours = vec![[0f64; 2]; cw]; // of this row, between two rows of samples
    for y in 0..h {
        let (above, below, f) = between(y, down, ch);
        for (i, c) in colours.iter_mut().enumerate() {
            for (k, v) in c.iter_mut().enumerate() {
                let of = |row: usize| sample(chroma + row * 2 * cw + i * 2 + k);
                *v = ((of(above) * (1.0 - f) + of(below) * f) - 128.0) * c_scale;
            }
        }
        for (x, &(left, right, f)) in columns.iter().enumerate() {
            let yy = (sample(y * w + x) - y_off) * y_scale;
            let [cb, cr] = [0, 1].map(|k| colours[left][k] * (1.0 - f) + colours[right][k] * f);
            let r = yy + 2.0 * (1.0 - kr) * cr;
            let b = yy + 2.0 * (1.0 - kb) * cb;
            let g = (yy - kr * r - kb * b) / kg;
            let (r, g, b) = match &hdr {
                Some(s) => s.show([r as f32, g as f32, b as f32]).map(f64::from).into(),
                None => (r, g, b),
            };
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
    /// An HLS stream past a boundary (another variant, a discontinuity): its stream, with a decoder of its own,
    /// decoding ahead while `st`'s last pictures are shown.
    next: Option<Stream>,
    /// The picture on show was the stream before a boundary's (its decoder is gone; nothing to release).
    orphan: bool,
    /// An RTSP camera's run after a reconnect, behind the clock: since when it has been held (RTSP_REJOIN).
    rejoin: Option<Instant>,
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
            let colour = render::colour_bits(matrix, full_range, (0, 0, pic.size.0, pic.size.1), self.st.dec.coded(), if p010 { bits.max(10) } else { 8 }).lit(self.st.light()).sited(self.st.siting(), self.st.dec.coded());
            let (texture, slices) = self.st.dec.source();
            r.set_source(texture, slices, self.st.dec.format(), &colour, pic.size)?;
            self.look.3 = pic.size;
        }
        let future = self.st.after(pic.surface);
        let slice = self.st.dec.present(&r.device().context, pic.surface, pic.field, future)?;
        r.draw(if self.black { None } else { Some(slice) }, 0, pic.pts)?;
        let old = std::mem::replace(&mut self.shown, pic);
        if !std::mem::take(&mut self.orphan) {
            self.st.dec.release(old.surface);
        }
        self.held_counted = false;
        Ok(())
    }

    /// An HLS boundary: the stream after it, made from the reader it hands on and decoding ahead.
    /// For a seek into another run: the stream for the segment holding `t`, made ready as the next one.
    fn prepare_at(&mut self, shared: &Shared, r: &render::Renderer, t: f64) -> Result<(), String> {
        let Demuxer::Hls(h) = &mut self.st.src.demux else { return Ok(()) };
        let Some((v, video, at)) = h.reader_at(t)? else { return Ok(()) };
        let name = crate::net::file_name(&shared.path);
        let src = finish_open(&name, crate::net::Input::Nothing, Demuxer::Hls(Box::new(v)), video, &|m| shared.mark(m))?;
        let st = stream_for(r.device(), src, shared.flags)?;
        shared.mark(&format!("seek {t:.3} into another run (from {at:.3} s): {}", st.src.demux.describe()));
        self.next = Some(st);
        Ok(())
    }

    fn prepare_next(&mut self, shared: &Shared, r: &render::Renderer) -> Result<(), String> {
        let Demuxer::Hls(h) = &mut self.st.src.demux else { return Ok(()) };
        let Some((v, video, at)) = h.split()? else { return Ok(()) };
        let name = crate::net::file_name(&shared.path);
        let src = finish_open(&name, crate::net::Input::Nothing, Demuxer::Hls(Box::new(v)), video, &|m| shared.mark(m))?;
        let mut st = stream_for(r.device(), src, shared.flags)?;
        st.restart_at(at)?;
        shared.mark(&format!("HLS boundary at {at:.3} s: {}", st.src.demux.describe()));
        self.next = Some(st);
        Ok(())
    }

    /// At an HLS boundary, once this stream's last picture is shown: the next stream's first picture when it is
    /// due (at once when the time line jumps ahead, a live stream catching up, and the clock with it). Its decoder's
    /// pictures are shown from here on.
    fn cross_boundary(&mut self, shared: &Shared, r: &mut render::Renderer, pace: f64) -> Result<(), String> {
        if !self.clock.running() || !self.st.eos || !self.st.queue.is_empty() {
            return Ok(());
        }
        let Some(first) = self.next.as_ref().and_then(|n| n.queue.front()).map(|p| p.pts) else { return Ok(()) };
        let now = self.clock.now();
        // an RTSP camera's run after a reconnect: the clock went on through the gap, so its first picture is already
        // behind it. It is held RTSP_REJOIN (more of the run comes meanwhile), then the clock goes back to it: a
        // start with something in hand, instead of its pictures being dropped as they come, never catching up
        let behind = self.st.src.demux.rtsp() && first < now - 2.0 * self.st.frame.max(0.01);
        if behind {
            if self.rejoin.is_none() {
                shared.mark(&format!("RTSP run after a reconnect {:.3} s behind the clock: held", now - first));
            }
            let since = *self.rejoin.get_or_insert_with(Instant::now);
            if since.elapsed() < RTSP_REJOIN {
                return Ok(());
            }
        }
        self.rejoin = None;
        let jump = first > self.shown.pts + 1.0 || behind;
        if !jump && first > now + self.vsync * 0.5 * pace {
            return Ok(());
        }
        self.take_next(shared, r, first, jump)?;
        if behind {
            shared.mark(&format!("the clock went back to the RTSP run's first picture at {first:.3} s"));
        }
        Ok(())
    }

    /// The stream after an HLS boundary takes over (`first`: its first picture's time; `jump`: the clock goes there).
    fn take_next(&mut self, shared: &Shared, r: &mut render::Renderer, first: f64, jump: bool) -> Result<(), String> {
        let Some(next) = self.next.take() else { return Ok(()) };
        let mut old = std::mem::replace(&mut self.st, next);
        // the picture on show is the old decoder's: given back to it, and the old stream goes
        old.dec.release(self.shown.surface);
        self.orphan = true;
        let (matrix, full_range, bits) = self.st.src.book.colour();
        let matrix = if matrix == 2 { self.st.src.video.matrix.unwrap_or(2) } else { matrix };
        let full_range = full_range || self.st.src.video.full_range == Some(true);
        let visible = self.st.dec.visible();
        let p010 = self.st.dec.format() == crate::sys::DXGI_FORMAT_P010;
        let colour = render::colour_bits(matrix, full_range, visible, self.st.dec.coded(), if p010 { bits.max(10) } else { 8 }).lit(self.st.light()).sited(self.st.siting(), self.st.dec.coded());
        {
            let (texture, slices) = self.st.dec.source();
            r.set_source(texture, slices, self.st.dec.format(), &colour, (visible.2, visible.3))?;
        }
        let sar = self.st.src.sar(shared.flags);
        r.set_sar(sar);
        self.look = (matrix, full_range, bits, (visible.2, visible.3));
        drop(old);
        if jump {
            self.clock.play_from(first);
        }
        if let Ok(mut s) = shared.stats.lock() {
            s.decoder = format!("{}; {} {}", self.st.dec.label(), self.st.src.video.codec.name(), self.st.src.demux.describe());
            s.size = (visible.2, visible.3);
            s.display = crate::shape::display_size(visible.2, visible.3, sar);
        }
        shared.mark(&format!("HLS boundary crossed at {first:.3} s{}", if jump { " (the clock moved to it)" } else { "" }));
        Ok(())
    }

    fn set_stopped(&self, shared: &Shared, stopped: bool) {
        if let Ok(mut s) = shared.stats.lock() {
            s.stopped = stopped;
        }
    }

    /// Played to the end (nothing more to show).
    fn at_end(&self) -> bool {
        self.st.eos && self.st.queue.is_empty() && self.next.is_none() && self.clock.now() >= self.st.duration() - self.st.frame
    }

    /// The picture on screen read back from the graphics card (or the software decoder) as BGRA.
    fn snapshot(&self, r: &render::Renderer) -> Result<Snapshot, String> {
        let pic = self.shown;
        let (w, h) = pic.size;
        let (data, p010) = match &self.st.dec {
            Dec::Hw(d) if d.out.is_some() => (dxva::read_back_shown(&r.device().device, &r.device().context, d, (0, 0, w, h))?, false),
            Dec::Hw(d) => (dxva::read_back_at(&r.device().device, &r.device().context, d, pic.surface, (0, 0, w, h))?, d.format == crate::sys::DXGI_FORMAT_P010),
            Dec::Sw(d, _) => {
                let frame = d.frame(pic.surface).ok_or("the picture on screen is missing")?;
                let mut v = Vec::new();
                frame.get().ok_or("the picture on screen is missing")?.write_nv12(self.st.dec.visible(), &mut v);
                (v, false)
            }
            Dec::Raw(d, _) => (render::packed(d.picture(pic.surface), w, h, d.p010), d.p010),
            // as it was last shown
            Dec::Mpeg2(d, _) => (render::packed(&d.last_shown().data, w, h, false), false),
        };
        let (matrix, full_range, _, _) = self.look;
        Ok(Snapshot { width: w, height: h, pts: pic.pts, bgra: to_bgra(&data, w, h, p010, (matrix, full_range), self.st.light(), self.st.siting()) })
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
        // an HLS boundary (another variant, a discontinuity): on into the stream after it, as playing goes on
        if self.st.queue.is_empty() && self.st.eos {
            if self.next.is_none() && self.st.src.demux.hls_boundary() {
                self.prepare_next(shared, r)?;
            }
            if self.next.is_some() {
                let first = self.next.as_ref().and_then(|n| n.queue.front()).map_or(self.shown.pts, |p| p.pts);
                self.take_next(shared, r, first, false)?;
                while self.st.queue.is_empty() && !self.st.eos {
                    self.st.decode_next()?;
                }
            }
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
                    Command::Redraw => {
                        let slice = self.st.dec.slice(self.shown.surface);
                        r.draw(if self.black { None } else { Some(slice) }, 0, self.shown.pts)?;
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
                    // never the picture to pause at, however late it comes
                    let to = self.pause_at.map_or(now, |t| now.min(t - PAUSE_AT_SLACK));
                    self.st.skip_before = self.st.skip_before.max(to);
                }
            }
            // decode ahead
            self.st.patient = true;
            while self.st.queue.len() < AHEAD && !self.st.eos && self.st.dec.free_surfaces() > 1 {
                let slow = if self.clock.running() { flags::TEST_SLOW_PLAY } else { flags::TEST_SLOW_SEEK };
                if shared.flags & slow != 0 {
                    std::thread::sleep(Duration::from_millis(20));
                }
                // None before the end: a decoder on its own thread has nothing done yet (the pictures waiting are
                // shown meanwhile)
                let got = self.st.decode_next();
                if !matches!(got, Ok(Some(_))) && !self.st.eos {
                    self.st.patient = false;
                    got?;
                    break;
                }
            }
            self.st.patient = false;
            // an HLS boundary: the stream after it made, and decoding ahead too
            if self.st.eos && self.next.is_none() && self.st.src.demux.hls_boundary() {
                self.prepare_next(shared, r)?;
            }
            if let Some(n) = self.next.as_mut() {
                n.patient = true;
                while n.queue.len() < AHEAD && !n.eos && n.dec.free_surfaces() > 1 {
                    let got = n.decode_next();
                    if !matches!(got, Ok(Some(_))) && !n.eos {
                        n.patient = false;
                        got?;
                        break;
                    }
                }
                n.patient = false;
            }
            // the subtitle thread draws ahead for the pictures waiting
            shared.subs.want(self.st.queue.iter().map(|p| crate::subs::live::ms_of(p.pts)));
            // media seconds a second: the waits below are in wall time (a picture due 33 ms of media ahead is due
            // in 8 ms at 4x)
            let speed = shared.get_controls().speed.max(0.01);
            let pace = if shared.flags & flags::TEST_MEDIA_PACING != 0 { 1.0 } else { speed };
            self.cross_boundary(shared, r, pace)?;
            let now = self.clock.now();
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
            let ended = self.st.eos && self.st.queue.is_empty() && self.next.is_none();
            // the next picture was due and the decoder has not got it out: the one on screen is held
            let overdue = now - self.shown.pts > 1.5 * self.st.frame + self.vsync * speed;
            let held = self.clock.running() && !presented && !self.held_counted && self.st.queue.is_empty() && !ended && overdue;
            self.held_counted |= held;
            if let Ok(mut s) = shared.stats.lock() {
                s.held += held as u64;
                if let Some(d) = self.st.src.demux.live_duration() {
                    s.duration = d;
                }
                s.position = now.clamp(0.0, s.duration.max(0.0));
                s.decoded = self.st.decoded;
                s.skipped = self.st.skipped;
                s.concealed = self.st.concealed;
                s.order_errors = self.st.order_errors;
                s.paused = !self.clock.running();
                s.ended = ended && now >= s.duration;
                s.shown_pts = self.shown.pts;
                s.subs = shared.subs.counts();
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
        // a stream made for an HLS boundary is let go: the seek goes on with this one's variant
        self.next = None;
        let t = t.clamp(0.0, (self.st.duration() - self.st.frame).max(0.0));
        if self.st.src.demux.hls_other_run(t) {
            // another run (a DASH Period, an HLS discontinuity) may have another picture size or codec: a new
            // stream for it, taken over as at a boundary
            self.prepare_at(shared, r, t)?;
            self.take_next(shared, r, t, false)?;
        }
        let key = self.st.restart_at(if exact { self.st.lead(t) } else { t })?;
        self.st.skip_before = if exact { t } else { key } - self.st.frame / 2.0;
        let decoded = loop {
            match self.st.decode_next()? {
                Some(p) => break p,
                None if self.st.eos => return Err("seek found no picture".into()),
                None => {}
            }
        };
        let pic = Pic { surface: decoded.surface, pts: key, size: decoded.size, field: 0 };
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
        let mut found = if exact { self.st.queue.pop_front() } else { None };
        if exact && found.is_none() && self.st.eos && self.st.src.demux.hls_boundary() {
            // the run (a DASH Period, an HLS discontinuity run) ends before the frame for `t`: the next run's first
            // picture is the first from half a frame before `t`, as frame steps go on to it
            if self.next.is_none() {
                self.prepare_next(shared, r)?;
            }
            if self.next.is_some() {
                let first = self.next.as_ref().and_then(|n| n.queue.front()).map_or(self.shown.pts, |p| p.pts);
                self.take_next(shared, r, first, false)?;
                while self.st.queue.is_empty() && !self.st.eos {
                    self.st.decode_next()?;
                }
                found = self.st.queue.pop_front();
                if found.is_none() {
                    return Err("seek found no picture after a boundary".into());
                }
            }
        }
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
                // the deinterlacer looks ahead too: the next frame first
                while self.st.fields && self.st.after(p.surface).is_none() && !self.st.eos && self.st.dec.free_surfaces() > 1 && !self.give_up(shared) {
                    self.st.decode_next()?;
                }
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
pub fn decode_frames(path: &Path, start: f64, count: u32, f: u32, each: impl FnMut(u32, f64, &[u8], u32, u32) -> bool) -> Result<u32, String> {
    decode_frames_with(path, start, count, f, None, each)
}

/// `decode_frames`, with `loss`: the file is read as a stream that loses data (Stream::set_loss: Some(true) as live
/// streams play, Some(false) the way before, the control).
pub fn decode_frames_with(path: &Path, start: f64, count: u32, f: u32, loss: Option<bool>, mut each: impl FnMut(u32, f64, &[u8], u32, u32) -> bool) -> Result<u32, String> {
    // SAFETY: joins this thread to the multithreaded apartment
    unsafe { crate::sys::CoInitializeEx(std::ptr::null_mut(), crate::sys::COINIT_MULTITHREADED) };
    let dev = render::create_device(f, &|_| {})?;
    let src = open_or_ffmpeg(path, None, start, &|_| {})?;
    let mut st = stream_or_ffmpeg(&dev, src, path, None, start, f, &|_| {})?;
    if let Some(c) = loss {
        st.set_loss(c);
    }
    st.restart_at(start)?;
    // FFmpeg's pictures: from the one nearest `start` (their times are rounded to the millisecond)
    st.skip_before = if matches!(st.dec, Dec::Raw(..)) { start - st.frame / 2.0 } else { start - 1e-6 };
    let vis = st.dec.visible();
    let (w, h) = (vis.2, vis.3);
    let mut n = 0;
    let mut data = Vec::new();
    let shown = f & flags::TEST_DEINTERLACED_FRAMES != 0;
    while n < count {
        if let Some(p) = st.queue.pop_front() {
            if p.field > 0 && !shown {
                // frames as decoded: one picture a frame, before any deinterlacing
                st.dec.release(p.surface);
                continue;
            }
            // deinterlaced: the next frame decoded first, as when playing (the deinterlacer's future frame)
            while shown && !st.eos && st.after(p.surface).is_none() {
                st.decode_next()?;
            }
            let future = st.after(p.surface);
            match &mut st.dec {
                Dec::Hw(d) if shown && d.out.is_some() => {
                    d.present(&dev.context, p.surface, p.field, future)?;
                    data = dxva::read_back_shown(&dev.device, &dev.context, d, (0, 0, p.size.0, p.size.1))?;
                }
                Dec::Hw(d) => data = dxva::read_back_at(&dev.device, &dev.context, d, p.surface, (0, 0, p.size.0, p.size.1))?,
                Dec::Sw(d, _) => {
                    let frame = d.frame(p.surface).ok_or("a decoded picture is missing")?;
                    frame.get().ok_or("a decoded picture is missing")?.write_nv12(vis, &mut data);
                }
                Dec::Raw(d, _) => data = render::packed(d.picture(p.surface), d.width, d.height, d.p010),
                Dec::Mpeg2(d, _) => {
                    let o = if shown { d.shown(p.surface, p.field, future)? } else { d.whole(p.surface)? };
                    data = render::packed(&o.data, w, h, false);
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
                    return Ok(Some(Pic { surface: p.surface, pts: key, size: p.size, field: 0 }));
                }
                None if st.eos => return Ok(None),
                None => {}
            }
        }
    }
    st.restart_at(st.lead(t))?;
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
    let src = open_or_ffmpeg(path, None, 0.0, &|_| {})?;
    let mut r = render::Renderer::new(render::create_device(f, &|_| {})?)?;
    let mut st = stream_or_ffmpeg(r.device(), src, path, None, 0.0, f, &|_| {})?;
    let (matrix, full_range, bits) = st.src.book.colour();
    let matrix = if matrix == 2 { st.src.video.matrix.unwrap_or(2) } else { matrix };
    let full_range = full_range || st.src.video.full_range == Some(true);
    let rotation = st.src.video.rotation;
    let visible = st.dec.visible();
    let colour = render::colour_bits(matrix, full_range, visible, st.dec.coded(), if st.dec.format() == crate::sys::DXGI_FORMAT_P010 { bits.max(10) } else { 8 }).lit(st.light()).sited(st.siting(), st.dec.coded());
    {
        let (texture, slices) = st.dec.source();
        r.set_source(texture, slices, st.dec.format(), &colour, (visible.2, visible.3))?;
    }
    r.set_sar(st.src.sar(f));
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
    // FFmpeg starts at the exact picture either way
    let keys_only = duration > STRIP_KEYFRAMES_ONLY && !matches!(st.src.book, Book::Raw { .. });
    let row = width as usize * 4;
    let mut data = vec![0u8; row * height as usize];
    let mut n = 0;
    for i in 0..count {
        let t = (i as f64 + 0.5) * duration / count as f64;
        let Some(pic) = strip_picture(&mut st, t, keys_only)? else { continue };
        let drawn = st.dec.present(&r.device().context, pic.surface, pic.field, None).and_then(|slice| r.draw_off_screen(Some(slice), size, &staging, &mut keep, None));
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
    let sound_only = shared.sound_only();
    let path = shared.path.clone();
    // reelport's own decoding, else FFmpeg's (from `at` seconds on) when its path is set
    let open_track = |choice: Option<u64>, at: f64| -> Result<crate::sound::Track, String> {
        if crate::hls::is_stream(&path) {
            return crate::sound::Track::open_hls(&path, choice);
        }
        let f = crate::net::open(&path).map_err(|e| format!("can't open the file for sound: {e}"))?;
        if crate::net::is_live(&path) {
            // radio: played as it comes, never sought
            return crate::sound::Track::open_radio(Box::new(f), &path);
        }
        let _quick = crate::sound::quick_open(crate::net::is_url(&path));
        match crate::sound::Track::open_choice(Box::new(crate::near::Near::with_capacity(1 << 16, f)), choice) {
            Ok(t) => Ok(t),
            // nothing to play; or an address that can't be read
            Err(e) if e == "no sound track" || crate::net::code_of(&e).is_some() => Err(e),
            Err(e) => match ffmpeg::sound_track(&path, choice, at) {
                None => Err(ffmpeg::needs(&e)),
                Some(Ok(t)) => {
                    shared.mark(&format!("reelport can't play the sound ({e}): FFmpeg decodes it"));
                    Ok(t)
                }
                Some(Err(fe)) => Err(format!("{e}; FFmpeg can't either: {fe}")),
            },
        }
    };
    let track = match open_track(shared.sound_choice, shared.start) {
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
    // radio: no length, no seeking; its position is the time played
    let live = pipe.track.as_ref().is_some_and(|t| t.is_live());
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
                SoundCmd::Track(id) => match open_track(Some(id), if sound_only { clock.now() } else { snd.now() }) {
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
                    // a live stream plays on: a seek is not taken (the host shows none)
                    Command::Seek(..) | Command::SeekFast(..) if live => {}
                    Command::Seek(t, at) | Command::SeekFast(t, at) => {
                        let t = t.clamp(0.0, pipe.track.as_ref().map_or(0.0, |tr| tr.info.duration).max(0.0));
                        clock.set(t);
                        seek_at = Some((at, t));
                        set_stopped(false);
                    }
                    Command::Stop if live => {
                        clock.pause();
                        set_stopped(true);
                    }
                    Command::Stop => {
                        clock.pause();
                        clock.set(0.0);
                        set_stopped(true);
                    }
                    Command::Step(_) | Command::PauseAt(_) | Command::Redraw => {}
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
            pipe.find_sound = first_sound.is_none();
            pipe.take_timed(free as usize, &mut buf, &mut segs);
            let written_before = snd.line().0;
            let n = snd.write_tapped(e, &buf, &segs, &pipe.pre_gain);
            if n > 0 && first_sound.is_none() && snd.running() {
                // the first sound before the volume (a muted start has one too)
                if let Some(i) = pipe.sound_at {
                    first_sound = Some((e, written_before + i as u64));
                    shared.mark("first sound written");
                }
            }
            if let (Some((stalls, seconds)), Ok(mut s)) = (pipe.track.as_ref().and_then(|t| t.radio_stalls()), shared.stats.lock()) {
                s.underruns = stalls;
                s.starved_seconds = seconds;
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
                if let Ok(mut s) = shared.stats.lock() {
                    s.first_sound_ms = shared.created.elapsed().as_secs_f64() * 1000.0;
                }
            }
        }
        if let Some(err) = pipe.error.take() {
            shared.mark(&format!("sound stopped: {err}"));
            if live && sound_only {
                // the station is gone (every reconnect failed) or changed format: an error, not an end
                shared.fail(&err);
            }
        }
        let (_, running, _) = snd.line();
        if sound_only {
            if let Ok(mut s) = shared.stats.lock() {
                let now = clock.now();
                s.position = if live { now.max(0.0) } else { now.clamp(0.0, s.duration.max(0.0)) };
                s.paused = !running;
                // ended once the device plays the silence after the sound (within 50 ms of it). The device is fed
                // silence after the end, so its buffer never runs dry: "everything written was played" never came.
                let end = pipe.sound_end().unwrap_or(f64::INFINITY);
                s.ended = pipe.done() && now >= end - 0.05;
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

    /// ProRes takes the threads its pictures need with half the time to spare, one for most.
    #[test]
    fn prores_takes_the_threads_it_needs() {
        let of = |ms: f64, fps: f64| prores_threads(ms / 1000.0, 1.0 / fps, 4);
        assert_eq!((of(0.0, 30.0), of(5.0, 30.0), of(16.0, 30.0), of(17.0, 30.0), of(40.0, 30.0), of(62.0, 30.0), of(500.0, 30.0)), (1, 1, 1, 2, 3, 4, 4));
        assert_eq!(prores_threads(0.5, 0.0, 4), 1, "no rate known");
    }

    fn queue(pts: &[f64]) -> VecDeque<Pic> {
        pts.iter().map(|&pts| Pic { surface: 0, pts, size: (16, 16), field: 0 }).collect()
    }

    /// The shape the pictures are shown with, as the player opens each display shape fixture (media.rs SHAPES): the
    /// container's, else the stream's; square with the test switch.
    #[test]
    fn pictures_show_at_the_shape_the_file_gives() {
        for (name, sar, _) in crate::media::tests::SHAPES {
            let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").join(name);
            let src = open(&path, None, &|_| {}).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(src.sar(0), sar, "{name}");
            assert_eq!(src.sar(flags::TEST_SQUARE_PIXELS), crate::shape::SQUARE, "{name}");
        }
    }

    /// Frames `decode_frames` gives from `start`: (time, packed NV12 or P010).
    fn frames_from(path: &Path, start: f64, count: u32) -> Result<Vec<(f64, Vec<u8>)>, String> {
        let mut out = Vec::new();
        decode_frames(path, start, count, 0, |_, pts, data, _, _| {
            out.push((pts, data.to_vec()));
            true
        })?;
        Ok(out)
    }

    /// VP9 on reelport's own decoder through the player's path (REELPORT_TEST_VP9=own: the graphics card left out).
    /// The stream is on "reelport's VP9 decoder"; the frames from the start, and from a seek to a frame in the
    /// middle, are the decoder's own pictures (soft::vp9 run on the samples directly) at their times, packed as the
    /// player packs them; where the graphics card decodes VP9 (REELPORT_TEST_VP9=gpu) its frames are the same.
    /// Without the wiring there is no software VP9 decoder: the label check fails (and with no FFmpeg, the stream).
    #[test]
    fn vp9_plays_and_seeks_on_reelports_own_decoder() {
        use crate::demux::Demuxer;
        // the devices made here go to the device pool when dropped: not while the pool's own tests run
        let _one = render::tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures");
        for (name, frames) in [("v64.webm", 30usize), ("v64-10.mkv", 20)] {
            let path = fx.join(name);
            // the decoder's own pictures
            let mut want = Vec::new();
            let mut f = File::open(&path).unwrap();
            let (mut dm, _) = Demuxer::open(&mut f).unwrap();
            let mut dec = soft::vp9::Decoder::new(1);
            let mut buf = Vec::new();
            let mut i420 = Vec::new();
            while let Some(p) = dm.next(&mut f, &mut buf).unwrap() {
                for pic in dec.decode(&buf).unwrap() {
                    pic.write_i420(&mut i420);
                    want.push((seconds(p.pts), render::packed(&i420, pic.width() as u32, pic.height() as u32, pic.bit_depth() > 8)));
                }
                buf.clear();
            }
            assert_eq!(want.len(), frames, "{name}");
            std::env::set_var("REELPORT_TEST_VP9", "own");
            // SAFETY: joins this thread to the multithreaded apartment
            unsafe { crate::sys::CoInitializeEx(std::ptr::null_mut(), crate::sys::COINIT_MULTITHREADED) };
            let dev = render::create_device(0, &|_| {}).unwrap();
            let src = open_or_ffmpeg(&path, None, 0.0, &|_| {}).unwrap();
            let label = stream_or_ffmpeg(&dev, src, &path, None, 0.0, 0, &|_| {}).map(|st| st.dec.label());
            assert!(label.as_deref().is_ok_and(|l| l.starts_with("reelport's VP9 decoder")), "{name}: {label:?}");
            let k = frames / 2;
            let all = frames_from(&path, 0.0, frames as u32).unwrap();
            let seek = frames_from(&path, want[k].0, (frames - k) as u32).unwrap();
            std::env::set_var("REELPORT_TEST_VP9", "gpu");
            let card = frames_from(&path, 0.0, frames as u32);
            std::env::remove_var("REELPORT_TEST_VP9");
            assert_eq!(all.len(), frames, "{name}");
            for (i, (got, w)) in all.iter().zip(&want).enumerate() {
                assert!((got.0 - w.0).abs() < 1e-6 && got.1 == w.1, "{name}: frame {i} at {} (want {})", got.0, w.0);
            }
            assert_eq!(seek.len(), frames - k, "{name}: from the seek");
            for (i, (got, w)) in seek.iter().zip(&want[k..]).enumerate() {
                assert!((got.0 - w.0).abs() < 1e-6 && got.1 == w.1, "{name}: frame {} after the seek at {}", k + i, got.0);
            }
            match card {
                Ok(card) => {
                    let same = card.iter().zip(&want).filter(|(c, w)| c.1 == w.1).count();
                    println!("{name}: the graphics card's frames: {same} of {} the same as reelport's decoder's", want.len());
                    assert_eq!((card.len(), same), (frames, frames), "{name}: the graphics card's frames");
                }
                Err(e) => println!("{name}: the graphics card does not decode it here ({e})"),
            }
        }
    }

    /// AV1 on reelport's own decoder through the player's path (REELPORT_TEST_AV1=own: the graphics card left out).
    /// The stream is on "reelport's AV1 decoder"; the frames from the start, and from a seek to a frame in the
    /// middle, are the decoder's own pictures (soft::av1 run on the samples directly, film grain added) at their
    /// times, packed as the player packs them. a64-grain.webm: the frames shown have the grain (the control: the same
    /// frames without it differ). a64-mono.webm (monochrome): shown grey, every chroma sample at the middle value.
    /// Where the graphics card decodes AV1 (REELPORT_TEST_AV1=gpu) its frames are the same. Without the wiring there
    /// is no software AV1 decoder: the label check fails.
    #[test]
    fn av1_plays_and_seeks_on_reelports_own_decoder() {
        use crate::demux::Demuxer;
        // the devices made here go to the device pool when dropped: not while the pool's own tests run
        let _one = render::tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures");
        for (name, frames) in [("a64.mp4", 30usize), ("a64-10.mkv", 20), ("a64-grain.webm", 24), ("a64-mono.webm", 20)] {
            let path = fx.join(name);
            // the decoder's own pictures (and, for the control, the same without film grain)
            let mut want = Vec::new();
            let mut bare = Vec::new();
            let mut f = File::open(&path).unwrap();
            let (mut dm, _) = Demuxer::open(&mut f).unwrap();
            let mut dec = soft::av1::Decoder::new(1);
            let mut dec_bare = soft::av1::Decoder::new(1);
            dec_bare.hurry = true;
            let mut buf = Vec::new();
            let mut i420 = Vec::new();
            while let Some(p) = dm.next(&mut f, &mut buf).unwrap() {
                for pic in dec.decode(&buf).unwrap() {
                    pic.write_i420(&mut i420);
                    want.push((seconds(p.pts), render::packed(&i420, pic.width() as u32, pic.height() as u32, pic.bit_depth() > 8)));
                }
                // (hurry also leaves out frames nothing refers to: those are compared by time below)
                for pic in dec_bare.decode(&buf).unwrap() {
                    pic.write_i420(&mut i420);
                    bare.push((seconds(p.pts), render::packed(&i420, pic.width() as u32, pic.height() as u32, pic.bit_depth() > 8)));
                }
                buf.clear();
            }
            assert_eq!(want.len(), frames, "{name}");
            if name == "a64-grain.webm" {
                let differ = bare.iter().filter(|b| want.iter().any(|w| (w.0 - b.0).abs() < 1e-6 && w.1 != b.1)).count();
                println!("{name}: {differ} of {} frames differ without the grain", bare.len());
                assert!(!bare.is_empty() && differ == bare.len(), "{name}: grain applied ({differ} of {})", bare.len());
            }
            if name == "a64-mono.webm" {
                // packed NV12: the luma, then the interleaved chroma, all at 128
                let pic = &want[0].1;
                let mut sizes = File::open(&path).unwrap();
                let (_, v) = Demuxer::open(&mut sizes).unwrap();
                let luma = (v.width * v.height) as usize;
                assert!(pic.len() > luma && pic[luma..].iter().all(|&c| c == 128), "{name}: chroma not grey");
                assert!(pic[..luma].iter().any(|&y| y != pic[0]), "{name}: the control, a picture in the luma");
            }
            std::env::set_var("REELPORT_TEST_AV1", "own");
            // SAFETY: joins this thread to the multithreaded apartment
            unsafe { crate::sys::CoInitializeEx(std::ptr::null_mut(), crate::sys::COINIT_MULTITHREADED) };
            let dev = render::create_device(0, &|_| {}).unwrap();
            let src = open_or_ffmpeg(&path, None, 0.0, &|_| {}).unwrap();
            let label = stream_or_ffmpeg(&dev, src, &path, None, 0.0, 0, &|_| {}).map(|st| st.dec.label());
            assert!(label.as_deref().is_ok_and(|l| l.starts_with("reelport's AV1 decoder")), "{name}: {label:?}");
            let k = frames / 2;
            let all = frames_from(&path, 0.0, frames as u32).unwrap();
            let seek = frames_from(&path, want[k].0, (frames - k) as u32).unwrap();
            std::env::set_var("REELPORT_TEST_AV1", "gpu");
            let card = frames_from(&path, 0.0, frames as u32);
            std::env::remove_var("REELPORT_TEST_AV1");
            assert_eq!(all.len(), frames, "{name}");
            for (i, (got, w)) in all.iter().zip(&want).enumerate() {
                assert!((got.0 - w.0).abs() < 1e-6 && got.1 == w.1, "{name}: frame {i} at {} (want {})", got.0, w.0);
            }
            assert_eq!(seek.len(), frames - k, "{name}: from the seek");
            for (i, (got, w)) in seek.iter().zip(&want[k..]).enumerate() {
                assert!((got.0 - w.0).abs() < 1e-6 && got.1 == w.1, "{name}: frame {} after the seek at {}", k + i, got.0);
            }
            match card {
                Ok(card) => {
                    let same = card.iter().zip(&want).filter(|(c, w)| c.1 == w.1).count();
                    println!("{name}: the graphics card's frames: {same} of {} the same as reelport's decoder's", want.len());
                }
                Err(e) => println!("{name}: the graphics card does not decode it here ({e})"),
            }
        }
    }

    /// HEVC on reelport's own decoder through the player's path (REELPORT_TEST_HEVC=own: the graphics card left out).
    /// The stream is on "reelport's HEVC decoder"; the frames from the start, and from a seek to a frame in the
    /// middle, are the decoder's own pictures (soft::hevc run on the samples directly) at their times, packed as the
    /// player packs them; the control: consecutive frames differ. Where the graphics card decodes HEVC
    /// (REELPORT_TEST_HEVC=gpu) its frames are compared and counted. Without the wiring the label check fails.
    #[test]
    fn hevc_plays_and_seeks_on_reelports_own_decoder() {
        use crate::demux::Demuxer;
        use soft::hevc::bits::length_units;
        use soft::hevc::decoder::{Decoder, Options};
        // the devices made here go to the device pool when dropped: not while the pool's own tests run
        let _one = render::tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures");
        for (name, frames) in [("h64.mkv", 30usize), ("h64.mp4", 30), ("k64-hevc10.mkv", 3)] {
            let path = fx.join(name);
            // the decoder's own pictures, by their times
            let mut want = Vec::new();
            let mut f = File::open(&path).unwrap();
            let (mut dm, v) = Demuxer::open(&mut f).unwrap();
            let cfg = crate::hevc::parse_hvcc(&v.config).unwrap();
            let mut dec = Decoder::new(Options::default());
            for n in &cfg.nals {
                dec.nal(n, 0).unwrap();
            }
            let mut buf = Vec::new();
            let mut i420 = Vec::new();
            let mut more = true;
            while more {
                buf.clear();
                match dm.next(&mut f, &mut buf).unwrap() {
                    Some(p) => dec.decode_sample(&length_units(&buf, cfg.length_size as usize).unwrap(), p.pts).unwrap(),
                    None => {
                        dec.flush().unwrap();
                        more = false;
                    }
                }
                while let Some(pic) = dec.take() {
                    pic.write_i420(&mut i420);
                    let (w, h) = pic.visible();
                    want.push((seconds(pic.tag), render::packed(&i420, w as u32, h as u32, pic.bit_depth_y > 8)));
                }
            }
            assert_eq!(want.len(), frames, "{name}");
            // the control: the times go up, and at least half the frames differ from the one before
            let differ = want.windows(2).filter(|p| p[0].1 != p[1].1).count();
            println!("{name}: {differ} of {} frames differ from the one before", want.len() - 1);
            assert!(want.windows(2).all(|p| p[0].0 < p[1].0) && 2 * differ >= want.len() - 1, "{name}: the control ({differ} differ)");
            std::env::set_var("REELPORT_TEST_HEVC", "own");
            // SAFETY: joins this thread to the multithreaded apartment
            unsafe { crate::sys::CoInitializeEx(std::ptr::null_mut(), crate::sys::COINIT_MULTITHREADED) };
            let dev = render::create_device(0, &|_| {}).unwrap();
            let src = open_or_ffmpeg(&path, None, 0.0, &|_| {}).unwrap();
            let label = stream_or_ffmpeg(&dev, src, &path, None, 0.0, 0, &|_| {}).map(|st| st.dec.label());
            assert!(label.as_deref().is_ok_and(|l| l.starts_with("reelport's HEVC decoder")), "{name}: {label:?}");
            let k = frames / 2;
            let all = frames_from(&path, 0.0, frames as u32).unwrap();
            let seek = frames_from(&path, want[k].0, (frames - k) as u32).unwrap();
            std::env::set_var("REELPORT_TEST_HEVC", "gpu");
            let card = frames_from(&path, 0.0, frames as u32);
            std::env::remove_var("REELPORT_TEST_HEVC");
            assert_eq!(all.len(), frames, "{name}");
            for (i, (got, w)) in all.iter().zip(&want).enumerate() {
                assert!((got.0 - w.0).abs() < 1e-6 && got.1 == w.1, "{name}: frame {i} at {} (want {})", got.0, w.0);
            }
            assert_eq!(seek.len(), frames - k, "{name}: from the seek");
            for (i, (got, w)) in seek.iter().zip(&want[k..]).enumerate() {
                assert!((got.0 - w.0).abs() < 1e-6 && got.1 == w.1, "{name}: frame {} after the seek at {}", k + i, got.0);
            }
            match card {
                Ok(card) => {
                    let same = card.iter().zip(&want).filter(|(c, w)| c.1 == w.1).count();
                    println!("{name}: the graphics card's frames: {same} of {} the same as reelport's decoder's", want.len());
                }
                Err(e) => println!("{name}: the graphics card does not decode it here ({e})"),
            }
        }
    }

    /// H.264 that isn't 8-bit 4:2:0 (k64-rgb.mkv: 4:4:4) is refused when the file is opened, so open_or_ffmpeg hands
    /// it to FFmpeg (it was refused at the first picture: an error, a black window). Control: 8-bit 4:2:0 opens.
    #[test]
    fn h264_reelport_cant_decode_is_refused_at_open() {
        let fx = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures");
        let e = open(&fx.join("k64-rgb.mkv"), None, &|_| {}).err().expect("k64-rgb.mkv opened");
        assert!(e.contains("chroma format 3 is not supported"), "{e}");
        assert!(open(&fx.join("k64-col6-vui709.mkv"), None, &|_| {}).is_ok());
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
                Command::Redraw => 'R',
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
        let px = to_bgra(&nv12, w, h, false, (matrix, false), 0, 1);
        let c = render::colour_bits(matrix, false, (0, 0, w, h), (w, h), 8);
        let v = [y as f32 / 255.0, cb as f32 / 255.0, cr as f32 / 255.0, 1.0];
        let q = |r: &[f32; 4]| (r.iter().zip(&v).map(|(a, b)| a * b).sum::<f32>() * 255.0).round().clamp(0.0, 255.0) as u8;
        ([px[2], px[1], px[0]], [q(&c.rows[0]), q(&c.rows[1]), q(&c.rows[2])])
    }

    #[test]
    fn a_snapshot_of_an_odd_sized_picture_keeps_its_colours_in_place() {
        // 5 x 3: luma 100 everywhere, the colours of the last column of samples (one pixel wide) other than the rest
        let (w, h) = (5usize, 3usize);
        let mut nv12 = vec![100u8; w * h];
        for _ in 0..h.div_ceil(2) {
            nv12.extend([128, 128, 128, 128, 128, 240]);
        }
        let px = to_bgra(&nv12, w as u32, h as u32, false, (6, false), 0, 1);
        let red = |x: usize, y: usize| px[(y * w + x) * 4 + 2];
        for y in 0..h {
            assert_eq!((red(0, y), red(1, y), red(2, y)), (98, 98, 98), "row {y}: grey on the left");
            assert!(red(4, y) > 230, "row {y}: red in the last column, {}", red(4, y));
        }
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
