//! AV1 decoding on the processor, written from the AV1 Bitstream & Decoding Process Specification (with its errata):
//! the Main profile at 8 and 10 bits, 4:2:0 and monochrome; every frame type, show_existing_frame, tiles, 64x64 and
//! 128x128 superblocks, every partition, the intra modes (directional with the edge filter and upsampling, smooth,
//! Paeth, chroma from luma, palette, intra block copy, filter intra), inter prediction (single and compound: average,
//! distance, wedge and difference weighted; inter-intra; overlapped blocks; local warp and global motion; the eight-tap
//! and dual filters; scaled references), motion vector prediction with the projected motion field, the transforms
//! from 4x4 to 64x64 (DCT, ADST, flipped ADST, identity, Walsh-Hadamard), quantizer matrices, segmentation, delta q and
//! delta loop filter, the loop filter, CDEF, loop restoration (Wiener and self-guided), superres and film grain. The
//! sequence and frame headers are read by `crate::av1` (the parser the graphics card path uses); this module decodes
//! the tiles and everything after them.
//!
//! The High and Professional profiles (4:4:4, 4:2:2, 12 bits) are refused by name and played by FFmpeg; so is large
//! scale tile decoding. Damaged streams never panic: the symbol decoder reads past its data as the specification
//! pads it, every index is bounded, and a frame larger than 8192 x 4352 samples (or 16384 on a side) is refused before
//! anything is allocated for it.
//!
//! Planes are stored in whole 128x128 superblocks (prediction writes whole blocks past the picture's edge). Inter
//! prediction clamps its reads to the reference picture as 7.11.3.3 does.

// indices here name the specification's blocks, planes, lists, rows and columns; iterators would hide them
#![allow(clippy::needless_range_loop, clippy::too_many_arguments)]

pub mod cdef;
pub mod cdf;
pub mod cover;
pub mod grain;
pub mod inter;
pub mod intra;
pub mod itx;
pub mod kernels;
pub mod lf;
pub mod lr;
pub mod mvpred;
pub mod pipe;
pub mod symbol;
pub mod tables;
pub mod tile;

pub use super::vp9::{Pic, Picture, Pixel};
use crate::av1::{Av1, FilmGrain, Frame, FrameHeader, Job, SequenceHeader, KEY_FRAME, NUM_REF_FRAMES, PRIMARY_REF_NONE};
use cdf::Cdfs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub type Result<T> = std::result::Result<T, String>;

/// Whether reelport decodes AV1 the graphics card can't decode itself when nothing says otherwise (the M12 rule: our
/// decoder is used only where it measures at least as fast as VLC's). Off: FFmpeg decodes it when FFmpeg is set, and
/// reelport's decoder only when it isn't (the last resort).
pub const ON_BY_DEFAULT: bool = false;

/// Why an AV1 track the graphics card can't decode goes to FFmpeg while reelport's decoder is off.
pub const OFF: &str = "AV1 is decoded by FFmpeg (reelport's own AV1 decoder is turned off)";

/// Why an AV1 track goes to FFmpeg with the test switch REELPORT_TEST_AV1=ffmpeg.
pub const FFMPEG_ONLY: &str = "AV1 is decoded by FFmpeg (test switch REELPORT_TEST_AV1=ffmpeg)";

/// Who decodes AV1, as the test switch REELPORT_TEST_AV1 asks: "own" (reelport's decoder, never the graphics card),
/// "gpu" (the graphics card, else FFmpeg) or "ffmpeg" (FFmpeg); None: the graphics card, then reelport's decoder when
/// ON_BY_DEFAULT, then FFmpeg when it is set, then reelport's decoder (the last resort).
pub fn forced() -> Option<&'static str> {
    match std::env::var("REELPORT_TEST_AV1").as_deref() {
        Ok("own") => Some("own"),
        Ok("gpu") => Some("gpu"),
        Ok("ffmpeg") => Some("ffmpeg"),
        _ => None,
    }
}

/// Whether reelport's own decoder takes AV1 the graphics card doesn't (or, with REELPORT_TEST_AV1=own, all AV1).
pub fn enabled() -> bool {
    match forced() {
        Some("own") => true,
        Some(_) => false,
        None => ON_BY_DEFAULT,
    }
}

/// Test switch REELPORT_TEST_AV1_NO_CARD=1: the graphics card's AV1 decoder is taken as missing.
pub fn card_left_out() -> bool {
    std::env::var("REELPORT_TEST_AV1_NO_CARD").as_deref() == Ok("1")
}

static NO_LF: AtomicBool = AtomicBool::new(false);
static NO_CDEF: AtomicBool = AtomicBool::new(false);
static NO_LR: AtomicBool = AtomicBool::new(false);

/// Test switches (controls for the exactness checks): the loop filter, CDEF and loop restoration left out.
pub fn test_leave_out(lf: bool, cdef: bool, lr: bool) {
    NO_LF.store(lf, Ordering::Relaxed);
    NO_CDEF.store(cdef, Ordering::Relaxed);
    NO_LR.store(lr, Ordering::Relaxed);
}

/// Runs `job(i)` for i in 0..n on up to `threads` threads (this one and threads - 1 started for the call), each
/// taking the next index when it is done with one.
pub fn par_for(threads: usize, n: usize, job: &(dyn Fn(usize) + Sync)) {
    par_for_w(threads, n, &|_, i| job(i));
}

/// As par_for, with the worker's number (0..threads) given to `job(worker, i)` as well (for scratch kept per worker).
pub fn par_for_w(threads: usize, n: usize, job: &(dyn Fn(usize, usize) + Sync)) {
    let workers = threads.min(n).max(1);
    if workers == 1 {
        for i in 0..n {
            job(0, i);
        }
        return;
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let work = &|w: usize| loop {
        let i = next.fetch_add(1, Ordering::Relaxed);
        if i >= n {
            break;
        }
        job(w, i);
    };
    std::thread::scope(|s| {
        for w in 1..workers {
            s.spawn(move || work(w));
        }
        work(0);
    });
}

/// The largest picture decoded (level 6.3's 8192 x 4352 in samples, and 16384 on a side).
pub const MAX_AREA: usize = 8192 * 4352;
pub const MAX_SIDE: usize = 16384;

// block sizes
pub const BLOCK_4X4: usize = 0;
pub const BLOCK_4X8: usize = 1;
pub const BLOCK_8X4: usize = 2;
pub const BLOCK_8X8: usize = 3;
pub const BLOCK_8X16: usize = 4;
pub const BLOCK_16X8: usize = 5;
pub const BLOCK_16X16: usize = 6;
pub const BLOCK_32X32: usize = 9;
pub const BLOCK_64X64: usize = 12;
pub const BLOCK_128X128: usize = 15;
pub const BLOCK_INVALID: usize = 22;

// partitions
pub const PARTITION_NONE: usize = 0;
pub const PARTITION_HORZ: usize = 1;
pub const PARTITION_VERT: usize = 2;
pub const PARTITION_SPLIT: usize = 3;
pub const PARTITION_HORZ_A: usize = 4;
pub const PARTITION_HORZ_B: usize = 5;
pub const PARTITION_VERT_A: usize = 6;
pub const PARTITION_VERT_B: usize = 7;
pub const PARTITION_HORZ_4: usize = 8;
pub const PARTITION_VERT_4: usize = 9;

// transform sizes
pub const TX_4X4: usize = 0;
pub const TX_8X8: usize = 1;
pub const TX_16X16: usize = 2;
pub const TX_32X32: usize = 3;
pub const TX_64X64: usize = 4;
pub const TX_16X32: usize = 9;
pub const TX_32X16: usize = 10;
pub const TX_32X64: usize = 11;
pub const TX_64X32: usize = 12;
pub const TX_16X64: usize = 17;
pub const TX_64X16: usize = 18;

// transform types
pub const DCT_DCT: u8 = 0;
pub const ADST_DCT: u8 = 1;
pub const DCT_ADST: u8 = 2;
pub const ADST_ADST: u8 = 3;
pub const FLIPADST_DCT: u8 = 4;
pub const DCT_FLIPADST: u8 = 5;
pub const FLIPADST_FLIPADST: u8 = 6;
pub const ADST_FLIPADST: u8 = 7;
pub const FLIPADST_ADST: u8 = 8;
pub const IDTX: u8 = 9;
pub const V_DCT: u8 = 10;
pub const H_DCT: u8 = 11;
pub const V_ADST: u8 = 12;
pub const H_ADST: u8 = 13;
pub const V_FLIPADST: u8 = 14;
pub const H_FLIPADST: u8 = 15;

// reference frames
pub const NONE: i8 = -1;
pub const INTRA_FRAME: i8 = 0;
pub const LAST_FRAME: i8 = 1;
pub const LAST2_FRAME: i8 = 2;
pub const LAST3_FRAME: i8 = 3;
pub const GOLDEN_FRAME: i8 = 4;
pub const BWDREF_FRAME: i8 = 5;
pub const ALTREF2_FRAME: i8 = 6;
pub const ALTREF_FRAME: i8 = 7;

// y modes after the intra ones
pub const NEARESTMV: u8 = 13;
pub const NEARMV: u8 = 14;
pub const GLOBALMV: u8 = 15;
pub const NEWMV: u8 = 16;
pub const NEAREST_NEARESTMV: u8 = 17;
pub const NEAR_NEARMV: u8 = 18;
pub const NEAREST_NEWMV: u8 = 19;
pub const NEW_NEARESTMV: u8 = 20;
pub const NEAR_NEWMV: u8 = 21;
pub const NEW_NEARMV: u8 = 22;
pub const GLOBAL_GLOBALMV: u8 = 23;
pub const NEW_NEWMV: u8 = 24;

// motion modes, compound types, interpolation filters
pub const SIMPLE: u8 = 0;
pub const OBMC: u8 = 1;
pub const LOCALWARP: u8 = 2;
pub const COMPOUND_WEDGE: u8 = 0;
pub const COMPOUND_DIFFWTD: u8 = 1;
pub const COMPOUND_AVERAGE: u8 = 2;
pub const COMPOUND_INTRA: u8 = 3;
pub const COMPOUND_DISTANCE: u8 = 4;
pub const EIGHTTAP: u8 = 0;
pub const BILINEAR: u8 = 3;
pub const SWITCHABLE: u8 = 4;

// global motion types
pub const IDENTITY: u8 = 0;
pub const TRANSLATION: u8 = 1;

// segmentation features
pub const SEG_LVL_ALT_Q: usize = 0;
pub const SEG_LVL_ALT_LF_Y_V: usize = 1;
pub const SEG_LVL_REF_FRAME: usize = 5;
pub const SEG_LVL_SKIP: usize = 6;
pub const SEG_LVL_GLOBALMV: usize = 7;

// loop restoration types
pub const RESTORE_NONE: u8 = 0;
pub const RESTORE_WIENER: u8 = 1;
pub const RESTORE_SGRPROJ: u8 = 2;
pub const RESTORE_SWITCHABLE: u8 = 3;

pub const WARPEDMODEL_PREC_BITS: u32 = 16;

#[inline(always)]
pub fn block_width(size: usize) -> usize {
    4 * tables::NUM_4X4_BLOCKS_WIDE[size] as usize
}

#[inline(always)]
pub fn block_height(size: usize) -> usize {
    4 * tables::NUM_4X4_BLOCKS_HIGH[size] as usize
}

#[inline(always)]
pub fn round2(x: i32, n: u32) -> i32 {
    if n == 0 {
        x
    } else {
        (x + (1 << (n - 1))) >> n
    }
}

#[inline(always)]
pub fn round2_64(x: i64, n: u32) -> i64 {
    if n == 0 {
        x
    } else {
        (x + (1 << (n - 1))) >> n
    }
}

#[inline(always)]
pub fn round2_signed(x: i32, n: u32) -> i32 {
    if x >= 0 {
        round2(x, n)
    } else {
        -round2(-x, n)
    }
}

#[inline(always)]
pub fn round2_signed_64(x: i64, n: u32) -> i64 {
    if x >= 0 {
        round2_64(x, n)
    } else {
        -round2_64(-x, n)
    }
}

pub fn floor_log2(x: u32) -> u32 {
    31 - x.leading_zeros()
}

pub fn ceil_log2(x: u32) -> u32 {
    if x < 2 {
        0
    } else {
        32 - (x - 1).leading_zeros()
    }
}

/// What the rest of the frame reads of a decoded block, in each 4x4 it covers (the arrays written at the end of
/// decode_block, 5.11.5).
#[derive(Clone, Copy, Debug, Default)]
pub struct Mi {
    pub mv: [[i16; 2]; 2],
    pub ref_frame: [i8; 2],
    /// The frame this entry was written for ("has been written for this frame").
    pub stamp: u16,
    pub size: u8,
    pub y_mode: u8,
    pub uv_mode: u8,
    pub interp: [u8; 2],
    pub is_inter: bool,
    pub skip: bool,
    pub skip_mode: bool,
    pub comp_group_idx: u8,
    pub compound_idx: u8,
    pub seg_id: u8,
    pub tx_size: u8,
    pub inter_tx: u8,
    pub palette_size: [u8; 2],
    pub delta_lf: [i8; 4],
}

/// One loop restoration unit's filter (LrType, LrWiener, LrSgrSet, LrSgrXqd).
#[derive(Clone, Copy, Debug, Default)]
pub struct LrUnit {
    pub kind: u8,
    pub sgr_set: u8,
    pub wiener: [[i8; 3]; 2],
    pub sgr_xqd: [i16; 2],
}

/// A reference frame as the frame being decoded sees it.
pub struct RefView<'a, P> {
    pub pic: &'a Pic<P>,
    /// RefUpscaledWidth and RefFrameHeight.
    pub width: usize,
    pub height: usize,
    /// 7.11.3.3's xScale and yScale.
    pub x_scale: i32,
    pub y_scale: i32,
}

impl<P> RefView<'_, P> {
    pub fn scaled(&self) -> bool {
        self.x_scale != 1 << 14 || self.y_scale != 1 << 14
    }
}

/// The frame's grids and planes, shared by its tiles (each writes only its own blocks).
#[derive(Clone, Copy)]
pub struct Grids<P> {
    pub mi: *mut Mi,
    /// Columns of the 4x4 grids (MiCols rounded up to whole 128x128 superblocks).
    pub mi_stride: usize,
    pub tx_types: *mut u8,
    pub lf_tx: [*mut u8; 3],
    pub cdef_idx: *mut i8,
    /// cdef_idx columns (one per 64x64).
    pub cdef_stride: usize,
    pub lr: [*mut LrUnit; 3],
    /// Units per row and per column of each plane.
    pub lr_cols: [usize; 3],
    pub lr_rows: [usize; 3],
    pub planes: [*mut P; 3],
    pub stride: [usize; 3],
    pub plane_len: [usize; 3],
}

// SAFETY: the tiles of a frame write disjoint blocks of the grids and planes; nothing reads what another thread writes
// before the threads are joined.
unsafe impl<P> Send for Grids<P> {}
unsafe impl<P> Sync for Grids<P> {}

impl<P> Grids<P> {
    #[inline(always)]
    pub fn mi(&self, row: usize, col: usize) -> &Mi {
        // SAFETY: rows and columns inside the grid (callers keep them below MiRows and MiCols rounded up to 32)
        unsafe { &*self.mi.add(row * self.mi_stride + col) }
    }
    #[inline(always)]
    #[allow(clippy::mut_from_ref)]
    pub fn mi_mut(&self, row: usize, col: usize) -> &mut Mi {
        // SAFETY: as above; each tile writes only its own blocks
        unsafe { &mut *self.mi.add(row * self.mi_stride + col) }
    }
    /// A plane as a slice (the tile writes only its own blocks of it).
    #[inline(always)]
    #[allow(clippy::mut_from_ref)]
    pub fn plane(&self, p: usize) -> &mut [P] {
        // SAFETY: the plane's whole allocation
        unsafe { std::slice::from_raw_parts_mut(self.planes[p], self.plane_len[p]) }
    }
}

/// What the tiles of a frame share (read only, but for the grids).
pub struct FrameInfo<'a, P> {
    pub seq: &'a SequenceHeader,
    pub h: &'a FrameHeader,
    pub mi_rows: usize,
    pub mi_cols: usize,
    pub bd: u32,
    pub num_planes: usize,
    pub sb128: bool,
    pub intra: bool,
    pub lossless: [bool; 8],
    pub qm_level: [[u8; 8]; 3],
    pub seg_pre_skip: bool,
    pub last_active_seg: u8,
    /// OrderHints and RefFrameSignBias by reference frame (index 1..7).
    pub order_hints: [u32; 8],
    pub sign_bias: [bool; 8],
    pub skip_mode_frame: [i8; 2],
    pub refs: [Option<RefView<'a, P>>; 8],
    /// MotionFieldMvs[ ref ][ y8 ][ x8 ] (empty when use_ref_frame_mvs is 0).
    pub mf: &'a [[i16; 2]],
    pub prev_seg: &'a [u8],
    pub stamp: u16,
    pub g: Grids<P>,
}

impl<P> FrameInfo<'_, P> {
    pub fn seg_feature(&self, seg: usize, feature: usize) -> bool {
        self.h.segmentation_enabled && self.h.feature_enabled[seg][feature]
    }

    /// get_qindex( ignoreDeltaQ, segmentId ) with CurrentQIndex.
    pub fn qindex(&self, ignore_delta: bool, seg: usize, current: i32) -> i32 {
        let h = self.h;
        if self.seg_feature(seg, SEG_LVL_ALT_Q) {
            let data = h.feature_data[seg][SEG_LVL_ALT_Q] as i32;
            let q = if !ignore_delta && h.delta_q_present { current + data } else { h.base_q_idx as i32 + data };
            q.clamp(0, 255)
        } else if !ignore_delta && h.delta_q_present {
            current
        } else {
            h.base_q_idx as i32
        }
    }

    pub fn sub(&self, plane: usize) -> (usize, usize) {
        if plane > 0 {
            (self.seq.subsampling_x as usize, self.seq.subsampling_y as usize)
        } else {
            (0, 0)
        }
    }
}

/// A reference slot: the frame (after every filter) and the state 7.20 saves with it.
pub struct Slot {
    pub pic: Arc<Picture>,
    pub frame_type: u8,
    pub order_hint: u32,
    pub saved_order_hints: [u32; 8],
    pub mi_cols: usize,
    pub mi_rows: usize,
    pub upscaled_width: usize,
    pub frame_width: usize,
    pub frame_height: usize,
    /// SavedRefFrames and SavedMvs (MfRefFrames and MfMvs) at the odd rows and columns: one per 8x8.
    pub mvs: Arc<Vec<([i16; 2], i8)>>,
    pub seg_ids: Arc<Vec<u8>>,
    pub cdfs: Arc<Cdfs>,
    pub grain: FilmGrain,
    pub bit_depth: u32,
}

/// AV1 decoded frame by frame on the caller's thread.
pub struct Decoder {
    pub hdr: Av1,
    slots: [Option<Arc<Slot>>; NUM_REF_FRAMES],
    mi: Vec<Mi>,
    tx_types: Vec<u8>,
    lf_tx: [Vec<u8>; 3],
    cdef_idx: Vec<i8>,
    seg_ids: Vec<u8>,
    grid: (usize, usize),
    stamp: u16,
    threads: usize,
    /// Frames decoded (not counting those shown again).
    pub frames: u64,
    /// On the way to a seek's target (set by the player): frames nothing refers to are not decoded, and the frames
    /// shown get no film grain (they are not shown).
    pub hurry: bool,
    recycle: Vec<Arc<Picture>>,
    /// Pictures of the last frame's size nobody holds (a frame's planes before CDEF and loop restoration), taken
    /// again by the next frame instead of new memory.
    spare: Vec<Picture>,
    /// Each tile worker's scratch, kept from frame to frame.
    tile_scratch: Vec<std::sync::Mutex<Option<tile::TileScratch>>>,
    /// The film grain workers' noise rows, kept from frame to frame.
    grain_scratch: grain::Scratch,
    /// The mutation loop's control (tests only): the third frame decoded panics.
    #[cfg(test)]
    pub(crate) plant_panic: bool,
}

impl Default for Decoder {
    fn default() -> Self {
        Decoder::new(1)
    }
}

/// The soft decoder's own check of a sequence: Main profile, 8 or 10 bits, 4:2:0 or monochrome.
pub fn check_sequence(s: &SequenceHeader) -> Result<()> {
    if s.profile != 0 {
        return Err(format!("AV1 profile {} (4:4:4 or 4:2:2) is not decoded by reelport", s.profile));
    }
    if s.bit_depth > 10 {
        return Err("12-bit AV1 is not decoded by reelport".into());
    }
    if !(s.subsampling_x && s.subsampling_y) {
        return Err("AV1 other than 4:2:0 or monochrome is not decoded by reelport".into());
    }
    Ok(())
}

impl Decoder {
    pub fn new(threads: usize) -> Decoder {
        Decoder {
            hdr: Av1 { software: true, ..Default::default() },
            slots: Default::default(),
            mi: Vec::new(),
            tx_types: Vec::new(),
            lf_tx: Default::default(),
            cdef_idx: Vec::new(),
            seg_ids: Vec::new(),
            grid: (0, 0),
            stamp: 0,
            threads: threads.max(1),
            frames: 0,
            hurry: false,
            recycle: Vec::new(),
            spare: Vec::new(),
            tile_scratch: Vec::new(),
            grain_scratch: Vec::new(),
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
    }

    /// Decodes one temporal unit and returns the pictures it shows, in order (usually one; none before the first key
    /// frame).
    pub fn decode(&mut self, data: &[u8]) -> Result<Vec<Arc<Picture>>> {
        let jobs = self.hdr.temporal_unit(data)?;
        let seq = match &self.hdr.seq {
            Some(s) => s.clone(),
            None => return Ok(Vec::new()),
        };
        check_sequence(&seq)?;
        let mut shown = Vec::new();
        for job in jobs {
            match job {
                Job::Show { slot, key, .. } => {
                    if cover::enabled() {
                        cover::add("show_existing");
                    }
                    let s = self.slots[slot].clone().ok_or("damaged stream: shows a frame that is not there")?;
                    if key {
                        for i in 0..NUM_REF_FRAMES {
                            self.slots[i] = Some(s.clone());
                        }
                    }
                    let grain = s.grain.clone();
                    shown.push(self.output(&seq, &s.pic, &grain)?);
                }
                Job::Decode(f) => {
                    if self.hurry && f.header.refresh_frame_flags == 0 {
                        continue;
                    }
                    #[cfg(test)]
                    if self.plant_panic && self.frames >= 2 {
                        panic!("the mutation loop's control: a planted panic");
                    }
                    let slot = if seq.bit_depth > 8 { self.frame::<u16>(&seq, &f, data)? } else { self.frame::<u8>(&seq, &f, data)? };
                    let slot = Arc::new(slot);
                    for i in 0..NUM_REF_FRAMES {
                        if (f.header.refresh_frame_flags >> i) & 1 == 1 {
                            self.slots[i] = Some(slot.clone());
                        }
                    }
                    if f.header.show_frame {
                        shown.push(self.output(&seq, &slot.pic, &f.header.film_grain)?);
                    }
                }
            }
        }
        Ok(shown)
    }

    /// The output process (7.18): the frame with its film grain, if it has any.
    fn output(&mut self, seq: &SequenceHeader, pic: &Arc<Picture>, g: &FilmGrain) -> Result<Arc<Picture>> {
        if !seq.film_grain_params_present || !g.apply || self.hurry {
            return Ok(pic.clone());
        }
        let (w, h, bd, mono) = (pic.width(), pic.height(), seq.bit_depth, seq.mono_chrome);
        let out = Arc::new(match &**pic {
            Picture::B8(p) => {
                let mut o = self.picture::<u8>(w, h, bd, mono);
                grain::apply(seq, g, p, &mut o, self.threads, &mut self.grain_scratch);
                Picture::B8(o)
            }
            Picture::B16(p) => {
                let mut o = self.picture::<u16>(w, h, bd, mono);
                grain::apply(seq, g, p, &mut o, self.threads, &mut self.grain_scratch);
                Picture::B16(o)
            }
        });
        // taken again once nobody holds it
        self.keep(&out);
        Ok(out)
    }

    /// The grids for a frame of mi_cols x mi_rows (rounded up to whole 128x128 superblocks).
    fn grids(&mut self, mi_cols: usize, mi_rows: usize) {
        let (c, r) = (mi_cols.next_multiple_of(32), mi_rows.next_multiple_of(32));
        if self.grid != (c, r) {
            let n = c * r;
            self.mi = vec![Mi::default(); n];
            self.tx_types = vec![0; n];
            self.lf_tx = [vec![0; n], vec![0; n], vec![0; n]];
            self.cdef_idx = vec![-1; (c / 16) * (r / 16)];
            self.seg_ids = vec![0; n];
            self.grid = (c, r);
            self.stamp = 0;
        }
        self.stamp = self.stamp.wrapping_add(1);
        if self.stamp == 0 {
            self.mi.fill(Mi::default());
            self.stamp = 1;
        }
    }

    /// A picture of this size: a recycled one nobody holds any more, else a new one.
    fn picture<P: Pixel>(&mut self, width: usize, height: usize, bd: u32, mono: bool) -> Pic<P> {
        if let Some(i) = self.spare.iter().position(|p| p.width() == width && p.height() == height && P::pic(p).is_some()) {
            if let Some(p) = P::unwrap(self.spare.swap_remove(i)) {
                return p;
            }
        }
        let free = self.recycle.iter().position(|p| Arc::strong_count(p) == 1 && p.width() == width && p.height() == height && P::pic(p).is_some());
        if let Some(i) = free {
            if let Ok(p) = Arc::try_unwrap(self.recycle.remove(i)) {
                if let Some(p) = P::unwrap(p) {
                    return p;
                }
            }
        }
        new_pic(width, height, bd, mono)
    }

    /// A picture of this frame no longer needed, kept for the next (at most 3, all of one size).
    fn give_back<P: Pixel>(&mut self, p: Pic<P>) {
        let (w, h) = (p.width, p.height);
        self.spare.retain(|s| (s.width(), s.height()) == (w, h));
        if self.spare.len() < 3 {
            self.spare.push(P::wrap(p));
        }
    }

    fn keep(&mut self, pic: &Arc<Picture>) {
        let (w, h) = (pic.width(), pic.height());
        self.recycle.retain(|p| Arc::strong_count(p) > 1 || (p.width(), p.height()) == (w, h));
        if self.recycle.len() >= 16 {
            self.recycle.remove(0);
        }
        self.recycle.push(pic.clone());
    }

    /// Decodes one frame and returns its slot state (the caller places it in the slots of refresh_frame_flags).
    fn frame<P: Pixel>(&mut self, seq: &SequenceHeader, f: &Frame, data: &[u8]) -> Result<Slot> {
        let h = &f.header;
        let (width, height, up_width) = (h.frame_width as usize, h.frame_height as usize, h.upscaled_width as usize);
        if width == 0 || height == 0 || up_width > MAX_SIDE || height > MAX_SIDE || up_width * height > MAX_AREA {
            return Err(format!("an AV1 picture of {up_width} x {height} is larger than reelport decodes (8192 x 4352)"));
        }
        let bd = seq.bit_depth;
        let mono = seq.mono_chrome;
        let (mi_cols, mi_rows) = (h.mi_cols as usize, h.mi_rows as usize);
        let intra = h.frame_is_intra;

        // the references, checked before anything is allocated
        let mut ref_slots: [Option<Arc<Slot>>; 8] = Default::default();
        let mut order_hints = [0u32; 8];
        let mut sign_bias = [false; 8];
        if !intra {
            for i in 0..7 {
                let s = self.slots[h.ref_frame_idx[i]].clone().ok_or("damaged stream: a frame refers to an empty reference slot")?;
                if s.bit_depth != bd || P::pic(&s.pic).is_none() {
                    return Err("damaged stream: a frame refers to a reference of another bit depth".into());
                }
                let (rw, rh) = (s.upscaled_width, s.frame_height);
                if 2 * width < rw || 2 * height < rh || width > 16 * rw || height > 16 * rh {
                    return Err("damaged stream: a reference frame's size is out of the scaling range".into());
                }
                order_hints[i + 1] = s.order_hint;
                sign_bias[i + 1] = seq.enable_order_hint && crate::av1::get_relative_dist(seq, s.order_hint, h.order_hint) > 0;
                ref_slots[i + 1] = Some(s);
            }
        }
        if cover::enabled() {
            let scaled = ref_slots.iter().flatten().any(|s| s.upscaled_width != width || s.frame_height != height);
            cover::frame(seq, h, scaled);
        }
        // an intra frame copying blocks of itself (intrabc) or using palettes still needs nothing else
        let mut prev_cdfs: Option<Arc<Cdfs>> = None;
        let mut prev_seg: Vec<u8> = Vec::new();
        let mut prev_frame: Option<Arc<Slot>> = None;
        if h.primary_ref_frame != PRIMARY_REF_NONE {
            let s = self.slots[h.ref_frame_idx[h.primary_ref_frame as usize]].clone().ok_or("damaged stream: the primary reference frame is missing")?;
            prev_cdfs = Some(s.cdfs.clone());
            prev_frame = Some(s);
        }

        self.grids(mi_cols, mi_rows);
        let mi_stride = self.grid.0;
        // load_previous_segment_ids( )
        let seg_len = self.seg_ids.len();
        if let Some(s) = &prev_frame {
            if h.segmentation_enabled && s.mi_cols == mi_cols && s.mi_rows == mi_rows && s.seg_ids.len() == seg_len {
                prev_seg = (*s.seg_ids).clone();
            }
        }
        if prev_seg.len() != seg_len {
            prev_seg = vec![0; seg_len];
        }

        // the frame's CDFs (init_non_coeff_cdfs and init_coeff_cdfs, or load_cdfs)
        let mut cdfs = Cdfs::default();
        match &prev_cdfs {
            Some(c) => cdfs.load(c),
            None => cdfs.init_coeff(h.base_q_idx as u32),
        }

        // LosslessArray, SegQMLevel, SegIdPreSkip, LastActiveSegId
        let mut lossless = [false; 8];
        let mut qm_level = [[15u8; 8]; 3];
        let (mut seg_pre_skip, mut last_active_seg) = (false, 0u8);
        for s in 0..8 {
            let q = if h.segmentation_enabled && h.feature_enabled[s][SEG_LVL_ALT_Q] {
                (h.base_q_idx as i32 + h.feature_data[s][SEG_LVL_ALT_Q] as i32).clamp(0, 255)
            } else {
                h.base_q_idx as i32
            };
            lossless[s] = q == 0 && h.delta_q_y_dc == 0 && h.delta_q_u_ac == 0 && h.delta_q_u_dc == 0 && h.delta_q_v_ac == 0 && h.delta_q_v_dc == 0;
            if h.using_qmatrix && !lossless[s] {
                qm_level[0][s] = h.qm_y;
                qm_level[1][s] = h.qm_u;
                qm_level[2][s] = h.qm_v;
            }
            for j in 0..8 {
                if h.feature_enabled[s][j] {
                    last_active_seg = s as u8;
                    if j >= SEG_LVL_REF_FRAME {
                        seg_pre_skip = true;
                    }
                }
            }
        }

        // SkipModeFrame (7.?? skip mode params)
        let mut skip_mode_frame = [NONE; 2];
        if h.skip_mode_present {
            skip_mode_frame = skip_mode_frames(seq, h, &order_hints);
        }

        // the motion field (7.9)
        let mf = if h.use_ref_frame_mvs { mvpred::motion_field(seq, h, mi_rows, mi_cols, &order_hints, &ref_slots) } else { Vec::new() };

        let mut cur = self.picture::<P>(width, height, bd, mono);

        // loop restoration units per plane
        let num_planes = if mono { 1 } else { 3 };
        let mut lr_cols = [0usize; 3];
        let mut lr_rows = [0usize; 3];
        let mut lr_units: [Vec<LrUnit>; 3] = Default::default();
        for p in 0..num_planes {
            if h.lr_type[p] != RESTORE_NONE {
                let ss = (p > 0) as u32;
                let size = 1usize << h.lr_unit_log2[p];
                let count = |frame: usize| ((frame + (size >> 1)) / size).max(1);
                lr_rows[p] = count(round2(height as i32, ss) as usize);
                lr_cols[p] = count(round2(up_width as i32, ss) as usize);
                lr_units[p] = vec![LrUnit::default(); lr_rows[p] * lr_cols[p]];
            }
        }
        self.cdef_idx.fill(-1);
        let mut planes = [std::ptr::null_mut(); 3];
        let mut plane_len = [0; 3];
        for p in 0..3 {
            planes[p] = cur.data[p].as_mut_ptr();
            plane_len[p] = cur.data[p].len();
        }
        let g = Grids {
            mi: self.mi.as_mut_ptr(),
            mi_stride,
            tx_types: self.tx_types.as_mut_ptr(),
            lf_tx: [self.lf_tx[0].as_mut_ptr(), self.lf_tx[1].as_mut_ptr(), self.lf_tx[2].as_mut_ptr()],
            cdef_idx: self.cdef_idx.as_mut_ptr(),
            cdef_stride: mi_stride / 16,
            lr: [lr_units[0].as_mut_ptr(), lr_units[1].as_mut_ptr(), lr_units[2].as_mut_ptr()],
            lr_cols,
            lr_rows,
            planes,
            stride: cur.stride,
            plane_len,
        };
        let refs: [Option<RefView<P>>; 8] = std::array::from_fn(|i| {
            let s = ref_slots[i].as_ref()?;
            let pic = P::pic(&s.pic)?;
            let x_scale = (((s.upscaled_width as i64) << 14) + (width as i64 / 2)) / width as i64;
            let y_scale = (((s.frame_height as i64) << 14) + (height as i64 / 2)) / height as i64;
            Some(RefView { pic, width: s.upscaled_width, height: s.frame_height, x_scale: x_scale as i32, y_scale: y_scale as i32 })
        });
        let fi = FrameInfo {
            seq,
            h,
            mi_rows,
            mi_cols,
            bd,
            num_planes,
            sb128: seq.use_128x128_superblock,
            intra,
            lossless,
            qm_level,
            seg_pre_skip,
            last_active_seg,
            order_hints,
            sign_bias,
            skip_mode_frame,
            refs,
            mf: &mf,
            prev_seg: &prev_seg,
            stamp: self.stamp,
            g,
        };

        // the tiles (on up to `threads` threads: each writes only its own blocks, and reads only inside itself)
        let mut saved: Option<Cdfs> = None;
        for t in &f.tiles {
            data.get(t.offset..t.offset + t.size).ok_or("damaged stream: a tile lies outside its sample")?;
        }
        let results: Vec<std::sync::Mutex<Option<Result<Option<Cdfs>>>>> = f.tiles.iter().map(|_| std::sync::Mutex::new(None)).collect();
        let workers = self.threads.min(f.tiles.len()).max(1);
        if self.tile_scratch.len() < workers {
            self.tile_scratch.resize_with(workers, || std::sync::Mutex::new(None));
        }
        let scratch = &self.tile_scratch;
        par_for_w(self.threads, f.tiles.len(), &|w, i| {
            let t = &f.tiles[i];
            let tile_id = t.row as u32 * h.tile_cols + t.col as u32;
            let mut sc = scratch[w].lock().unwrap_or_else(|e| e.into_inner());
            let r = tile::decode_tile(&fi, &data[t.offset..t.offset + t.size], t.row as usize, t.col as usize, &cdfs, tile_id == h.context_update_tile_id, &mut sc);
            if let Ok(mut slot) = results[i].lock() {
                *slot = Some(r);
            }
        });
        for r in results {
            match r.into_inner().ok().flatten() {
                Some(Ok(Some(s))) => saved = Some(s),
                Some(Ok(None)) => {}
                Some(Err(e)) => return Err(e),
                None => return Err("a tile was not decoded".into()),
            }
        }
        if !h.disable_frame_end_update_cdf {
            if let Some(s) = saved {
                cdfs = s;
            }
        }

        // decode_frame_wrapup( ) (7.4)
        if (h.loop_filter_level[0] != 0 || h.loop_filter_level[1] != 0) && !NO_LF.load(Ordering::Relaxed) {
            lf::loop_filter(&fi, self.threads);
        }
        let cdef_on = seq.enable_cdef && !h.coded_lossless && !h.allow_intrabc && !NO_CDEF.load(Ordering::Relaxed);
        let cdef_pic = if cdef_on {
            let mut out = self.picture::<P>(width, height, bd, mono);
            cdef::cdef(&fi, &cur, &mut out, self.threads);
            Some(out)
        } else {
            None
        };
        let lr_on = h.lr_type.iter().any(|&t| t != RESTORE_NONE) && !NO_LR.load(Ordering::Relaxed);
        let (up_cur, up_cdef) = if h.use_superres {
            let c = lr::upscale(&fi, &cur, up_width);
            let d = match &cdef_pic {
                Some(p) => lr::upscale(&fi, p, up_width),
                None => lr::upscale(&fi, &cur, up_width),
            };
            (c, Some(d))
        } else {
            (cur, cdef_pic)
        };
        let lr_frame = if lr_on {
            let src = up_cdef.as_ref().unwrap_or(&up_cur);
            let mut out = self.picture::<P>(up_width, height, bd, mono);
            lr::restore(&fi, &up_cur, src, &mut out, &lr_units, self.threads);
            self.give_back(up_cur);
            if let Some(p) = up_cdef {
                self.give_back(p);
            }
            out
        } else {
            match up_cdef {
                Some(p) => {
                    self.give_back(up_cur);
                    p
                }
                None => up_cur,
            }
        };
        // the motion field motion vector storage (7.19), at the odd rows and columns
        let mvs = mvpred::store_motion_field(&fi);
        // segment ids
        if h.segmentation_enabled && !h.segmentation_update_map {
            self.seg_ids.copy_from_slice(&prev_seg);
        } else {
            for r in 0..mi_rows {
                for c in 0..mi_cols {
                    self.seg_ids[r * mi_stride + c] = self.mi[r * mi_stride + c].seg_id;
                }
            }
        }
        if !h.segmentation_enabled {
            // SegmentIds of a frame without segmentation are its blocks' segment_id: 0
            self.seg_ids.fill(0);
        }
        self.frames += 1;
        let mut lr_frame = lr_frame;
        lr_frame.width = up_width;
        lr_frame.height = height;
        let pic = Arc::new(P::wrap(lr_frame));
        self.keep(&pic);
        let mut saved_order_hints = [0u32; 8];
        saved_order_hints[1..].copy_from_slice(&order_hints[1..]);
        Ok(Slot {
            pic,
            frame_type: h.frame_type,
            order_hint: h.order_hint,
            saved_order_hints,
            mi_cols,
            mi_rows,
            upscaled_width: up_width,
            frame_width: width,
            frame_height: height,
            mvs: Arc::new(mvs),
            seg_ids: Arc::new(self.seg_ids.clone()),
            cdfs: Arc::new(cdfs),
            grain: h.film_grain.clone(),
            bit_depth: bd,
        })
    }
}

/// A new picture: planes in whole 128x128 superblocks (chroma of a monochrome stream filled with mid grey).
pub fn new_pic<P: Pixel>(width: usize, height: usize, bd: u32, mono: bool) -> Pic<P> {
    let aw = width.div_ceil(128) * 128 + 128;
    let ah = height.div_ceil(128) * 128;
    let mut p = Pic { data: Default::default(), stride: [0; 3], pad: [0; 3], alloc: [(0, 0); 3], width, height };
    for plane in 0..3 {
        let ss = (plane > 0) as usize;
        let (w, h) = (aw >> ss, ah >> ss);
        let stride = w.next_multiple_of(32);
        p.stride[plane] = stride;
        p.alloc[plane] = (w, h);
        let fill = if plane > 0 && mono { P::from_i32(1 << (bd - 1)) } else { P::default() };
        // a row of slack after the plane: the vector code reads whole registers
        p.data[plane] = vec![fill; stride * (h + 1)];
    }
    p
}

/// SkipModeFrame[ 0..1 ] (5.9.22's skip mode params, with the references' order hints).
fn skip_mode_frames(seq: &SequenceHeader, h: &FrameHeader, order_hints: &[u32; 8]) -> [i8; 2] {
    let dist = |a: u32, b: u32| crate::av1::get_relative_dist(seq, a, b);
    // (reference, its order hint)
    type Pick = Option<(usize, u32)>;
    let (mut fwd, mut bwd): (Pick, Pick) = (None, None);
    for i in 0..7 {
        let rh = order_hints[i + 1];
        if dist(rh, h.order_hint) < 0 {
            if fwd.is_none_or(|(_, fh)| dist(rh, fh) > 0) {
                fwd = Some((i, rh));
            }
        } else if dist(rh, h.order_hint) > 0 && bwd.is_none_or(|(_, bh)| dist(rh, bh) < 0) {
            bwd = Some((i, rh));
        }
    }
    let (fi, fh) = match fwd {
        Some(f) => f,
        None => return [NONE; 2],
    };
    if let Some((bi, _)) = bwd {
        return [(fi.min(bi) + 1) as i8, (fi.max(bi) + 1) as i8];
    }
    let mut second: Option<(usize, u32)> = None;
    for i in 0..7 {
        let rh = order_hints[i + 1];
        if dist(rh, fh) < 0 && second.is_none_or(|(_, sh)| dist(rh, sh) > 0) {
            second = Some((i, rh));
        }
    }
    match second {
        Some((si, _)) => [(fi.min(si) + 1) as i8, (fi.max(si) + 1) as i8],
        None => [NONE; 2],
    }
}

#[allow(dead_code)]
fn _key(h: &FrameHeader) -> bool {
    h.frame_type == KEY_FRAME
}
