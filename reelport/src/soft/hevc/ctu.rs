//! Slice segment data (H.265 7.3.8): CTUs, SAO parameters, the coding quadtree, coding units (intra, inter and
//! skipped), prediction units, transform trees and residual coding, decoded with CABAC (9.3) and reconstructed (8.4
//! intra prediction, 8.5 inter prediction, 8.6 scaling and transforms) as they are read, or later on another thread
//! from the list of work `Deferred` keeps (parsing never reads the picture's samples). Deblocking and SAO come after
//! the picture. From pixport's HEVC decoder (intra), with the inter syntax and motion added.

use super::cabac::{Cabac, Contexts};
use super::ctxinit::ctx;
use super::inter;
use super::intra;
use super::mv;
use super::picture::{Geometry, MvField, SaoComp, Shared, SliceRefs, E_HOR, E_VER, F_INTER, F_NZ, F_PCM_LF_OFF, F_SKIP, P_HOR, P_VER};
use super::slice::{SliceHeader, SLICE_B, SLICE_I};
use super::tables::{diag_scan, qpc_420, Scans, CTX_IDX_MAP};
use super::transform;
use super::{bad, Result};
use crate::hevc::{Pps, Scaling, Sps};

pub const PART_2NX2N: u8 = 0;
pub const PART_2NXN: u8 = 1;
pub const PART_NX2N: u8 = 2;
pub const PART_NXN: u8 = 3;
pub const PART_2NXNU: u8 = 4;
pub const PART_2NXND: u8 = 5;
pub const PART_NLX2N: u8 = 6;
pub const PART_NRX2N: u8 = 7;

const PRED_L0: u32 = 0;
const PRED_L1: u32 = 1;
const PRED_BI: u32 = 2;

/// The sequence parameters the CTU decoder reads, in the form it reads them.
#[derive(Clone, Debug)]
pub struct Seq {
    pub bd_y: u32,
    pub bd_c: u32,
    pub log2_ctb: u32,
    pub log2_min_cb: u32,
    pub log2_min_tb: u32,
    pub log2_max_tb: u32,
    pub max_th_inter: u32,
    pub max_th_intra: u32,
    /// PCM: bit depths (luma, chroma), smallest and largest log2 size, pcm_loop_filter_disabled_flag.
    pub pcm: Option<(u32, u32, u32, u32, bool)>,
    pub amp: bool,
    pub strong_intra: bool,
    pub scaling: bool,
    pub chroma: bool,
}

impl Seq {
    pub fn new(sps: &Sps) -> Seq {
        let log2_min_cb = sps.log2_min_cb_minus3 + 3;
        let log2_min_tb = sps.log2_min_tb_minus2 + 2;
        Seq {
            bd_y: sps.bit_depth_luma as u32,
            bd_c: sps.bit_depth_chroma as u32,
            log2_ctb: sps.ctb_log2(),
            log2_min_cb,
            log2_min_tb,
            log2_max_tb: log2_min_tb + sps.log2_diff_max_min_tb,
            max_th_inter: sps.max_th_depth_inter,
            max_th_intra: sps.max_th_depth_intra,
            pcm: sps.pcm.map(|(y, c, min, diff, lf)| (y as u32 + 1, c as u32 + 1, min + 3, min + 3 + diff, lf)),
            amp: sps.amp,
            strong_intra: sps.strong_intra_smoothing,
            scaling: sps.scaling_list_enabled,
            chroma: sps.chroma_format_idc != 0,
        }
    }
}

/// ScalingFactor (7.4.5) for every size and matrix, as row-major (y * n + x) arrays; 32x32 uses matrixId 0 and 3.
pub struct ScalingFactors {
    pub factor: [[Vec<u8>; 6]; 4],
}

impl ScalingFactors {
    pub fn new(s: &Scaling) -> ScalingFactors {
        let mut factor: [[Vec<u8>; 6]; 4] = Default::default();
        for size_id in 0..4 {
            let n = 4usize << size_id;
            let coef = if size_id == 0 { 4 } else { 8 };
            let scan = diag_scan(coef);
            let rep = n / coef;
            for m in 0..6 {
                let src: &[u8] = if size_id == 0 { &s.l4[m] } else { &s.l8[size_id - 1][m] };
                let mut f = vec![0u8; n * n];
                for (i, &(x, y)) in scan.iter().enumerate() {
                    for j in 0..rep {
                        for k in 0..rep {
                            f[(y as usize * rep + j) * n + x as usize * rep + k] = src[i];
                        }
                    }
                }
                if size_id == 2 {
                    f[0] = s.dc16[m];
                } else if size_id == 3 {
                    f[0] = s.dc32[m];
                }
                factor[size_id][m] = f;
            }
        }
        ScalingFactors { factor }
    }
}

/// What every CTU of a picture shares: parameter sets, geometry, the picture, its segments and their reference lists.
pub struct PicCtx<'a> {
    pub seq: &'a Seq,
    pub pps: &'a Pps,
    pub geo: &'a Geometry,
    pub pic: Shared,
    pub scans: &'a Scans,
    pub scaling: Option<&'a ScalingFactors>,
    pub segs: &'a [SliceHeader],
    pub refs: &'a [SliceRefs],
    pub poc: i32,
}

impl<'a> PicCtx<'a> {
    /// 6.4.1: whether the block covering luma (xn, yn) is available to the one at (xc, yc).
    #[inline]
    pub fn avail(&self, xc: usize, yc: usize, xn: isize, yn: isize) -> bool {
        let g = self.geo;
        if xn < 0 || yn < 0 || xn as usize >= g.width || yn as usize >= g.height {
            return false;
        }
        let (xn, yn) = (xn as usize, yn as usize);
        let cn = g.ctb_of(xn, yn);
        let cc = g.ctb_of(xc, yc);
        if cn == cc {
            return g.zscan_in_ctb(xn, yn) <= g.zscan_in_ctb(xc, yc);
        }
        if g.rs2ts[cn] > g.rs2ts[cc] || g.tile_id[cn] != g.tile_id[cc] {
            return false;
        }
        let sn = self.pic.slice_of(cn);
        let sc = self.pic.slice_of(cc);
        sn != u32::MAX && sc != u32::MAX && self.segs[sn as usize].slice_addr == self.segs[sc as usize].slice_addr
    }

    #[inline(always)]
    pub fn i4(&self, x: usize, y: usize) -> usize {
        (y >> 2) * self.geo.w4 + (x >> 2)
    }

    /// Sets `v` in a per-4x4 array over the block (x, y, w, h) in luma samples.
    pub fn fill4(&self, arr: *mut u8, x: usize, y: usize, w: usize, h: usize, v: u8) {
        let (w4, h4) = ((w >> 2).max(1), (h >> 2).max(1));
        for j in 0..h4 {
            let row = ((y >> 2) + j) * self.geo.w4 + (x >> 2);
            for i in 0..w4 {
                self.pic.set4(arr, row + i, v);
            }
        }
    }

    /// ORs `v` into a per-4x4 array over the block (x, y, w, h) in luma samples.
    pub fn or4(&self, arr: *mut u8, x: usize, y: usize, w: usize, h: usize, v: u8) {
        let (w4, h4) = ((w >> 2).max(1), (h >> 2).max(1));
        for j in 0..h4 {
            let row = ((y >> 2) + j) * self.geo.w4 + (x >> 2);
            for i in 0..w4 {
                let o = self.pic.get4(arr, row + i);
                self.pic.set4(arr, row + i, o | v);
            }
        }
    }
}

/// Reconstruction left for another thread: predictions and residuals in decoding order, the residuals' scaled
/// coefficients (only the part that can be non-zero) in `coeffs`.
#[derive(Default)]
pub struct Deferred {
    pub ops: Vec<Op>,
    pub coeffs: Vec<i32>,
}

#[derive(Clone, Copy)]
pub enum Op {
    Predict { c: u8, x: u32, y: u32, log2: u8, mode: u8 },
    /// kind: 0 DCT, 1 DST, 2 transform skip, 3 transquant bypass
    Residual { c: u8, x: u32, y: u32, log2: u8, kind: u8, max_x: u8, max_y: u8, at: u32 },
    Inter { x: u32, y: u32, w: u8, h: u8, seg: u32, mv: MvField },
}

/// Scratch space of the reconstruction.
pub struct Work {
    pub refs: [i32; 129],
    pub buf: Vec<i32>,
    pub mc: inter::Scratch,
}

impl Work {
    pub fn new() -> Work {
        Work { refs: [0; 129], buf: vec![0; 32 * 32], mc: inter::Scratch::new() }
    }
}

impl Default for Work {
    fn default() -> Self {
        Work::new()
    }
}

/// Does the deferred work of `d` in order.
pub fn run_deferred(p: &PicCtx, d: &Deferred, w: &mut Work) -> Result<()> {
    for op in &d.ops {
        match *op {
            Op::Predict { c, x, y, log2, mode } => predict_block(p, &mut w.refs, c as usize, x as usize, y as usize, log2 as u32, mode as u32)?,
            Op::Residual { c, x, y, log2, kind, max_x, max_y, at } => {
                let n = 1usize << log2;
                let (mx, my) = (max_x as usize, max_y as usize);
                let buf = &mut w.buf[..n * n];
                buf.fill(0);
                let mut k = at as usize;
                for row in 0..=my {
                    let src = d.coeffs.get(k..k + mx + 1).ok_or_else(|| bad("deferred coefficients are missing"))?;
                    buf[row * n..row * n + mx + 1].copy_from_slice(src);
                    k += mx + 1;
                }
                reconstruct(p, buf, c as usize, x as usize, y as usize, log2 as u32, kind, mx, my)?;
            }
            Op::Inter { x, y, w: bw, h: bh, seg, mv } => inter::predict(p, seg as usize, x as usize, y as usize, bw as usize, bh as usize, mv, &mut w.mc)?,
        }
    }
    Ok(())
}

/// Adds a residual (scaled coefficients `coeffs`, n x n) to the prediction at (x0, y0).
fn reconstruct(p: &PicCtx, coeffs: &[i32], c: usize, x0: usize, y0: usize, log2: u32, kind: u8, max_x: usize, max_y: usize) -> Result<()> {
    let n = 1usize << log2;
    let bd = if c == 0 { p.seq.bd_y } else { p.seq.bd_c };
    p.pic.at(c, x0, y0 + n - 1, n).ok_or_else(|| bad("a block lies outside its picture"))?;
    let dst = p.pic.at(c, x0, y0, n).ok_or_else(|| bad("a block lies outside its picture"))?;
    let stride = p.pic.stride[c];
    // SAFETY: both the first and the last row of the block are inside the plane (checked above)
    unsafe {
        match kind {
            3 => transform::bypass_add(coeffs, n, bd, dst, stride),
            2 => transform::skip_add(coeffs, n, bd, dst, stride),
            k => transform::inverse_add(coeffs, n, max_x, max_y, k == 1, bd, dst, stride),
        }
    }
    Ok(())
}

pub struct CtuDecoder<'p, 'd> {
    p: &'p PicCtx<'p>,
    sh: &'p SliceHeader,
    seg: u32,
    pub cabac: Cabac<'d>,
    pub ctx: Contexts,
    /// QpY of the last coding unit decoded (qPY_PREV for the next quantization group)
    pub last_qpy: i32,
    qpy_prev: i32,
    cu_qp_delta_coded: bool,
    cu_qp_delta: i32,
    qpy: i32,
    log2_min_qg: u32,
    // the current coding unit
    cu_bypass: bool,
    cu_intra: bool,
    cu_x: usize,
    cu_y: usize,
    cu_log2: u32,
    cu_depth: u32,
    chroma_mode: u32,
    coeffs: [i32; 32 * 32],
    work: Work,
    /// Some: reconstruction is listed here for another thread instead of done now
    pub defer: Option<Deferred>,
}

impl<'p, 'd> CtuDecoder<'p, 'd> {
    pub fn new(p: &'p PicCtx<'p>, seg: u32, data: &'d [u8], ctx: Contexts, last_qpy: i32) -> Self {
        let sh = &p.segs[seg as usize];
        CtuDecoder {
            p,
            sh,
            seg,
            cabac: Cabac::new(data),
            ctx,
            last_qpy,
            qpy_prev: last_qpy,
            cu_qp_delta_coded: false,
            cu_qp_delta: 0,
            qpy: last_qpy,
            log2_min_qg: p.seq.log2_ctb.saturating_sub(p.pps.diff_cu_qp_delta_depth),
            cu_bypass: false,
            cu_intra: true,
            cu_x: 0,
            cu_y: 0,
            cu_log2: 3,
            cu_depth: 0,
            chroma_mode: 0,
            coeffs: [0; 32 * 32],
            work: Work::new(),
            defer: None,
        }
    }

    pub fn restart(&mut self, data: &'d [u8]) {
        self.cabac = Cabac::new(data);
    }

    /// coding_tree_unit() for the CTB at raster address rs; returns end_of_slice_segment_flag.
    pub fn ctu(&mut self, rs: usize) -> Result<bool> {
        let g = self.p.geo;
        self.p.pic.set_slice_of(rs, self.seg);
        let rx = rs % g.wctb;
        let ry = rs / g.wctb;
        if self.sh.sao_luma || self.sh.sao_chroma {
            self.sao(rs, rx, ry);
        }
        self.quadtree(rx << g.log2_ctb, ry << g.log2_ctb, g.log2_ctb, 0)?;
        let end = self.cabac.terminate() == 1;
        if self.cabac.overrun() {
            return Err(bad("an HEVC slice is cut short or damaged"));
        }
        Ok(end)
    }

    /// end_of_subset_one_bit; the next substream's data starts at the next byte, returned.
    pub fn end_of_subset(&mut self) -> Result<&'d [u8]> {
        if self.cabac.terminate() != 1 {
            return Err(bad("an HEVC slice is damaged (a substream doesn't end where it should)"));
        }
        let pos = self.cabac.aligned_position();
        Ok(self.cabac.data().get(pos..).unwrap_or(&[]))
    }

    pub fn reset_qp(&mut self) {
        self.last_qpy = self.sh.qp;
    }

    // ---- SAO (7.3.8.3, 7.4.9.3)

    fn sao(&mut self, rs: usize, rx: usize, ry: usize) {
        let g = self.p.geo;
        let slice_addr = self.sh.slice_addr as usize;
        let mut merge_left = false;
        let mut merge_up = false;
        if rx > 0 && rs > slice_addr && g.tile_id[rs] == g.tile_id[rs - 1] {
            merge_left = self.cabac.bin(&mut self.ctx.0[ctx::SAO_MERGE]) == 1;
        }
        if ry > 0 && !merge_left && rs - g.wctb >= slice_addr && g.tile_id[rs] == g.tile_id[rs - g.wctb] {
            merge_up = self.cabac.bin(&mut self.ctx.0[ctx::SAO_MERGE]) == 1;
        }
        if merge_left {
            let v = self.p.pic.sao_at(rs - 1);
            self.p.pic.set_sao(rs, v);
            return;
        }
        if merge_up {
            let v = self.p.pic.sao_at(rs - g.wctb);
            self.p.pic.set_sao(rs, v);
            return;
        }
        let mut out = [SaoComp::default(); 3];
        let comps = if g.chroma { 3 } else { 1 };
        for c in 0..comps {
            if !((self.sh.sao_luma && c == 0) || (self.sh.sao_chroma && c > 0)) {
                continue;
            }
            let kind = if c == 2 {
                out[1].kind
            } else if self.cabac.bin(&mut self.ctx.0[ctx::SAO_TYPE]) == 0 {
                0
            } else if self.cabac.bypass() == 0 {
                1
            } else {
                2
            };
            out[c].kind = kind;
            if kind == 0 {
                continue;
            }
            let bd = if c == 0 { self.p.seq.bd_y } else { self.p.seq.bd_c };
            let cmax = (1 << (bd.min(10) - 5)) - 1;
            let mut abs = [0i32; 4];
            for a in abs.iter_mut() {
                let mut v = 0;
                while v < cmax && self.cabac.bypass() == 1 {
                    v += 1;
                }
                *a = v;
            }
            if kind == 1 {
                for a in abs.iter_mut() {
                    if *a != 0 && self.cabac.bypass() == 1 {
                        *a = -*a;
                    }
                }
                out[c].class = self.cabac.bypass_bits(5) as u8;
            } else {
                abs[2] = -abs[2];
                abs[3] = -abs[3];
                // Cr shares Cb's edge class
                out[c].class = if c < 2 { self.cabac.bypass_bits(2) as u8 } else { out[1].class };
            }
            for (o, &a) in out[c].offsets[1..].iter_mut().zip(abs.iter()) {
                *o = a as i8; // log2_sao_offset_scale is 0 without range extensions
            }
        }
        self.p.pic.set_sao(rs, out);
    }

    // ---- coding quadtree (7.3.8.4)

    fn quadtree(&mut self, x0: usize, y0: usize, log2: u32, depth: u32) -> Result<()> {
        let p = self.p;
        let g = p.geo;
        let size = 1usize << log2;
        let split = if x0 + size <= g.width && y0 + size <= g.height && log2 > p.seq.log2_min_cb {
            let mut inc = 0;
            if p.avail(x0, y0, x0 as isize - 1, y0 as isize) && p.pic.get4(p.pic.depth, p.i4(x0 - 1, y0)) as u32 > depth {
                inc += 1;
            }
            if p.avail(x0, y0, x0 as isize, y0 as isize - 1) && p.pic.get4(p.pic.depth, p.i4(x0, y0 - 1)) as u32 > depth {
                inc += 1;
            }
            self.cabac.bin(&mut self.ctx.0[ctx::SPLIT_CU + inc]) == 1
        } else {
            log2 > p.seq.log2_min_cb
        };
        if p.pps.cu_qp_delta && log2 >= self.log2_min_qg {
            self.cu_qp_delta_coded = false;
            self.cu_qp_delta = 0;
        }
        if log2 >= self.log2_min_qg {
            self.qpy_prev = self.last_qpy;
        }
        if split {
            let h = size / 2;
            self.quadtree(x0, y0, log2 - 1, depth + 1)?;
            if x0 + h < g.width {
                self.quadtree(x0 + h, y0, log2 - 1, depth + 1)?;
            }
            if y0 + h < g.height {
                self.quadtree(x0, y0 + h, log2 - 1, depth + 1)?;
            }
            if x0 + h < g.width && y0 + h < g.height {
                self.quadtree(x0 + h, y0 + h, log2 - 1, depth + 1)?;
            }
            Ok(())
        } else {
            self.coding_unit(x0, y0, log2, depth)
        }
    }

    /// 8.6.1: qPY_PRED for the quantization group holding the coding unit at (x, y).
    fn qp_pred(&self, x: usize, y: usize) -> i32 {
        let p = self.p;
        let mask = (1usize << self.log2_min_qg) - 1;
        let (xq, yq) = (x & !mask, y & !mask);
        let ctb_mask = p.geo.ctb - 1;
        let a = if xq & ctb_mask != 0 { p.pic.qp_at(p.i4(xq - 1, yq)) } else { self.qpy_prev };
        let b = if yq & ctb_mask != 0 { p.pic.qp_at(p.i4(xq, yq - 1)) } else { self.qpy_prev };
        (a + b + 1) >> 1
    }

    fn set_cu_qp(&mut self) {
        let qp_bd = 6 * (self.p.seq.bd_y as i32 - 8);
        let pred = self.qp_pred(self.cu_x, self.cu_y);
        self.qpy = ((pred + self.cu_qp_delta + 52 + 2 * qp_bd) % (52 + qp_bd)) - qp_bd;
    }

    // ---- coding unit (7.3.8.5)

    fn coding_unit(&mut self, x0: usize, y0: usize, log2: u32, depth: u32) -> Result<()> {
        let p = self.p;
        let seq = p.seq;
        let g = p.geo;
        self.cu_x = x0;
        self.cu_y = y0;
        self.cu_log2 = log2;
        self.cu_depth = depth;
        let n = 1usize << log2;
        self.cu_bypass = p.pps.transquant_bypass && self.cabac.bin(&mut self.ctx.0[ctx::TRANSQUANT_BYPASS]) == 1;
        let inter_slice = self.sh.slice_type != SLICE_I;
        let mut skip = false;
        if inter_slice {
            let mut inc = 0;
            if p.avail(x0, y0, x0 as isize - 1, y0 as isize) && p.pic.get4(p.pic.flags, p.i4(x0 - 1, y0)) & F_SKIP != 0 {
                inc += 1;
            }
            if p.avail(x0, y0, x0 as isize, y0 as isize - 1) && p.pic.get4(p.pic.flags, p.i4(x0, y0 - 1)) & F_SKIP != 0 {
                inc += 1;
            }
            skip = self.cabac.bin(&mut self.ctx.0[ctx::CU_SKIP + inc]) == 1;
        }
        p.fill4(p.pic.depth, x0, y0, n, n, depth as u8);
        self.set_cu_qp();
        let keep = if self.cu_bypass { F_PCM_LF_OFF } else { 0 };
        let mut keep_pcm = 0;
        if skip {
            self.cu_intra = false;
            p.fill4(p.pic.flags, x0, y0, n, n, F_INTER | F_SKIP | keep);
            p.fill4(p.pic.mode, x0, y0, n, n, 1);
            self.prediction_unit(x0, y0, n, x0, y0, n, n, 0, PART_2NX2N, true)?;
            self.mark_tu_edges(x0, y0, n);
        } else {
            let intra = !inter_slice || self.cabac.bin(&mut self.ctx.0[ctx::PRED_MODE]) == 1;
            self.cu_intra = intra;
            let part = if !intra || log2 == seq.log2_min_cb { self.part_mode(intra, log2) } else { PART_2NX2N };
            if intra {
                p.fill4(p.pic.flags, x0, y0, n, n, keep);
                keep_pcm = self.intra_cu(x0, y0, log2, part == PART_NXN)?;
            } else {
                p.fill4(p.pic.flags, x0, y0, n, n, F_INTER | keep);
                p.fill4(p.pic.mode, x0, y0, n, n, 1);
                let (h2, q) = (n / 2, n / 4);
                let pus: &[(usize, usize, usize, usize)] = match part {
                    PART_2NX2N => &[(0, 0, n, n)],
                    PART_2NXN => &[(0, 0, n, h2), (0, h2, n, h2)],
                    PART_NX2N => &[(0, 0, h2, n), (h2, 0, h2, n)],
                    PART_2NXNU => &[(0, 0, n, q), (0, q, n, n - q)],
                    PART_2NXND => &[(0, 0, n, n - q), (0, n - q, n, q)],
                    PART_NLX2N => &[(0, 0, q, n), (q, 0, n - q, n)],
                    PART_NRX2N => &[(0, 0, n - q, n), (n - q, 0, q, n)],
                    _ => &[(0, 0, h2, h2), (h2, 0, h2, h2), (0, h2, h2, h2), (h2, h2, h2, h2)],
                };
                let mut merge0 = false;
                for (k, &(dx, dy, w, h)) in pus.iter().enumerate() {
                    let m = self.prediction_unit(x0, y0, n, x0 + dx, y0 + dy, w, h, k, part, false)?;
                    if k == 0 {
                        merge0 = m;
                    }
                }
                self.mark_pu_edges(x0, y0, n, part);
                let root_cbf = if part == PART_2NX2N && merge0 { true } else { self.cabac.bin(&mut self.ctx.0[ctx::RQT_ROOT_CBF]) == 1 };
                if root_cbf {
                    let inter_split = seq.max_th_inter == 0 && part != PART_2NX2N;
                    self.transform_tree(x0, y0, x0, y0, log2, 0, 0, seq.max_th_inter, false, inter_split, [true, true])?;
                } else {
                    self.mark_tu_edges(x0, y0, n);
                }
            }
        }
        // the final QpY (after any cu_qp_delta) for the whole coding unit
        let (x4, y4) = (x0 >> 2, y0 >> 2);
        let n4 = (n >> 2).max(1);
        for j in 0..n4 {
            for i in 0..n4 {
                p.pic.set_qp((y4 + j) * g.w4 + x4 + i, self.qpy);
            }
        }
        if keep_pcm != 0 {
            p.or4(p.pic.flags, x0, y0, n, n, keep_pcm);
        }
        self.last_qpy = self.qpy;
        Ok(())
    }

    /// part_mode (Table 9-43, 9.3.4.2.2).
    fn part_mode(&mut self, intra: bool, log2: u32) -> u8 {
        let c = ctx::PART_MODE;
        if self.cabac.bin(&mut self.ctx.0[c]) == 1 {
            return PART_2NX2N;
        }
        if intra {
            return PART_NXN;
        }
        let seq = self.p.seq;
        if log2 == seq.log2_min_cb {
            if self.cabac.bin(&mut self.ctx.0[c + 1]) == 1 {
                return PART_2NXN;
            }
            if log2 == 3 {
                return PART_NX2N;
            }
            return if self.cabac.bin(&mut self.ctx.0[c + 2]) == 1 { PART_NX2N } else { PART_NXN };
        }
        let horizontal = self.cabac.bin(&mut self.ctx.0[c + 1]) == 1;
        if !seq.amp {
            return if horizontal { PART_2NXN } else { PART_NX2N };
        }
        if self.cabac.bin(&mut self.ctx.0[c + 3]) == 1 {
            return if horizontal { PART_2NXN } else { PART_NX2N };
        }
        let second = self.cabac.bypass() == 1;
        match (horizontal, second) {
            (true, false) => PART_2NXNU,
            (true, true) => PART_2NXND,
            (false, false) => PART_NLX2N,
            (false, true) => PART_NRX2N,
        }
    }

    /// An intra coding unit after its part_mode: PCM, or the prediction modes and the transform tree. Returns the flag
    /// the filters keep a PCM block with (or 0).
    fn intra_cu(&mut self, x0: usize, y0: usize, log2: u32, nxn: bool) -> Result<u8> {
        let p = self.p;
        let seq = p.seq;
        let g = p.geo;
        let n = 1usize << log2;
        let pcm = match seq.pcm {
            Some((_, _, lo, hi, _)) => !nxn && log2 >= lo && log2 <= hi && self.cabac.terminate() == 1,
            None => false,
        };
        if pcm {
            self.pcm_sample(x0, y0, log2)?;
            p.fill4(p.pic.mode, x0, y0, n, n, 1);
            return Ok(if seq.pcm.is_some_and(|c| c.4) { F_PCM_LF_OFF } else { 0 });
        }
        let parts = if nxn { 2 } else { 1 };
        let pb = n / parts;
        let mut prev = [false; 4];
        for f in prev.iter_mut().take(parts * parts) {
            *f = self.cabac.bin(&mut self.ctx.0[ctx::PREV_INTRA_LUMA]) == 1;
        }
        for (k, &from_mpm) in prev.iter().enumerate().take(parts * parts) {
            let xp = x0 + (k % 2) * pb;
            let yp = y0 + (k / 2) * pb;
            let mpm_or_rem = if from_mpm {
                let mut idx = 0;
                while idx < 2 && self.cabac.bypass() == 1 {
                    idx += 1;
                }
                (true, idx)
            } else {
                (false, self.cabac.bypass_bits(5))
            };
            let mode = self.luma_mode(xp, yp, mpm_or_rem);
            p.fill4(p.pic.mode, xp, yp, pb, pb, mode as u8);
        }
        if g.chroma {
            let icpm = if self.cabac.bin(&mut self.ctx.0[ctx::CHROMA_PRED]) == 0 { 4 } else { self.cabac.bypass_bits(2) };
            let luma = p.pic.get4(p.pic.mode, p.i4(x0, y0)) as u32;
            self.chroma_mode = match icpm {
                4 => luma,
                _ => {
                    let m = [0, 26, 10, 1][icpm as usize];
                    if m == luma {
                        34
                    } else {
                        m
                    }
                }
            };
        }
        let max_depth = seq.max_th_intra + nxn as u32;
        self.transform_tree(x0, y0, x0, y0, log2, 0, 0, max_depth, nxn, false, [true, true])?;
        Ok(0)
    }

    /// 8.4.2: IntraPredModeY of the prediction block at (xp, yp).
    fn luma_mode(&self, xp: usize, yp: usize, (mpm, v): (bool, u32)) -> u32 {
        let p = self.p;
        let cand = |xn: isize, yn: isize, is_b: bool| -> u32 {
            if !p.avail(xp, yp, xn, yn) {
                return 1;
            }
            if is_b && (yn as usize) < ((yp >> p.geo.log2_ctb) << p.geo.log2_ctb) {
                return 1;
            }
            let k = p.i4(xn as usize, yn as usize);
            if p.pic.get4(p.pic.flags, k) & F_INTER != 0 {
                return 1;
            }
            p.pic.get4(p.pic.mode, k) as u32
        };
        let a = cand(xp as isize - 1, yp as isize, false);
        let b = cand(xp as isize, yp as isize - 1, true);
        let mut list = if a == b {
            if a < 2 {
                [0, 1, 26]
            } else {
                [a, 2 + ((a + 29) % 32), 2 + ((a - 2 + 1) % 32)]
            }
        } else {
            let c = if a != 0 && b != 0 {
                0
            } else if a != 1 && b != 1 {
                1
            } else {
                26
            };
            [a, b, c]
        };
        if mpm {
            return list[v as usize];
        }
        list.sort_unstable();
        let mut m = v;
        for &c in list.iter() {
            if m >= c {
                m += 1;
            }
        }
        m
    }

    fn pcm_sample(&mut self, x0: usize, y0: usize, log2: u32) -> Result<()> {
        let p = self.p;
        let Some((pbd_y, pbd_c, _, _, _)) = p.seq.pcm else { return Err(bad("PCM without PCM parameters")) };
        let data = self.cabac.data();
        let start = self.cabac.aligned_position();
        let n = 1usize << log2;
        let mut bits = crate::h264::Bits::new(data.get(start..).unwrap_or(&[]));
        let read_block = |bits: &mut crate::h264::Bits, c: usize, x: usize, y: usize, size: usize, pcm_bd: u32, bd: u32| -> Result<()> {
            if pcm_bd > bd {
                return Err(bad("PCM samples are deeper than the picture"));
            }
            for j in 0..size {
                let row = p.pic.at(c, x, y + j, size).ok_or_else(|| bad("a PCM block lies outside its picture"))?;
                for i in 0..size {
                    let v = bits.u(pcm_bd)? << (bd - pcm_bd);
                    // SAFETY: `row` is valid for `size` samples (checked by at())
                    unsafe { *row.add(i) = v as u16 };
                }
            }
            Ok(())
        };
        read_block(&mut bits, 0, x0, y0, n, pbd_y, p.seq.bd_y)?;
        if p.geo.chroma {
            read_block(&mut bits, 1, x0 / 2, y0 / 2, n / 2, pbd_c, p.seq.bd_c)?;
            read_block(&mut bits, 2, x0 / 2, y0 / 2, n / 2, pbd_c, p.seq.bd_c)?;
        }
        // 9.3.2.6: the arithmetic decoder starts again after the samples
        let end = start + bits.pos().div_ceil(8);
        self.cabac = Cabac::new(data.get(end..).unwrap_or(&[]));
        self.mark_tu_edges(x0, y0, n);
        Ok(())
    }

    // ---- prediction units (7.3.8.6, 7.3.8.9) and their motion (8.5.3.2)

    fn prediction_unit(&mut self, xc: usize, yc: usize, ncb: usize, xp: usize, yp: usize, w: usize, h: usize, part_idx: usize, part: u8, skip: bool) -> Result<bool> {
        let p = self.p;
        let sh = self.sh;
        let seg = self.seg as usize;
        let merge = skip || self.cabac.bin(&mut self.ctx.0[ctx::MERGE_FLAG]) == 1;
        let m = if merge {
            let mut idx = 0;
            if sh.max_merge > 1 && self.cabac.bin(&mut self.ctx.0[ctx::MERGE_IDX]) == 1 {
                idx = 1;
                while idx < sh.max_merge - 1 && self.cabac.bypass() == 1 {
                    idx += 1;
                }
            }
            mv::merge(p, seg, xc, yc, ncb, xp, yp, w, h, part_idx, part, idx)
        } else {
            let mut idc = PRED_L0;
            if sh.slice_type == SLICE_B {
                idc = if w + h != 12 && self.cabac.bin(&mut self.ctx.0[ctx::INTER_PRED + (self.cu_depth as usize).min(3)]) == 1 {
                    PRED_BI
                } else if self.cabac.bin(&mut self.ctx.0[ctx::INTER_PRED + 4]) == 1 {
                    PRED_L1
                } else {
                    PRED_L0
                };
            }
            let mut ref_idx = [-1i8; 2];
            let mut mvd = [[0i32; 2]; 2];
            let mut flag = [0u32; 2];
            for l in 0..2 {
                let used = if l == 0 { idc != PRED_L1 } else { idc != PRED_L0 };
                if !used {
                    continue;
                }
                ref_idx[l] = self.ref_idx(sh.num_ref[l]) as i8;
                if l == 1 && sh.mvd_l1_zero && idc == PRED_BI {
                    mvd[1] = [0, 0];
                } else {
                    mvd[l] = self.mvd_coding()?;
                }
                flag[l] = self.cabac.bin(&mut self.ctx.0[ctx::MVP_FLAG]);
            }
            let mut m = MvField::default();
            for l in 0..2 {
                if ref_idx[l] < 0 {
                    continue;
                }
                let mvp = mv::amvp(p, seg, xc, yc, ncb, xp, yp, w, h, part_idx, l, ref_idx[l], flag[l]);
                m.ref_idx[l] = ref_idx[l];
                m.mv[l] = [(mvp[0] as i32 + mvd[l][0]) as i16, (mvp[1] as i32 + mvd[l][1]) as i16];
            }
            m
        };
        // the motion of every 4x4 block of the prediction unit
        let (w4, h4) = (w >> 2, h >> 2);
        for j in 0..h4 {
            let row = ((yp >> 2) + j) * p.geo.w4 + (xp >> 2);
            for i in 0..w4 {
                p.pic.set_mv(row + i, m);
            }
        }
        if let Some(d) = self.defer.as_mut() {
            d.ops.push(Op::Inter { x: xp as u32, y: yp as u32, w: w as u8, h: h as u8, seg: self.seg, mv: m });
        } else {
            inter::predict(p, seg, xp, yp, w, h, m, &mut self.work.mc)?;
        }
        Ok(merge)
    }

    /// ref_idx_lX: truncated Rice with cMax num_ref - 1, the first two bins in contexts, the rest bypass.
    fn ref_idx(&mut self, num_ref: usize) -> usize {
        if num_ref <= 1 {
            return 0;
        }
        let max = num_ref - 1;
        let mut i = 0;
        while i < max {
            let b = if i < 2 { self.cabac.bin(&mut self.ctx.0[ctx::REF_IDX + i]) } else { self.cabac.bypass() };
            if b == 0 {
                break;
            }
            i += 1;
        }
        i
    }

    /// mvd_coding( ) (7.3.8.9): MvdLX.
    fn mvd_coding(&mut self) -> Result<[i32; 2]> {
        let g0 = [self.cabac.bin(&mut self.ctx.0[ctx::MVD_GT0]) == 1, self.cabac.bin(&mut self.ctx.0[ctx::MVD_GT0]) == 1];
        let mut g1 = [false; 2];
        for k in 0..2 {
            if g0[k] {
                g1[k] = self.cabac.bin(&mut self.ctx.0[ctx::MVD_GT1]) == 1;
            }
        }
        let mut out = [0i32; 2];
        for k in 0..2 {
            if !g0[k] {
                continue;
            }
            let mut abs = 1i32;
            if g1[k] {
                abs = 2 + self.eg1()?;
            }
            out[k] = if self.cabac.bypass() == 1 { -abs } else { abs };
        }
        Ok(out)
    }

    /// abs_mvd_minus2: a first order Exp-Golomb code in bypass bins (9.3.3.12).
    fn eg1(&mut self) -> Result<i32> {
        let mut k = 1u32;
        let mut v = 0i64;
        while self.cabac.bypass() == 1 {
            v += 1 << k;
            k += 1;
            if k > 16 {
                return Err(bad("an HEVC slice is damaged (a motion vector difference is too long)"));
            }
        }
        let mut left = k;
        let mut suffix = 0i64;
        while left > 0 {
            let take = left.min(16);
            suffix = (suffix << take) | self.cabac.bypass_bits(take) as i64;
            left -= take;
        }
        let v = v + suffix;
        if v > 32766 {
            return Err(bad("an HEVC slice is damaged (a motion vector difference is too large)"));
        }
        Ok(v as i32)
    }

    // ---- transform tree (7.3.8.8) and unit (7.3.8.10)

    fn transform_tree(
        &mut self,
        x0: usize,
        y0: usize,
        xb: usize,
        yb: usize,
        log2: u32,
        depth: u32,
        blk: u32,
        max_depth: u32,
        intra_split: bool,
        inter_split: bool,
        parent_cbf: [bool; 2],
    ) -> Result<()> {
        let seq = self.p.seq;
        let chroma = self.p.geo.chroma;
        let split = if log2 <= seq.log2_max_tb && log2 > seq.log2_min_tb && depth < max_depth && !(intra_split && depth == 0) {
            self.cabac.bin(&mut self.ctx.0[ctx::SPLIT_TRANSFORM + 5 - log2 as usize]) == 1
        } else {
            log2 > seq.log2_max_tb || (intra_split && depth == 0) || (inter_split && depth == 0)
        };
        let mut cbf_c = [false, false];
        if log2 > 2 && chroma {
            for (k, cb) in cbf_c.iter_mut().enumerate() {
                if depth == 0 || parent_cbf[k] {
                    *cb = self.cabac.bin(&mut self.ctx.0[ctx::CBF_CHROMA + depth as usize]) == 1;
                }
            }
        } else if log2 == 2 && chroma {
            cbf_c = parent_cbf; // 4x4 luma: chroma goes with the parent (cbfDepthC)
        }
        if split {
            let h = 1usize << (log2 - 1);
            self.transform_tree(x0, y0, x0, y0, log2 - 1, depth + 1, 0, max_depth, intra_split, inter_split, cbf_c)?;
            self.transform_tree(x0 + h, y0, x0, y0, log2 - 1, depth + 1, 1, max_depth, intra_split, inter_split, cbf_c)?;
            self.transform_tree(x0, y0 + h, x0, y0, log2 - 1, depth + 1, 2, max_depth, intra_split, inter_split, cbf_c)?;
            self.transform_tree(x0 + h, y0 + h, x0, y0, log2 - 1, depth + 1, 3, max_depth, intra_split, inter_split, cbf_c)?;
            return Ok(());
        }
        let cbf_luma = if self.cu_intra || depth != 0 || cbf_c[0] || cbf_c[1] {
            self.cabac.bin(&mut self.ctx.0[ctx::CBF_LUMA + (depth == 0) as usize]) == 1
        } else {
            true
        };
        self.transform_unit(x0, y0, xb, yb, log2, blk, cbf_luma, cbf_c)
    }

    fn transform_unit(&mut self, x0: usize, y0: usize, xb: usize, yb: usize, log2: u32, blk: u32, cbf_luma: bool, cbf_c: [bool; 2]) -> Result<()> {
        let p = self.p;
        let chroma = p.geo.chroma;
        if (cbf_luma || (chroma && (cbf_c[0] || cbf_c[1]))) && p.pps.cu_qp_delta && !self.cu_qp_delta_coded {
            // delta_qp() (7.3.8.14)
            let mut v = 0i32;
            while v < 5 && self.cabac.bin(&mut self.ctx.0[ctx::CU_QP_DELTA + (v > 0) as usize]) == 1 {
                v += 1;
            }
            if v == 5 {
                let mut k = 0;
                while self.cabac.bypass() == 1 {
                    k += 1;
                    if k > 16 {
                        return Err(bad("an HEVC slice is damaged (cu_qp_delta_abs)"));
                    }
                }
                v += ((1 << k) - 1) + self.cabac.bypass_bits(k) as i32;
            }
            if v != 0 && self.cabac.bypass() == 1 {
                v = -v;
            }
            let qp_bd = 6 * (p.seq.bd_y as i32 - 8);
            if v < -(26 + qp_bd / 2) || v > 25 + qp_bd / 2 {
                return Err(bad("an HEVC slice is damaged (cu_qp_delta out of range)"));
            }
            self.cu_qp_delta_coded = true;
            self.cu_qp_delta = v;
            self.set_cu_qp();
        }
        let n = 1usize << log2;
        let intra = self.cu_intra;
        // luma: prediction (intra only: inter samples are predicted already), then the residual
        let mode_y = if intra { p.pic.get4(p.pic.mode, p.i4(x0, y0)) as u32 } else { 1 };
        if intra {
            self.predict(0, x0, y0, log2, mode_y)?;
        }
        if cbf_luma {
            self.residual(0, x0, y0, log2, mode_y)?;
            p.or4(p.pic.flags, x0, y0, n, n, F_NZ);
        }
        self.mark_tu_edges(x0, y0, n);
        if chroma {
            let mode_c = if intra { self.chroma_mode } else { 1 };
            if log2 > 2 {
                let (xc, yc) = (x0 / 2, y0 / 2);
                for c in 1..3 {
                    if intra {
                        self.predict(c, xc, yc, log2 - 1, mode_c)?;
                    }
                    if cbf_c[c - 1] {
                        self.residual(c, xc, yc, log2 - 1, mode_c)?;
                    }
                }
            } else if blk == 3 {
                let (xc, yc) = (xb / 2, yb / 2);
                for c in 1..3 {
                    if intra {
                        self.predict(c, xc, yc, 2, mode_c)?;
                    }
                    if cbf_c[c - 1] {
                        self.residual(c, xc, yc, 2, mode_c)?;
                    }
                }
            }
        }
        Ok(())
    }

    // ---- deblocking edges (8.7.2.2, 8.7.2.3): transform and prediction block edges on the 8x8 grid

    /// filterEdgeFlag of a coding block's left (vertical) or top edge at (x, y).
    fn edge_filtered(&self, x: usize, y: usize, vertical: bool) -> bool {
        let p = self.p;
        if (vertical && x == 0) || (!vertical && y == 0) {
            return false;
        }
        let g = p.geo;
        let here = g.ctb_of(x, y);
        let there = if vertical { g.ctb_of(x - 1, y) } else { g.ctb_of(x, y - 1) };
        if here == there {
            return true;
        }
        if !p.pps.loop_filter_across_tiles && g.tile_id[here] != g.tile_id[there] {
            return false;
        }
        // a picture of one slice segment has every CTB in it (and its tiles may be decoded at once, so a CTB of
        // another tile may not be marked yet)
        if !self.sh.loop_filter_across_slices && p.segs.len() > 1 {
            let s = p.pic.slice_of(there);
            if s == u32::MAX || p.segs[s as usize].slice_addr != self.sh.slice_addr {
                return false;
            }
        }
        true
    }

    fn mark_tu_edges(&self, x0: usize, y0: usize, n: usize) {
        if self.sh.deblocking_disabled {
            return;
        }
        let p = self.p;
        let n4 = (n >> 2).max(1);
        if x0 & 7 == 0 && (x0 != self.cu_x || self.edge_filtered(x0, y0, true)) {
            for j in 0..n4 {
                let k = p.i4(x0, y0 + 4 * j);
                let v = p.pic.get4(p.pic.edges, k);
                p.pic.set4(p.pic.edges, k, v | E_VER);
            }
        }
        if y0 & 7 == 0 && (y0 != self.cu_y || self.edge_filtered(x0, y0, false)) {
            for i in 0..n4 {
                let k = p.i4(x0 + 4 * i, y0);
                let v = p.pic.get4(p.pic.edges, k);
                p.pic.set4(p.pic.edges, k, v | E_HOR);
            }
        }
    }

    /// The prediction block edges inside a coding unit (8.7.2.3), where they lie on the 8x8 grid.
    fn mark_pu_edges(&self, x0: usize, y0: usize, n: usize, part: u8) {
        if self.sh.deblocking_disabled {
            return;
        }
        let p = self.p;
        let vert = match part {
            PART_NX2N | PART_NXN => Some(n / 2),
            PART_NLX2N => Some(n / 4),
            PART_NRX2N => Some(3 * n / 4),
            _ => None,
        };
        let hor = match part {
            PART_2NXN | PART_NXN => Some(n / 2),
            PART_2NXNU => Some(n / 4),
            PART_2NXND => Some(3 * n / 4),
            _ => None,
        };
        if let Some(d) = vert {
            if (x0 + d) & 7 == 0 {
                p.or4(p.pic.edges, x0 + d, y0, 4, n, P_VER);
            }
        }
        if let Some(d) = hor {
            if (y0 + d) & 7 == 0 {
                p.or4(p.pic.edges, x0, y0 + d, n, 4, P_HOR);
            }
        }
    }

    // ---- intra prediction of one block (8.4.4.2.1, 8.4.4.2.2)

    fn predict(&mut self, c: usize, x: usize, y: usize, log2: u32, mode: u32) -> Result<()> {
        if let Some(d) = self.defer.as_mut() {
            d.ops.push(Op::Predict { c: c as u8, x: x as u32, y: y as u32, log2: log2 as u8, mode: mode as u8 });
            return Ok(());
        }
        predict_block(self.p, &mut self.work.refs, c, x, y, log2, mode)
    }
}

/// Intra prediction of one block (8.4.4.2): its neighbours (substituted where they aren't available, or are inter
/// coded with constrained_intra_pred_flag) and the predicted samples written into the picture.
fn predict_block(p: &PicCtx, r: &mut [i32; 129], c: usize, x: usize, y: usize, log2: u32, mode: u32) -> Result<()> {
    let n = 1usize << log2;
    let (sub, unit) = if c == 0 { (1usize, 4usize) } else { (2, 2) };
    let (xy, yy) = (x * sub, y * sub); // luma position of the block
    let bd = if c == 0 { p.seq.bd_y } else { p.seq.bd_c };
    let constrained = p.pps.constrained_intra_pred;
    let usable = |xn: isize, yn: isize| -> bool {
        p.avail(xy, yy, xn, yn) && !(constrained && p.pic.get4(p.pic.flags, p.i4(xn as usize, yn as usize)) & F_INTER != 0)
    };
    let mut avail = [false; 129];
    let mut any = false;
    let mut all = true;
    // left column, bottom (y = 2N - 1) to top, in units sharing one availability
    let units = 2 * n / unit;
    for k in 0..units {
        let yk = y + 2 * n - unit * (k + 1); // top sample of the unit
        if usable(xy as isize - 1, (yk * sub) as isize) {
            let base = p.pic.at(c, x - 1, yk, 1).ok_or_else(|| bad("a block's neighbour lies outside its picture"))?;
            p.pic.at(c, x - 1, yk + unit - 1, 1).ok_or_else(|| bad("a block's neighbour lies outside its picture"))?;
            let s = p.pic.stride[c];
            for u in 0..unit {
                // index of p[-1][yk + u] is 2N - 1 - (yk - y + u)
                let idx = 2 * n - 1 - (yk - y + u);
                // SAFETY: rows yk..yk + unit of column x - 1 are inside the plane (checked above)
                r[idx] = unsafe { *base.add(u * s) } as i32;
                avail[idx] = true;
            }
            any = true;
        } else {
            all = false;
        }
    }
    // corner
    if usable(xy as isize - 1, yy as isize - 1) {
        let ptr = p.pic.at(c, x - 1, y - 1, 1).ok_or_else(|| bad("a block's neighbour lies outside its picture"))?;
        // SAFETY: checked by at()
        r[2 * n] = unsafe { *ptr } as i32;
        avail[2 * n] = true;
        any = true;
    } else {
        all = false;
    }
    // top row, left to right
    for k in 0..units {
        let xk = x + unit * k;
        if usable((xk * sub) as isize, yy as isize - 1) {
            let base = p.pic.at(c, xk, y - 1, unit).ok_or_else(|| bad("a block's neighbour lies outside its picture"))?;
            for u in 0..unit {
                let idx = 2 * n + 1 + xk - x + u;
                // SAFETY: `unit` samples of the row are inside the plane (checked by at())
                r[idx] = unsafe { *base.add(u) } as i32;
                avail[idx] = true;
            }
            any = true;
        } else {
            all = false;
        }
    }
    let len = 4 * n + 1;
    if !any {
        let v = 1 << (bd - 1);
        r[..len].fill(v);
    } else if !all {
        if !avail[0] {
            let first = (1..len).find(|&i| avail[i]).unwrap_or(0);
            r[0] = r[first];
        }
        for i in 1..len {
            if !avail[i] {
                r[i] = r[i - 1];
            }
        }
    }
    p.pic.at(c, x, y + n - 1, n).ok_or_else(|| bad("a block lies outside its picture"))?;
    let dst = p.pic.at(c, x, y, n).ok_or_else(|| bad("a block lies outside its picture"))?;
    // SAFETY: the block's first and last rows are inside the plane (checked above)
    unsafe {
        intra::predict(r, n, mode, c == 0, bd, p.seq.strong_intra, true, dst, p.pic.stride[c]);
    }
    Ok(())
}

impl<'p, 'd> CtuDecoder<'p, 'd> {
    // ---- residual coding (7.3.8.11) and reconstruction

    fn residual(&mut self, c: usize, x0: usize, y0: usize, log2: u32, pred_mode: u32) -> Result<()> {
        let p = self.p;
        let n = 1usize << log2;
        let luma = c == 0;
        let ts = p.pps.transform_skip && !self.cu_bypass && log2 == 2 && self.cabac.bin(&mut self.ctx.0[ctx::TRANSFORM_SKIP + (!luma) as usize]) == 1;
        // last significant coefficient
        let (off, shift) = if luma { (3 * (log2 - 2) + ((log2 - 1) >> 2), (log2 + 1) >> 2) } else { (15, log2 - 2) };
        let cmax = (log2 << 1) - 1;
        let mut px = 0;
        while px < cmax && self.cabac.bin(&mut self.ctx.0[ctx::LAST_X + (off + (px >> shift)) as usize]) == 1 {
            px += 1;
        }
        let mut py = 0;
        while py < cmax && self.cabac.bin(&mut self.ctx.0[ctx::LAST_Y + (off + (py >> shift)) as usize]) == 1 {
            py += 1;
        }
        let mut lx = px as usize;
        if px > 3 {
            let nb = (px >> 1) - 1;
            lx = ((1 << nb) * (2 + (px & 1)) + self.cabac.bypass_bits(nb)) as usize;
        }
        let mut ly = py as usize;
        if py > 3 {
            let nb = (py >> 1) - 1;
            ly = ((1 << nb) * (2 + (py & 1)) + self.cabac.bypass_bits(nb)) as usize;
        }
        let scan_idx = if self.cu_intra && (log2 == 2 || (log2 == 3 && luma)) {
            if (6..=14).contains(&pred_mode) {
                2
            } else if (22..=30).contains(&pred_mode) {
                1
            } else {
                0
            }
        } else {
            0
        };
        if scan_idx == 2 {
            std::mem::swap(&mut lx, &mut ly);
        }
        if lx >= n || ly >= n {
            return Err(bad("an HEVC slice is damaged (a coefficient outside its block)"));
        }
        let scans = p.scans;
        let log2sb = (log2 - 2) as usize;
        let sb_scan = &scans.pos[log2sb][scan_idx];
        let co_scan = &scans.pos[2][scan_idx];
        let nsb = 1usize << log2sb;
        let last_sb = sb_scan[..nsb * nsb].iter().position(|&(a, b)| a as usize == lx >> 2 && b as usize == ly >> 2).unwrap_or(0);
        let last_pos = co_scan[..16].iter().position(|&(a, b)| a as usize == lx & 3 && b as usize == ly & 3).unwrap_or(0);
        self.coeffs[..n * n].fill(0);
        let mut csbf = [0u8; 64]; // by yS * 8 + xS
        let mut max_x = 0usize;
        let mut max_y = 0usize;
        let mut prev_gt1_ctx: Option<bool> = None; // whether the last sub-block with greater1 flags ended at greater1Ctx 0
        let sdh = p.pps.sign_data_hiding && !self.cu_bypass;
        let cbase = if luma { 0 } else { 27 };
        // scaling (8.6.3), done to each coefficient as it is read: the factor matrix, levelScale << (qP / 6), bdShift
        let bd = if luma { p.seq.bd_y } else { p.seq.bd_c };
        let scaling = if self.cu_bypass {
            None
        } else {
            let qp = self.qp_for(c);
            let m = if p.seq.scaling {
                let size_id = log2 as usize - 2;
                let matrix = if size_id == 3 { if self.cu_intra { 0 } else { 3 } } else { c + if self.cu_intra { 0 } else { 3 } };
                p.scaling.map(|s| &s.factor[size_id][matrix][..])
            } else {
                None
            };
            let bd_shift = bd + log2 - 5; // BitDepth + Log2(nTbS) + 10 - 15
            Some((m, transform::LEVEL_SCALE[(qp % 6) as usize] << (qp / 6), bd_shift, 1i64 << (bd_shift - 1)))
        };
        for i in (0..=last_sb).rev() {
            let (xs, ys) = (sb_scan[i].0 as usize, sb_scan[i].1 as usize);
            let right = if xs + 1 < nsb { csbf[ys * 8 + xs + 1] } else { 0 };
            let below = if ys + 1 < nsb { csbf[(ys + 1) * 8 + xs] } else { 0 };
            let mut infer_dc = false;
            let coded = if i < last_sb && i > 0 {
                let inc = (right | below).min(1) as usize + if luma { 0 } else { 2 };
                let f = self.cabac.bin(&mut self.ctx.0[ctx::CSBF + inc]);
                infer_dc = true;
                f == 1
            } else {
                true
            };
            csbf[ys * 8 + xs] = coded as u8;
            if !coded {
                continue;
            }
            // significance flags, n from high to low
            let mut sig = [false; 16];
            let mut nsig = 0;
            let start = if i == last_sb {
                sig[last_pos] = true;
                nsig = 1;
                last_pos as isize - 1
            } else {
                15
            };
            let prev_csbf = right | (below << 1);
            let mut k = start;
            while k >= 0 {
                let kk = k as usize;
                let (xp, yp) = (co_scan[kk].0 as usize, co_scan[kk].1 as usize);
                if kk > 0 || !infer_dc {
                    let (xc, yc) = ((xs << 2) + xp, (ys << 2) + yp);
                    let sig_ctx = if log2 == 2 {
                        CTX_IDX_MAP[(yc << 2) + xc] as usize
                    } else if xc + yc == 0 {
                        0
                    } else {
                        let mut s = match prev_csbf {
                            0 => {
                                if xp + yp == 0 {
                                    2
                                } else if xp + yp < 3 {
                                    1
                                } else {
                                    0
                                }
                            }
                            1 => {
                                if yp == 0 {
                                    2
                                } else if yp == 1 {
                                    1
                                } else {
                                    0
                                }
                            }
                            2 => {
                                if xp == 0 {
                                    2
                                } else if xp == 1 {
                                    1
                                } else {
                                    0
                                }
                            }
                            _ => 2,
                        };
                        if luma {
                            if xs + ys > 0 {
                                s += 3;
                            }
                            s += if log2 == 3 {
                                if scan_idx == 0 {
                                    9
                                } else {
                                    15
                                }
                            } else {
                                21
                            };
                        } else {
                            s += if log2 == 3 { 9 } else { 12 };
                        }
                        s
                    };
                    let f = self.cabac.bin(&mut self.ctx.0[ctx::SIG + cbase + sig_ctx]) == 1;
                    if f {
                        sig[kk] = true;
                        nsig += 1;
                        infer_dc = false;
                    }
                } else {
                    // inferred DC of a coded sub-block whose other flags were all zero
                    sig[0] = true;
                    nsig += 1;
                }
                k -= 1;
            }
            if nsig == 0 {
                continue;
            }
            // greater1 / greater2 flags
            let mut ctx_set = if i == 0 || !luma { 0 } else { 2 };
            if let Some(ended_zero) = prev_gt1_ctx {
                if ended_zero {
                    ctx_set += 1;
                }
            }
            let mut g1ctx = 1usize;
            let mut gt1 = [false; 16];
            let mut gt2 = [false; 16];
            let mut num_g1 = 0;
            let mut last_g1_pos: isize = -1;
            let mut first_sig: isize = 16;
            let mut last_sig: isize = -1;
            for k in (0..16).rev() {
                if !sig[k] {
                    continue;
                }
                if num_g1 < 8 {
                    let inc = ctx_set * 4 + g1ctx.min(3) + if luma { 0 } else { 16 };
                    let f = self.cabac.bin(&mut self.ctx.0[ctx::GT1 + inc]) == 1;
                    gt1[k] = f;
                    num_g1 += 1;
                    if f {
                        g1ctx = 0;
                        if last_g1_pos == -1 {
                            last_g1_pos = k as isize;
                        }
                    } else if g1ctx > 0 {
                        g1ctx += 1;
                    }
                }
                if last_sig == -1 {
                    last_sig = k as isize;
                }
                first_sig = k as isize;
            }
            prev_gt1_ctx = Some(g1ctx == 0);
            let sign_hidden = sdh && last_sig - first_sig > 3;
            if last_g1_pos != -1 {
                let inc = ctx_set + if luma { 0 } else { 4 };
                gt2[last_g1_pos as usize] = self.cabac.bin(&mut self.ctx.0[ctx::GT2 + inc]) == 1;
            }
            // the sign bins, read at once (first in scan order is the most significant bit)
            let mut signs = [false; 16];
            let nsigns = nsig as u32 - sign_hidden as u32;
            let mut bits = self.cabac.bypass_bits(nsigns) << (32 - nsigns.max(1));
            if nsigns == 0 {
                bits = 0;
            }
            for k in (0..16).rev() {
                if sig[k] && (!sign_hidden || k as isize != first_sig) {
                    signs[k] = bits >> 31 == 1;
                    bits <<= 1;
                }
            }
            // remaining absolute levels
            let mut num_sig = 0;
            let mut sum_abs = 0i64;
            let mut rice = 0u32;
            for k in (0..16).rev() {
                if !sig[k] {
                    continue;
                }
                let base = 1 + gt1[k] as i64 + gt2[k] as i64;
                let thresh = if num_sig < 8 {
                    if k as isize == last_g1_pos {
                        3
                    } else {
                        2
                    }
                } else {
                    1
                };
                let mut abs = base;
                if base == thresh {
                    let rem = self.coeff_remaining(rice)?;
                    abs = base + rem;
                    if abs > 3 * (1i64 << rice) {
                        rice = (rice + 1).min(4);
                    }
                }
                let mut v = if signs[k] { -abs } else { abs };
                if sign_hidden {
                    sum_abs += abs;
                    if k as isize == first_sig && sum_abs & 1 == 1 {
                        v = -v;
                    }
                }
                let (xp, yp) = (co_scan[k].0 as usize, co_scan[k].1 as usize);
                let (xc, yc) = ((xs << 2) + xp, (ys << 2) + yp);
                let mut v = v.clamp(-32768, 32767);
                if let Some((m, scale, bd_shift, add)) = scaling {
                    let f = m.map_or(16, |m| m[yc * n + xc] as i64);
                    v = ((v * f * scale + add) >> bd_shift).clamp(-32768, 32767);
                }
                self.coeffs[yc * n + xc] = v as i32;
                max_x = max_x.max(xc);
                max_y = max_y.max(yc);
                num_sig += 1;
            }
        }
        // reconstruction now or later (the coefficients are scaled already)
        let kind = if self.cu_bypass {
            3
        } else if ts {
            2
        } else {
            (luma && log2 == 2 && self.cu_intra) as u8
        };
        if let Some(d) = self.defer.as_mut() {
            let at = d.coeffs.len() as u32;
            for row in 0..=max_y {
                d.coeffs.extend_from_slice(&self.coeffs[row * n..row * n + max_x + 1]);
            }
            d.ops.push(Op::Residual { c: c as u8, x: x0 as u32, y: y0 as u32, log2: log2 as u8, kind, max_x: max_x as u8, max_y: max_y as u8, at });
            return Ok(());
        }
        reconstruct(p, &self.coeffs, c, x0, y0, log2, kind, max_x, max_y)
    }

    /// qP for component c (8.6.1, 8.6.2).
    fn qp_for(&self, c: usize) -> i32 {
        let seq = self.p.seq;
        let qp_bd_y = 6 * (seq.bd_y as i32 - 8);
        if c == 0 {
            return self.qpy + qp_bd_y;
        }
        let qp_bd_c = 6 * (seq.bd_c as i32 - 8);
        let off = if c == 1 { self.p.pps.cb_qp_offset + self.sh.cb_qp_offset } else { self.p.pps.cr_qp_offset + self.sh.cr_qp_offset };
        let qpi = (self.qpy + off).clamp(-qp_bd_c, 57);
        qpc_420(qpi) + qp_bd_c
    }

    /// coeff_abs_level_remaining (9.3.3.11) with Rice parameter `rice`: from one look at the next 16 bypass bins when
    /// prefix and suffix fit in them (nearly always), else bin by bin.
    #[inline(always)]
    fn coeff_remaining(&mut self, rice: u32) -> Result<i64> {
        let peek = self.cabac.bypass_peek16();
        let ones = (!(peek << 16)).leading_zeros(); // the prefix: ones before the first zero
        if ones < 4 {
            let total = ones + 1 + rice;
            self.cabac.bypass_skip(peek, total);
            let suffix = (peek >> (16 - total)) & ((1 << rice) - 1);
            return Ok(((ones << rice) + suffix) as i64);
        }
        if ones < 16 {
            let q = ones - 4;
            let k = rice + 1 + q;
            let total = ones + 1 + k;
            if total <= 16 {
                self.cabac.bypass_skip(peek, total);
                let suffix = ((peek >> (16 - total)) & ((1 << k) - 1)) as i64;
                return Ok((4i64 << rice) + ((((1i64 << q) - 1) << (rice + 1)) + suffix));
            }
        }
        self.coeff_remaining_slow(rice)
    }

    fn coeff_remaining_slow(&mut self, rice: u32) -> Result<i64> {
        let mut prefix = 0u32;
        while self.cabac.bypass() == 1 {
            prefix += 1;
            if prefix > 32 {
                return Err(bad("an HEVC slice is damaged (a coefficient level is too long)"));
            }
        }
        if prefix < 4 {
            Ok(((prefix << rice) + self.cabac.bypass_bits(rice)) as i64)
        } else {
            let q = prefix - 4;
            let k = rice + 1 + q;
            if k > 31 {
                return Err(bad("an HEVC slice is damaged (a coefficient level is too large)"));
            }
            let mut suffix = 0i64;
            let mut left = k;
            while left > 0 {
                let take = left.min(16);
                suffix = (suffix << take) | self.cabac.bypass_bits(take) as i64;
                left -= take;
            }
            Ok((4i64 << rice) + ((((1i64 << q) - 1) << (rice + 1)) + suffix))
        }
    }
}
