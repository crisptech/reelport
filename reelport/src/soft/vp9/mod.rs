//! VP9 decoding on the processor, written from the VP9 Bitstream & Decoding Process Specification v0.6: profiles 0
//! and 2 (8 and 10 bits, 4:2:0), superframes, key, inter and intra-only frames, show_existing_frame, tiles (columns
//! and rows), every partition, intra and inter mode, motion vector prediction with the previous frame's vectors,
//! compound prediction, the four interpolation filters and scaled references, the DCT, ADST and WHT transforms from
//! 4x4 to 32x32, segmentation, the loop filter with its deltas, and the backward adaptation of the probabilities
//! (none in error-resilient and frame-parallel streams). The uncompressed header is read by `crate::vp9` (the
//! header parser the graphics card path uses); this module decodes the rest.
//!
//! Profiles 1 and 3 (4:2:2, 4:4:0, 4:4:4) and 12 bits are refused by name (the header parser does it) and played
//! by FFmpeg. Damaged frames never panic: a bool decoder reads zeros past its data, every index is bounded, and a
//! frame larger than 8192 x 4352 samples (or 16384 on a side) is refused before anything is allocated for it.
//!
//! Planes are stored in whole superblocks (inter prediction writes whole blocks past the picture's edge) with a
//! border of 80 luma samples (40 chroma) that is filled from the picture's last column and row once the frame is
//! done, which is what the clamped reads of 8.5.2.3 see: a block whose filter taps stay inside the border is
//! predicted from the samples directly.
//!
//! Threads: the tile columns of a frame are independent (8.4 keeps intra prediction and motion vector candidates
//! inside a tile column), so each runs on a thread of its own; the counts they gather are added up for the
//! adaptation.

// indices here name the specification's blocks, planes, lists, rows and columns; iterators would hide them. The
// probability and count tables keep the specification's nested shapes.
#![allow(clippy::needless_range_loop, clippy::type_complexity)]

pub mod filter;
pub mod probs;
pub mod recon;
pub mod simd;
pub mod tables;
pub mod tile;

use crate::vp9::{FrameHeader, Job, Vp9, KEY_FRAME};
use probs::{Counts, HeaderView, Probs};
pub use recon::DC_PRED;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tables::{AC_QLOOKUP, DC_QLOOKUP};
use tile::{FrameCtx, MvRef, RefPlanes, Shared, Tile};

pub type Result<T> = std::result::Result<T, String>;

/// Whether reelport decodes VP9 the graphics card can't decode itself when nothing says otherwise (the M12 rule:
/// our decoder is used only where it measures at least as fast as VLC's). Off: FFmpeg decodes it when FFmpeg is
/// set, and reelport's decoder only when it isn't (the last resort).
pub const ON_BY_DEFAULT: bool = false;

/// Why a VP9 track the graphics card can't decode goes to FFmpeg while reelport's decoder is off.
pub const OFF: &str = "VP9 is decoded by FFmpeg (reelport's own VP9 decoder is turned off)";

/// Why a VP9 track goes to FFmpeg with the test switch REELPORT_TEST_VP9=ffmpeg.
pub const FFMPEG_ONLY: &str = "VP9 is decoded by FFmpeg (test switch REELPORT_TEST_VP9=ffmpeg)";

/// Who decodes VP9, as the test switch REELPORT_TEST_VP9 asks: "own" (reelport's decoder, never the graphics
/// card), "gpu" (the graphics card, else FFmpeg) or "ffmpeg" (FFmpeg); None: the graphics card, then reelport's
/// decoder when ON_BY_DEFAULT, then FFmpeg when it is set, then reelport's decoder (the last resort). Read when a
/// file is opened or probed.
pub fn forced() -> Option<&'static str> {
    match std::env::var("REELPORT_TEST_VP9").as_deref() {
        Ok("own") => Some("own"),
        Ok("gpu") => Some("gpu"),
        Ok("ffmpeg") => Some("ffmpeg"),
        _ => None,
    }
}

/// Whether reelport's own decoder takes VP9 the graphics card doesn't (or, with REELPORT_TEST_VP9=own, all VP9).
pub fn enabled() -> bool {
    match forced() {
        Some("own") => true,
        Some(_) => false,
        None => ON_BY_DEFAULT,
    }
}

/// Test switch REELPORT_TEST_VP9_NO_CARD=1: the graphics card's VP9 decoder is taken as missing (as on a card
/// without one), so the order after it (reelport's decoder when on, FFmpeg when set, the last resort) is what plays.
pub fn card_left_out() -> bool {
    std::env::var("REELPORT_TEST_VP9_NO_CARD").as_deref() == Ok("1")
}

static NO_FILTER: AtomicBool = AtomicBool::new(false);

/// Test switch (a control for the exactness checks): the loop filter is left out.
pub fn test_no_filter(on: bool) {
    NO_FILTER.store(on, Ordering::Relaxed);
}

/// The largest picture decoded (level 6.2's 8192 x 4352 in samples, and 16384 on a side).
pub const MAX_AREA: usize = 8192 * 4352;
pub const MAX_SIDE: usize = 16384;

/// Border around the luma plane (half around chroma): a 64-wide block's vector may reach 4 + 64 samples beyond
/// the picture, and the filter 4 more.
pub const BORDER: usize = 80;

// block sizes (MiSize)
pub const BLOCK_4X4: u8 = 0;
pub const BLOCK_8X8: u8 = 3;
pub const BLOCK_16X16: u8 = 6;
pub const BLOCK_32X32: u8 = 9;
pub const BLOCK_64X64: u8 = 12;
pub const BLOCK_INVALID: u8 = 14;

pub const PARTITION_NONE: u8 = 0;
pub const PARTITION_HORZ: u8 = 1;
pub const PARTITION_VERT: u8 = 2;
pub const PARTITION_SPLIT: u8 = 3;

pub const TX_4X4: u8 = 0;
pub const TX_8X8: u8 = 1;
pub const TX_16X16: u8 = 2;
pub const TX_32X32: u8 = 3;

// tx_mode
pub const ONLY_4X4: u8 = 0;
pub const ALLOW_32X32: u8 = 3;
pub const TX_MODE_SELECT: u8 = 4;

// reference_mode
pub const SINGLE_REFERENCE: u8 = 0;
pub const COMPOUND_REFERENCE: u8 = 1;
pub const REFERENCE_MODE_SELECT: u8 = 2;

// reference frames
pub const NONE: i8 = -1;
pub const INTRA_FRAME: i8 = 0;
pub const LAST_FRAME: i8 = 1;
pub const GOLDEN_FRAME: i8 = 2;
pub const ALTREF_FRAME: i8 = 3;

// inter modes (after the ten intra modes)
pub const NEARESTMV: u8 = 10;
pub const NEARMV: u8 = 11;
pub const ZEROMV: u8 = 12;
pub const NEWMV: u8 = 13;

pub const SWITCHABLE: u8 = crate::vp9::SWITCHABLE;

// segmentation features
pub const SEG_LVL_ALT_Q: usize = 0;
pub const SEG_LVL_ALT_L: usize = 1;
pub const SEG_LVL_REF_FRAME: usize = 2;
pub const SEG_LVL_SKIP: usize = 3;

// 10.2's lookups by block size
pub const B_WIDTH_LOG2: [u8; 13] = [0, 0, 1, 1, 1, 2, 2, 2, 3, 3, 3, 4, 4];
pub const B_HEIGHT_LOG2: [u8; 13] = [0, 1, 0, 1, 2, 1, 2, 3, 2, 3, 4, 3, 4];
pub const NUM_4X4_WIDE: [u8; 13] = [1, 1, 2, 2, 2, 4, 4, 4, 8, 8, 8, 16, 16];
pub const NUM_4X4_HIGH: [u8; 13] = [1, 2, 1, 2, 4, 2, 4, 8, 4, 8, 16, 8, 16];
pub const MI_WIDTH_LOG2: [u8; 13] = [0, 0, 0, 0, 0, 1, 1, 1, 2, 2, 2, 3, 3];
pub const MI_HEIGHT_LOG2: [u8; 13] = [0, 0, 0, 0, 1, 0, 1, 2, 1, 2, 3, 2, 3];
pub const NUM_8X8_WIDE: [u8; 13] = [1, 1, 1, 1, 1, 2, 2, 2, 4, 4, 4, 8, 8];
pub const NUM_8X8_HIGH: [u8; 13] = [1, 1, 1, 1, 2, 1, 2, 4, 2, 4, 8, 4, 8];
pub const SIZE_GROUP: [u8; 13] = [0, 0, 0, 1, 1, 1, 2, 2, 2, 3, 3, 3, 3];
pub const MAX_TXSIZE: [u8; 13] = [0, 0, 0, 1, 1, 1, 2, 2, 2, 3, 3, 3, 3];
/// tx_mode_to_biggest_tx_size (entries past TX_MODE_SELECT are never used).
pub const TX_MODE_TO_BIGGEST: [u8; 8] = [0, 1, 2, 3, 3, 3, 3, 3];
/// subsize_lookup[ partition ][ size ] (BLOCK_INVALID where a partition does not apply).
pub const SUBSIZE: [[u8; 13]; 4] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12],
    [14, 14, 14, 2, 14, 14, 5, 14, 14, 8, 14, 14, 11],
    [14, 14, 14, 1, 14, 14, 4, 14, 14, 7, 14, 14, 10],
    [14, 14, 14, 0, 14, 14, 3, 14, 14, 6, 14, 14, 9],
];
/// The 4:2:0 chroma block of each size (ss_size_lookup[ size ][ 1 ][ 1 ]; the sizes below 8x8 are never asked).
pub const UV_SIZE: [u8; 13] = [0, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9];
/// The largest transform of that chroma block.
pub const UV_MAX_TX: [u8; 13] = [0, 0, 0, 0, 0, 0, 1, 1, 1, 2, 2, 2, 3];

/// A sample: 8 bits in a byte, 10 in a u16.
pub trait Pixel: Copy + Default + Send + Sync + 'static {
    fn from_i32(v: i32) -> Self;
    fn to_i32(self) -> i32;
    /// The picture of this sample type, if `p` is one.
    fn pic(p: &Picture) -> Option<&Pic<Self>>;
    fn wrap(p: Pic<Self>) -> Picture;
    fn unwrap(p: Picture) -> Option<Pic<Self>>;
}

impl Pixel for u8 {
    #[inline(always)]
    fn from_i32(v: i32) -> u8 {
        v as u8
    }
    #[inline(always)]
    fn to_i32(self) -> i32 {
        self as i32
    }
    fn pic(p: &Picture) -> Option<&Pic<u8>> {
        match p {
            Picture::B8(p) => Some(p),
            Picture::B16(_) => None,
        }
    }
    fn wrap(p: Pic<u8>) -> Picture {
        Picture::B8(p)
    }
    fn unwrap(p: Picture) -> Option<Pic<u8>> {
        match p {
            Picture::B8(p) => Some(p),
            Picture::B16(_) => None,
        }
    }
}

impl Pixel for u16 {
    #[inline(always)]
    fn from_i32(v: i32) -> u16 {
        v as u16
    }
    #[inline(always)]
    fn to_i32(self) -> i32 {
        self as i32
    }
    fn pic(p: &Picture) -> Option<&Pic<u16>> {
        match p {
            Picture::B16(p) => Some(p),
            Picture::B8(_) => None,
        }
    }
    fn wrap(p: Pic<u16>) -> Picture {
        Picture::B16(p)
    }
    fn unwrap(p: Picture) -> Option<Pic<u16>> {
        match p {
            Picture::B16(p) => Some(p),
            Picture::B8(_) => None,
        }
    }
}

/// What the rest of the frame reads of a decoded block (the arrays of 6.4.4), in each 8x8 it covers.
#[derive(Clone, Copy, Debug, Default)]
pub struct Mi {
    pub size: u8,
    pub skip: bool,
    pub tx: u8,
    pub y_mode: u8,
    pub uv_mode: u8,
    pub sub_modes: [u8; 4],
    pub seg: u8,
    pub refs: [i8; 2],
    pub filter: u8,
    pub mv: [[tile::Mv; 4]; 2],
}

/// A decoded picture's samples: planar 4:2:0 in whole superblocks, with the border around each plane.
pub struct Pic<P> {
    pub data: [Vec<P>; 3],
    pub stride: [usize; 3],
    pub pad: [usize; 3],
    /// Columns and rows of each plane before the border (whole superblocks).
    pub alloc: [(usize, usize); 3],
    /// FrameWidth and FrameHeight.
    pub width: usize,
    pub height: usize,
}

impl<P: Pixel> Pic<P> {
    fn new(width: usize, height: usize) -> Pic<P> {
        let aw = width.div_ceil(64) * 64;
        let ah = height.div_ceil(64) * 64;
        let mut p = Pic { data: Default::default(), stride: [0; 3], pad: [0; 3], alloc: [(0, 0); 3], width, height };
        for plane in 0..3 {
            let ss = (plane > 0) as usize;
            let pad = BORDER >> ss;
            let (w, h) = (aw >> ss, ah >> ss);
            let stride = (w + 2 * pad).next_multiple_of(32);
            p.stride[plane] = stride;
            p.pad[plane] = pad;
            p.alloc[plane] = (w, h);
            // a row of slack after the plane: the vector code reads whole registers
            p.data[plane] = vec![P::default(); stride * (h + 2 * pad + 1)];
        }
        p
    }

    /// Index of sample (0, 0) of a plane.
    #[inline]
    pub fn origin(&self, plane: usize) -> usize {
        self.pad[plane] * self.stride[plane] + self.pad[plane]
    }

    /// The plane's size on the picture (chroma rounded up).
    #[inline]
    pub fn plane_size(&self, plane: usize) -> (usize, usize) {
        if plane == 0 {
            (self.width, self.height)
        } else {
            (self.width.div_ceil(2), self.height.div_ceil(2))
        }
    }

    /// Fills everything outside the picture (the rest of the superblocks and the border) from its last column and
    /// row, and the border before it from its first: what the clamped reads of 8.5.2.3 see there.
    fn extend(&mut self) {
        for plane in 0..3 {
            let (w, h) = self.plane_size(plane);
            let (aw, ah) = self.alloc[plane];
            let (stride, pad) = (self.stride[plane], self.pad[plane]);
            let d = &mut self.data[plane];
            for y in 0..h {
                let row = &mut d[(y + pad) * stride..(y + pad + 1) * stride];
                let (l, r) = (row[pad], row[pad + w - 1]);
                row[..pad].fill(l);
                row[pad + w..pad + aw + pad].fill(r);
            }
            let last = (h - 1 + pad) * stride;
            for y in h..ah + pad {
                d.copy_within(last..last + stride, (y + pad) * stride);
            }
            let first = pad * stride;
            for y in 0..pad {
                d.copy_within(first..first + stride, y * stride);
            }
        }
    }
}

/// A decoded picture of either depth.
pub enum Picture {
    B8(Pic<u8>),
    B16(Pic<u16>),
}

impl Picture {
    pub fn width(&self) -> usize {
        match self {
            Picture::B8(p) => p.width,
            Picture::B16(p) => p.width,
        }
    }

    pub fn height(&self) -> usize {
        match self {
            Picture::B8(p) => p.height,
            Picture::B16(p) => p.height,
        }
    }

    pub fn bit_depth(&self) -> u32 {
        match self {
            Picture::B8(_) => 8,
            Picture::B16(_) => 10,
        }
    }

    /// The picture as planar 4:2:0 (Y, then Cb, then Cr; odd sizes round the chroma up), 8-bit samples as bytes
    /// and 10-bit ones as little-endian pairs (yuv420p10le).
    pub fn write_i420(&self, out: &mut Vec<u8>) {
        out.clear();
        match self {
            Picture::B8(p) => {
                for plane in 0..3 {
                    let (w, h) = p.plane_size(plane);
                    let o = p.origin(plane);
                    for y in 0..h {
                        let s = o + y * p.stride[plane];
                        out.extend_from_slice(&p.data[plane][s..s + w]);
                    }
                }
            }
            Picture::B16(p) => {
                for plane in 0..3 {
                    let (w, h) = p.plane_size(plane);
                    let o = p.origin(plane);
                    for y in 0..h {
                        let s = o + y * p.stride[plane];
                        for &v in &p.data[plane][s..s + w] {
                            out.extend_from_slice(&v.to_le_bytes());
                        }
                    }
                }
            }
        }
    }

    /// One plane's rows on the picture, as samples widened to u16 (for the player's 10-bit path and the tests).
    pub fn plane_u16(&self, plane: usize) -> (usize, usize, Vec<u16>) {
        let mut out = Vec::new();
        let (w, h) = match self {
            Picture::B8(p) => p.plane_size(plane),
            Picture::B16(p) => p.plane_size(plane),
        };
        for y in 0..h {
            match self {
                Picture::B8(p) => {
                    let s = p.origin(plane) + y * p.stride[plane];
                    out.extend(p.data[plane][s..s + w].iter().map(|&v| v as u16));
                }
                Picture::B16(p) => {
                    let s = p.origin(plane) + y * p.stride[plane];
                    out.extend_from_slice(&p.data[plane][s..s + w]);
                }
            }
        }
        (w, h, out)
    }
}

/// VP9 decoded frame by frame on the caller's thread, tile columns on threads of their own.
pub struct Decoder {
    pub hdr: Vp9,
    slots: [Option<Arc<Picture>>; 8],
    /// The four saved frame contexts, and the probabilities of the frame being decoded.
    ctx: Box<[Probs; 4]>,
    probs: Box<Probs>,
    /// The mode info of the frame being decoded, its vectors and segment ids, and the previous frame's.
    mi: Vec<Mi>,
    mvs: Vec<MvRef>,
    prev_mvs: Vec<MvRef>,
    seg: Vec<u8>,
    prev_seg: Vec<u8>,
    /// What the loop filter reads of each 8x8 of the frame being decoded (`filter::lf_info`).
    lf: Vec<[u8; 2]>,
    /// MiCols and MiRows of the grids above (they are cleared when the size changes).
    grid: (usize, usize),
    above: Vec<u8>,
    last_frame_type: u8,
    threads: usize,
    /// Frames decoded (not counting those shown again).
    pub frames: u64,
    /// Pictures made lately: one nobody else holds any more is decoded into again instead of a new one.
    recycle: Vec<Arc<Picture>>,
    /// The mutation loop's control (tests only): the third frame decoded panics.
    #[cfg(test)]
    pub(crate) plant_panic: bool,
}

impl Default for Decoder {
    fn default() -> Self {
        Decoder::new(1)
    }
}

/// The level of each segment, reference and mode type (8.8.1).
fn levels(h: &FrameHeader) -> [[[u8; 2]; 4]; 8] {
    let mut lvl = [[[0u8; 2]; 4]; 8];
    let c = &h.carried;
    let base = h.loop_filter_level as i32;
    let n_shift = base >> 5;
    for seg in 0..8 {
        let mut lvl_seg = base;
        if h.segmentation_enabled && c.feature_enabled[seg][SEG_LVL_ALT_L] {
            let d = c.feature_data[seg][SEG_LVL_ALT_L] as i32;
            lvl_seg = if c.abs_or_delta_update { d } else { base + d };
            lvl_seg = lvl_seg.clamp(0, 63);
        }
        for r in 0..4 {
            lvl[seg][r] = [lvl_seg as u8; 2];
        }
        if h.loop_filter_delta_enabled {
            let intra = lvl_seg + ((c.ref_deltas[0] as i32) << n_shift);
            lvl[seg][0][0] = intra.clamp(0, 63) as u8;
            for r in 1..4 {
                for m in 0..2 {
                    let v = lvl_seg + ((c.ref_deltas[r] as i32) << n_shift) + ((c.mode_deltas[m] as i32) << n_shift);
                    lvl[seg][r][m] = v.clamp(0, 63) as u8;
                }
            }
        }
    }
    lvl
}

impl Decoder {
    /// `threads`: the most tile columns decoded at once (0 or 1: all on the caller's thread).
    pub fn new(threads: usize) -> Decoder {
        Decoder {
            hdr: Vp9::default(),
            slots: Default::default(),
            ctx: Box::new(std::array::from_fn(|_| Probs::default())),
            probs: Box::default(),
            mi: Vec::new(),
            mvs: Vec::new(),
            prev_mvs: Vec::new(),
            seg: Vec::new(),
            prev_seg: Vec::new(),
            lf: Vec::new(),
            grid: (0, 0),
            above: Vec::new(),
            last_frame_type: KEY_FRAME,
            threads: threads.max(1),
            frames: 0,
            recycle: Vec::new(),
            #[cfg(test)]
            plant_panic: false,
        }
    }

    pub fn threads(&self) -> usize {
        self.threads
    }

    pub fn set_threads(&mut self, threads: usize) {
        self.threads = threads.max(1);
    }

    /// Forgets the stream (a seek: decoding starts again at a key frame).
    pub fn reset(&mut self) {
        self.hdr.reset();
        self.slots = Default::default();
        self.grid = (0, 0);
    }

    /// Decodes one sample (a frame or a superframe) and returns the pictures it shows, in order (usually one; none
    /// for a sample of hidden frames, or one before the first key frame).
    pub fn decode(&mut self, data: &[u8]) -> Result<Vec<Arc<Picture>>> {
        let jobs = self.hdr.sample(data)?;
        let mut shown = Vec::new();
        for job in jobs {
            match job {
                Job::Show { slot } => match &self.slots[slot] {
                    Some(p) => shown.push(p.clone()),
                    None => return Err("damaged stream: shows a frame that is not there".into()),
                },
                Job::Decode(f) => {
                    #[cfg(test)]
                    if self.plant_panic && self.frames >= 2 {
                        panic!("the mutation loop's control: a planted panic");
                    }
                    let d = data.get(f.offset..f.offset + f.size).ok_or("damaged stream: a frame lies outside its sample")?;
                    let pic = if f.header.bit_depth > 8 { self.frame::<u16>(&f.header, d)? } else { self.frame::<u8>(&f.header, d)? };
                    for i in 0..8 {
                        if (f.header.refresh_frame_flags >> i) & 1 == 1 {
                            self.slots[i] = Some(pic.clone());
                        }
                    }
                    if f.header.show_frame {
                        shown.push(pic);
                    }
                }
            }
        }
        Ok(shown)
    }

    /// The grids for a frame of mi_cols x mi_rows; cleared (with the previous frame's segment ids and vectors)
    /// when the size changes.
    fn grids(&mut self, mi_cols: usize, mi_rows: usize) {
        if self.grid != (mi_cols, mi_rows) {
            let n = mi_cols * mi_rows;
            self.mi = vec![Mi::default(); n];
            self.mvs = vec![MvRef::default(); n];
            self.prev_mvs = vec![MvRef::default(); n];
            self.seg = vec![0; n];
            self.prev_seg = vec![0; n];
            self.lf = vec![[0; 2]; n];
            self.grid = (mi_cols, mi_rows);
        }
    }

    /// A picture of this size to decode into: a recycled one nobody holds any more (its samples are all written again:
    /// decoding covers the superblocks on the picture, the border is filled after), else a new one.
    fn picture<P: Pixel>(&mut self, width: usize, height: usize) -> Pic<P> {
        let free = self.recycle.iter().position(|p| Arc::strong_count(p) == 1 && p.width() == width && p.height() == height && P::pic(p).is_some());
        if let Some(i) = free {
            if let Ok(p) = Arc::try_unwrap(self.recycle.remove(i)) {
                if let Some(p) = P::unwrap(p) {
                    return p;
                }
            }
        }
        Pic::new(width, height)
    }

    /// Decodes one frame (its uncompressed header already read into `h`; `d` is the whole frame).
    fn frame<P: Pixel>(&mut self, h: &FrameHeader, d: &[u8]) -> Result<Arc<Picture>> {
        let (width, height) = (h.width as usize, h.height as usize);
        if width == 0 || height == 0 || width > MAX_SIDE || height > MAX_SIDE || width * height > MAX_AREA {
            return Err(format!("a VP9 picture of {width} x {height} is larger than reelport decodes (8192 x 4352)"));
        }
        if !(h.subsampling_x && h.subsampling_y) || !(h.bit_depth == 8 || h.bit_depth == 10) {
            return Err("VP9 other than 4:2:0 at 8 or 10 bits is not supported".into());
        }
        let (mi_cols, mi_rows) = (h.mi_cols() as usize, h.mi_rows() as usize);
        let intra = h.frame_is_intra();
        let bd = h.bit_depth;
        // the references, checked before anything is allocated
        let mut ref_pics: [Option<Arc<Picture>>; 4] = Default::default();
        if !intra {
            for i in 0..3 {
                let p = self.slots[h.ref_frame_idx[i] as usize].clone().ok_or("damaged stream: a frame refers to an empty reference slot")?;
                if P::pic(&p).is_none() {
                    return Err("damaged stream: a frame refers to a reference of another bit depth".into());
                }
                ref_pics[i + 1] = Some(p);
            }
        }
        self.grids(mi_cols, mi_rows);
        let mut pic = self.picture::<P>(width, height);

        // the probabilities (6.1.2, 7.2: setup_past_independence and the contexts it resets)
        let ctx_idx = if intra || h.error_resilient_mode {
            *self.probs = Probs::default();
            self.prev_seg.fill(0);
            if h.frame_type == KEY_FRAME || h.error_resilient_mode || h.reset_frame_context == 3 {
                for c in self.ctx.iter_mut() {
                    *c = Probs::default();
                }
            } else if h.reset_frame_context == 2 {
                self.ctx[h.frame_context_idx as usize & 3] = Probs::default();
            }
            0
        } else {
            h.frame_context_idx as usize & 3
        };
        self.probs.load(&self.ctx[ctx_idx]);
        self.probs.load2(&self.ctx[ctx_idx]);
        let lossless = h.base_q_idx == 0 && h.delta_q_y_dc == 0 && h.delta_q_uv_dc == 0 && h.delta_q_uv_ac == 0;
        let start = h.uncompressed_header_size;
        let end = start + h.header_size_in_bytes as usize;
        let ch = d.get(start..end).ok_or("damaged stream: a frame is shorter than its headers")?;
        let mut bdec = crate::soft::vp8::coder::BoolDecoder::new(ch);
        bdec.read(128);
        let view = HeaderView {
            lossless,
            frame_is_intra: intra,
            switchable: h.interpolation_filter == SWITCHABLE,
            allow_hp: h.allow_high_precision_mv,
            sign_bias: h.ref_frame_sign_bias,
        };
        let comp = probs::compressed_header(&mut bdec, &mut self.probs, &view);

        // dequantisation by segment (8.6.1)
        let qi = (bd as usize - 8) >> 1;
        let q = |v: i32| v.clamp(0, 255) as usize;
        let mut dq = [[[0i32; 2]; 2]; 8];
        for seg in 0..8 {
            let mut qindex = h.base_q_idx as i32;
            if h.segmentation_enabled && h.carried.feature_enabled[seg][SEG_LVL_ALT_Q] {
                let data = h.carried.feature_data[seg][SEG_LVL_ALT_Q] as i32;
                qindex = if h.carried.abs_or_delta_update { data } else { qindex + data }.clamp(0, 255);
            }
            dq[seg][0] = [DC_QLOOKUP[qi][q(qindex + h.delta_q_y_dc as i32)], AC_QLOOKUP[qi][q(qindex)]];
            dq[seg][1] = [DC_QLOOKUP[qi][q(qindex + h.delta_q_uv_dc as i32)], AC_QLOOKUP[qi][q(qindex + h.delta_q_uv_ac as i32)]];
        }

        // the tiles (6.4): each one's octets
        let tile_cols = 1usize << h.tile_cols_log2;
        let tile_rows = 1usize << h.tile_rows_log2;
        let offset = |n: usize, mis: usize, log2: u8| (((n * mis.div_ceil(8)) >> log2) << 3).min(mis);
        let mut tiles: Vec<(usize, usize, &[u8])> = Vec::with_capacity(tile_cols * tile_rows);
        let mut pos = end;
        for r in 0..tile_rows {
            for c in 0..tile_cols {
                let last = r == tile_rows - 1 && c == tile_cols - 1;
                let size = if last {
                    d.len().saturating_sub(pos)
                } else {
                    let s = d.get(pos..pos + 4).ok_or("damaged stream: a tile size lies past the frame")?;
                    pos += 4;
                    u32::from_be_bytes([s[0], s[1], s[2], s[3]]) as usize
                };
                let t = d.get(pos..pos.saturating_add(size)).ok_or("damaged stream: a tile lies past the frame")?;
                pos += size;
                tiles.push((r, c, t));
            }
        }

        let sb_cols = mi_cols.div_ceil(8);
        let above_len = sb_cols * 16;
        self.above.clear();
        self.above.resize(above_len * 5, 0);
        let counting = !h.error_resilient_mode && !h.frame_parallel_decoding_mode;
        let mut counts = Counts::default();
        // the loop filter (8.8): its levels go into each block's lf_info as the block is decoded
        let filter_on = h.loop_filter_level != 0 && !NO_FILTER.load(Ordering::Relaxed);
        let lf_lvl = if filter_on { levels(h) } else { [[[0; 2]; 4]; 8] };
        let strengths = filter::strengths(h.loop_filter_sharpness);
        {
            let refs: [Option<RefPlanes<P>>; 4] = std::array::from_fn(|i| {
                let p = P::pic(ref_pics[i].as_deref()?)?;
                Some(RefPlanes {
                    planes: std::array::from_fn(|k| &p.data[k][..]),
                    origin: std::array::from_fn(|k| p.origin(k)),
                    stride: p.stride,
                    pad: p.pad,
                    alloc: p.alloc,
                    width: p.width,
                    height: p.height,
                    x_scale: ((p.width as i64) << 14) / width as i64,
                    y_scale: ((p.height as i64) << 14) / height as i64,
                })
            });
            let use_prev = h.use_prev_frame_mvs && self.prev_mvs.len() == mi_cols * mi_rows;
            let c = &h.carried;
            let fctx = FrameCtx {
                probs: &self.probs,
                mi_cols,
                mi_rows,
                width,
                height,
                intra,
                lossless,
                bd,
                tx_mode: comp.tx_mode,
                reference_mode: comp.reference_mode,
                comp_fixed_ref: comp.comp_fixed_ref,
                comp_var_ref: comp.comp_var_ref,
                interp_filter: h.interpolation_filter,
                allow_hp: h.allow_high_precision_mv,
                sign_bias: h.ref_frame_sign_bias,
                seg_enabled: h.segmentation_enabled,
                seg_update_map: h.segmentation_update_map,
                seg_temporal: h.segmentation_temporal_update,
                seg_tree: c.tree_probs,
                seg_pred: c.pred_probs,
                seg_feature_enabled: c.feature_enabled,
                seg_feature_data: c.feature_data,
                dq,
                refs,
                prev: if use_prev { Some(&self.prev_mvs[..]) } else { None },
                prev_seg: &self.prev_seg,
                counting,
                lf_lvl,
            };
            let above = self.above.as_mut_ptr();
            let origin: [usize; 3] = std::array::from_fn(|k| pic.origin(k));
            let lf = self.lf.as_mut_ptr();
            let shared = Shared {
                // SAFETY: inside each plane (its origin)
                planes: std::array::from_fn(|k| unsafe { pic.data[k].as_mut_ptr().add(origin[k]) }),
                stride: pic.stride,
                pad: pic.pad,
                alloc: pic.alloc,
                mi: self.mi.as_mut_ptr(),
                mvs: self.mvs.as_mut_ptr(),
                seg: self.seg.as_mut_ptr(),
                lf,
                // SAFETY: five arrays of above_len in `above`
                above_nz: unsafe { [above, above.add(above_len), above.add(2 * above_len)] },
                above_part: unsafe { above.add(3 * above_len) },
                above_seg: unsafe { above.add(4 * above_len) },
                above_len,
            };
            let plan = filter::Plan { lf, mi_cols, mi_rows, strengths: &strengths, bd };
            // one superblock row filtered (once every tile column has decoded it, and the row below too: intra
            // prediction there reads this row's samples before the filter)
            let filter_row = |row: usize| {
                for col in (0..mi_cols).step_by(8) {
                    // SAFETY: the filters read and write at most 8 samples either side of an edge, and runs of 16 at
                    // most, inside the picture's superblocks: all inside the planes and their borders. No tile writes
                    // these rows any more.
                    unsafe { filter::superblock(&plan, shared.planes, shared.stride, row, col) };
                }
            };
            let tile_cols_of = |c: usize| (offset(c, mi_cols, h.tile_cols_log2), offset(c + 1, mi_cols, h.tile_cols_log2));
            let tile_rows_of = |r: usize| (offset(r, mi_rows, h.tile_rows_log2), offset(r + 1, mi_rows, h.tile_rows_log2));
            let workers = self.threads.min(tile_cols);
            if workers <= 1 {
                // superblock rows across the tile columns in turn (tiles are independent but for the above context
                // arrays, whose columns they share with no other tile column), each row filtered while in cache
                let mut pending = None;
                for tr in 0..tile_rows {
                    let (r0, r1) = tile_rows_of(tr);
                    let mut row_tiles: Vec<Tile<P>> = (0..tile_cols)
                        .map(|tc| {
                            let (c0, c1) = tile_cols_of(tc);
                            Tile::new(&fctx, shared, tiles[tr * tile_cols + tc].2, c0, c1)
                        })
                        .collect();
                    let mut r = r0;
                    while r < r1 {
                        for t in row_tiles.iter_mut() {
                            t.decode_row(r);
                        }
                        if filter_on {
                            if let Some(p) = pending.replace(r) {
                                filter_row(p);
                            }
                        }
                        r += 8;
                    }
                    if counting {
                        for t in &row_tiles {
                            counts.merge(&t.counts);
                        }
                    }
                }
                if let Some(p) = pending {
                    filter_row(p);
                }
            } else {
                let column = |col: usize| -> Counts {
                    let mut counts = Counts::default();
                    for &(r, c, t) in tiles.iter().filter(|t| t.1 == col) {
                        let (c0, c1) = tile_cols_of(c);
                        let (r0, r1) = tile_rows_of(r);
                        let mut tile = Tile::new(&fctx, shared, t, c0, c1);
                        tile.decode(r0, r1, &mut |_| {});
                        if counting {
                            counts.merge(&tile.counts);
                        }
                    }
                    counts
                };
                std::thread::scope(|s| {
                    let column = &column;
                    let handles: Vec<_> = (0..workers)
                        .map(|w| {
                            s.spawn(move || {
                                let mut counts = Counts::default();
                                let mut col = w;
                                while col < tile_cols {
                                    counts.merge(&column(col));
                                    col += workers;
                                }
                                counts
                            })
                        })
                        .collect();
                    for hd in handles {
                        if let Ok(c) = hd.join() {
                            counts.merge(&c);
                        }
                    }
                });
                if filter_on {
                    for row in (0..mi_rows).step_by(8) {
                        filter_row(row);
                    }
                }
            }
        }

        // the backward adaptation (8.4) and the saved context
        if counting {
            let saved = self.ctx[ctx_idx].clone();
            self.probs.load(&saved);
            probs::adapt_coef(&mut self.probs, &counts, intra, self.last_frame_type == KEY_FRAME);
            if !intra {
                self.probs.load2(&saved);
                probs::adapt_noncoef(&mut self.probs, &counts, h.interpolation_filter == SWITCHABLE, comp.tx_mode == TX_MODE_SELECT, h.allow_high_precision_mv);
            }
        }
        if h.refresh_frame_context {
            self.ctx[ctx_idx] = (*self.probs).clone();
        }
        self.last_frame_type = h.frame_type;
        // 8.1 step 3, 8.4.2's PrevMvs
        if h.segmentation_enabled && h.segmentation_update_map {
            std::mem::swap(&mut self.seg, &mut self.prev_seg);
        }
        std::mem::swap(&mut self.mvs, &mut self.prev_mvs);
        pic.extend();
        self.frames += 1;
        let pic = Arc::new(P::wrap(pic));
        // pictures of another size that nobody holds go now (a stream that keeps changing its size, as a damaged one
        // may, would otherwise keep up to 12 of the largest)
        self.recycle.retain(|p| Arc::strong_count(p) > 1 || (p.width(), p.height()) == (width, height));
        if self.recycle.len() >= 12 {
            self.recycle.remove(0);
        }
        self.recycle.push(pic.clone());
        Ok(pic)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_size_tables_agree() {
        for s in 0..13 {
            assert_eq!(NUM_4X4_WIDE[s], 1 << B_WIDTH_LOG2[s]);
            assert_eq!(NUM_4X4_HIGH[s], 1 << B_HEIGHT_LOG2[s]);
            assert_eq!(NUM_8X8_WIDE[s], 1 << MI_WIDTH_LOG2[s]);
            assert_eq!(NUM_8X8_HIGH[s], 1 << MI_HEIGHT_LOG2[s]);
        }
        for p in 0..4 {
            for s in 0..13 {
                let sub = SUBSIZE[p][s];
                if sub != BLOCK_INVALID {
                    assert!(NUM_4X4_WIDE[sub as usize] <= NUM_4X4_WIDE[s]);
                }
            }
        }
    }

    #[test]
    fn giant_frames_are_refused_before_anything_is_allocated() {
        let mut h = FrameHeader { width: 16385, height: 16, bit_depth: 8, subsampling_x: true, subsampling_y: true, ..Default::default() };
        let mut d = Decoder::new(1);
        assert!(d.frame::<u8>(&h, &[]).err().unwrap_or_default().contains("larger"));
        h.width = 9000;
        h.height = 9000;
        assert!(d.frame::<u8>(&h, &[]).err().unwrap_or_default().contains("larger"));
        assert!(d.mi.is_empty());
    }
}
