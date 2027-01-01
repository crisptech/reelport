//! A picture being decoded: its sample planes (padded to whole CTBs) and what the filters and later blocks need to
//! know about each 4x4 block (prediction mode, QP, flags, transform and prediction edges, motion) and each CTB. The
//! CTU decoders of several threads write disjoint parts of it at once, so it is reached through `Shared`, a view of
//! raw pointers whose users keep to the order the decoder schedules (each CTB written by one thread, read by others
//! only after that thread has published it). From pixport's HEVC decoder, with the motion field of inter pictures
//! added (the deblocking strengths are worked out from it when filtering).

use super::Result;
use crate::hevc::{Pps, Sps};

/// Per 4x4 `flags`: PCM with pcm_loop_filter_disabled_flag, or cu_transquant_bypass (the filters keep it); coded in
/// inter prediction; cu_skip_flag; the luma transform block holds a non-zero coefficient.
pub const F_PCM_LF_OFF: u8 = 1;
pub const F_INTER: u8 = 2;
pub const F_SKIP: u8 = 4;
pub const F_NZ: u8 = 8;
/// Per 4x4 `edges`: a transform block edge to filter at its left (E_VER) or top (E_HOR); a prediction block edge
/// there (P_VER, P_HOR; inside a coding unit, so always filtered).
pub const E_VER: u8 = 1;
pub const E_HOR: u8 = 2;
pub const P_VER: u8 = 4;
pub const P_HOR: u8 = 8;

#[derive(Clone, Copy, Default)]
pub struct SaoComp {
    pub kind: u8,  // SaoTypeIdx: 0 off, 1 band, 2 edge
    pub class: u8, // band position or edge class
    pub offsets: [i8; 5],
}

/// The motion of one 4x4 block (MvLX, RefIdxLX; PredFlagLX is ref_idx >= 0). Lists not used hold a zero vector and
/// index -1, so two fields compare equal exactly when they predict the same way (8.5.3.2.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MvField {
    pub mv: [[i16; 2]; 2],
    pub ref_idx: [i8; 2],
}

impl Default for MvField {
    fn default() -> Self {
        MvField { mv: [[0; 2]; 2], ref_idx: [-1; 2] }
    }
}

impl MvField {
    #[inline(always)]
    pub fn pred(&self, l: usize) -> bool {
        self.ref_idx[l] >= 0
    }
}

/// What a later picture reads of this one's motion (8.5.3.2.9), for each 16x16 block (its top-left 4x4): the
/// vectors, the picture order count of each list's reference picture, and flags: bit l the list is used, bit 2 + l
/// its reference was a long-term one. Intra blocks have no list used.
#[derive(Clone, Copy, Default)]
pub struct ColMv {
    pub mv: [[i16; 2]; 2],
    pub poc: [i32; 2],
    pub flags: u8,
}

/// The per-picture working storage, kept from picture to picture (sizes change with the SPS).
#[derive(Default)]
pub struct PicBuffers {
    pub planes: [Vec<u16>; 3],
    pub stride: [usize; 3],
    pub rows: [usize; 3],
    pub qp: Vec<i8>,
    pub mode: Vec<u8>,
    pub depth: Vec<u8>,
    pub flags: Vec<u8>,
    pub edges: Vec<u8>,
    pub mvs: Vec<MvField>,
    pub ctb_slice: Vec<u32>, // index into the picture's segments, u32::MAX until the CTB is decoded
    pub sao: Vec<[SaoComp; 3]>,
}

pub struct Geometry {
    pub width: usize,
    pub height: usize,
    pub chroma: bool,
    pub log2_ctb: u32,
    pub ctb: usize,
    pub wctb: usize,
    pub hctb: usize,
    pub w4: usize, // 4x4 units per row (padded)
    pub h4: usize,
    pub log2_min_tb: u32,
    pub rs2ts: Vec<u32>,
    pub ts2rs: Vec<u32>,
    pub tile_id: Vec<u16>, // by raster address
    pub col_bd: Vec<u32>,
    pub row_bd: Vec<u32>,
}

/// Tile column and row boundaries in CTBs (6.5.1): uniform spacing or the coded sizes.
fn tile_bounds(pps: &Pps, w: u32, h: u32) -> Result<(Vec<u32>, Vec<u32>)> {
    fn bounds(n: u32, total: u32, uniform: bool, sizes: &[u32]) -> Result<Vec<u32>> {
        if n > total {
            return Err(super::bad("a picture has more tile columns or rows than CTBs"));
        }
        let mut bd = vec![0u32];
        if uniform {
            for i in 0..n {
                bd.push(((i + 1) * total) / n);
            }
        } else {
            let mut acc = 0u32;
            for &s in sizes {
                acc = acc.saturating_add(s + 1);
                if acc >= total {
                    return Err(super::bad("tile sizes don't fit the picture"));
                }
                bd.push(acc);
            }
            bd.push(total);
        }
        Ok(bd)
    }
    if !pps.tiles {
        return Ok((vec![0, w], vec![0, h]));
    }
    Ok((
        bounds(pps.num_tile_columns_minus1 + 1, w, pps.uniform_spacing, &pps.column_width_minus1)?,
        bounds(pps.num_tile_rows_minus1 + 1, h, pps.uniform_spacing, &pps.row_height_minus1)?,
    ))
}

impl Geometry {
    pub fn new(sps: &Sps, pps: &Pps) -> Result<Geometry> {
        let wctb = sps.width_in_ctbs() as usize;
        let hctb = sps.height_in_ctbs() as usize;
        let (col_bd, row_bd) = tile_bounds(pps, sps.width_in_ctbs(), sps.height_in_ctbs())?;
        let n = wctb * hctb;
        let mut rs2ts = vec![0u32; n];
        let mut tile_id = vec![0u16; n];
        let mut ts = 0u32;
        let mut tid = 0u16;
        for j in 0..row_bd.len() - 1 {
            for i in 0..col_bd.len() - 1 {
                for y in row_bd[j]..row_bd[j + 1] {
                    for x in col_bd[i]..col_bd[i + 1] {
                        let rs = y as usize * wctb + x as usize;
                        rs2ts[rs] = ts;
                        tile_id[rs] = tid;
                        ts += 1;
                    }
                }
                tid += 1;
            }
        }
        let mut ts2rs = vec![0u32; n];
        for (rs, &t) in rs2ts.iter().enumerate() {
            ts2rs[t as usize] = rs as u32;
        }
        let log2_ctb = sps.ctb_log2();
        let ctb = 1usize << log2_ctb;
        Ok(Geometry {
            width: sps.width as usize,
            height: sps.height as usize,
            chroma: sps.chroma_format_idc != 0,
            log2_ctb,
            ctb,
            wctb,
            hctb,
            w4: wctb * ctb / 4,
            h4: hctb * ctb / 4,
            log2_min_tb: sps.log2_min_tb_minus2 + 2,
            rs2ts,
            ts2rs,
            tile_id,
            col_bd,
            row_bd,
        })
    }

    /// The planes' sizes: luma and chroma columns and rows (whole CTBs).
    pub fn plane_dims(&self) -> [(usize, usize); 3] {
        let lw = self.wctb * self.ctb;
        let lh = self.hctb * self.ctb;
        let (cw, ch) = if self.chroma { (lw / 2, lh / 2) } else { (0, 0) };
        [(lw, lh), (cw, ch), (cw, ch)]
    }

    /// Sizes the working storage for this geometry (keeping what fits) and clears what must start empty: the edges,
    /// the strengths and the CTBs' slices. The planes are given by the caller (a recycled picture's, or new ones).
    pub fn prepare(&self, b: &mut PicBuffers, planes: [Vec<u16>; 3]) {
        let n4 = self.w4 * self.h4;
        let nctb = self.wctb * self.hctb;
        b.planes = planes;
        for (c, (w, h)) in self.plane_dims().into_iter().enumerate() {
            b.planes[c].resize(w * h, 0);
            b.stride[c] = w;
            b.rows[c] = h;
        }
        b.qp.resize(n4, 0);
        b.mode.resize(n4, 1);
        b.depth.resize(n4, 0);
        b.flags.resize(n4, 0);
        b.edges.clear();
        b.edges.resize(n4, 0);
        b.mvs.resize(n4, MvField::default());
        b.ctb_slice.clear();
        b.ctb_slice.resize(nctb, u32::MAX);
        b.sao.resize(nctb, [SaoComp::default(); 3]);
    }

    /// The z-scan address of the minimum transform block covering (x, y) within its CTB (6.5.2).
    #[inline(always)]
    pub fn zscan_in_ctb(&self, x: usize, y: usize) -> u32 {
        let mask = self.ctb - 1;
        let xs = ((x & mask) >> self.log2_min_tb) as u32;
        let ys = ((y & mask) >> self.log2_min_tb) as u32;
        spread(xs) | (spread(ys) << 1)
    }

    #[inline(always)]
    pub fn ctb_of(&self, x: usize, y: usize) -> usize {
        (y >> self.log2_ctb) * self.wctb + (x >> self.log2_ctb)
    }
}

#[inline(always)]
fn spread(v: u32) -> u32 {
    // interleave zeros between the low 4 bits (a 64-sample CTB has 16 minimum blocks a side)
    let mut v = v & 0xf;
    v = (v | (v << 2)) & 0x33;
    (v | (v << 1)) & 0x55
}

/// Raw view of a picture's buffers for the decoding threads. See the module notes.
#[derive(Clone, Copy)]
pub struct Shared {
    pub planes: [*mut u16; 3],
    pub plane_len: [usize; 3],
    pub stride: [usize; 3],
    pub qp: *mut i8,
    pub mode: *mut u8,
    pub depth: *mut u8,
    pub flags: *mut u8,
    pub edges: *mut u8,
    pub mvs: *mut MvField,
    pub n4: usize,
    pub ctb_slice: *mut u32,
    pub sao: *mut [SaoComp; 3],
    pub nctb: usize,
}

unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

impl Shared {
    pub fn new(b: &mut PicBuffers) -> Shared {
        Shared {
            planes: [b.planes[0].as_mut_ptr(), b.planes[1].as_mut_ptr(), b.planes[2].as_mut_ptr()],
            plane_len: [b.planes[0].len(), b.planes[1].len(), b.planes[2].len()],
            stride: b.stride,
            qp: b.qp.as_mut_ptr(),
            mode: b.mode.as_mut_ptr(),
            depth: b.depth.as_mut_ptr(),
            flags: b.flags.as_mut_ptr(),
            edges: b.edges.as_mut_ptr(),
            mvs: b.mvs.as_mut_ptr(),
            n4: b.qp.len(),
            ctb_slice: b.ctb_slice.as_mut_ptr(),
            sao: b.sao.as_mut_ptr(),
            nctb: b.ctb_slice.len(),
        }
    }

    // Per-4x4 metadata. Indices come from block positions inside the padded picture; the checks turn a logic error
    // into a no-op instead of a stray write. `arr` is always one of this view's own per-4x4 arrays (mode, depth,
    // flags, edges), each n4 long.
    #[inline(always)]
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn get4(&self, arr: *mut u8, i: usize) -> u8 {
        if i < self.n4 {
            unsafe { *arr.add(i) }
        } else {
            0
        }
    }

    #[inline(always)]
    #[allow(clippy::not_unsafe_ptr_arg_deref)]
    pub fn set4(&self, arr: *mut u8, i: usize, v: u8) {
        if i < self.n4 {
            unsafe { *arr.add(i) = v }
        }
    }

    #[inline(always)]
    pub fn qp_at(&self, i: usize) -> i32 {
        if i < self.n4 {
            unsafe { *self.qp.add(i) as i32 }
        } else {
            0
        }
    }

    #[inline(always)]
    pub fn set_qp(&self, i: usize, v: i32) {
        if i < self.n4 {
            unsafe { *self.qp.add(i) = v as i8 }
        }
    }

    #[inline(always)]
    pub fn mv_at(&self, i: usize) -> MvField {
        if i < self.n4 {
            unsafe { *self.mvs.add(i) }
        } else {
            MvField::default()
        }
    }

    #[inline(always)]
    pub fn set_mv(&self, i: usize, v: MvField) {
        if i < self.n4 {
            unsafe { *self.mvs.add(i) = v }
        }
    }

    #[inline(always)]
    pub fn slice_of(&self, ctb: usize) -> u32 {
        if ctb < self.nctb {
            unsafe { *self.ctb_slice.add(ctb) }
        } else {
            u32::MAX
        }
    }

    #[inline(always)]
    pub fn set_slice_of(&self, ctb: usize, v: u32) {
        if ctb < self.nctb {
            unsafe { *self.ctb_slice.add(ctb) = v }
        }
    }

    #[inline(always)]
    pub fn sao_at(&self, ctb: usize) -> [SaoComp; 3] {
        if ctb < self.nctb {
            unsafe { *self.sao.add(ctb) }
        } else {
            [SaoComp::default(); 3]
        }
    }

    #[inline(always)]
    pub fn set_sao(&self, ctb: usize, v: [SaoComp; 3]) {
        if ctb < self.nctb {
            unsafe { *self.sao.add(ctb) = v }
        }
    }

    /// A pointer to sample (x, y) of plane c, valid for `len` samples on that row, or None.
    #[inline(always)]
    pub fn at(&self, c: usize, x: usize, y: usize, len: usize) -> Option<*mut u16> {
        let s = self.stride[c];
        if x + len <= s && (y * s + x + len) <= self.plane_len[c] {
            Some(unsafe { self.planes[c].add(y * s + x) })
        } else {
            None
        }
    }
}

/// A decoded picture: its planes (whole CTBs; the picture is `width` x `height` of them, the conformance window in
/// `crop`), and what later pictures read of it (its picture order count and its motion, for temporal candidates).
pub struct Frame {
    pub planes: [Vec<u16>; 3],
    pub stride: [usize; 3],
    pub width: usize,
    pub height: usize,
    pub chroma: bool,
    pub bit_depth_y: u32,
    pub bit_depth_c: u32,
    /// Conformance window offsets in luma samples: left, right, top, bottom.
    pub crop: (u32, u32, u32, u32),
    pub poc: i32,
    /// Motion per 16x16 block, `w16` blocks a row.
    pub col: Vec<ColMv>,
    pub w16: usize,
    /// The caller's tag (the sample's presentation time).
    pub tag: i64,
    /// None: the stream has no picture hash for it (or it was not checked); Some: it matched or not.
    pub hash_ok: Option<bool>,
    /// The picture broke off (damaged data) and its missing part was taken from a reference picture.
    pub damaged: bool,
}

impl Frame {
    /// The picture inside its conformance window: width and height.
    pub fn visible(&self) -> (usize, usize) {
        let (l, r, t, b) = self.crop;
        (self.width.saturating_sub((l + r) as usize), self.height.saturating_sub((t + b) as usize))
    }

    /// Plane c inside the conformance window: (columns, rows, first sample, stride).
    pub fn window(&self, c: usize) -> (usize, usize, usize, usize) {
        let sub = if c == 0 { 1 } else { 2 };
        let (l, r, t, b) = self.crop;
        let w = (self.width / sub).saturating_sub((l + r) as usize / sub);
        let h = (self.height / sub).saturating_sub((t + b) as usize / sub);
        (w, h, (t as usize / sub) * self.stride[c] + l as usize / sub, self.stride[c])
    }

    /// The picture as I420 inside its conformance window: 8-bit samples as bytes, deeper ones as 16-bit little-endian
    /// words; a monochrome picture gets grey chroma planes.
    pub fn write_i420(&self, out: &mut Vec<u8>) {
        out.clear();
        let deep = self.bit_depth_y > 8 || self.bit_depth_c > 8;
        for c in 0..3 {
            let (w, h, o, s) = if c > 0 && !self.chroma {
                let (w, h, _, _) = self.window(0);
                (w.div_ceil(2), h.div_ceil(2), 0, 0)
            } else {
                self.window(c)
            };
            for y in 0..h {
                if c > 0 && !self.chroma {
                    let grey = 1u16 << (self.bit_depth_c - 1);
                    for _ in 0..w {
                        if deep {
                            out.extend_from_slice(&grey.to_le_bytes());
                        } else {
                            out.push(grey as u8);
                        }
                    }
                    continue;
                }
                let row = &self.planes[c][o + y * s..o + y * s + w];
                if deep {
                    for &v in row {
                        out.extend_from_slice(&v.to_le_bytes());
                    }
                } else {
                    out.extend(row.iter().map(|&v| v as u8));
                }
            }
        }
    }
}

/// One entry of a reference picture list: the picture, its picture order count, whether it is a long-term reference,
/// and its place in the decoded picture buffer (which tells two pictures apart for the deblocking strengths).
#[derive(Clone)]
pub struct RefPic {
    pub frame: std::sync::Arc<Frame>,
    pub poc: i32,
    pub lt: bool,
    pub id: u32,
}

/// The reference picture lists of a slice (8.3.4), its collocated picture and NoBackwardPredFlag.
#[derive(Clone, Default)]
pub struct SliceRefs {
    pub list: [Vec<RefPic>; 2],
    pub col: Option<std::sync::Arc<Frame>>,
    pub no_backward: bool,
}
