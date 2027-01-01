//! VP8 decoding on the processor, written from RFC 6386 (its prose and the reference decoder printed in it): key and
//! inter frames, every token partition layout, segmentation, both loop filters with their deltas, the golden and
//! altref frames with their sign bias, probability updates and the probabilities saved for one frame, the bilinear
//! and full-sample variants (versions 1 to 3), and any picture size. Pictures are planar 4:2:0 in whole macroblocks
//! with a border the motion vectors may point into; a block reaching beyond the border is read through clamped
//! coordinates, which is what an endless border would hold.
//!
//! Each macroblock row is decoded in one pass (modes, coefficients, prediction and residue, macroblock by
//! macroblock); the loop filter follows a row behind, so intra prediction sees the samples before filtering, as the
//! format requires, and the filter never touches a row still being predicted.
//!
//! A frame is decoded in two parts: its header on the caller's thread (`Decoder::begin`, which keeps the stream's
//! state: probabilities, segmentation, loop filter settings, which picture each reference is), then its macroblocks
//! (`run`) on any thread. Rows are published as they become final (filtered, with their border), and a frame that
//! predicts from one still being decoded waits only for the rows its vectors reach, so `Pipeline` decodes several
//! frames at once on worker threads.

pub mod coder;
pub mod filter;
pub mod recon;
pub mod simd;
pub mod tables;

use coder::BoolDecoder;
use filter::Strength;
use recon::{B_PRED, DC_PRED, H_PRED, TM_PRED, V_PRED};
use std::cell::UnsafeCell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use tables::*;

pub type Result<T> = std::result::Result<T, String>;

/// Whether reelport decodes VP8 itself when nothing says otherwise (the M12 rule: our decoder is used only where it
/// measures at least as fast as VLC's; on VP8 it does on the first picture, CPU, memory, dropped frames and seeks).
/// Off: FFmpeg decodes VP8.
pub const ON_BY_DEFAULT: bool = true;

/// Why a VP8 track goes to FFmpeg while reelport's decoder is off.
pub const OFF: &str = "VP8 is decoded by FFmpeg (reelport's own VP8 decoder is turned off)";

/// Whether reelport decodes VP8 itself: ON_BY_DEFAULT, unless the test switch REELPORT_TEST_VP8 is "own" (always)
/// or "ffmpeg" (never), read when a file is opened or probed.
pub fn enabled() -> bool {
    match std::env::var("REELPORT_TEST_VP8").as_deref() {
        Ok("own") => true,
        Ok("ffmpeg") => false,
        _ => ON_BY_DEFAULT,
    }
}

static NO_FILTER: AtomicBool = AtomicBool::new(false);

/// Test switch (a control for the exactness checks): the loop filter is left out.
pub fn test_no_filter(on: bool) {
    NO_FILTER.store(on, Ordering::Relaxed);
}

/// Samples of border around the luma plane (half that around chroma).
pub const BORDER: usize = 32;
const CBORDER: usize = BORDER / 2;

const NEARESTMV: u8 = 5;
const NEARMV: u8 = 6;
const ZEROMV: u8 = 7;
const NEWMV: u8 = 8;
const SPLITMV: u8 = 9;

const KF_Y_MODE_TREE: [i8; 8] = [-(B_PRED as i8), 2, 4, 6, -(DC_PRED as i8), -(V_PRED as i8), -(H_PRED as i8), -(TM_PRED as i8)];
const Y_MODE_TREE: [i8; 8] = [-(DC_PRED as i8), 2, 4, 6, -(V_PRED as i8), -(H_PRED as i8), -(TM_PRED as i8), -(B_PRED as i8)];
const UV_MODE_TREE: [i8; 6] = [-(DC_PRED as i8), 2, -(V_PRED as i8), 4, -(H_PRED as i8), -(TM_PRED as i8)];
const B_MODE_TREE: [i8; 18] = [0, 2, -1, 4, -2, 6, 8, 12, -3, 10, -5, -6, -4, 14, -7, 16, -8, -9];
const MV_REF_TREE: [i8; 8] = [-(ZEROMV as i8), 2, -(NEARESTMV as i8), 4, -(NEARMV as i8), 6, -(NEWMV as i8), -(SPLITMV as i8)];
const SPLIT_MV_TREE: [i8; 6] = [-3, 2, -2, 4, 0, -1];
const SMALL_MV_TREE: [i8; 14] = [2, 8, 4, 6, 0, -1, -2, -3, 10, 12, -4, -5, -6, -7];
/// LEFT4X4, ABOVE4X4, ZERO4X4, NEW4X4 as 0 to 3.
const SUBMV_REF_TREE: [i8; 6] = [0, 2, -1, 4, -2, -3];

/// Coefficient bands by position, and the zigzag order (section 13).
const BAND: [usize; 17] = [0, 1, 2, 3, 6, 4, 5, 6, 6, 6, 6, 6, 6, 6, 6, 7, 0];
const ZIGZAG: [usize; 16] = [0, 1, 4, 8, 5, 2, 3, 6, 9, 12, 13, 10, 7, 11, 14, 15];

/// A decoded picture: planar 4:2:0 in whole macroblocks, with a border.
pub struct Picture {
    pub mbw: usize,
    pub mbh: usize,
    /// Size in luma samples (whole macroblocks).
    pub width: usize,
    pub height: usize,
    pub ystride: usize,
    pub cstride: usize,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
}

impl Picture {
    pub fn new(mbw: usize, mbh: usize) -> Picture {
        let (w, h) = (mbw * 16, mbh * 16);
        let ystride = (w + 2 * BORDER).next_multiple_of(32);
        let cstride = (w / 2 + 2 * CBORDER).next_multiple_of(32);
        // a row of slack after each plane: the vector code reads whole registers
        Picture {
            mbw,
            mbh,
            width: w,
            height: h,
            ystride,
            cstride,
            y: vec![0; ystride * (h + 2 * BORDER + 1)],
            u: vec![0; cstride * (h / 2 + 2 * CBORDER + 1)],
            v: vec![0; cstride * (h / 2 + 2 * CBORDER + 1)],
        }
    }

    /// Index of luma sample (x, y), picture coordinates.
    #[inline]
    pub fn yo(&self, x: usize, y: usize) -> usize {
        (y + BORDER) * self.ystride + x + BORDER
    }

    #[inline]
    pub fn co(&self, x: usize, y: usize) -> usize {
        (y + CBORDER) * self.cstride + x + CBORDER
    }

    /// The edges outside the picture as intra prediction sees them (section 12.2): 127 above the first row (and
    /// above its right end, and at the corner), 129 left of the first column.
    fn prepare_edges(&mut self) {
        fn plane(p: &mut [u8], stride: usize, border: usize, w: usize, h: usize) {
            for y in 0..h {
                p[(y + border) * stride + border - 1] = 129;
            }
            let row = (border - 1) * stride;
            p[row + border - 1..row + border + w + 4].fill(127);
        }
        plane(&mut self.y, self.ystride, BORDER, self.width, self.height);
        plane(&mut self.u, self.cstride, CBORDER, self.width / 2, self.height / 2);
        plane(&mut self.v, self.cstride, CBORDER, self.width / 2, self.height / 2);
    }

    /// The border left and right of luma rows y0..y1 (and of the chroma rows beside them; both even) from the
    /// rows' edge samples (what motion vectors pointing outside see).
    fn extend_rows(&mut self, y0: usize, y1: usize) {
        fn plane(p: &mut [u8], stride: usize, border: usize, w: usize, y0: usize, y1: usize) {
            for y in border + y0..border + y1 {
                let row = &mut p[y * stride..(y + 1) * stride];
                let (l, r) = (row[border], row[border + w - 1]);
                row[..border].fill(l);
                row[border + w..border + w + border].fill(r);
            }
        }
        plane(&mut self.y, self.ystride, BORDER, self.width, y0, y1);
        plane(&mut self.u, self.cstride, CBORDER, self.width / 2, y0 / 2, y1 / 2);
        plane(&mut self.v, self.cstride, CBORDER, self.width / 2, y0 / 2, y1 / 2);
    }

    /// The border above the picture (`top`) or below it, from its first or last row (border included).
    fn extend_edge(&mut self, top: bool) {
        fn plane(p: &mut [u8], stride: usize, border: usize, h: usize, top: bool) {
            let from = if top { border } else { border + h - 1 } * stride;
            for y in 0..border {
                let to = if top { y } else { border + h + y };
                p.copy_within(from..from + stride, to * stride);
            }
        }
        plane(&mut self.y, self.ystride, BORDER, self.height, top);
        plane(&mut self.u, self.cstride, CBORDER, self.height / 2, top);
        plane(&mut self.v, self.cstride, CBORDER, self.height / 2, top);
    }

    /// The top left `w` x `h` as planar 4:2:0 (Y, then Cb, then Cr; odd sizes round the chroma up).
    pub fn write_i420(&self, w: usize, h: usize, out: &mut Vec<u8>) {
        out.clear();
        let (w, h) = (w.min(self.width), h.min(self.height));
        for y in 0..h {
            let o = self.yo(0, y);
            out.extend_from_slice(&self.y[o..o + w]);
        }
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        for plane in [&self.u, &self.v] {
            for y in 0..ch {
                let o = self.co(0, y);
                out.extend_from_slice(&plane[o..o + cw]);
            }
        }
    }
}

/// The frame tag and, on key frames, the size (sections 9.1 and 19.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tag {
    pub key: bool,
    pub version: u8,
    pub show: bool,
    /// The first partition's size in octets.
    pub first: usize,
    /// Key frames: the size and the scaling the picture asks for when shown (2 bits each way; not applied here, as
    /// other decoders don't either).
    pub width: u16,
    pub height: u16,
    pub hscale: u8,
    pub vscale: u8,
}

pub fn tag(data: &[u8]) -> Result<Tag> {
    if data.len() < 3 {
        return Err("damaged VP8 frame: shorter than its tag".into());
    }
    let raw = data[0] as u32 | (data[1] as u32) << 8 | (data[2] as u32) << 16;
    let mut t = Tag { key: raw & 1 == 0, version: ((raw >> 1) & 7) as u8, show: (raw >> 4) & 1 == 1, first: (raw >> 5) as usize, ..Default::default() };
    if t.key {
        if data.len() < 10 {
            return Err("damaged VP8 key frame: shorter than its header".into());
        }
        if data[3..6] != [0x9d, 0x01, 0x2a] {
            return Err("damaged VP8 key frame: no start code".into());
        }
        let w = data[6] as u16 | (data[7] as u16) << 8;
        let h = data[8] as u16 | (data[9] as u16) << 8;
        (t.width, t.hscale, t.height, t.vscale) = (w & 0x3fff, (w >> 14) as u8, h & 0x3fff, (h >> 14) as u8);
        if t.width == 0 || t.height == 0 {
            return Err("damaged VP8 key frame: no picture size".into());
        }
    }
    Ok(t)
}

/// The key frame tag at the start of a frame, if it is one.
pub fn key_frame_in(data: &[u8]) -> Option<Tag> {
    tag(data).ok().filter(|t| t.key)
}

#[derive(Clone)]
struct Probs {
    coeff: [[[[u8; 11]; 3]; 8]; 4],
    mv: [[u8; 19]; 2],
    y: [u8; 4],
    uv: [u8; 3],
}

impl Default for Probs {
    fn default() -> Probs {
        Probs { coeff: DEFAULT_COEFF_PROBS, mv: DEFAULT_MV_PROBS, y: DEFAULT_Y_MODE_PROBS, uv: DEFAULT_UV_MODE_PROBS }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Segmentation {
    enabled: bool,
    update_map: bool,
    abs: bool,
    quant: [i32; 4],
    lf: [i32; 4],
    tree: [u8; 3],
}

#[derive(Clone, Copy, Debug, Default)]
struct LoopFilter {
    simple: bool,
    level: i32,
    sharpness: u32,
    deltas: bool,
    refs: [i32; 4],
    modes: [i32; 4],
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mv {
    pub x: i16,
    pub y: i16,
}

impl Mv {
    const ZERO: Mv = Mv { x: 0, y: 0 };
    #[inline]
    fn is_zero(self) -> bool {
        self == Mv::ZERO
    }
}

/// What the macroblocks after this one read of it: modes, reference, vectors per subblock.
#[derive(Clone, Copy, Debug)]
struct MbInfo {
    y_mode: u8,
    uv_mode: u8,
    ref_frame: u8,
    segment: u8,
    skip: bool,
    mv: Mv,
    mvs: [Mv; 16],
    bmodes: [u8; 16],
}

impl Default for MbInfo {
    fn default() -> MbInfo {
        MbInfo { y_mode: DC_PRED, uv_mode: DC_PRED, ref_frame: 0, segment: 0, skip: false, mv: Mv::ZERO, mvs: [Mv::ZERO; 16], bmodes: [0; 16] }
    }
}

/// The loop filter's settings for one macroblock.
#[derive(Clone, Copy, Debug, Default)]
struct LfMb {
    s: Strength,
    on: bool,
    inner: bool,
}

/// Dequantization factors of one segment: [DC, AC] for Y, Y2 and chroma.
#[derive(Clone, Copy, Debug, Default)]
struct Dequant {
    y1: [i32; 2],
    y2: [i32; 2],
    uv: [i32; 2],
}

/// Header values that hold for one frame only.
#[derive(Clone, Copy, Debug, Default)]
struct FrameState {
    key: bool,
    bilinear: bool,
    full_pixel: bool,
    skip_enabled: bool,
    prob_skip: u8,
    prob_intra: u8,
    prob_last: u8,
    prob_gf: u8,
    sign_bias: [bool; 4],
}

/// What a stream used, counted as it decodes (the stress set's coverage).
#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub key: u64,
    pub inter: u64,
    pub hidden: u64,
    pub versions: [u64; 4],
    pub partitions: [u64; 4],
    pub seg_enabled: u64,
    pub seg_map: u64,
    pub seg_data: u64,
    pub seg_abs: u64,
    pub simple_filter: u64,
    pub no_filter: u64,
    pub sharpness: u64,
    pub lf_deltas: u64,
    pub refresh_golden: u64,
    pub refresh_altref: u64,
    pub copy_golden: [u64; 3],
    pub copy_altref: [u64; 3],
    pub sign_bias_golden: u64,
    pub sign_bias_altref: u64,
    pub no_refresh_last: u64,
    pub saved_probs: u64,
    pub no_skip: u64,
    pub q_deltas: u64,
    /// Macroblocks by mode (DC, V, H, TM, B, NEAREST, NEAR, ZERO, NEW, SPLIT), by reference (intra, last, golden,
    /// altref) and split layout (16x8, 8x16, 8x8, 4x4).
    pub modes: [u64; 10],
    pub refs: [u64; 4],
    pub splits: [u64; 4],
}

/// Blocks predicted from partly outside the reference picture, and from beyond its border (test counters).
pub static OUTSIDE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static BEYOND_BORDER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The value of a progress that is complete.
const DONE: usize = usize::MAX;

/// How far a frame (or a segment map) is: other frames wait on it for what they need of it.
struct Progress {
    done: AtomicUsize,
    waiting: AtomicUsize,
    lock: Mutex<()>,
    cv: Condvar,
}

impl Progress {
    fn new(v: usize) -> Progress {
        Progress { done: AtomicUsize::new(v), waiting: AtomicUsize::new(0), lock: Mutex::new(()), cv: Condvar::new() }
    }

    #[inline]
    fn get(&self) -> usize {
        self.done.load(Ordering::Acquire)
    }

    /// Moves on to `v` and wakes those waiting (sequentially consistent with `wait_slow`'s count, so a waiter never
    /// sleeps through it).
    fn set(&self, v: usize) {
        self.done.store(v, Ordering::SeqCst);
        if self.waiting.load(Ordering::SeqCst) > 0 {
            let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            self.cv.notify_all();
        }
    }

    /// Blocks until at least `v`.
    #[inline]
    fn wait(&self, v: usize) {
        if self.get() < v {
            self.wait_slow(v);
        }
    }

    #[cold]
    fn wait_slow(&self, v: usize) {
        let mut g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        self.waiting.fetch_add(1, Ordering::SeqCst);
        while self.done.load(Ordering::SeqCst) < v {
            g = self.cv.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        self.waiting.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A picture decoded, or being decoded: later frames predict from the rows it has published.
pub struct Frame {
    pic: UnsafeCell<Picture>,
    /// Luma rows (picture coordinates, from the top) final with their border; DONE once the whole picture and its
    /// border are.
    rows: Progress,
}

// SAFETY: one thread at a time (the one decoding the frame) writes the picture; other threads read only the rows
// `rows` has published, which the writer no longer touches (its Release store, their Acquire load).
unsafe impl Sync for Frame {}
unsafe impl Send for Frame {}

impl Frame {
    fn new(mbw: usize, mbh: usize) -> Frame {
        Frame { pic: UnsafeCell::new(Picture::new(mbw, mbh)), rows: Progress::new(DONE) }
    }

    /// The picture, once decoded (waits for it).
    pub fn picture(&self) -> &Picture {
        self.rows.wait(DONE);
        // SAFETY: decoded: nothing writes it while anyone holds the frame
        unsafe { &*self.pic.get() }
    }

    pub fn done(&self) -> bool {
        self.rows.get() == DONE
    }
}

/// The segment of each macroblock as the frame that last updated it left it; later frames read it as it is filled.
struct SegMap {
    ids: Vec<AtomicU8>,
    /// Macroblock rows filled.
    rows: Progress,
}

impl SegMap {
    fn new(n: usize, rows: usize) -> SegMap {
        SegMap { ids: (0..n).map(|_| AtomicU8::new(0)).collect(), rows: Progress::new(rows) }
    }

    #[inline]
    fn set(&self, i: usize, v: u8) {
        if let Some(x) = self.ids.get(i) {
            x.store(v, Ordering::Relaxed);
        }
    }

    #[inline]
    fn get(&self, i: usize) -> u8 {
        self.ids.get(i).map_or(0, |x| x.load(Ordering::Relaxed))
    }
}

/// One frame to decode: its octets, where its header left the first partition, the state it decodes with (a copy)
/// and the pictures it predicts from and decodes into.
struct Job {
    data: Vec<u8>,
    tag: i64,
    first: (usize, usize),
    bd: coder::Saved,
    /// The token partitions (offset, length in `data`).
    parts: Vec<(usize, usize)>,
    fs: FrameState,
    show: bool,
    probs: Probs,
    seg: Segmentation,
    lf: LoopFilter,
    /// The segment map read, or (`writes_map`) the one this frame fills.
    map: Arc<SegMap>,
    writes_map: bool,
    dq: [Dequant; 4],
    strengths: [Strength; 64],
    refs: [Option<Arc<Frame>>; 3],
    target: Arc<Frame>,
    mbw: usize,
    mbh: usize,
    /// A seek: stop at the next row (the picture is not used).
    cancel: AtomicBool,
    started: AtomicBool,
}

/// What decoding a frame's macroblocks works in: the row above and the current one, and the coefficients (one per
/// thread).
struct Scratch {
    /// Token contexts of the macroblock row above (4 Y, 2 U, 2 V, Y2 per column).
    above_nz: Vec<[u8; 9]>,
    above: Vec<MbInfo>,
    cur: Vec<MbInfo>,
    lf_prev: Vec<LfMb>,
    lf_cur: Vec<LfMb>,
    coeffs: Box<[i16; 400]>,
    /// Macroblocks by mode, reference and split layout (Stats).
    modes: [u64; 10],
    refs: [u64; 4],
    splits: [u64; 4],
}

impl Scratch {
    fn new() -> Scratch {
        Scratch {
            above_nz: Vec::new(),
            above: Vec::new(),
            cur: Vec::new(),
            lf_prev: Vec::new(),
            lf_cur: Vec::new(),
            coeffs: Box::new([0; 400]),
            modes: [0; 10],
            refs: [0; 4],
            splits: [0; 4],
        }
    }

    fn prepare(&mut self, mbw: usize) {
        self.above_nz.clear();
        self.above_nz.resize(mbw, [0; 9]);
        self.above.clear();
        self.above.resize(mbw + 1, MbInfo::default());
        self.cur.clear();
        self.cur.resize(mbw + 1, MbInfo::default());
        self.lf_prev.clear();
        self.lf_prev.resize(mbw, LfMb::default());
        self.lf_cur.clear();
        self.lf_cur.resize(mbw, LfMb::default());
    }
}

/// The stream's state across frames, and (`decode`) a frame decoded on the caller's thread.
pub struct Decoder {
    pub width: usize,
    pub height: usize,
    mbw: usize,
    mbh: usize,
    probs: Probs,
    seg: Segmentation,
    lf: LoopFilter,
    map: Arc<SegMap>,
    /// Last, golden and altref.
    refs: [Option<Arc<Frame>>; 3],
    pool: Vec<Arc<Frame>>,
    scratch: Scratch,
    pub frames: u64,
    pub stats: Stats,
}

impl Default for Decoder {
    fn default() -> Decoder {
        Decoder::new()
    }
}

/// Reads the signed values of section 9.3 / 9.6 (a flag, a magnitude, a sign).
fn read_q_delta(bd: &mut BoolDecoder) -> i32 {
    bd.maybe_signed(4)
}

fn bmode_of(y_mode: u8) -> u8 {
    match y_mode {
        V_PRED => recon::B_VE_PRED,
        H_PRED => recon::B_HE_PRED,
        TM_PRED => recon::B_TM_PRED,
        _ => recon::B_DC_PRED,
    }
}

fn read_mv_component(bd: &mut BoolDecoder, p: &[u8; 19]) -> i16 {
    const BITS: usize = 9;
    let mut x: i32 = 0;
    if bd.read(p[0]) {
        for i in 0..3 {
            x += (bd.read(p[BITS + i]) as i32) << i;
        }
        for i in (4..10).rev() {
            x += (bd.read(p[BITS + i]) as i32) << i;
        }
        if x & 0xfff0 == 0 || bd.read(p[BITS + 3]) {
            x += 8;
        }
    } else {
        x = bd.tree(&SMALL_MV_TREE, &p[2..9]) as i32;
    }
    if x != 0 && bd.read(p[1]) {
        x = -x;
    }
    (x << 1) as i16
}

fn read_mv(bd: &mut BoolDecoder, p: &[[u8; 19]; 2]) -> Mv {
    let y = read_mv_component(bd, &p[0]);
    let x = read_mv_component(bd, &p[1]);
    Mv { x, y }
}

#[derive(Clone, Copy)]
struct Bounds {
    left: i32,
    right: i32,
    top: i32,
    bottom: i32,
}

fn clamp_mv(m: Mv, b: &Bounds) -> Mv {
    Mv { x: (m.x as i32).clamp(b.left, b.right.max(b.left)) as i16, y: (m.y as i32).clamp(b.top, b.bottom.max(b.top)) as i16 }
}

/// The coefficients of one block (section 13): `first` is 1 for luma blocks whose DC is in the Y2 block. Returns the
/// position after the last token read (`first` when the block is empty). The reference decoder's quirk for a zero
/// token in the last position (taken as the block's end) is kept.
#[inline]
fn read_block(bd: &mut BoolDecoder, probs: &[[[u8; 11]; 3]; 8], first: usize, ctx: usize, dq: [i32; 2], out: &mut [i16]) -> usize {
    let mut c = first;
    let mut p = &probs[BAND[c]][ctx];
    if !bd.read(p[0]) {
        return c;
    }
    loop {
        while !bd.read(p[1]) {
            if c >= 15 {
                return 15;
            }
            c += 1;
            p = &probs[BAND[c]][0];
        }
        let (v, next): (i32, usize) = if !bd.read(p[2]) {
            (1, 1)
        } else if !bd.read(p[3]) {
            (if !bd.read(p[4]) { 2 } else { 3 + bd.read(p[5]) as i32 }, 2)
        } else if !bd.read(p[6]) {
            if !bd.read(p[7]) {
                (5 + bd.read(159) as i32, 2)
            } else {
                (7 + 2 * bd.read(165) as i32 + bd.read(145) as i32, 2)
            }
        } else {
            let (base, probs): (i32, &[u8]) = if !bd.read(p[8]) {
                if !bd.read(p[9]) {
                    (11, &[173, 148, 140])
                } else {
                    (19, &[176, 155, 140, 135])
                }
            } else if !bd.read(p[10]) {
                (35, &[180, 157, 141, 134, 130])
            } else {
                (67, &[254, 254, 243, 230, 196, 177, 153, 140, 133, 130, 129])
            };
            let mut e = 0;
            for &q in probs {
                e = (e << 1) | bd.read(q) as i32;
            }
            (base + e, 2)
        };
        let v = if bd.bit() { -v } else { v };
        out[ZIGZAG[c]] = (v * dq[(c > 0) as usize]) as i16;
        if c >= 15 {
            return 16;
        }
        c += 1;
        p = &probs[BAND[c]][next];
        if !bd.read(p[0]) {
            return c;
        }
    }
}

/// Where a block's prediction comes from in a reference plane: whole-sample position (x, y) and fractions; the
/// samples needed are read from the plane when they lie within its border, else through clamped coordinates.
#[allow(clippy::too_many_arguments)]
fn predict_from(
    dst: &mut [u8],
    d: usize,
    ds: usize,
    plane: &[u8],
    origin: usize,
    stride: usize,
    pw: usize,
    ph: usize,
    border: usize,
    x: i32,
    y: i32,
    w: usize,
    h: usize,
    mx: usize,
    my: usize,
    bilinear: bool,
) {
    let b = border as i32;
    if x < 0 || y < 0 || x + w as i32 > pw as i32 || y + h as i32 > ph as i32 {
        OUTSIDE.fetch_add(1, Ordering::Relaxed);
    }
    if x - 2 >= -b && x + w as i32 + 3 <= pw as i32 + b && y - 2 >= -b && y + h as i32 + 3 <= ph as i32 + b {
        let so = (origin as isize + y as isize * stride as isize + x as isize) as usize;
        simd::predict_inter(dst, d, ds, plane, so, stride, w, h, mx, my, bilinear);
        return;
    }
    BEYOND_BORDER.fetch_add(1, Ordering::Relaxed);
    // beyond the border: the block and the filters' reach, from the nearest samples inside the picture
    let mut t = [0u8; 21 * 32];
    for r in 0..h + 5 {
        let yy = (y - 2 + r as i32).clamp(0, ph as i32 - 1) as usize;
        let row = origin + yy * stride;
        for c in 0..w + 5 {
            let xx = (x - 2 + c as i32).clamp(0, pw as i32 - 1) as usize;
            t[r * 32 + c] = plane[row + xx];
        }
    }
    simd::predict_inter(dst, d, ds, &t, 2 * 32 + 2, 32, w, h, mx, my, bilinear);
}

impl Decoder {
    pub fn new() -> Decoder {
        Decoder {
            width: 0,
            height: 0,
            mbw: 0,
            mbh: 0,
            probs: Probs::default(),
            seg: Segmentation::default(),
            lf: LoopFilter::default(),
            map: Arc::new(SegMap::new(0, DONE)),
            refs: [None, None, None],
            pool: Vec::new(),
            scratch: Scratch::new(),
            frames: 0,
            stats: Stats::default(),
        }
    }

    /// Forgets the reference frames (a seek: decoding starts again at a key frame).
    pub fn reset(&mut self) {
        self.refs = [None, None, None];
    }

    /// A frame nothing else holds (a reference, a frame being decoded, or a picture the player still has).
    fn free_frame(&mut self) -> Arc<Frame> {
        if let Some(i) = self.pool.iter().position(|p| Arc::strong_count(p) == 1) {
            return self.pool.swap_remove(i);
        }
        Arc::new(Frame::new(self.mbw, self.mbh))
    }

    /// Decodes one frame; returns its picture when the frame is shown (an altref frame is decoded but not shown).
    pub fn decode(&mut self, data: &[u8]) -> Result<Option<Arc<Frame>>> {
        let job = self.begin(data, 0)?;
        run(&job, &mut self.scratch);
        let sc = &mut self.scratch;
        for (a, b) in self.stats.modes.iter_mut().zip(std::mem::take(&mut sc.modes)) {
            *a += b;
        }
        for (a, b) in self.stats.refs.iter_mut().zip(std::mem::take(&mut sc.refs)) {
            *a += b;
        }
        for (a, b) in self.stats.splits.iter_mut().zip(std::mem::take(&mut sc.splits)) {
            *a += b;
        }
        Ok(if job.show { Some(job.target.clone()) } else { None })
    }

    /// A frame's header (sections 9 and 19.2): the stream's state moves on to after it, and the references to what
    /// they are after this frame (this frame's picture, decoded later by `run`, where it refreshes one).
    fn begin(&mut self, data: &[u8], stamp: i64) -> Result<Job> {
        let t = tag(data)?;
        if t.key {
            let (w, h) = (t.width as usize, t.height as usize);
            if (w, h) != (self.width, self.height) {
                self.width = w;
                self.height = h;
                self.mbw = w.div_ceil(16);
                self.mbh = h.div_ceil(16);
                self.refs = [None, None, None];
                self.pool.clear();
                self.map = Arc::new(SegMap::new(self.mbw * self.mbh, DONE));
            }
        } else if self.refs[0].is_none() {
            return Err("a VP8 frame that needs a key frame before it".into());
        }
        let start = if t.key { 10 } else { 3 };
        let first = data.get(start..start + t.first).ok_or("damaged VP8 frame: its first partition is cut off")?;
        let rest = &data[start + t.first..];
        let mut bd = BoolDecoder::new(first);
        let mut fs = FrameState { key: t.key, bilinear: t.version != 0, full_pixel: t.version == 3, ..Default::default() };
        if t.key {
            // colour space and clamping type: neither changes decoding (pixels are always clamped)
            bd.bit();
            bd.bit();
            self.seg = Segmentation::default();
            self.lf = LoopFilter::default();
        }
        // segmentation (section 9.3)
        self.seg.enabled = bd.bit();
        if self.seg.enabled {
            self.seg.update_map = bd.bit();
            let update_data = bd.bit();
            if update_data {
                self.stats.seg_data += 1;
                self.seg.abs = bd.bit();
                for i in 0..4 {
                    self.seg.quant[i] = bd.maybe_signed(7);
                }
                for i in 0..4 {
                    self.seg.lf[i] = bd.maybe_signed(6);
                }
            }
            if self.seg.update_map {
                for i in 0..3 {
                    self.seg.tree[i] = if bd.bit() { bd.literal(8) as u8 } else { 255 };
                }
            }
        } else {
            self.seg.update_map = false;
        }
        // loop filter (section 9.4)
        self.lf.simple = bd.bit();
        self.lf.level = bd.literal(6) as i32;
        self.lf.sharpness = bd.literal(3);
        self.lf.deltas = bd.bit();
        if self.lf.deltas && bd.bit() {
            for i in 0..4 {
                self.lf.refs[i] = bd.maybe_signed(6);
            }
            for i in 0..4 {
                self.lf.modes[i] = bd.maybe_signed(6);
            }
        }
        // token partitions (section 9.5)
        let parts = 1usize << bd.literal(2);
        let sizes_len = 3 * (parts - 1);
        let sizes = rest.get(..sizes_len).ok_or("damaged VP8 frame: its partition sizes are cut off")?;
        let mut at = start + t.first + sizes_len;
        let mut partitions: Vec<(usize, usize)> = Vec::with_capacity(parts);
        for i in 0..parts {
            let left = data.len() - at;
            let n = if i + 1 < parts { sizes[3 * i] as usize | (sizes[3 * i + 1] as usize) << 8 | (sizes[3 * i + 2] as usize) << 16 } else { left };
            // a size past the end is cut to what is there: a damaged frame decodes to something
            let n = n.min(left);
            partitions.push((at, n));
            at += n;
        }
        // quantizer indices (section 9.6)
        let q = bd.literal(7) as i32;
        let (y1dc, y2dc, y2ac, uvdc, uvac) = (read_q_delta(&mut bd), read_q_delta(&mut bd), read_q_delta(&mut bd), read_q_delta(&mut bd), read_q_delta(&mut bd));
        // reference updates (sections 9.7, 9.8)
        let (mut refresh_gf, mut refresh_arf, mut copy_gf, mut copy_arf) = (true, true, 0, 0);
        if !t.key {
            refresh_gf = bd.bit();
            refresh_arf = bd.bit();
            if !refresh_gf {
                copy_gf = bd.literal(2);
            }
            if !refresh_arf {
                copy_arf = bd.literal(2);
            }
            fs.sign_bias[2] = bd.bit();
            fs.sign_bias[3] = bd.bit();
        }
        let refresh_entropy = bd.bit();
        let refresh_last = if t.key { true } else { bd.bit() };
        if t.key {
            self.probs = Probs::default();
        }
        let saved = if refresh_entropy { None } else { Some(self.probs.clone()) };
        // coefficient probability updates (section 13.4)
        for i in 0..4 {
            for j in 0..8 {
                for k in 0..3 {
                    for l in 0..11 {
                        if bd.read(COEFF_UPDATE_PROBS[i][j][k][l]) {
                            self.probs.coeff[i][j][k][l] = bd.literal(8) as u8;
                        }
                    }
                }
            }
        }
        fs.skip_enabled = bd.bit();
        if fs.skip_enabled {
            fs.prob_skip = bd.literal(8) as u8;
        }
        if !t.key {
            fs.prob_intra = bd.literal(8) as u8;
            fs.prob_last = bd.literal(8) as u8;
            fs.prob_gf = bd.literal(8) as u8;
            if bd.bit() {
                for i in 0..4 {
                    self.probs.y[i] = bd.literal(8) as u8;
                }
            }
            if bd.bit() {
                for i in 0..3 {
                    self.probs.uv[i] = bd.literal(8) as u8;
                }
            }
            for i in 0..2 {
                for j in 0..19 {
                    if bd.read(MV_UPDATE_PROBS[i][j]) {
                        let x = bd.literal(7) as u8;
                        self.probs.mv[i][j] = if x != 0 { x << 1 } else { 1 };
                    }
                }
            }
        }

        {
            let st = &mut self.stats;
            if t.key {
                st.key += 1;
            } else {
                st.inter += 1;
            }
            st.hidden += !t.show as u64;
            st.versions[(t.version as usize).min(3)] += 1;
            st.partitions[parts.trailing_zeros() as usize & 3] += 1;
            st.seg_enabled += self.seg.enabled as u64;
            st.seg_map += self.seg.update_map as u64;
            st.seg_abs += (self.seg.enabled && self.seg.abs) as u64;
            st.simple_filter += self.lf.simple as u64;
            st.no_filter += (self.lf.level == 0) as u64;
            st.sharpness += (self.lf.sharpness != 0) as u64;
            st.lf_deltas += self.lf.deltas as u64;
            st.refresh_golden += (!t.key && refresh_gf) as u64;
            st.refresh_altref += (!t.key && refresh_arf) as u64;
            st.copy_golden[(copy_gf as usize).min(2)] += 1;
            st.copy_altref[(copy_arf as usize).min(2)] += 1;
            st.sign_bias_golden += fs.sign_bias[2] as u64;
            st.sign_bias_altref += fs.sign_bias[3] as u64;
            st.no_refresh_last += !refresh_last as u64;
            st.saved_probs += saved.is_some() as u64;
            st.no_skip += !fs.skip_enabled as u64;
            st.q_deltas += [y1dc, y2dc, y2ac, uvdc, uvac].iter().any(|&d| d != 0) as u64;
        }
        // per segment: dequantization factors and loop filter strengths
        let mut dq = [Dequant::default(); 4];
        let nseg = if self.seg.enabled { 4 } else { 1 };
        for (i, d) in dq.iter_mut().enumerate().take(nseg) {
            let mut qi = q;
            if self.seg.enabled {
                qi = if self.seg.abs { self.seg.quant[i] } else { qi + self.seg.quant[i] };
            }
            let qi = qi.clamp(0, 127);
            let dc = |delta: i32| DC_Q[(qi + delta).clamp(0, 127) as usize] as i32;
            let ac = |delta: i32| AC_Q[(qi + delta).clamp(0, 127) as usize] as i32;
            d.y1 = [dc(y1dc), ac(0)];
            d.y2 = [dc(y2dc) * 2, (ac(y2ac) * 155 / 100).max(8)];
            d.uv = [dc(uvdc).min(132), ac(uvac)];
        }
        if NO_FILTER.load(Ordering::Relaxed) {
            self.lf.level = 0;
        }
        let mut strengths = [Strength::default(); 64];
        for (level, s) in strengths.iter_mut().enumerate() {
            *s = Strength::new(level as i32, self.lf.sharpness, t.key);
        }

        let mut target = self.free_frame();
        {
            let f = Arc::get_mut(&mut target).ok_or("a picture buffer is still in use")?;
            f.rows = Progress::new(0);
            f.pic.get_mut().prepare_edges();
        }
        // the segment map: this frame fills a new one (an update, or a key frame's zeros), or reads the last
        let writes_map = self.seg.update_map || t.key;
        if writes_map {
            self.map = Arc::new(SegMap::new(self.mbw * self.mbh, 0));
        }
        let probs = self.probs.clone();
        if let Some(s) = saved {
            self.probs = s;
        }
        let refs = self.refs.clone();
        // reference updates: the copies first (altref from the old last or golden, then golden from the old last or
        // the altref as just set), then the refreshes with this frame
        if copy_arf == 1 {
            self.refs[2] = self.refs[0].clone();
        } else if copy_arf == 2 {
            self.refs[2] = self.refs[1].clone();
        }
        if copy_gf == 1 {
            self.refs[1] = self.refs[0].clone();
        } else if copy_gf == 2 {
            self.refs[1] = self.refs[2].clone();
        }
        if refresh_gf {
            self.refs[1] = Some(target.clone());
        }
        if refresh_arf {
            self.refs[2] = Some(target.clone());
        }
        if refresh_last {
            self.refs[0] = Some(target.clone());
        }
        self.pool.push(target.clone());
        self.frames += 1;
        let first = (start, t.first);
        Ok(Job {
            bd: bd.save(),
            data: data.to_vec(),
            tag: stamp,
            first,
            parts: partitions,
            fs,
            show: t.show,
            probs,
            seg: self.seg,
            lf: self.lf,
            map: self.map.clone(),
            writes_map,
            dq,
            strengths,
            refs,
            target,
            mbw: self.mbw,
            mbh: self.mbh,
            cancel: AtomicBool::new(false),
            started: AtomicBool::new(false),
        })
    }
}

/// Waits until the reference macroblock `m` predicts from has published the rows its vectors reach (with the
/// filters' reach and some slack, so a frame close behind sleeps a while rather than at every row).
#[inline]
fn wait_for_reference(job: &Job, m: &MbInfo, row: usize) {
    let Some(f) = job.refs[(m.ref_frame as usize - 1).min(2)].as_deref().or(job.refs[0].as_deref()) else { return };
    if f.done() {
        return;
    }
    let down = m.mvs.iter().map(|v| v.y as i32).max().unwrap_or(0).max(m.mv.y as i32).max(0) as usize >> 3;
    let need = (row + 1) * 16 + down + 48;
    f.rows.wait(if need >= job.mbh * 16 { DONE } else { need });
}

/// Rows y0..y1 of the picture are final: their border is filled (the top border with the first rows) and they are
/// published. Returns y1.
fn publish(job: &Job, p: &mut Picture, y0: usize, y1: usize) -> usize {
    if y1 <= y0 {
        return y0;
    }
    p.extend_rows(y0, y1);
    if y0 == 0 {
        p.extend_edge(true);
    }
    job.target.rows.set(y1);
    y1
}

/// Decodes a frame's macroblocks into its picture: rows in order, the loop filter a row behind, each row published
/// once nothing changes it any more (filtered by the row below too, its border filled).
fn run(job: &Job, s: &mut Scratch) {
    let (mbw, mbh) = (job.mbw, job.mbh);
    // SAFETY: this thread alone writes the target until it is published done (Frame's protocol)
    let p = unsafe { &mut *job.target.pic.get() };
    // SAFETY: the references are read only in rows they have published (wait_for_reference)
    let refs: [Option<&Picture>; 3] = std::array::from_fn(|i| job.refs[i].as_deref().map(|f| unsafe { &*f.pic.get() }));
    let mut bd = BoolDecoder::restore(&job.data[job.first.0..job.first.0 + job.first.1], job.bd);
    let mut parts: Vec<BoolDecoder> = job.parts.iter().map(|&(o, n)| BoolDecoder::new(&job.data[o..o + n])).collect();
    s.prepare(mbw);
    let mut published = 0;
    let mut cancelled = false;
    for row in 0..mbh {
        if job.cancel.load(Ordering::Relaxed) {
            cancelled = true;
            break;
        }
        if !job.writes_map && job.seg.enabled {
            job.map.rows.wait(row + 1);
        }
        let n = parts.len();
        let part = &mut parts[row % n];
        let mut left_nz = [0u8; 9];
        s.cur[0] = MbInfo::default();
        for col in 0..mbw {
            let m = s.read_modes(job, &mut bd, row, col);
            s.cur[col + 1] = m;
            let (blocks, any) = s.read_tokens(job, part, &m, col, &mut left_nz);
            if m.ref_frame != 0 {
                wait_for_reference(job, &m, row);
            }
            s.reconstruct(p, &m, row, col, blocks, &refs, &job.fs);
            // loop filter settings (section 15.4: deltas by reference and mode, then the strength)
            let (lf, seg) = (&job.lf, &job.seg);
            let mut level = lf.level;
            if seg.enabled {
                let v = seg.lf[m.segment as usize & 3];
                level = if seg.abs { v } else { level + v };
            }
            level = level.clamp(0, 63);
            if lf.deltas {
                level += lf.refs[m.ref_frame as usize & 3];
                level += match (m.ref_frame, m.y_mode) {
                    (0, B_PRED) => lf.modes[0],
                    (0, _) => 0,
                    (_, ZEROMV) => lf.modes[1],
                    (_, SPLITMV) => lf.modes[3],
                    _ => lf.modes[2],
                };
                level = level.clamp(0, 63);
            }
            s.modes[m.y_mode as usize % 10] += 1;
            s.refs[m.ref_frame as usize & 3] += 1;
            let inner = any || m.y_mode == B_PRED || m.y_mode == SPLITMV;
            s.lf_cur[col] = LfMb { s: job.strengths[level as usize], on: level > 0, inner };
        }
        if job.writes_map {
            job.map.rows.set(row + 1);
        }
        // the four samples right of the row's last one, for the next row's last subblocks (section 12.3)
        let o = p.yo(p.width - 1, row * 16 + 15);
        let v = p.y[o];
        p.y[o + 1..o + 5].fill(v);
        if row > 0 && job.lf.level > 0 {
            s.filter_row(p, row - 1, true, job.lf.simple);
        }
        std::mem::swap(&mut s.above, &mut s.cur);
        std::mem::swap(&mut s.lf_prev, &mut s.lf_cur);
        // the row before last is final now (the last filter changed its bottom rows)
        if row >= 1 {
            published = publish(job, p, published, 16 * (row - 1));
        }
    }
    if !cancelled {
        if job.lf.level > 0 {
            s.filter_row(p, mbh - 1, true, job.lf.simple);
        }
        publish(job, p, published, mbh * 16);
        p.extend_edge(false);
    }
    if job.writes_map {
        job.map.rows.set(DONE);
    }
    job.target.rows.set(DONE);
}

/// What the worker threads share: the frames waiting to be decoded, in order.
struct Queue {
    jobs: Mutex<(VecDeque<Arc<Job>>, bool)>,
    cv: Condvar,
}

/// VP8 decoded with frames on worker threads, several at once (each waits for the rows of its references it needs);
/// pictures come out in the order the frames went in.
pub struct Pipeline {
    dec: Decoder,
    queue: Arc<Queue>,
    workers: Vec<std::thread::JoinHandle<()>>,
    inflight: VecDeque<Arc<Job>>,
}

impl Pipeline {
    /// `threads` workers (0 or 1: each frame decoded on the caller's thread as it goes in).
    pub fn new(threads: usize) -> Pipeline {
        let queue = Arc::new(Queue { jobs: Mutex::new((VecDeque::new(), false)), cv: Condvar::new() });
        let mut workers = Vec::new();
        if threads > 1 {
            for _ in 0..threads {
                let q = queue.clone();
                match std::thread::Builder::new().name("reelport-vp8".into()).spawn(move || worker(&q)) {
                    Ok(h) => workers.push(h),
                    Err(_) => break,
                }
            }
        }
        Pipeline { dec: Decoder::new(), queue, workers, inflight: VecDeque::new() }
    }

    pub fn threads(&self) -> usize {
        self.workers.len().max(1)
    }

    /// The picture size (of the last key frame's header).
    pub fn size(&self) -> (usize, usize) {
        (self.dec.width, self.dec.height)
    }

    /// Frames gone in and not taken out yet.
    pub fn pending(&self) -> usize {
        self.inflight.len()
    }

    /// Starts decoding a frame (its header is read here: an error is a damaged or unsupported header). `here`: when
    /// no frame is in flight, it is decoded on the caller's thread before this returns (a player keeping up decodes
    /// one frame at a time, without handing it over; the workers are for catching up).
    pub fn submit(&mut self, data: &[u8], tag: i64, here: bool) -> Result<()> {
        let job = Arc::new(self.dec.begin(data, tag)?);
        if self.workers.is_empty() || (here && self.inflight.is_empty()) {
            job.started.store(true, Ordering::Relaxed);
            run(&job, &mut self.dec.scratch);
        } else {
            let mut q = self.queue.jobs.lock().unwrap_or_else(|e| e.into_inner());
            q.0.push_back(job.clone());
            drop(q);
            self.queue.cv.notify_one();
        }
        self.inflight.push_back(job);
        Ok(())
    }

    /// The oldest frame gone in once it is decoded (`wait`: blocks for it; else None while it is not done): its
    /// picture (None: a frame not shown) and tag.
    pub fn take(&mut self, wait: bool) -> Option<(Option<Arc<Frame>>, i64)> {
        let job = self.inflight.front()?;
        if !wait && !job.target.done() {
            return None;
        }
        job.target.rows.wait(DONE);
        let job = self.inflight.pop_front()?;
        Some((job.show.then(|| job.target.clone()), job.tag))
    }

    /// Drops every frame not taken out (those being decoded stop at their next row) and forgets the references (a
    /// seek: decoding starts again at a key frame).
    pub fn reset(&mut self) {
        for j in &self.inflight {
            j.cancel.store(true, Ordering::Relaxed);
        }
        {
            let mut q = self.queue.jobs.lock().unwrap_or_else(|e| e.into_inner());
            // never started: nothing will publish them, so they are marked done here (nothing waits on them then)
            for j in q.0.drain(..) {
                if j.writes_map {
                    j.map.rows.set(DONE);
                }
                j.target.rows.set(DONE);
            }
        }
        for j in self.inflight.drain(..) {
            j.target.rows.wait(DONE);
        }
        self.dec.reset();
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.reset();
        self.queue.jobs.lock().unwrap_or_else(|e| e.into_inner()).1 = true;
        self.queue.cv.notify_all();
        for h in self.workers.drain(..) {
            let _ = h.join();
        }
    }
}

fn worker(q: &Queue) {
    let mut scratch = Scratch::new();
    loop {
        let job = {
            let mut g = q.jobs.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if g.1 {
                    return;
                }
                if let Some(j) = g.0.pop_front() {
                    j.started.store(true, Ordering::Relaxed);
                    break j;
                }
                g = q.cv.wait(g).unwrap_or_else(|e| e.into_inner());
            }
        };
        run(&job, &mut scratch);
    }
}

impl Scratch {
    /// The modes and motion vectors of one macroblock (sections 10, 11, 16, 17).
    fn read_modes(&mut self, job: &Job, bd: &mut BoolDecoder, row: usize, col: usize) -> MbInfo {
        let fs = &job.fs;
        let mut m = MbInfo::default();
        let i = row * job.mbw + col;
        let seg = if job.seg.update_map {
            let t = job.seg.tree;
            let s = if bd.read(t[0]) { 2 + bd.read(t[2]) as u8 } else { bd.read(t[1]) as u8 };
            job.map.set(i, s);
            s
        } else if fs.key {
            job.map.set(i, 0);
            0
        } else if job.seg.enabled {
            job.map.get(i)
        } else {
            0
        };
        m.segment = if job.seg.enabled { seg } else { 0 };
        m.skip = fs.skip_enabled && bd.read(fs.prob_skip);
        let above = self.above[col + 1];
        let left = self.cur[col];
        if fs.key {
            m.y_mode = bd.tree(&KF_Y_MODE_TREE, &KF_Y_MODE_PROBS);
            if m.y_mode == B_PRED {
                for b in 0..16 {
                    let a = if b < 4 { above.bmodes[b + 12] } else { m.bmodes[b - 4] } as usize;
                    let l = if b & 3 == 0 { left.bmodes[b + 3] } else { m.bmodes[b - 1] } as usize;
                    m.bmodes[b] = bd.tree(&B_MODE_TREE, &KF_B_MODE_PROBS[a.min(9)][l.min(9)]);
                }
            } else {
                m.bmodes = [bmode_of(m.y_mode); 16];
            }
            m.uv_mode = bd.tree(&UV_MODE_TREE, &KF_UV_MODE_PROBS);
            return m;
        }
        if !bd.read(fs.prob_intra) {
            m.y_mode = bd.tree(&Y_MODE_TREE, &job.probs.y);
            if m.y_mode == B_PRED {
                for b in 0..16 {
                    m.bmodes[b] = bd.tree(&B_MODE_TREE, &B_MODE_PROBS);
                }
            } else {
                m.bmodes = [bmode_of(m.y_mode); 16];
            }
            m.uv_mode = bd.tree(&UV_MODE_TREE, &job.probs.uv);
            return m;
        }
        m.ref_frame = if bd.read(fs.prob_last) { 2 + bd.read(fs.prob_gf) as u8 } else { 1 };
        // near and nearest vectors from above, left and above left (section 16.3)
        let above_left = self.above[col];
        let mut near = [Mv::ZERO; 4];
        let mut cnt = [0u8; 4];
        let mut idx = 0;
        let bias = |n: &MbInfo| -> Mv {
            if fs.sign_bias[n.ref_frame as usize & 3] != fs.sign_bias[m.ref_frame as usize & 3] {
                Mv { x: n.mv.x.wrapping_neg(), y: n.mv.y.wrapping_neg() }
            } else {
                n.mv
            }
        };
        if above.ref_frame != 0 {
            if !above.mv.is_zero() {
                idx += 1;
                near[idx] = bias(&above);
            }
            cnt[idx] += 2;
        }
        for (n, weight) in [(&left, 2u8), (&above_left, 1u8)] {
            if n.ref_frame != 0 {
                if !n.mv.is_zero() {
                    let v = bias(n);
                    if v != near[idx] {
                        idx += 1;
                        near[idx] = v;
                    }
                    cnt[idx] += weight;
                } else {
                    cnt[0] += weight;
                }
            }
        }
        if cnt[3] != 0 && near[idx] == near[1] {
            cnt[1] += 1;
        }
        cnt[3] = (above.y_mode == SPLITMV) as u8 * 2 + (left.y_mode == SPLITMV) as u8 * 2 + (above_left.y_mode == SPLITMV) as u8;
        if cnt[2] > cnt[1] {
            cnt.swap(1, 2);
            near.swap(1, 2);
        }
        if cnt[1] >= cnt[0] {
            near[0] = near[1];
        }
        let probs: [u8; 4] = std::array::from_fn(|k| MV_COUNTS_TO_PROBS[(cnt[k] as usize).min(5)][k]);
        m.y_mode = bd.tree(&MV_REF_TREE, &probs);
        m.uv_mode = m.y_mode;
        let bounds = Bounds {
            left: -(((col + 1) << 7) as i32),
            right: ((job.mbw - col) << 7) as i32,
            top: -(((row + 1) << 7) as i32),
            bottom: ((job.mbh - row) << 7) as i32,
        };
        match m.y_mode {
            NEARESTMV => m.mv = clamp_mv(near[1], &bounds),
            NEARMV => m.mv = clamp_mv(near[2], &bounds),
            ZEROMV => m.mv = Mv::ZERO,
            NEWMV => {
                let best = clamp_mv(near[0], &bounds);
                let d = read_mv(bd, &job.probs.mv);
                m.mv = Mv { x: d.x.wrapping_add(best.x), y: d.y.wrapping_add(best.y) };
            }
            _ => {
                // SPLITMV (section 16.4)
                let best = clamp_mv(near[0], &bounds);
                let id = bd.tree(&SPLIT_MV_TREE, &SPLIT_MV_PROBS) as usize & 3;
                self.splits[id] += 1;
                let layout = &MV_PARTITIONS[id];
                let parts = [2, 2, 4, 16][id];
                for j in 0..parts {
                    let k = layout.iter().position(|&x| x as usize == j).unwrap_or(0);
                    let l = if k & 3 == 0 { left.mvs[k + 3] } else { m.mvs[k - 1] };
                    let a = if k < 4 { above.mvs[k + 12] } else { m.mvs[k - 4] };
                    let ctx = if l == a {
                        if l.is_zero() {
                            4
                        } else {
                            3
                        }
                    } else if a.is_zero() {
                        2
                    } else if l.is_zero() {
                        1
                    } else {
                        0
                    };
                    let v = match bd.tree(&SUBMV_REF_TREE, &SUBMV_REF_PROBS[ctx]) {
                        0 => l,
                        1 => a,
                        2 => Mv::ZERO,
                        _ => {
                            let d = read_mv(bd, &job.probs.mv);
                            Mv { x: d.x.wrapping_add(best.x), y: d.y.wrapping_add(best.y) }
                        }
                    };
                    for (kk, &x) in layout.iter().enumerate().skip(k) {
                        if x as usize == j {
                            m.mvs[kk] = v;
                        }
                    }
                }
                m.mv = m.mvs[15];
                return m;
            }
        }
        m.mvs = [m.mv; 16];
        m
    }

    /// The coefficients of one macroblock into `self.coeffs` (dequantized). Returns per block (0 to 15 Y, 16 to 23
    /// U and V, 24 Y2) the position after its last token, and whether any block had a token.
    fn read_tokens(&mut self, job: &Job, bd: &mut BoolDecoder, m: &MbInfo, col: usize, left: &mut [u8; 9]) -> ([u8; 25], bool) {
        let mut eob = [0u8; 25];
        let has_y2 = m.y_mode != B_PRED && m.y_mode != SPLITMV;
        let above = &mut self.above_nz[col];
        if m.skip {
            above[..8].fill(0);
            left[..8].fill(0);
            if has_y2 {
                above[8] = 0;
                left[8] = 0;
            }
            return (eob, false);
        }
        let d = job.dq[m.segment as usize & 3];
        let probs = &job.probs.coeff;
        let c = &mut self.coeffs;
        let mut any = false;
        let (first, ytype) = if has_y2 {
            let ctx = (above[8] + left[8]) as usize;
            let n = read_block(bd, &probs[1], 0, ctx, d.y2, &mut c[384..400]);
            let nz = (n > 0) as u8;
            above[8] = nz;
            left[8] = nz;
            eob[24] = n as u8;
            any |= n > 0;
            (1, 0)
        } else {
            (0, 3)
        };
        for b in 0..16 {
            let ctx = (above[b & 3] + left[b >> 2]) as usize;
            let n = read_block(bd, &probs[ytype], first, ctx, d.y1, &mut c[b * 16..b * 16 + 16]);
            let nz = (n > first) as u8;
            above[b & 3] = nz;
            left[b >> 2] = nz;
            eob[b] = n as u8;
            any |= n > first;
        }
        for b in 16..24 {
            let (ai, li) = if b < 20 { (4 + (b & 1), 4 + ((b - 16) >> 1)) } else { (6 + (b & 1), 6 + ((b - 20) >> 1)) };
            let ctx = (above[ai] + left[li]) as usize;
            let n = read_block(bd, &probs[2], 0, ctx, d.uv, &mut c[b * 16..b * 16 + 16]);
            let nz = (n > 0) as u8;
            above[ai] = nz;
            left[li] = nz;
            eob[b] = n as u8;
            any |= n > 0;
        }
        (eob, any)
    }

    /// Adds block `b`'s residue to the prediction at `o` and clears its coefficients for the next macroblock.
    #[inline]
    fn residue(coeffs: &mut [i16; 400], b: usize, eob: u8, plane: &mut [u8], o: usize, s: usize) {
        let c: &mut [i16; 16] = (&mut coeffs[b * 16..b * 16 + 16]).try_into().unwrap();
        if eob > 1 {
            simd::idct_add(plane, o, s, c);
            *c = [0; 16];
        } else if c[0] != 0 {
            simd::dc_add(plane, o, s, c[0]);
            c[0] = 0;
        }
    }

    /// The residue of blocks `b` and `b + 1`, side by side with `b` at `o` (both through the inverse DCT when either
    /// has more than a DC: a DC alone comes out of it as dc_add makes it).
    #[inline]
    fn residue2(coeffs: &mut [i16; 400], b: usize, ea: u8, eb: u8, plane: &mut [u8], o: usize, s: usize) {
        let (head, tail) = coeffs.split_at_mut(b * 16 + 16);
        let ca: &mut [i16; 16] = (&mut head[b * 16..]).try_into().unwrap();
        let cb: &mut [i16; 16] = (&mut tail[..16]).try_into().unwrap();
        if ea > 1 || eb > 1 {
            simd::idct_add2(plane, o, s, ca, cb);
            *ca = [0; 16];
            *cb = [0; 16];
        } else if ca[0] != 0 || cb[0] != 0 {
            simd::dc_add2(plane, o, s, ca[0], cb[0]);
            ca[0] = 0;
            cb[0] = 0;
        }
    }

    /// Prediction and residue of one macroblock (sections 12, 14, 18).
    #[allow(clippy::too_many_arguments)]
    fn reconstruct(&mut self, p: &mut Picture, m: &MbInfo, row: usize, col: usize, mut eob: [u8; 25], refs: &[Option<&Picture>; 3], fs: &FrameState) {
        let (ys, cs) = (p.ystride, p.cstride);
        let yo = p.yo(col * 16, row * 16);
        let uo = p.co(col * 8, row * 8);
        let has_y2 = m.y_mode != B_PRED && m.y_mode != SPLITMV;
        if has_y2 && eob[24] > 0 {
            // the second-order block gives each luma block its DC
            let y2: &mut [i16; 16] = (&mut self.coeffs[384..400]).try_into().unwrap();
            let dcs = if eob[24] > 1 { recon::iwht(y2) } else { [((y2[0] as i32 + 3) >> 3) as i16; 16] };
            *y2 = [0; 16];
            for (b, &dc) in dcs.iter().enumerate() {
                self.coeffs[b * 16] = dc;
                // a DC alone keeps the cheap path; with AC the whole transform runs anyway
                if eob[b] <= 1 {
                    eob[b] = (dc != 0) as u8;
                }
            }
        }
        if m.ref_frame == 0 {
            if m.y_mode == B_PRED {
                // the four samples above right of the macroblock serve the right column's subblocks (section 12.3)
                let ar = yo - ys + 16;
                let v: [u8; 4] = p.y[ar..ar + 4].try_into().unwrap();
                for r in [3, 7, 11] {
                    p.y[yo + r * ys + 16..yo + r * ys + 20].copy_from_slice(&v);
                }
                for b in 0..16 {
                    let o = yo + (b >> 2) * 4 * ys + (b & 3) * 4;
                    recon::predict_sub(&mut p.y, o, ys, m.bmodes[b]);
                    Self::residue(&mut self.coeffs, b, eob[b], &mut p.y, o, ys);
                }
            } else {
                simd::predict_block(&mut p.y, yo, ys, 16, m.y_mode, row > 0, col > 0);
                for b in (0..16).step_by(2) {
                    Self::residue2(&mut self.coeffs, b, eob[b], eob[b + 1], &mut p.y, yo + (b >> 2) * 4 * ys + (b & 3) * 4, ys);
                }
            }
            simd::predict_block(&mut p.u, uo, cs, 8, m.uv_mode, row > 0, col > 0);
            simd::predict_block(&mut p.v, uo, cs, 8, m.uv_mode, row > 0, col > 0);
        } else {
            let Some(r) = refs[(m.ref_frame as usize - 1).min(2)].or(refs[0]) else { return };
            let (pw, ph) = (r.width, r.height);
            let (x0, y0) = ((col * 16) as i32, (row * 16) as i32);
            let ry = r.yo(0, 0);
            if m.y_mode != SPLITMV {
                let mv = m.mv;
                predict_from(&mut p.y, yo, ys, &r.y, ry, r.ystride, pw, ph, BORDER, x0 + (mv.x as i32 >> 3), y0 + (mv.y as i32 >> 3), 16, 16, (mv.x & 7) as usize, (mv.y & 7) as usize, fs.bilinear);
            } else {
                for q in 0..4 {
                    // an 8x8 quarter with one vector in all four subblocks is predicted at once
                    let b0 = (q >> 1) * 8 + (q & 1) * 2;
                    let same = m.mvs[b0] == m.mvs[b0 + 1] && m.mvs[b0] == m.mvs[b0 + 4] && m.mvs[b0] == m.mvs[b0 + 5];
                    let blocks: &[usize] = if same { &[0] } else { &[0, 1, 4, 5] };
                    let size = if same { 8 } else { 4 };
                    for &k in blocks {
                        let b = b0 + k;
                        let mv = m.mvs[b];
                        let (bx, by) = ((b & 3) * 4, (b >> 2) * 4);
                        predict_from(
                            &mut p.y,
                            yo + by * ys + bx,
                            ys,
                            &r.y,
                            ry,
                            r.ystride,
                            pw,
                            ph,
                            BORDER,
                            x0 + bx as i32 + (mv.x as i32 >> 3),
                            y0 + by as i32 + (mv.y as i32 >> 3),
                            size,
                            size,
                            (mv.x & 7) as usize,
                            (mv.y & 7) as usize,
                            fs.bilinear,
                        );
                    }
                }
            }
            // chroma vectors (section 17.4): the luma vector in eighth chroma samples, or each quarter's average
            let mut cmv = [Mv::ZERO; 4];
            if m.y_mode != SPLITMV {
                let f = |v: i16| -> i16 {
                    let v = v as i32;
                    let r = if v < 0 { (v - 1) / 2 } else { (v + 1) / 2 };
                    r as i16
                };
                let mut v = Mv { x: f(m.mv.x), y: f(m.mv.y) };
                if fs.full_pixel {
                    v = Mv { x: v.x & !7, y: v.y & !7 };
                }
                cmv = [v; 4];
            } else {
                for (q, c) in cmv.iter_mut().enumerate() {
                    let b = (q >> 1) * 8 + (q & 1) * 2;
                    let avg = |get: &dyn Fn(Mv) -> i16| -> i16 {
                        let t: i32 = [b, b + 1, b + 4, b + 5].iter().map(|&k| get(m.mvs[k]) as i32).sum();
                        let t = if t < 0 { t - 4 } else { t + 4 };
                        (t / 8) as i16
                    };
                    let mut v = Mv { x: avg(&|v| v.x), y: avg(&|v| v.y) };
                    if fs.full_pixel {
                        v = Mv { x: v.x & !7, y: v.y & !7 };
                    }
                    *c = v;
                }
            }
            let rc = r.co(0, 0);
            let (cx0, cy0) = ((col * 8) as i32, (row * 8) as i32);
            let same = cmv.iter().all(|&v| v == cmv[0]);
            for (plane, src) in [(&mut p.u, &r.u), (&mut p.v, &r.v)] {
                if same {
                    let v = cmv[0];
                    predict_from(plane, uo, cs, src, rc, r.cstride, pw / 2, ph / 2, CBORDER, cx0 + (v.x as i32 >> 3), cy0 + (v.y as i32 >> 3), 8, 8, (v.x & 7) as usize, (v.y & 7) as usize, fs.bilinear);
                } else {
                    for (q, &v) in cmv.iter().enumerate() {
                        let (bx, by) = ((q & 1) * 4, (q >> 1) * 4);
                        predict_from(
                            plane,
                            uo + by * cs + bx,
                            cs,
                            src,
                            rc,
                            r.cstride,
                            pw / 2,
                            ph / 2,
                            CBORDER,
                            cx0 + bx as i32 + (v.x as i32 >> 3),
                            cy0 + by as i32 + (v.y as i32 >> 3),
                            4,
                            4,
                            (v.x & 7) as usize,
                            (v.y & 7) as usize,
                            fs.bilinear,
                        );
                    }
                }
            }
            for b in (0..16).step_by(2) {
                Self::residue2(&mut self.coeffs, b, eob[b], eob[b + 1], &mut p.y, yo + (b >> 2) * 4 * ys + (b & 3) * 4, ys);
            }
        }
        for b in (16..24).step_by(2) {
            let q = (b - 16) & 3;
            let o = uo + (q >> 1) * 4 * cs;
            let plane = if b < 20 { &mut p.u } else { &mut p.v };
            Self::residue2(&mut self.coeffs, b, eob[b], eob[b + 1], plane, o, cs);
        }
    }

    /// The loop filter over macroblock row `row` (section 15), whose settings are in `lf_prev` when `prev`.
    fn filter_row(&self, p: &mut Picture, row: usize, prev: bool, simple: bool) {
        let infos = if prev { &self.lf_prev } else { &self.lf_cur };
        let (ys, cs) = (p.ystride, p.cstride);
        for (col, f) in infos.iter().enumerate() {
            if !f.on {
                continue;
            }
            let s = f.s;
            let yo = p.yo(col * 16, row * 16);
            let uo = p.co(col * 8, row * 8);
            use simd::Edge;
            if simple {
                if col > 0 {
                    simd::edge16(&mut p.y, yo, ys, true, Edge::Simple(s.mb_limit), s);
                }
                if f.inner {
                    for x in [4, 8, 12] {
                        simd::edge16(&mut p.y, yo + x, ys, true, Edge::Simple(s.sub_limit), s);
                    }
                }
                if row > 0 {
                    simd::edge16(&mut p.y, yo, ys, false, Edge::Simple(s.mb_limit), s);
                }
                if f.inner {
                    for y in [4, 8, 12] {
                        simd::edge16(&mut p.y, yo + y * ys, ys, false, Edge::Simple(s.sub_limit), s);
                    }
                }
                continue;
            }
            // luma and chroma edges at the same place go together (the planes are independent, and each plane's
            // edges keep their order)
            if col > 0 {
                simd::edge_yuv(&mut p.y, &mut p.u, &mut p.v, yo, ys, uo, cs, true, Edge::Mb, s);
            }
            if f.inner {
                simd::edge_yuv(&mut p.y, &mut p.u, &mut p.v, yo + 4, ys, uo + 4, cs, true, Edge::Sub, s);
                simd::edge16(&mut p.y, yo + 8, ys, true, Edge::Sub, s);
                simd::edge16(&mut p.y, yo + 12, ys, true, Edge::Sub, s);
            }
            if row > 0 {
                simd::edge_yuv(&mut p.y, &mut p.u, &mut p.v, yo, ys, uo, cs, false, Edge::Mb, s);
            }
            if f.inner {
                simd::edge_yuv(&mut p.y, &mut p.u, &mut p.v, yo + 4 * ys, ys, uo + 4 * cs, cs, false, Edge::Sub, s);
                simd::edge16(&mut p.y, yo + 8 * ys, ys, false, Edge::Sub, s);
                simd::edge16(&mut p.y, yo + 12 * ys, ys, false, Edge::Sub, s);
            }
        }
    }
}
