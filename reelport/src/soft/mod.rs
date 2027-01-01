//! Software H.264 decoding (written from ITU-T H.264): 8-bit 4:2:0 progressive frame pictures in the
//! Baseline (without FMO/ASO), Main and High profiles, CAVLC and CABAC. The picture order count, reference
//! marking and output order come from `h264` (the same bookkeeping the hardware path uses); this module
//! decodes the samples: reference picture lists (8.2.4), the macroblock layer (`mb`), deblocking
//! (`deblock`) and edge padding for motion compensation.
//!
//! Refused with an error: field pictures and MBAFF, 4:0:0/4:2:2/4:4:4, more than 8 bits, lossless
//! (transform bypass) macroblocks, SP/SI slices, slice groups and data partitioning.
//! Damaged slices never panic: the decoder stops at the bad macroblock, conceals the rest of the picture
//! from a reference (or grey) and counts it in `damaged`.
//!
//! Threads: a picture is one job. With more than one thread the jobs run on worker threads, each waiting
//! for the pictures it predicts from, so pictures that do not depend on each other (B pictures between
//! the same references, a P picture and the B pictures before it) decode at the same time. A frame is
//! written by one thread only and read by others once it is complete.

// indices here name the standard's blocks, lists, rows and columns; iterators would hide them
#![allow(clippy::needless_range_loop)]

mod cabac;
mod cavlc;
mod deblock;
mod mb;
pub mod recon;
pub mod simd;
pub mod av1;
pub mod hevc;
pub mod mjpeg;
pub mod topfield;
pub mod mpeg2;
pub mod prores;
pub mod vp8;
pub mod vp9;
mod tables;

use crate::h264::{self, Current, Picture, Ref, Sps, NO_SURFACE};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};

pub type Result<T> = std::result::Result<T, String>;

/// Border around each plane (luma samples; chroma has half), filled with the edge samples after
/// decoding so motion compensation can read outside the picture without clamping each sample.
pub const PAD: usize = 32;

/// Largest picture accepted (macroblocks): level 6.2's MaxFS, 8192 x 4320.
pub const MAX_MBS: usize = 139_264;

// MbCtx::flags
pub const F_SKIP: u8 = 1;
pub const F_INTRA: u8 = 2;
pub const F_I16: u8 = 4;
pub const F_INXN: u8 = 8;
pub const F_PCM: u8 = 16;
pub const F_T8: u8 = 32;
/// B_Skip or B_Direct_16x16.
pub const F_DIRECT: u8 = 64;
/// The macroblock's cells of the mvd grids are valid (inter, not skipped, not wholly direct).
pub const F_MVD: u8 = 128;

/// What later macroblocks of the slice need to know about a decoded macroblock (context derivation).
#[derive(Clone, Copy, Debug, Default)]
pub struct MbCtx {
    pub flags: u8,
    /// coded_block_pattern (0 for skipped macroblocks, 0x2f for I_PCM).
    pub cbp: u8,
    /// intra_chroma_pred_mode (0 for inter and I_PCM).
    pub cmode: u8,
    /// coded_block_flag of the Intra_16x16 luma DC (bit 0) and the Cb, Cr DC (bits 1, 2); 7 for I_PCM.
    pub cbf_dc: u8,
    /// 8x8 quadrants predicted in direct mode.
    pub direct8: u8,
    pub qp: u8,
    /// Luma 4x4 blocks with non-zero coefficients for the deblocking filter (raster bits; an 8x8
    /// transform block sets its four).
    pub nzd: u16,
    /// The whole macroblock has one motion (one partition, or direct prediction that came out uniform).
    pub uni: bool,
}

/// What the deblocking filter needs for one macroblock: the boundary strengths of its 4 vertical edges
/// (`bs[edge * 4 + row group]`) and 4 horizontal edges (`bs[16 + edge * 4 + column group]`), already 0
/// where an edge is not filtered, the QPs and the slice's filter offsets.
#[derive(Clone, Copy, Debug, Default)]
pub struct DbInfo {
    pub bs: [u8; 32],
    /// QPY (0 for I_PCM) and the chroma QPs that go with it.
    pub qp: u8,
    pub qpc: [u8; 2],
    pub a: i8,
    pub b: i8,
}

/// A decoded frame: padded planes plus the motion a later picture's direct prediction reads.
pub struct Frame {
    pub mbw: usize,
    pub mbh: usize,
    /// Coded size in luma samples (whole macroblocks).
    pub width: usize,
    pub height: usize,
    pub ystride: usize,
    pub cstride: usize,
    pub y: Vec<u8>,
    pub u: Vec<u8>,
    pub v: Vec<u8>,
    /// Unique per decoded picture (reference identity for temporal direct prediction).
    pub serial: u32,
    pub poc: i32,
    /// Widths of the 4x4 and 8x8 block grids (mbw * 4, mbw * 2).
    pub s4: usize,
    pub s8: usize,
    /// Motion vectors per 4x4 block (raster over the picture), per list.
    pub mv: [Vec<[i16; 2]>; 2],
    /// Per 8x8 block and list: the reference index (-1 unused) and the referenced picture as an index into
    /// `ref_serials` (-1 unused).
    pub refi: [Vec<i8>; 2],
    pub refid: [Vec<i8>; 2],
    pub ref_serials: Vec<u32>,
}

impl Frame {
    pub fn new(mbw: usize, mbh: usize) -> Frame {
        let (w, h) = (mbw * 16, mbh * 16);
        let ystride = w + 2 * PAD;
        let cstride = w / 2 + PAD;
        let (n4, n8) = (mbw * mbh * 16, mbw * mbh * 4);
        Frame {
            mbw,
            mbh,
            width: w,
            height: h,
            ystride,
            cstride,
            // a little slack after each plane: the vector code reads whole registers near the end
            y: vec![128; ystride * (h + 2 * PAD) + 64],
            u: vec![128; cstride * (h / 2 + PAD) + 64],
            v: vec![128; cstride * (h / 2 + PAD) + 64],
            serial: 0,
            poc: 0,
            s4: mbw * 4,
            s8: mbw * 2,
            mv: [vec![[0; 2]; n4], vec![[0; 2]; n4]],
            refi: [vec![-1; n8], vec![-1; n8]],
            refid: [vec![-1; n8], vec![-1; n8]],
            ref_serials: Vec::new(),
        }
    }

    /// Index of luma sample (x, y) (picture coordinates, 0-based).
    #[inline]
    pub fn yo(&self, x: usize, y: usize) -> usize {
        (y + PAD) * self.ystride + x + PAD
    }

    #[inline]
    pub fn co(&self, x: usize, y: usize) -> usize {
        (y + PAD / 2) * self.cstride + x + PAD / 2
    }

    /// Fills the left and right borders of luma rows `y0..y1` (and the chroma rows that go with them).
    fn extend_sides(&mut self, y0: usize, y1: usize) {
        fn rows(p: &mut [u8], stride: usize, w: usize, pad: usize, y0: usize, y1: usize) {
            for y in pad + y0..pad + y1 {
                let row = &mut p[y * stride..(y + 1) * stride];
                let (l, r) = (row[pad], row[pad + w - 1]);
                row[..pad].fill(l);
                row[pad + w..].fill(r);
            }
        }
        rows(&mut self.y, self.ystride, self.width, PAD, y0, y1);
        rows(&mut self.u, self.cstride, self.width / 2, PAD / 2, y0 / 2, y1 / 2);
        rows(&mut self.v, self.cstride, self.width / 2, PAD / 2, y0 / 2, y1 / 2);
    }

    /// Fills the top and bottom borders from the first and last rows (whose sides are already filled).
    fn extend_top_bottom(&mut self) {
        fn plane(p: &mut [u8], stride: usize, h: usize, pad: usize) {
            let (first, last) = (pad * stride, (pad + h - 1) * stride);
            for y in 0..pad {
                p.copy_within(first..first + stride, y * stride);
                p.copy_within(last..last + stride, (pad + h + y) * stride);
            }
        }
        plane(&mut self.y, self.ystride, self.height, PAD);
        plane(&mut self.u, self.cstride, self.height / 2, PAD / 2);
        plane(&mut self.v, self.cstride, self.height / 2, PAD / 2);
    }

    /// The visible part as NV12 (w x h luma, then interleaved Cb Cr at half size).
    pub fn write_nv12(&self, vis: (u32, u32, u32, u32), out: &mut Vec<u8>) {
        let (x0, y0, w, h) = (vis.0 as usize, vis.1 as usize, vis.2 as usize, vis.3 as usize);
        out.clear();
        out.reserve(w * h * 3 / 2);
        for y in 0..h {
            let o = self.yo(x0, y0 + y);
            out.extend_from_slice(&self.y[o..o + w]);
        }
        for y in 0..h / 2 {
            let o = self.co(x0 / 2, y0 / 2 + y);
            let at = out.len();
            out.resize(at + 2 * (w / 2), 0);
            simd::interleave(&mut out[at..], &self.u[o..o + w / 2], &self.v[o..o + w / 2]);
        }
    }

    /// The visible part as planar 4:2:0 (Y, then Cb, then Cr).
    pub fn write_i420(&self, vis: (u32, u32, u32, u32), out: &mut Vec<u8>) {
        let (x0, y0, w, h) = (vis.0 as usize, vis.1 as usize, vis.2 as usize, vis.3 as usize);
        out.clear();
        for y in 0..h {
            let o = self.yo(x0, y0 + y);
            out.extend_from_slice(&self.y[o..o + w]);
        }
        for plane in [&self.u, &self.v] {
            for y in 0..h / 2 {
                let o = self.co(x0 / 2, y0 / 2 + y);
                out.extend_from_slice(&plane[o..o + w / 2]);
            }
        }
    }
}

/// Per-picture working state that later pictures do not need (reused from picture to picture).
pub struct Scratch {
    /// Number of the slice (1-based within the picture) each macroblock was decoded in; 0: not decoded.
    pub slice_of: Vec<u32>,
    pub mb: Vec<MbCtx>,
    /// Per luma 4x4 block: CAVLC TotalCoeff (CABAC: non-zero when the block's coded_block_flag is 1).
    pub nzc: Vec<u8>,
    /// The same per chroma 4x4 block (AC), per component, on the 8x8 grid.
    pub nzc_c: [Vec<u8>; 2],
    /// Intra4x4PredMode / Intra8x8PredMode per 4x4 block (valid in Intra NxN macroblocks).
    pub ipm: Vec<i8>,
    /// |mvd| per list, 4x4 block and component (saturated at 255).
    pub mvd: [Vec<[u8; 2]>; 2],
    pub db: Vec<DbInfo>,
    /// Macroblock rows already deblocked.
    pub deblocked: usize,
}

impl Scratch {
    fn new(mbw: usize, mbh: usize) -> Scratch {
        let n = mbw * mbh;
        Scratch {
            slice_of: vec![0; n],
            mb: vec![MbCtx::default(); n],
            nzc: vec![0; n * 16],
            nzc_c: [vec![0; n * 4], vec![0; n * 4]],
            ipm: vec![2; n * 16],
            mvd: [vec![[0; 2]; n * 16], vec![[0; 2]; n * 16]],
            db: vec![DbInfo::default(); n],
            deblocked: 0,
        }
    }
}

/// A frame that is being decoded or has been: later pictures hold it as a reference and wait for it.
pub struct Slot {
    frame: OnceLock<Frame>,
    done: Mutex<bool>,
    ready: Condvar,
    pub serial: u32,
    home: Arc<Shared>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Slot {
    /// Blocks until the frame is decoded.
    fn wait(&self) {
        let mut done = lock(&self.done);
        while !*done {
            done = self.ready.wait(done).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn set(&self, f: Frame) {
        let _ = self.frame.set(f);
        *lock(&self.done) = true;
        self.ready.notify_all();
    }

    /// The frame once it is decoded.
    pub fn get(&self) -> Option<&Frame> {
        self.frame.get()
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        // nobody refers to the frame any more: keep its buffers for a later picture
        if let Some(f) = self.frame.take() {
            let mut spare = lock(&self.home.spare);
            if spare.len() < 8 {
                spare.push(f);
            }
        }
    }
}

/// A decoded frame, kept alive while this is held.
pub struct FrameRef(Arc<Slot>);

impl FrameRef {
    pub fn get(&self) -> Option<&Frame> {
        self.0.get()
    }
}

/// An entry of a reference picture list.
#[derive(Clone)]
pub struct RefEntry {
    pub slot: Option<Arc<Slot>>,
    pub serial: u32,
    pub poc: i32,
    pub long: bool,
    /// PicNum (short-term: FrameNumWrap) or LongTermPicNum.
    pub num: i64,
    /// Index of the picture in the current frame's `ref_serials`.
    pub id: i8,
}

impl RefEntry {
    fn same(&self, o: &RefEntry) -> bool {
        self.long == o.long && self.num == o.num && self.serial == o.serial
    }

    /// The referenced frame (None: a frame the stream never carried, or one not decoded yet).
    #[inline]
    pub fn frame(&self) -> Option<&Frame> {
        self.slot.as_ref()?.get()
    }
}

/// LevelScale4x4 and LevelScale8x8 (8.5.9) for the picture's scaling matrices, folded with the shift for
/// each QP: a level becomes (level * t[qp][raster] + DQ_ADD) >> DQ_SH (see `dq4`, `dq8`).
pub struct Scales {
    pub t4: [[[i32; 16]; 52]; 6],
    pub t8: [[[i32; 64]; 52]; 2],
    /// LevelScale4x4[qP % 6][0][0] per list (the DC paths use it unshifted).
    pub dc: [[i32; 6]; 6],
}

impl Scales {
    pub fn new(s: &h264::Scaling) -> Box<Scales> {
        let mut t = Box::new(Scales { t4: [[[0; 16]; 52]; 6], t8: [[[0; 64]; 52]; 2], dc: [[0; 6]; 6] });
        for list in 0..6 {
            for qp in 0..52 {
                let (m, q6) = (qp % 6, qp / 6);
                for k in 0..16 {
                    let r = tables::ZIGZAG4[k] as usize;
                    let ls = s.l4[list][k] as i32 * tables::norm_adjust4(m, r / 4, r % 4);
                    t.t4[list][qp][r] = if q6 >= 4 { ls << (q6 - 4) } else { ls };
                    if r == 0 {
                        t.dc[list][m] = ls;
                    }
                }
            }
        }
        for list in 0..2 {
            for qp in 0..52 {
                let (m, q6) = (qp % 6, qp / 6);
                for k in 0..64 {
                    let r = tables::ZIGZAG8[k] as usize;
                    let ls = s.l8[list][k] as i32 * tables::norm_adjust8(m, r / 8, r % 8);
                    t.t8[list][qp][r] = if q6 >= 6 { ls << (q6 - 6) } else { ls };
                }
            }
        }
        t
    }
}

/// Rounding term and shift that go with `Scales::t4` (8-336, 8-337) for a QP.
#[inline]
pub fn dq4(qp: usize) -> (i32, u32) {
    let q6 = qp / 6;
    if q6 >= 4 {
        (0, 0)
    } else {
        (1 << (3 - q6), 4 - q6 as u32)
    }
}

/// The same for `Scales::t8` (8-356, 8-357).
#[inline]
pub fn dq8(qp: usize) -> (i32, u32) {
    let q6 = qp / 6;
    if q6 >= 6 {
        (0, 0)
    } else {
        (1 << (5 - q6), 6 - q6 as u32)
    }
}

/// Weighted sample prediction of a slice (8.4.2.3): 0 default, 1 explicit, 2 implicit.
#[derive(Default)]
pub struct Weights {
    pub mode: u8,
    pub log_l: u32,
    pub log_c: u32,
    pub luma: [Vec<(i32, i32)>; 2],
    pub chroma: [Vec<[(i32, i32); 2]>; 2],
    /// Explicit mode: the reference's weights are not the defaults.
    pub used: [Vec<bool>; 2],
    /// Implicit weights (w0, w1) by refIdxL0 * n1 + refIdxL1.
    pub implicit: Vec<(i32, i32)>,
    pub n1: usize,
}

impl Weights {
    fn new(pps: &h264::Pps, hdr: &h264::SliceHeader, lists: &[Vec<RefEntry>; 2], poc: i32) -> Weights {
        let mut w = Weights::default();
        let explicit = (pps.weighted_pred && matches!(hdr.slice_type, 0 | 3)) || (pps.weighted_bipred_idc == 1 && hdr.slice_type == 1);
        if explicit {
            if let Some(p) = &hdr.weights {
                w.mode = 1;
                w.log_l = p.luma_log2_denom;
                w.log_c = p.chroma_log2_denom;
                for list in 0..2 {
                    let n = p.luma[list].len().max(lists[list].len());
                    for r in 0..n {
                        let l = p.luma[list].get(r).copied().flatten();
                        let c = p.chroma[list].get(r).copied().flatten();
                        w.luma[list].push(l.unwrap_or((1 << p.luma_log2_denom, 0)));
                        w.chroma[list].push(c.unwrap_or([(1 << p.chroma_log2_denom, 0); 2]));
                        w.used[list].push(l.is_some() || c.is_some());
                    }
                }
            }
        } else if pps.weighted_bipred_idc == 2 && hdr.slice_type == 1 {
            w.mode = 2;
            w.log_l = 5;
            w.log_c = 5;
            w.n1 = lists[1].len();
            for p0 in &lists[0] {
                for p1 in &lists[1] {
                    let tb = (poc - p0.poc).clamp(-128, 127);
                    let d = p1.poc.wrapping_sub(p0.poc);
                    let td = d.clamp(-128, 127);
                    let pair = if d == 0 || p0.long || p1.long {
                        (32, 32)
                    } else {
                        let tx = (16384 + (td / 2).abs()) / td;
                        let dsf = ((tb * tx + 32) >> 6).clamp(-1024, 1023);
                        if (dsf >> 2) < -64 || (dsf >> 2) > 128 {
                            (32, 32)
                        } else {
                            (64 - (dsf >> 2), dsf >> 2)
                        }
                    };
                    w.implicit.push(pair);
                }
            }
        }
        w
    }

    /// One list's weight and offset: (luma w, luma o, chroma w, chroma o).
    #[inline]
    pub fn single(&self, list: usize, r: usize) -> (i32, i32, [i32; 2], [i32; 2]) {
        let (lw, lo) = self.luma[list].get(r).copied().unwrap_or((1 << self.log_l, 0));
        let c = self.chroma[list].get(r).copied().unwrap_or([(1 << self.log_c, 0); 2]);
        (lw, lo, [c[0].0, c[1].0], [c[0].1, c[1].1])
    }

    /// Both lists: Some((luma w0, w1, offset, chroma w0, w1, offsets)), or None when the plain average does.
    #[allow(clippy::type_complexity)]
    #[inline]
    pub fn bi(&self, r0: usize, r1: usize) -> Option<(i32, i32, i32, [i32; 2], [i32; 2], [i32; 2])> {
        match self.mode {
            2 => {
                let (w0, w1) = self.implicit.get(r0 * self.n1 + r1).copied().unwrap_or((32, 32));
                if w0 == 32 {
                    return None;
                }
                Some((w0, w1, 0, [w0; 2], [w1; 2], [0; 2]))
            }
            1 => {
                if !self.used[0].get(r0).copied().unwrap_or(false) && !self.used[1].get(r1).copied().unwrap_or(false) {
                    return None;
                }
                let a = self.single(0, r0);
                let b = self.single(1, r1);
                let lo = (a.1 + b.1 + 1) >> 1;
                let co = [(a.3[0] + b.3[0] + 1) >> 1, (a.3[1] + b.3[1] + 1) >> 1];
                Some((a.0, b.0, lo, a.2, b.2, co))
            }
            _ => None,
        }
    }
}

/// What a slice predicts from: its reference picture lists and prediction weights.
pub struct SliceRefs {
    pub list: [Vec<RefEntry>; 2],
    pub weights: Weights,
}

/// Is this stream something the software decoder can decode? (The reason when not.)
pub fn supported(sps: &Sps) -> Result<()> {
    if !sps.frame_mbs_only && sps.mb_adaptive_frame_field {
        return Err("interlaced H.264 (MBAFF) is not supported by the software decoder".into());
    }
    if sps.chroma_format_idc != 1 || sps.separate_colour_plane {
        return Err(format!("only 4:2:0 H.264 is supported by the software decoder (chroma format {})", sps.chroma_format_idc));
    }
    if sps.bit_depth_luma != 8 || sps.bit_depth_chroma != 8 {
        return Err(format!("only 8-bit H.264 is supported by the software decoder ({}-bit)", sps.bit_depth_luma));
    }
    let mbs = (sps.width_mbs as usize).saturating_mul(sps.height_mbs() as usize);
    if mbs == 0 || mbs > MAX_MBS {
        return Err(format!("the picture size is not supported ({} macroblocks)", mbs));
    }
    Ok(())
}

/// What the decoder's threads share: spare buffers, the job queue and the counters.
struct Shared {
    spare: Mutex<Vec<Frame>>,
    scratch: Mutex<Vec<Scratch>>,
    queue: Mutex<Queue>,
    /// Workers wait here for jobs; whoever submits waits on `room` for a job to finish.
    work: Condvar,
    room: Condvar,
    damaged: AtomicU64,
    panics: AtomicU64,
    /// The last damaged slice's message, and a refusal ("... not supported") found while decoding.
    errors: Mutex<(String, Option<String>)>,
}

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    /// Jobs queued or running.
    inflight: usize,
    stop: bool,
}

/// One slice ready to decode: its unescaped bytes, header and reference lists.
struct SliceJob {
    rbsp: Vec<u8>,
    hdr: h264::SliceHeader,
    lists: [Vec<RefEntry>; 2],
}

/// One picture to decode.
struct Job {
    sps: Sps,
    pps: h264::Pps,
    slices: Vec<SliceJob>,
    /// A slice that could not even be set up (its message).
    bad: Option<String>,
    poc: i32,
    target: Arc<Slot>,
    /// The reference closest in time, for concealing missing macroblocks.
    conceal: Option<Arc<Slot>>,
    no_deblock: bool,
    mbw: usize,
    mbh: usize,
}

impl Job {
    fn run(self, sh: &Shared) {
        let target = self.target.clone();
        let (mbw, mbh) = (self.mbw, self.mbh);
        let frame = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.decode(sh))).unwrap_or_else(|_| {
            // a bug, not a damaged stream: still hand out a frame so nothing waits forever
            sh.panics.fetch_add(1, Ordering::Relaxed);
            lock(&sh.errors).0 = "the decoder failed on a picture".into();
            Frame::new(mbw, mbh)
        });
        target.set(frame);
    }

    fn decode(self, sh: &Shared) -> Frame {
        let n = self.mbw * self.mbh;
        let mut frame = match lock(&sh.spare).pop() {
            Some(f) if f.mbw == self.mbw && f.mbh == self.mbh => f,
            _ => Frame::new(self.mbw, self.mbh),
        };
        let mut scratch = match lock(&sh.scratch).pop() {
            Some(s) if s.slice_of.len() == n => s,
            _ => Scratch::new(self.mbw, self.mbh),
        };
        frame.serial = self.target.serial;
        frame.poc = self.poc;
        frame.ref_serials.clear();
        for l in 0..2 {
            frame.refi[l].fill(-1);
            frame.refid[l].fill(-1);
        }
        scratch.slice_of.fill(0);
        scratch.db.fill(DbInfo::default());
        scratch.deblocked = 0;
        // the pictures this one predicts from must be complete
        for sj in &self.slices {
            for e in sj.lists.iter().flatten() {
                if let Some(s) = &e.slot {
                    s.wait();
                }
            }
        }
        let scales = Scales::new(&self.pps.scaling);
        let mut damaged = self.bad.is_some();
        let mut err = self.bad.clone().unwrap_or_default();
        for (i, sj) in self.slices.iter().enumerate() {
            // the pictures this frame refers to, by position in its table
            let mut list = sj.lists.clone();
            for e in list.iter_mut().flatten() {
                if e.slot.is_none() {
                    continue;
                }
                let at = match frame.ref_serials.iter().position(|&s| s == e.serial) {
                    Some(i) => i,
                    None => {
                        frame.ref_serials.push(e.serial);
                        frame.ref_serials.len() - 1
                    }
                };
                e.id = at.min(126) as i8;
            }
            let weights = Weights::new(&self.pps, &sj.hdr, &list, self.poc);
            let refs = SliceRefs { list, weights };
            let r = mb::SliceDec::new(&self.sps, &self.pps, &sj.hdr, &sj.rbsp, &mut frame, &mut scratch, &refs, &scales, i as u32 + 1, self.no_deblock).and_then(|mut sd| sd.run());
            if let Err(e) = r {
                if e.contains("not supported") {
                    lock(&sh.errors).1 = Some(e.clone());
                }
                damaged = true;
                err = e;
            }
        }
        // conceal macroblocks no slice decoded
        let missing: Vec<usize> = (0..n).filter(|&i| scratch.slice_of[i] == 0).collect();
        if !missing.is_empty() {
            damaged = true;
            if err.is_empty() {
                err = format!("{} macroblocks missing", missing.len());
            }
            let src = self.conceal.as_ref().and_then(|c| {
                c.wait();
                c.get()
            });
            for &m in &missing {
                let (x, y) = ((m % self.mbw) * 16, (m / self.mbw) * 16);
                for r in 0..16 {
                    let o = frame.yo(x, y + r);
                    match src {
                        Some(s) => frame.y[o..o + 16].copy_from_slice(&s.y[o..o + 16]),
                        None => frame.y[o..o + 16].fill(128),
                    }
                }
                for r in 0..8 {
                    let o = frame.co(x / 2, y / 2 + r);
                    match src {
                        Some(s) => {
                            frame.u[o..o + 8].copy_from_slice(&s.u[o..o + 8]);
                            frame.v[o..o + 8].copy_from_slice(&s.v[o..o + 8]);
                        }
                        None => {
                            frame.u[o..o + 8].fill(128);
                            frame.v[o..o + 8].fill(128);
                        }
                    }
                }
            }
        }
        if !self.no_deblock {
            deblock::rows(&mut frame, &mut scratch, self.mbh);
        }
        frame.extend_sides(0, frame.height);
        frame.extend_top_bottom();
        let mut keep = lock(&sh.scratch);
        if keep.len() < 8 {
            keep.push(scratch);
        }
        drop(keep);
        if damaged {
            sh.damaged.fetch_add(1, Ordering::Relaxed);
            lock(&sh.errors).0 = err;
        }
        frame
    }
}

fn worker(sh: Arc<Shared>) {
    loop {
        let job = {
            let mut q = lock(&sh.queue);
            loop {
                if q.stop {
                    return;
                }
                if let Some(j) = q.jobs.pop_front() {
                    break j;
                }
                q = sh.work.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        };
        job.run(&sh);
        lock(&sh.queue).inflight -= 1;
        sh.room.notify_all();
    }
}

/// The software decoder: frames (the "surfaces" the decoded picture buffer refers to by id) and the
/// threads that decode them.
pub struct Decoder {
    slots: Vec<Option<Arc<Slot>>>,
    holders: Vec<u32>,
    shared: Arc<Shared>,
    workers: Vec<std::thread::JoinHandle<()>>,
    serial: u32,
    pub mbw: usize,
    pub mbh: usize,
    pub coded: (u32, u32),
    pub visible: (u32, u32, u32, u32),
    pub made_for: (u32, u32, u32),
    pub label: String,
    /// Test control: skip the deblocking filter (a decode that must then differ on filtered streams).
    pub no_deblock: bool,
    threads: usize,
    /// The picture decoded last: what a picture with no reference (an IDR) that lost slices shows where they were.
    last: Option<Arc<Slot>>,
}

impl Decoder {
    pub fn new(sps: &Sps, surfaces: u32) -> Result<Decoder> {
        supported(sps)?;
        cavlc::warm();
        let (mbw, mbh) = (sps.width_mbs as usize, sps.height_mbs() as usize);
        let n = surfaces.clamp(1, 40) as usize;
        Ok(Decoder {
            slots: (0..n).map(|_| None).collect(),
            holders: vec![0; n],
            shared: Arc::new(Shared {
                spare: Mutex::new(Vec::new()),
                scratch: Mutex::new(Vec::new()),
                queue: Mutex::new(Queue::default()),
                work: Condvar::new(),
                room: Condvar::new(),
                damaged: AtomicU64::new(0),
                panics: AtomicU64::new(0),
                errors: Mutex::new((String::new(), None)),
            }),
            workers: Vec::new(),
            serial: 0,
            mbw,
            mbh,
            coded: (mbw as u32 * 16, mbh as u32 * 16),
            visible: sps.visible(),
            made_for: (sps.width_mbs, sps.height_mbs(), sps.dpb_frames()),
            label: format!("reelport software H.264 ({n} frames)"),
            no_deblock: false,
            threads: 1,
            last: None,
        })
    }

    pub fn surfaces(&self) -> u32 {
        self.slots.len() as u32
    }

    /// Threads that decode pictures (1: the calling thread decodes, and `decode` returns when the picture
    /// is done). Set before the first picture.
    pub fn set_threads(&mut self, n: usize) {
        if self.workers.is_empty() {
            self.threads = n.clamp(1, 16);
        }
    }

    pub fn threads(&self) -> usize {
        self.threads
    }

    /// Pictures with at least one damaged or missing slice (concealed).
    pub fn damaged(&self) -> u64 {
        self.shared.damaged.load(Ordering::Relaxed)
    }

    /// Pictures on which the decoder itself failed (always 0 unless there is a bug).
    pub fn panics(&self) -> u64 {
        self.shared.panics.load(Ordering::Relaxed)
    }

    pub fn last_error(&self) -> String {
        lock(&self.shared.errors).0.clone()
    }

    pub fn free_surfaces(&self) -> usize {
        self.holders.iter().filter(|&&r| r == 0).count()
    }

    pub fn acquire(&mut self) -> Option<u32> {
        let i = self.holders.iter().position(|&r| r == 0)?;
        self.holders[i] = 1;
        Some(i as u32)
    }

    pub fn retain(&mut self, id: u32) {
        if let Some(r) = self.holders.get_mut(id as usize) {
            *r += 1;
        }
    }

    pub fn release(&mut self, id: u32) {
        let Some(r) = self.holders.get_mut(id as usize) else { return };
        *r = r.saturating_sub(1);
        if *r == 0 {
            self.slots[id as usize] = None;
        }
    }

    /// The decoded frame `id` (waits for it when it is still being decoded).
    pub fn frame(&self, id: u32) -> Option<FrameRef> {
        let slot = self.slots.get(id as usize)?.clone()?;
        slot.wait();
        slot.get()?;
        Some(FrameRef(slot))
    }

    /// Waits until every submitted picture is decoded.
    pub fn wait_idle(&self) {
        let mut q = lock(&self.shared.queue);
        while q.inflight > 0 {
            q = self.shared.room.wait(q).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// The reference picture lists of a slice (8.2.4): initial order, then the modifications.
    fn lists(&self, sps: &Sps, hdr: &h264::SliceHeader, cur: &Current, poc: i32) -> Result<[Vec<RefEntry>; 2]> {
        let max = sps.max_frame_num() as i64;
        let mut all: Vec<RefEntry> = Vec::with_capacity(cur.refs.len());
        for f in cur.refs.iter() {
            // a frame a lost picture left takes the nearest real one's picture (h264::Current::stand_in)
            let slot = cur.stand_in(sps, f).and_then(|id| self.slots.get(id as usize).cloned().flatten());
            let serial = slot.as_ref().map_or(0, |s| s.serial);
            let (long, num) = match f.reference {
                Ref::Long(idx) => (true, idx as i64),
                _ => (false, if f.frame_num > cur.frame_num { f.frame_num as i64 - max } else { f.frame_num as i64 }),
            };
            all.push(RefEntry { slot, serial, poc: f.poc(), long, num, id: -1 });
        }
        let shorts = || all.iter().filter(|p| !p.long).cloned();
        let mut longs: Vec<RefEntry> = all.iter().filter(|p| p.long).cloned().collect();
        longs.sort_by_key(|p| p.num);
        let mut l0: Vec<RefEntry>;
        let mut l1: Vec<RefEntry> = Vec::new();
        match hdr.slice_type {
            0 | 3 => {
                l0 = shorts().collect();
                l0.sort_by_key(|p| std::cmp::Reverse(p.num));
                l0.extend(longs.iter().cloned());
            }
            1 => {
                let mut before: Vec<RefEntry> = shorts().filter(|p| p.poc < poc).collect();
                before.sort_by_key(|p| std::cmp::Reverse(p.poc));
                let mut after: Vec<RefEntry> = shorts().filter(|p| p.poc > poc).collect();
                after.sort_by_key(|p| p.poc);
                l0 = before.iter().chain(&after).chain(&longs).cloned().collect();
                l1 = after.iter().chain(&before).chain(&longs).cloned().collect();
                if l1.len() > 1 && l1.iter().zip(&l0).all(|(a, b)| a.same(b)) {
                    l1.swap(0, 1);
                }
            }
            _ => return Ok([Vec::new(), Vec::new()]),
        }
        let mut out = [l0, l1];
        for (list, l) in out.iter_mut().enumerate() {
            let n = hdr.num_ref(list) as usize;
            if hdr.slice_type != 1 && list == 1 {
                l.clear();
                continue;
            }
            l.truncate(n);
            let mods = &hdr.modifications[list];
            if mods.is_empty() {
                continue;
            }
            // 8.2.4.3 on a list padded to num_ref_idx entries ("no reference picture" as None)
            let mut v: Vec<Option<RefEntry>> = l.iter().cloned().map(Some).collect();
            v.resize(n, None);
            let cur_num = cur.frame_num as i64;
            let mut pred = cur_num;
            for (k, &(idc, val)) in mods.iter().enumerate() {
                let pic = match idc {
                    0 | 1 => {
                        let d = val as i64 + 1;
                        let mut no_wrap = if idc == 0 { pred - d } else { pred + d };
                        if idc == 0 && no_wrap < 0 {
                            no_wrap += max;
                        }
                        if idc == 1 && no_wrap >= max {
                            no_wrap -= max;
                        }
                        pred = no_wrap;
                        let num = if no_wrap > cur_num { no_wrap - max } else { no_wrap };
                        all.iter().find(|p| !p.long && p.num == num).cloned().ok_or("damaged slice: a list modification names a missing picture")?
                    }
                    2 => all.iter().find(|p| p.long && p.num == val as i64).cloned().ok_or("damaged slice: a list modification names a missing long-term picture")?,
                    _ => return Err("damaged slice: bad modification_of_pic_nums_idc".into()),
                };
                if k >= n {
                    break;
                }
                let (long, num) = (pic.long, pic.num);
                v.insert(k, Some(pic));
                let mut w = k + 1;
                for c in k + 1..v.len() {
                    if v[c].as_ref().is_none_or(|p| p.long != long || p.num != num) {
                        v.swap(w, c);
                        w += 1;
                    }
                }
                v.truncate(n);
            }
            // trailing "no reference" entries cannot be used; an inner one stays a hole that errors if used
            let end = v.iter().rposition(|p| p.is_some()).map_or(0, |i| i + 1);
            v.truncate(end);
            *l = v.into_iter().map(|p| p.unwrap_or(RefEntry { slot: None, serial: 0, poc: 0, long: false, num: 0, id: -1 })).collect();
        }
        Ok(out)
    }

    /// A slice's header and reference lists (None for a slice that is not decoded: a redundant picture or
    /// a repeated first macroblock).
    fn prepare(&self, pic: &Picture, nal: &[u8], cur: &Current, poc: i32, seen: &mut Vec<u32>) -> Result<Option<SliceJob>> {
        let (sps, pps) = (&pic.sps, &pic.pps);
        let h = h264::nal_header(nal)?;
        let rbsp = h264::unescape(nal.get(1..).ok_or("empty slice")?);
        let hdr = h264::parse_slice_header_rbsp(h, &rbsp, |_| Some(sps.clone()), |_| Some(pps.clone()))?;
        if hdr.redundant_pic_cnt > 0 || seen.contains(&hdr.first_mb) {
            return Ok(None);
        }
        if pps.entropy_coding_mode && pps.transform_8x8_mode && !hdr.is_intra() && hdr.cabac_init_idc == 1 {
            // the start values of contexts 402 to 435 for cabac_init_idc 1 are not confirmed (streams made
            // this way do not decode to the reference frames), so such slices are refused, not guessed at
            return Err("CABAC slices with cabac_init_idc 1 in a stream that allows the 8x8 transform are not supported yet".into());
        }
        seen.push(hdr.first_mb);
        let lists = self.lists(sps, &hdr, cur, poc)?;
        Ok(Some(SliceJob { rbsp, hdr, lists }))
    }

    /// Decodes one picture into frame `target`. With one thread the picture is decoded when this returns;
    /// with more it is queued (`frame` waits for it). An error means the stream uses something the decoder
    /// refuses; damaged slices are concealed and counted instead.
    pub fn decode(&mut self, pic: &Picture, cur: &Current, target: u32) -> Result<()> {
        let sps = &pic.sps;
        let pps = &pic.pps;
        supported(sps)?;
        if pps.num_slice_groups > 1 {
            return Err("slice groups (FMO) are not supported".into());
        }
        if (sps.width_mbs as usize, sps.height_mbs() as usize) != (self.mbw, self.mbh) {
            return Err("the picture size changes inside the stream (not supported yet)".into());
        }
        let t = target as usize;
        if t >= self.slots.len() {
            return Err("bad frame index".into());
        }
        if let Some(e) = lock(&self.shared.errors).1.clone() {
            return Err(e);
        }
        self.serial = self.serial.wrapping_add(1).max(1);
        let poc = cur.top_poc.min(cur.bottom_poc);
        let mut slices = Vec::with_capacity(pic.slices.len());
        let mut bad = None;
        let mut seen = Vec::new();
        for nal in &pic.slices {
            match self.prepare(pic, nal, cur, poc, &mut seen) {
                Ok(Some(sj)) => slices.push(sj),
                Ok(None) => {}
                Err(e) if e.contains("not supported") => return Err(e),
                Err(e) => bad = Some(e),
            }
        }
        // the reference nearest in time, else (an IDR) the picture decoded last
        let conceal = cur
            .refs
            .iter()
            .filter(|f| f.id != NO_SURFACE)
            .min_by_key(|f| (f.poc() as i64 - poc as i64).abs())
            .and_then(|f| self.slots.get(f.id as usize).cloned().flatten())
            .or_else(|| self.last.clone());
        let slot = Arc::new(Slot { frame: OnceLock::new(), done: Mutex::new(false), ready: Condvar::new(), serial: self.serial, home: self.shared.clone() });
        self.slots[t] = Some(slot.clone());
        self.last = Some(slot.clone());
        let job = Job { sps: sps.clone(), pps: pps.clone(), slices, bad, poc, target: slot, conceal, no_deblock: self.no_deblock, mbw: self.mbw, mbh: self.mbh };
        if self.threads <= 1 {
            job.run(&self.shared);
            if let Some(e) = lock(&self.shared.errors).1.clone() {
                return Err(e);
            }
            return Ok(());
        }
        while self.workers.len() < self.threads {
            let sh = self.shared.clone();
            match std::thread::Builder::new().name("reelport-h264".into()).spawn(move || worker(sh)) {
                Ok(w) => self.workers.push(w),
                Err(e) => {
                    if self.workers.is_empty() {
                        return Err(format!("cannot start a decoding thread: {e}"));
                    }
                    break;
                }
            }
        }
        // a few pictures ahead at most: more would only hold more frames
        let limit = self.workers.len() + 2;
        let mut q = lock(&self.shared.queue);
        while q.inflight >= limit {
            q = self.shared.room.wait(q).unwrap_or_else(|e| e.into_inner());
        }
        q.jobs.push_back(job);
        q.inflight += 1;
        drop(q);
        self.shared.work.notify_one();
        Ok(())
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        {
            let mut q = lock(&self.shared.queue);
            q.stop = true;
            q.jobs.clear();
        }
        self.shared.work.notify_all();
        for w in self.workers.drain(..) {
            let _ = w.join();
        }
    }
}
