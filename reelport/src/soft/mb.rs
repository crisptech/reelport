//! Slice data (7.3.4) and the macroblock layer (7.3.5) for both entropy coders, with the decoding processes
//! a macroblock needs: neighbour derivation (6.4.11), intra prediction modes (8.3.1.1, 8.3.2.1), motion
//! vector prediction and direct modes (8.4.1), inter prediction (8.4.2) and residual reconstruction (8.5).
//! Samples go straight into the current frame; what later macroblocks need for their contexts lives in
//! per-picture grids (`Scratch`), the motion in the frame itself; the boundary strengths for the
//! deblocking filter are worked out as each macroblock finishes.

use super::cabac::Cabac;
use super::cavlc::{residual_block, Reader};
use super::recon::{self, Edges};
use super::tables::*;
use super::{deblock, dq4, dq8, simd, DbInfo, Frame, MbCtx, Result, Scales, Scratch, SliceRefs, F_DIRECT, F_I16, F_INTRA, F_INXN, F_MVD, F_PCM, F_SKIP, F_T8, PAD};
use crate::h264::{Pps, SliceHeader, Sps};

pub const SLICE_P: u8 = 0;
pub const SLICE_B: u8 = 1;
pub const SLICE_I: u8 = 2;

// macroblock kinds while parsing
const K_P: u8 = 0;
const K_B: u8 = 1;
const K_BDIRECT: u8 = 2;
const K_INXN: u8 = 3;
const K_I16: u8 = 4;

/// Pairs of prediction lists for B 16x8 / 8x16 types 4..21 ((type - 4) / 2): bit 0 = L0, bit 1 = L1.
const B_PAIRS: [(u8, u8); 9] = [(1, 1), (2, 2), (1, 2), (2, 1), (1, 3), (2, 3), (3, 1), (3, 2), (3, 3)];
/// B sub-macroblock types: (shape 0 8x8 / 1 8x4 / 2 4x8 / 3 4x4, lists); type 0 is direct.
const B_SUB: [(u8, u8); 13] = [(0, 0), (0, 1), (0, 2), (0, 3), (1, 1), (2, 1), (1, 2), (2, 2), (1, 3), (2, 3), (3, 1), (3, 2), (3, 3)];

/// Raster 4x4 block index (y * 4 + x) of luma4x4BlkIdx (z-order).
pub const BLK_RASTER: [usize; 16] = [0, 1, 4, 5, 2, 3, 6, 7, 8, 9, 12, 13, 10, 11, 14, 15];
/// Raster positions whose top-right neighbour comes later in decoding order (or lies in the macroblock to
/// the right): bit y * 4 + x, for y > 0.
const NO_TOP_RIGHT: u16 = (1 << 5) | (1 << 7) | (1 << 11) | (1 << 13) | (1 << 15);

/// A neighbouring partition's reference index (-2 not available, -1 none) and motion vector.
type Nb = (i32, [i16; 2]);

const A: usize = 0;
const B: usize = 1;
const C: usize = 2;
const D: usize = 3;

/// Parsed macroblock syntax.
struct Syn {
    kind: u8,
    i16_mode: u8,
    /// 0 16x16, 1 16x8, 2 8x16, 3 8x8
    parts: u8,
    /// Lists used per partition (or sub-macroblock): bit 0 L0, bit 1 L1.
    pred: [u8; 4],
    /// Sub-macroblock shapes: 0 8x8, 1 8x4, 2 4x8, 3 4x4.
    sub: [u8; 4],
    /// B_8x8 sub-macroblocks coded as B_Direct_8x8.
    sub_direct: u8,
    ref0: bool,
    /// prev_intra_pred_mode_flag (-1) or rem_intra_pred_mode, by block (z-order).
    rem: [i8; 16],
    chroma_mode: u8,
    cbp: u8,
    t8x8: bool,
}

impl Syn {
    fn new() -> Syn {
        Syn { kind: 0, i16_mode: 0, parts: 0, pred: [0; 4], sub: [0; 4], sub_direct: 0, ref0: false, rem: [-1; 16], chroma_mode: 0, cbp: 0, t8x8: false }
    }
}

/// Residual coefficients of one macroblock, already scaled (zeroed again by the inverse transforms).
struct Coefs {
    /// 4x4 blocks by luma4x4BlkIdx at [blk * 16..] (raster within the block), or 8x8 blocks at [b8 * 64..].
    luma: [i16; 256],
    /// Chroma: component c, block k at [c * 64 + k * 16..].
    chroma: [i16; 128],
    /// Intra_16x16 DC levels (raster of 4x4 blocks).
    dc: [i32; 16],
    /// Chroma DC levels (2x2 raster) per component.
    cdc: [[i32; 4]; 2],
    /// Luma blocks with coefficients (z-order bits; for 8x8 the four bits of the block).
    nz: u16,
    /// Of those, blocks whose only coefficient is the DC.
    dc_only: u16,
    /// Chroma blocks with coefficients (c * 4 + k), and those with only a DC.
    nz_c: u8,
    dc_only_c: u8,
    has_dc: bool,
    has_cdc: [bool; 2],
}

/// Spatial direct prediction of a macroblock (8.4.1.2.2).
#[derive(Clone, Copy, Default)]
struct Spatial {
    refs: [i8; 2],
    mv: [[i16; 2]; 2],
}

pub struct SliceDec<'a> {
    sps: &'a Sps,
    pps: &'a Pps,
    hdr: &'a SliceHeader,
    kind: u8,
    cabac: bool,
    rd: Reader<'a>,
    cab: Cabac<'a>,
    f: &'a mut Frame,
    s: &'a mut Scratch,
    refs: &'a SliceRefs,
    scales: &'a Scales,
    slice_id: u32,
    no_deblock: bool,
    mbw: usize,
    mbh: usize,
    s4: usize,
    s8: usize,
    ys: usize,
    cs: usize,
    qp: i32,
    last_dqp: bool,
    num_ref: [u32; 2],
    /// constrained_intra_pred_flag
    cip: bool,
    // ---- the current macroblock
    addr: usize,
    mbx: usize,
    mby: usize,
    /// Neighbours A, B, C, D decoded earlier in this slice.
    av: [bool; 4],
    /// Index of its top-left cell in the 4x4 and 8x8 grids, and of its top-left sample in the planes.
    g4: usize,
    g8: usize,
    yo: usize,
    co: usize,
    /// 4x4 blocks whose motion is final, per list (availability for motion vector prediction).
    done: [u16; 2],
    direct8: u8,
    cbf_dc: u8,
    co_: Box<Coefs>,
    tmp_y: [u8; 256],
    tmp_c: [u8; 64],
    emu: [u8; 21 * 24 + 32],
    /// Count of macroblocks decoded in this slice.
    pub decoded: usize,
}

impl<'a> SliceDec<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        sps: &'a Sps,
        pps: &'a Pps,
        hdr: &'a SliceHeader,
        rbsp: &'a [u8],
        f: &'a mut Frame,
        s: &'a mut Scratch,
        refs: &'a SliceRefs,
        scales: &'a Scales,
        slice_id: u32,
        no_deblock: bool,
    ) -> Result<SliceDec<'a>> {
        let kind = match hdr.slice_type {
            0 => SLICE_P,
            1 => SLICE_B,
            2 => SLICE_I,
            _ => return Err("SP and SI slices (Extended profile) are not supported".into()),
        };
        let qp = 26 + pps.pic_init_qp_minus26 + hdr.qp_delta;
        if !(0..=51).contains(&qp) {
            return Err(format!("damaged slice: slice QP {qp}"));
        }
        let cabac = pps.entropy_coding_mode;
        let mut rd = Reader::new(rbsp, hdr.data_bit);
        let cab = if cabac {
            rd.byte_align();
            let byte = rd.pos() / 8;
            let col = if kind == SLICE_I { 0 } else { 1 + hdr.cabac_init_idc as usize };
            Cabac::new(rbsp, byte, col, qp)?
        } else {
            Cabac::empty()
        };
        let (mbw, mbh) = (f.mbw, f.mbh);
        let (s4, s8, ys, cs) = (f.s4, f.s8, f.ystride, f.cstride);
        Ok(SliceDec {
            sps,
            pps,
            hdr,
            kind,
            cabac,
            rd,
            cab,
            f,
            s,
            refs,
            scales,
            slice_id,
            no_deblock,
            mbw,
            mbh,
            s4,
            s8,
            ys,
            cs,
            qp,
            last_dqp: false,
            num_ref: [hdr.num_ref(0), hdr.num_ref(1)],
            cip: pps.constrained_intra_pred,
            addr: 0,
            mbx: 0,
            mby: 0,
            av: [false; 4],
            g4: 0,
            g8: 0,
            yo: 0,
            co: 0,
            done: [0; 2],
            direct8: 0,
            cbf_dc: 0,
            co_: Box::new(Coefs {
                luma: [0; 256],
                chroma: [0; 128],
                dc: [0; 16],
                cdc: [[0; 4]; 2],
                nz: 0,
                dc_only: 0,
                nz_c: 0,
                dc_only_c: 0,
                has_dc: false,
                has_cdc: [false; 2],
            }),
            tmp_y: [0; 256],
            tmp_c: [0; 64],
            emu: [0; 21 * 24 + 32],
            decoded: 0,
        })
    }

    // ---- slice data ---------------------------------------------------------------------------------------------
    /// Decodes the slice's macroblocks (7.3.4).
    pub fn run(&mut self) -> Result<()> {
        let first = self.hdr.first_mb as usize;
        self.run_inner().map_err(|e| format!("{e} (macroblock {} of slice at {first})", self.addr))
    }

    fn run_inner(&mut self) -> Result<()> {
        let total = self.mbw * self.mbh;
        let mut addr = self.hdr.first_mb as usize;
        if addr >= total {
            return Err("damaged slice: first_mb_in_slice outside the picture".into());
        }
        if self.cabac {
            loop {
                self.setup(addr);
                let skip = self.kind != SLICE_I && self.skip_flag() == 1;
                if skip {
                    self.skip_mb()?;
                } else {
                    self.macroblock()?;
                }
                if self.cab.overrun() {
                    return Err("damaged slice: the data ran out".into());
                }
                self.decoded += 1;
                addr += 1;
                if self.cab.terminate() == 1 {
                    break;
                }
                if addr >= total {
                    return Err("damaged slice: more macroblocks than the picture holds".into());
                }
            }
        } else {
            let mut more = true;
            while more {
                if self.kind != SLICE_I {
                    let run = self.rd.ue()? as usize;
                    if run > total - addr {
                        return Err("damaged slice: a skip run past the end of the picture".into());
                    }
                    for _ in 0..run {
                        self.setup(addr);
                        self.skip_mb()?;
                        self.decoded += 1;
                        addr += 1;
                    }
                    if run > 0 {
                        more = self.rd.more_rbsp_data();
                        if !more {
                            break;
                        }
                    }
                }
                if addr >= total {
                    return Err("damaged slice: more macroblocks than the picture holds".into());
                }
                self.setup(addr);
                self.macroblock()?;
                if self.rd.overrun() {
                    return Err("damaged slice: the data ran out".into());
                }
                self.decoded += 1;
                addr += 1;
                more = self.rd.more_rbsp_data();
            }
        }
        Ok(())
    }

    /// Current macroblock and its neighbours (available = decoded earlier in this slice).
    fn setup(&mut self, addr: usize) {
        let (x, y, w) = (addr % self.mbw, addr / self.mbw, self.mbw);
        if x == 0 && y >= 2 && !self.no_deblock {
            // rows up to y - 2 are complete and nothing reads their unfiltered samples any more
            deblock::rows(self.f, self.s, y - 1);
        }
        self.addr = addr;
        self.mbx = x;
        self.mby = y;
        let id = self.slice_id;
        let so = &self.s.slice_of;
        self.av[A] = x > 0 && so[addr - 1] == id;
        self.av[B] = y > 0 && so[addr - w] == id;
        self.av[C] = y > 0 && x + 1 < w && so[addr - w + 1] == id;
        self.av[D] = y > 0 && x > 0 && so[addr - w - 1] == id;
        self.g4 = y * 4 * self.s4 + x * 4;
        self.g8 = y * 2 * self.s8 + x * 2;
        self.yo = (PAD + y * 16) * self.ys + PAD + x * 16;
        self.co = (PAD / 2 + y * 8) * self.cs + PAD / 2 + x * 8;
        self.done = [0; 2];
        self.direct8 = 0;
        self.cbf_dc = 0;
    }

    /// Records the finished macroblock for its neighbours and the deblocking filter.
    fn finish(&mut self, flags: u8, cbp: u8, cmode: u8, nzd: u16, uniform: bool) {
        let addr = self.addr;
        let qp_deb = if flags & F_PCM != 0 { 0 } else { self.qp };
        let ctx = MbCtx { flags, cbp, cmode, cbf_dc: self.cbf_dc, direct8: self.direct8, qp: self.qp as u8, nzd, uni: uniform };
        self.s.mb[addr] = ctx;
        self.s.slice_of[addr] = self.slice_id;
        let idc = self.hdr.disable_deblocking;
        let mut d = DbInfo {
            bs: [0; 32],
            qp: qp_deb as u8,
            qpc: [chroma_qp(qp_deb + self.pps.chroma_qp_index_offset) as u8, chroma_qp(qp_deb + self.pps.second_chroma_qp_index_offset) as u8],
            a: self.hdr.alpha_offset as i8,
            b: self.hdr.beta_offset as i8,
        };
        if idc != 1 {
            let left = self.mbx > 0 && if idc == 2 { self.av[A] } else { self.s.slice_of[addr - 1] != 0 };
            let top = self.mby > 0 && if idc == 2 { self.av[B] } else { self.s.slice_of[addr - self.mbw] != 0 };
            deblock::strengths(self.f, &self.s.mb, addr, &ctx, left, top, uniform, &mut d.bs);
        }
        self.s.db[addr] = d;
    }

    // ---- skipped macroblocks ------------------------------------------------------------------------------------------
    fn skip_mb(&mut self) -> Result<()> {
        self.last_dqp = false;
        self.zero_nzc();
        let uniform;
        if self.kind == SLICE_B {
            self.direct8 = 0xf;
            uniform = self.direct(0xf)?;
            self.mc_direct(0xf, uniform)?;
        } else {
            // 8.4.1.1: P_Skip
            let a = self.nb(0, -1, 0);
            let b = self.nb(0, 0, -1);
            let zero = |n: (i32, [i16; 2])| n.0 == 0 && n.1 == [0, 0];
            let mv = if a.0 == -2 || b.0 == -2 || zero(a) || zero(b) { [0, 0] } else { self.mvp(0, 0, 0, 4, 0, 0, 0) };
            self.set_motion(0, 0, 4, 4, 0, 0, mv);
            self.mc(0, 0, 4, 4)?;
            uniform = true;
        }
        let flags = F_SKIP | if self.kind == SLICE_B { F_DIRECT } else { 0 };
        self.finish(flags, 0, 0, 0, uniform);
        Ok(())
    }

    /// Clears the macroblock's coefficient counts (a macroblock without residual).
    fn zero_nzc(&mut self) {
        for y in 0..4 {
            let g = self.g4 + y * self.s4;
            self.s.nzc[g..g + 4].copy_from_slice(&[0; 4]);
        }
        for c in 0..2 {
            for y in 0..2 {
                let g = self.g8 + y * self.s8;
                self.s.nzc_c[c][g..g + 2].copy_from_slice(&[0; 2]);
            }
        }
    }

    // ---- the macroblock layer ------------------------------------------------------------------------------------------
    fn macroblock(&mut self) -> Result<()> {
        let mut s = Syn::new();
        let t = self.mb_type()?;
        let intra_t = match self.kind {
            SLICE_I => Some(t),
            SLICE_P => t.checked_sub(5),
            _ => t.checked_sub(23),
        };
        let mut no_sub8x8 = true;
        match intra_t {
            Some(0) => s.kind = K_INXN,
            Some(25) => return self.pcm(),
            Some(it) if it <= 24 => {
                s.kind = K_I16;
                s.i16_mode = ((it - 1) % 4) as u8;
                s.cbp = ((((it - 1) / 4) % 3) << 4) as u8 | if it >= 13 { 15 } else { 0 };
            }
            Some(_) => return Err("damaged slice: bad mb_type".into()),
            None if self.kind == SLICE_P => {
                s.kind = K_P;
                s.pred = [1; 4];
                s.parts = t.min(3) as u8;
                s.ref0 = t == 4;
            }
            None => {
                s.kind = K_B;
                match t {
                    0 => s.kind = K_BDIRECT,
                    1..=3 => {
                        s.parts = 0;
                        s.pred = [t as u8; 4];
                    }
                    4..=21 => {
                        s.parts = if t % 2 == 0 { 1 } else { 2 };
                        let (p0, p1) = B_PAIRS[((t - 4) / 2) as usize];
                        s.pred = [p0, p1, 0, 0];
                    }
                    _ => s.parts = 3,
                }
            }
        }
        let intra = s.kind >= K_INXN;
        self.zero_nzc();
        let mut uniform = false;
        if intra {
            if s.kind == K_INXN && self.pps.transform_8x8_mode {
                s.t8x8 = self.transform_flag() == 1;
            }
            self.intra_pred_syntax(&mut s)?;
        } else if s.kind == K_BDIRECT {
            self.direct8 = 0xf;
            uniform = self.direct(0xf)?;
        } else {
            // the macroblock's cells start as "no reference, no mvd"
            for l in 0..(1 + (self.kind == SLICE_B) as usize) {
                for y in 0..4 {
                    let g = self.g4 + y * self.s4;
                    self.s.mvd[l][g..g + 4].fill([0; 2]);
                }
            }
            if s.parts == 3 {
                for i in 0..4 {
                    let st = self.sub_mb_type()?;
                    if s.kind == K_P {
                        if st > 3 {
                            return Err("damaged slice: bad sub_mb_type".into());
                        }
                        s.sub[i] = st as u8;
                        s.pred[i] = 1;
                    } else {
                        if st > 12 {
                            return Err("damaged slice: bad sub_mb_type".into());
                        }
                        if st == 0 {
                            s.sub_direct |= 1 << i;
                        }
                        let (shape, lists) = B_SUB[st as usize];
                        s.sub[i] = shape;
                        s.pred[i] = lists;
                    }
                    if s.sub_direct & (1 << i) != 0 {
                        if !self.sps.direct_8x8_inference {
                            no_sub8x8 = false;
                        }
                    } else if s.sub[i] != 0 {
                        no_sub8x8 = false;
                    }
                }
                self.direct8 = s.sub_direct;
                self.sub_mb_pred(&s)?;
            } else {
                self.mb_pred_inter(&s)?;
                uniform = s.parts == 0;
            }
        }
        if s.kind != K_I16 {
            s.cbp = self.coded_block_pattern(s.kind == K_INXN)?;
            if s.cbp & 15 != 0 && self.pps.transform_8x8_mode && s.kind != K_INXN && no_sub8x8 && (s.kind != K_BDIRECT || self.sps.direct_8x8_inference) {
                s.t8x8 = self.transform_flag() == 1;
            }
        }
        let mut dqp_nz = false;
        if s.cbp != 0 || s.kind == K_I16 {
            let d = self.qp_delta()?;
            if !(-26..=25).contains(&d) {
                return Err("damaged slice: mb_qp_delta out of range".into());
            }
            dqp_nz = d != 0;
            self.qp = (self.qp + d + 52) % 52;
        }
        self.last_dqp = dqp_nz;
        if self.sps.transform_bypass && self.qp == 0 {
            return Err("lossless (transform bypass) macroblocks are not supported".into());
        }
        let r = self.residual(&s, intra);
        if r.is_err() {
            // a damaged block may have left levels behind: the next macroblock starts clean
            self.co_.luma = [0; 256];
            self.co_.chroma = [0; 128];
            self.co_.dc = [0; 16];
            self.co_.cdc = [[0; 4]; 2];
        }
        r?;
        // blocks with coefficients, as raster bits, for the deblocking filter
        let mut nzd = 0u16;
        for (blk, &r) in BLK_RASTER.iter().enumerate() {
            nzd |= ((self.co_.nz >> blk) & 1) << r;
        }
        let mut flags = if s.t8x8 { F_T8 } else { 0 };
        if intra {
            flags |= F_INTRA | if s.kind == K_I16 { F_I16 } else { F_INXN };
            self.intra_recon(&s);
        } else {
            flags |= if s.kind == K_BDIRECT { F_DIRECT } else { F_MVD };
            self.inter_recon(&s, uniform)?;
        }
        self.finish(flags, s.cbp, s.chroma_mode, nzd, uniform);
        Ok(())
    }

    fn pcm(&mut self) -> Result<()> {
        let (data, byte) = if self.cabac {
            let pos = self.cab.bit_pos();
            (self.cab.data(), pos.div_ceil(8))
        } else {
            self.rd.byte_align();
            (self.rd.data(), self.rd.pos() / 8)
        };
        if byte.saturating_add(384) > data.len() {
            return Err("damaged slice: I_PCM samples cut off".into());
        }
        let f = &mut *self.f;
        for y in 0..16 {
            let o = self.yo + y * self.ys;
            f.y[o..o + 16].copy_from_slice(&data[byte + y * 16..byte + y * 16 + 16]);
        }
        for y in 0..8 {
            let o = self.co + y * self.cs;
            f.u[o..o + 8].copy_from_slice(&data[byte + 256 + y * 8..byte + 264 + y * 8]);
            f.v[o..o + 8].copy_from_slice(&data[byte + 320 + y * 8..byte + 328 + y * 8]);
        }
        if self.cabac {
            self.cab.restart_at(byte + 384)?;
        } else {
            self.rd = Reader::new(self.rd.data(), (byte + 384) * 8);
        }
        for y in 0..4 {
            let g = self.g4 + y * self.s4;
            self.s.nzc[g..g + 4].fill(16);
        }
        for c in 0..2 {
            for y in 0..2 {
                let g = self.g8 + y * self.s8;
                self.s.nzc_c[c][g..g + 2].fill(16);
            }
        }
        self.cbf_dc = 7;
        self.last_dqp = false;
        self.finish(F_INTRA | F_PCM, 0x2f, 0, 0xffff, false);
        Ok(())
    }

    // ---- syntax elements ------------------------------------------------------------------------------------------
    /// Flags of neighbour A or B when available.
    #[inline]
    fn nb_mb(&self, n: usize) -> Option<&MbCtx> {
        if self.av[n] {
            Some(&self.s.mb[if n == A { self.addr - 1 } else { self.addr - self.mbw }])
        } else {
            None
        }
    }

    fn skip_flag(&mut self) -> u32 {
        let cond = |m: Option<&MbCtx>| m.is_some_and(|m| m.flags & F_SKIP == 0) as usize;
        let inc = cond(self.nb_mb(A)) + cond(self.nb_mb(B));
        let base = if self.kind == SLICE_B { 24 } else { 11 };
        self.cab.decision(base + inc)
    }

    fn mb_type(&mut self) -> Result<u32> {
        if !self.cabac {
            return self.rd.ue();
        }
        match self.kind {
            SLICE_I => Ok(self.mb_type_intra(true, 3)),
            SLICE_P => {
                if self.cab.decision(14) == 1 {
                    return Ok(5 + self.mb_type_intra(false, 17));
                }
                Ok(if self.cab.decision(15) == 0 {
                    if self.cab.decision(16) == 0 {
                        0
                    } else {
                        3
                    }
                } else if self.cab.decision(17) == 0 {
                    2
                } else {
                    1
                })
            }
            _ => {
                let cond = |m: Option<&MbCtx>| m.is_some_and(|m| m.flags & F_DIRECT == 0) as usize;
                let inc = cond(self.nb_mb(A)) + cond(self.nb_mb(B));
                if self.cab.decision(27 + inc) == 0 {
                    return Ok(0);
                }
                if self.cab.decision(30) == 0 {
                    return Ok(1 + self.cab.decision(32));
                }
                let mut bits = self.cab.decision(31) << 3;
                bits |= self.cab.decision(32) << 2;
                bits |= self.cab.decision(32) << 1;
                bits |= self.cab.decision(32);
                Ok(match bits {
                    0..=7 => bits + 3,
                    13 => 23 + self.mb_type_intra(false, 32),
                    14 => 11,
                    15 => 22,
                    _ => 12 + (((bits - 8) << 1) | self.cab.decision(32)),
                })
            }
        }
    }

    /// I macroblock types in CABAC (Table 9-36): 0 (I_NxN), 1..24 (I_16x16), 25 (I_PCM).
    /// `islice`: ctxIdxOffset 3 with neighbour context; otherwise the suffix of a P/B type at `o`.
    fn mb_type_intra(&mut self, islice: bool, o: usize) -> u32 {
        let b0 = if islice {
            let cond = |m: Option<&MbCtx>| m.is_some_and(|m| m.flags & F_INXN == 0) as usize;
            let inc = cond(self.nb_mb(A)) + cond(self.nb_mb(B));
            self.cab.decision(o + inc)
        } else {
            self.cab.decision(o)
        };
        if b0 == 0 {
            return 0;
        }
        if self.cab.terminate() == 1 {
            return 25;
        }
        let (cl, cc, cc2, p1, p2) = if islice { (o + 3, o + 4, o + 5, o + 6, o + 7) } else { (o + 1, o + 2, o + 2, o + 3, o + 3) };
        let luma = self.cab.decision(cl);
        let mut chroma = self.cab.decision(cc);
        if chroma != 0 {
            chroma += self.cab.decision(cc2);
        }
        let m = (self.cab.decision(p1) << 1) | self.cab.decision(p2);
        1 + m + 4 * chroma + 12 * luma
    }

    fn sub_mb_type(&mut self) -> Result<u32> {
        if !self.cabac {
            return self.rd.ue();
        }
        let c = &mut self.cab;
        if self.kind == SLICE_P {
            Ok(if c.decision(21) == 1 {
                0
            } else if c.decision(22) == 0 {
                1
            } else if c.decision(23) == 1 {
                2
            } else {
                3
            })
        } else {
            if c.decision(36) == 0 {
                return Ok(0);
            }
            if c.decision(37) == 0 {
                return Ok(1 + c.decision(39));
            }
            if c.decision(38) == 1 {
                if c.decision(39) == 1 {
                    return Ok(11 + c.decision(39));
                }
                let b4 = c.decision(39);
                let b5 = c.decision(39);
                return Ok(7 + 2 * b4 + b5);
            }
            let b3 = c.decision(39);
            let b4 = c.decision(39);
            Ok(3 + 2 * b3 + b4)
        }
    }

    fn transform_flag(&mut self) -> u32 {
        if !self.cabac {
            return self.rd.u(1);
        }
        let cond = |m: Option<&MbCtx>| m.is_some_and(|m| m.flags & F_T8 != 0) as usize;
        let inc = cond(self.nb_mb(A)) + cond(self.nb_mb(B));
        self.cab.decision(399 + inc)
    }

    fn coded_block_pattern(&mut self, intra: bool) -> Result<u8> {
        if !self.cabac {
            let v = self.rd.ue()? as usize;
            if v > 47 {
                return Err("damaged slice: coded_block_pattern out of range".into());
            }
            return Ok(if intra { CBP_INTRA[v] } else { CBP_INTER[v] });
        }
        // neighbours' patterns: not available counts as "all coded" for luma and "none" for chroma
        // (I_PCM is stored as 0x2f, skipped macroblocks as 0)
        let ca = self.nb_mb(A).map(|m| m.cbp);
        let cb = self.nb_mb(B).map(|m| m.cbp);
        let (la, lb) = (ca.unwrap_or(0x0f), cb.unwrap_or(0x0f));
        let mut luma = 0u8;
        for b8 in 0..4usize {
            let a = if b8 & 1 == 1 { (luma >> (b8 - 1)) & 1 == 0 } else { (la >> (b8 + 1)) & 1 == 0 };
            let b = if b8 >= 2 { (luma >> (b8 - 2)) & 1 == 0 } else { (lb >> (b8 + 2)) & 1 == 0 };
            luma |= (self.cab.decision(73 + a as usize + 2 * b as usize) as u8) << b8;
        }
        let (cha, chb) = (ca.unwrap_or(0) >> 4, cb.unwrap_or(0) >> 4);
        let inc = (cha != 0) as usize + 2 * (chb != 0) as usize;
        let mut chroma = 0u8;
        if self.cab.decision(77 + inc) == 1 {
            let inc = (cha == 2) as usize + 2 * (chb == 2) as usize;
            chroma = 1 + self.cab.decision(77 + 4 + inc) as u8;
        }
        Ok(luma | (chroma << 4))
    }

    fn qp_delta(&mut self) -> Result<i32> {
        if !self.cabac {
            return self.rd.se();
        }
        let first = 60 + self.last_dqp as usize;
        if self.cab.decision(first) == 0 {
            return Ok(0);
        }
        let mut k = 1;
        let mut ctx = 62;
        while self.cab.decision(ctx) == 1 {
            k += 1;
            ctx = 63;
            if k > 104 {
                return Err("damaged slice: mb_qp_delta too long".into());
            }
        }
        Ok(if k % 2 == 1 { (k + 1) / 2 } else { -(k / 2) })
    }

    fn intra_pred_syntax(&mut self, s: &mut Syn) -> Result<()> {
        if s.kind == K_INXN {
            let n = if s.t8x8 { 4 } else { 16 };
            for i in 0..n {
                let prev = if self.cabac { self.cab.decision(68) == 1 } else { self.rd.flag() };
                s.rem[i] = if prev {
                    -1
                } else if self.cabac {
                    let b0 = self.cab.decision(69);
                    let b1 = self.cab.decision(69);
                    let b2 = self.cab.decision(69);
                    (b0 | (b1 << 1) | (b2 << 2)) as i8
                } else {
                    self.rd.u(3) as i8
                };
            }
        }
        s.chroma_mode = if self.cabac {
            let cond = |m: Option<&MbCtx>| m.is_some_and(|m| m.cmode != 0) as usize;
            let inc = cond(self.nb_mb(A)) + cond(self.nb_mb(B));
            if self.cab.decision(64 + inc) == 0 {
                0
            } else if self.cab.decision(67) == 0 {
                1
            } else if self.cab.decision(67) == 0 {
                2
            } else {
                3
            }
        } else {
            let v = self.rd.ue()?;
            if v > 3 {
                return Err("damaged slice: bad intra_chroma_pred_mode".into());
            }
            v as u8
        };
        Ok(())
    }

    /// ref_idx_lX for the partition whose top-left 8x8 block is (bx, by).
    fn ref_idx(&mut self, list: usize, bx: usize, by: usize) -> Result<i8> {
        let n = self.num_ref[list];
        if !self.cabac {
            let v = self.rd.te(n - 1)?;
            if v >= n {
                return Err("damaged slice: ref_idx out of range".into());
            }
            return Ok(v as i8);
        }
        let refi = &self.f.refi[list];
        let g = self.g8 + by * self.s8 + bx;
        let a = if bx > 0 {
            (self.direct8 >> (by * 2)) & 1 == 0 && refi[g - 1] > 0
        } else {
            self.nb_mb(A).is_some_and(|m| (m.direct8 >> (by * 2 + 1)) & 1 == 0 && refi[g - 1] > 0)
        };
        let b = if by > 0 {
            (self.direct8 >> bx) & 1 == 0 && refi[g - self.s8] > 0
        } else {
            self.nb_mb(B).is_some_and(|m| (m.direct8 >> (2 + bx)) & 1 == 0 && refi[g - self.s8] > 0)
        };
        let inc = a as usize + 2 * b as usize;
        let mut v = 0u32;
        if self.cab.decision(54 + inc) == 1 {
            v = 1;
            if self.cab.decision(58) == 1 {
                v = 2;
                while self.cab.decision(59) == 1 {
                    v += 1;
                    if v > 32 {
                        return Err("damaged slice: ref_idx too long".into());
                    }
                }
            }
        }
        if v >= n {
            return Err("damaged slice: ref_idx out of range".into());
        }
        Ok(v as i8)
    }

    /// mvd_lX (both components) for the partition at 4x4 position (x, y), w x h blocks, stored for the
    /// contexts of later partitions.
    fn mvd(&mut self, list: usize, x: usize, y: usize, w: usize, h: usize) -> Result<[i32; 2]> {
        if !self.cabac {
            return Ok([self.rd.se()?, self.rd.se()?]);
        }
        let g = self.g4 + y * self.s4 + x;
        let grid = &self.s.mvd[list];
        let a = if x > 0 || self.nb_mb(A).is_some_and(|m| m.flags & F_MVD != 0) { grid[g - 1] } else { [0; 2] };
        let b = if y > 0 || self.nb_mb(B).is_some_and(|m| m.flags & F_MVD != 0) { grid[g - self.s4] } else { [0; 2] };
        let mut out = [0i32; 2];
        for (comp, o) in out.iter_mut().enumerate() {
            let sum = a[comp] as u32 + b[comp] as u32;
            let inc = if sum < 3 {
                0
            } else if sum > 32 {
                2
            } else {
                1
            };
            let base = if comp == 0 { 40 } else { 47 };
            let mut v: i32 = 0;
            if self.cab.decision(base + inc) == 1 {
                v = 1;
                let mut ctx = base + 3;
                while v < 9 && self.cab.decision(ctx) == 1 {
                    v += 1;
                    if ctx < base + 6 {
                        ctx += 1;
                    }
                }
                if v >= 9 {
                    v = v.saturating_add(self.cab.exp_golomb_bypass(3).min(1 << 20) as i32);
                }
                if self.cab.bypass() == 1 {
                    v = -v;
                }
            }
            *o = v;
        }
        let abs = [out[0].unsigned_abs().min(255) as u8, out[1].unsigned_abs().min(255) as u8];
        for yy in y..y + h {
            let g = self.g4 + yy * self.s4 + x;
            self.s.mvd[list][g..g + w].fill(abs);
        }
        Ok(out)
    }

    fn mb_pred_inter(&mut self, s: &Syn) -> Result<()> {
        let rects = part_rects(s.parts);
        let lists = 1 + (self.kind == SLICE_B) as usize;
        let mut refs = [[-1i8; 2]; 2];
        for list in 0..lists {
            for (p, &(x, y, w, h)) in rects.iter().enumerate() {
                if s.pred[p] & (1 << list) == 0 {
                    continue;
                }
                let r = if self.num_ref[list] > 1 { self.ref_idx(list, x >> 1, y >> 1)? } else { 0 };
                refs[list][p] = r;
                self.set_ref(x, y, w, h, list, r);
            }
        }
        for list in 0..lists {
            for (p, &(x, y, w, h)) in rects.iter().enumerate() {
                if s.pred[p] & (1 << list) != 0 {
                    let d = self.mvd(list, x, y, w, h)?;
                    let mvp = self.mvp(list, x as i32, y as i32, w as i32, s.parts, p, refs[list][p] as i32);
                    self.set_mv(x, y, w, h, list, add_mv(mvp, d));
                }
                self.done[list] |= rect_mask(x, y, w, h);
            }
        }
        Ok(())
    }

    fn sub_mb_pred(&mut self, s: &Syn) -> Result<()> {
        let lists = 1 + (self.kind == SLICE_B) as usize;
        let mut refs = [[-1i8; 4]; 2];
        for list in 0..lists {
            for q in 0..4 {
                if s.sub_direct & (1 << q) != 0 || s.pred[q] & (1 << list) == 0 {
                    continue;
                }
                let r = if self.num_ref[list] > 1 && !s.ref0 { self.ref_idx(list, q & 1, q >> 1)? } else { 0 };
                refs[list][q] = r;
                self.set_ref((q & 1) * 2, (q >> 1) * 2, 2, 2, list, r);
            }
        }
        if s.sub_direct != 0 {
            self.direct(s.sub_direct)?;
        }
        for list in 0..lists {
            for q in 0..4 {
                let (qx, qy) = ((q & 1) * 2, (q >> 1) * 2);
                if s.sub_direct & (1 << q) == 0 && s.pred[q] & (1 << list) != 0 {
                    for &(x, y, w, h) in sub_rects(s.sub[q]) {
                        let (x, y) = (qx + x, qy + y);
                        let d = self.mvd(list, x, y, w, h)?;
                        let mvp = self.mvp(list, x as i32, y as i32, w as i32, 0, 0, refs[list][q] as i32);
                        self.set_mv(x, y, w, h, list, add_mv(mvp, d));
                        self.done[list] |= rect_mask(x, y, w, h);
                    }
                }
                self.done[list] |= rect_mask(qx, qy, 2, 2);
            }
        }
        Ok(())
    }

    // ---- motion vectors -----------------------------------------------------------------------------------------------
    /// The neighbouring partition's (refIdx, mv) for list `list` at 4x4 position (x, y) relative to the current
    /// macroblock (x -1..=4, y -1..=3): refIdx -2 when not available (outside the slice or not yet decoded),
    /// -1 when intra or not using the list.
    #[inline]
    fn nb(&self, list: usize, x: i32, y: i32) -> (i32, [i16; 2]) {
        let ok = if y < 0 {
            if x < 0 {
                self.av[D]
            } else if x < 4 {
                self.av[B]
            } else {
                self.av[C]
            }
        } else if x < 0 {
            self.av[A]
        } else {
            x < 4 && self.done[list] & (1 << (y * 4 + x)) != 0
        };
        if !ok {
            return (-2, [0, 0]);
        }
        let (ax, ay) = ((self.mbx * 4) as i32 + x, (self.mby * 4) as i32 + y);
        let r = self.f.refi[list][(ay >> 1) as usize * self.s8 + (ax >> 1) as usize];
        if r < 0 {
            return (-1, [0, 0]);
        }
        (r as i32, self.f.mv[list][ay as usize * self.s4 + ax as usize])
    }

    /// 8.4.1.3: the predicted motion vector for reference index `r` of a partition at 4x4 (x, y), `w` 4x4
    /// blocks wide. `shape` 1 = 16x8 and 2 = 8x16 (with partition index `part`) take the directional rules.
    #[allow(clippy::too_many_arguments)]
    #[inline]
    fn mvp(&self, list: usize, x: i32, y: i32, w: i32, shape: u8, part: usize, r: i32) -> [i16; 2] {
        let (a, b, c) = self.nb3(list, x, y, w);
        Self::mvp_from(a, b, c, shape, part, r)
    }

    /// The neighbours A, B and C (D when C is not available) of a partition at 4x4 (x, y), `w` wide.
    #[inline]
    fn nb3(&self, list: usize, x: i32, y: i32, w: i32) -> (Nb, Nb, Nb) {
        let a = self.nb(list, x - 1, y);
        let b = self.nb(list, x, y - 1);
        let mut c = self.nb(list, x + w, y - 1);
        if c.0 == -2 {
            c = self.nb(list, x - 1, y - 1);
        }
        (a, b, c)
    }

    /// 8.4.1.3 from the three neighbours.
    #[inline]
    fn mvp_from(a: Nb, mut b: Nb, mut c: Nb, shape: u8, part: usize, r: i32) -> [i16; 2] {
        if shape == 1 {
            if part == 0 && b.0 == r {
                return b.1;
            }
            if part == 1 && a.0 == r {
                return a.1;
            }
        } else if shape == 2 {
            if part == 0 && a.0 == r {
                return a.1;
            }
            if part == 1 && c.0 == r {
                return c.1;
            }
        }
        if b.0 == -2 && c.0 == -2 && a.0 != -2 {
            b = a;
            c = a;
        }
        let hits = (a.0 == r) as u32 + (b.0 == r) as u32 + (c.0 == r) as u32;
        if hits == 1 {
            if a.0 == r {
                return a.1;
            }
            if b.0 == r {
                return b.1;
            }
            return c.1;
        }
        let med = |p: i16, q: i16, s: i16| p.max(q).min(p.min(q).max(s));
        [med(a.1[0], b.1[0], c.1[0]), med(a.1[1], b.1[1], c.1[1])]
    }

    /// Writes a partition's reference index (and the picture it names) for a list.
    #[inline]
    fn set_ref(&mut self, x: usize, y: usize, w: usize, h: usize, list: usize, r: i8) {
        let id = if r >= 0 { self.refs.list[list].get(r as usize).map_or(-1, |e| e.id) } else { -1 };
        let (refi, refid) = (&mut self.f.refi[list], &mut self.f.refid[list]);
        let g = self.g8 + (y >> 1) * self.s8 + (x >> 1);
        if w == 4 {
            for g in [g, g + self.s8].into_iter().take(h.div_ceil(2)) {
                refi[g..g + 2].copy_from_slice(&[r; 2]);
                refid[g..g + 2].copy_from_slice(&[id; 2]);
            }
        } else {
            refi[g] = r;
            refid[g] = id;
            if h == 4 {
                refi[g + self.s8] = r;
                refid[g + self.s8] = id;
            }
        }
    }

    #[inline]
    fn set_mv(&mut self, x: usize, y: usize, w: usize, h: usize, list: usize, mv: [i16; 2]) {
        let m = &mut self.f.mv[list];
        let mut g = self.g4 + y * self.s4 + x;
        for _ in 0..h {
            match w {
                4 => m[g..g + 4].copy_from_slice(&[mv; 4]),
                2 => m[g..g + 2].copy_from_slice(&[mv; 2]),
                _ => m[g] = mv,
            }
            g += self.s4;
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[inline]
    fn set_motion(&mut self, x: usize, y: usize, w: usize, h: usize, list: usize, r: i8, mv: [i16; 2]) {
        self.set_ref(x, y, w, h, list, r);
        self.set_mv(x, y, w, h, list, mv);
    }

    // ---- direct prediction --------------------------------------------------------------------------------------------
    /// Derives the motion of the 8x8 quadrants in `mask` (B_Skip, B_Direct_16x16, B_Direct_8x8). Returns
    /// whether the whole macroblock ended up with one motion (when all four were asked for).
    fn direct(&mut self, mask: u8) -> Result<bool> {
        let inference = self.sps.direct_8x8_inference;
        let spatial = if self.hdr.direct_spatial { Some(self.spatial_pred()) } else { None };
        let l1_short = self.refs.list[1].first().is_some_and(|p| !p.long);
        let cur_poc = self.f.poc;
        if let Some(sp) = spatial {
            // the co-located blocks only matter where a list predicts from index 0 with a non-zero vector
            let col_matters = l1_short && (0..2).any(|l| sp.refs[l] == 0 && sp.mv[l] != [0, 0]);
            if !col_matters {
                for list in 0..2 {
                    let mv = if sp.refs[list] < 0 { [0, 0] } else { sp.mv[list] };
                    if mask == 0xf {
                        self.set_motion(0, 0, 4, 4, list, sp.refs[list], mv);
                    } else {
                        for q in (0..4usize).filter(|q| mask & (1 << q) != 0) {
                            self.set_motion((q & 1) * 2, (q >> 1) * 2, 2, 2, list, sp.refs[list], mv);
                        }
                    }
                }
                return Ok(mask == 0xf);
            }
        }
        for q in 0..4usize {
            if mask & (1 << q) == 0 {
                continue;
            }
            let (qx, qy) = ((q & 1) * 2, (q >> 1) * 2);
            let n = if inference { 1 } else { 4 };
            for k in 0..n {
                // the block whose motion is derived, and the co-located block it looks at
                let (bx, by, bw) = if inference { (qx, qy, 2) } else { (qx + (k & 1), qy + (k >> 1), 1) };
                let (cx, cy) = if inference { ((q & 1) * 3, (q >> 1) * 3) } else { (bx, by) };
                let (rc, mvc, serial) = self.colocated(cx, cy);
                if let Some(sp) = spatial {
                    let col_zero = l1_short && rc == 0 && (-1..=1).contains(&mvc[0]) && (-1..=1).contains(&mvc[1]);
                    for list in 0..2 {
                        let r = sp.refs[list];
                        let mv = if r < 0 || (r == 0 && col_zero) { [0, 0] } else { sp.mv[list] };
                        self.set_motion(bx, by, bw, bw, list, r, mv);
                    }
                } else {
                    // temporal (8.4.1.2.3)
                    let r0 = if rc < 0 { 0 } else { self.refs.list[0].iter().position(|p| p.slot.is_some() && p.serial == serial).unwrap_or(0) };
                    let (p0_poc, p0_long, p1_poc) = match (self.refs.list[0].get(r0), self.refs.list[1].first()) {
                        (Some(a), Some(b)) => (a.poc, a.long, b.poc),
                        _ => return Err("damaged slice: temporal direct without reference pictures".into()),
                    };
                    let (mv0, mv1) = if p0_long || p1_poc == p0_poc {
                        (mvc, [0, 0])
                    } else {
                        let tb = (cur_poc.wrapping_sub(p0_poc)).clamp(-128, 127);
                        let td = (p1_poc.wrapping_sub(p0_poc)).clamp(-128, 127);
                        let tx = (16384 + (td / 2).abs()) / td;
                        let dsf = ((tb * tx + 32) >> 6).clamp(-1024, 1023);
                        let m0 = [((dsf * mvc[0] as i32 + 128) >> 8) as i16, ((dsf * mvc[1] as i32 + 128) >> 8) as i16];
                        (m0, [m0[0].wrapping_sub(mvc[0]), m0[1].wrapping_sub(mvc[1])])
                    };
                    self.set_motion(bx, by, bw, bw, 0, r0 as i8, mv0);
                    self.set_motion(bx, by, bw, bw, 1, 0, mv1);
                }
            }
        }
        if mask != 0xf {
            return Ok(false);
        }
        // one motion for the whole macroblock? (then it is predicted as a single 16x16 block)
        let mut uniform = true;
        for l in 0..2 {
            let r = &self.f.refi[l];
            let (g, s) = (self.g8, self.s8);
            uniform &= r[g] == r[g + 1] && r[g] == r[g + s] && r[g] == r[g + s + 1];
            let m = &self.f.mv[l];
            let first = m[self.g4];
            for y in 0..4 {
                let row = self.g4 + y * self.s4;
                uniform &= m[row..row + 4].iter().all(|v| *v == first);
            }
        }
        Ok(uniform)
    }

    fn spatial_pred(&self) -> Spatial {
        let mut sp = Spatial::default();
        let minpos = |a: i32, b: i32| if a >= 0 && b >= 0 { a.min(b) } else { a.max(b) };
        let n = [self.nb3(0, 0, 0, 4), self.nb3(1, 0, 0, 4)];
        for (list, r) in sp.refs.iter_mut().enumerate() {
            let (a, b, c) = n[list];
            *r = minpos(a.0.max(-1), minpos(b.0.max(-1), c.0.max(-1))) as i8;
        }
        if sp.refs[0] < 0 && sp.refs[1] < 0 {
            // directZeroPredictionFlag
            return Spatial { refs: [0, 0], mv: [[0, 0]; 2] };
        }
        for list in 0..2 {
            if sp.refs[list] >= 0 {
                let (a, b, c) = n[list];
                sp.mv[list] = Self::mvp_from(a, b, c, 0, 0, sp.refs[list] as i32);
            }
        }
        sp
    }

    /// The co-located block's (refIdxCol, mvCol, serial of the picture it refers to) for the 4x4 block
    /// (x, y) of this macroblock (8.4.1.2.1); refIdxCol -1 when it is intra (or there is no picture).
    fn colocated(&self, x: usize, y: usize) -> (i32, [i16; 2], u32) {
        let Some(col) = self.refs.list[1].first().and_then(|p| p.frame()) else { return (-1, [0, 0], 0) };
        let g8 = self.g8 + (y >> 1) * self.s8 + (x >> 1);
        let list = if col.refi[0][g8] >= 0 { 0 } else { 1 };
        let r = col.refi[list][g8];
        if r < 0 {
            return (-1, [0, 0], 0);
        }
        let serial = col.ref_serials.get(col.refid[list][g8] as usize).copied().unwrap_or(0);
        (r as i32, col.mv[list][self.g4 + y * self.s4 + x], serial)
    }

    // ---- inter prediction ---------------------------------------------------------------------------------------------
    fn inter_recon(&mut self, s: &Syn, uniform: bool) -> Result<()> {
        if s.kind == K_BDIRECT {
            self.mc_direct(0xf, uniform)?;
        } else if s.parts < 3 {
            for &(x, y, w, h) in part_rects(s.parts) {
                self.mc(x, y, w, h)?;
            }
        } else {
            for q in 0..4usize {
                let (qx, qy) = ((q & 1) * 2, (q >> 1) * 2);
                if s.sub_direct & (1 << q) != 0 {
                    self.mc_direct(1 << q, false)?;
                } else {
                    for &(x, y, w, h) in sub_rects(s.sub[q]) {
                        self.mc(qx + x, qy + y, w, h)?;
                    }
                }
            }
        }
        self.add_residual_inter(s);
        Ok(())
    }

    fn mc_direct(&mut self, mask: u8, uniform: bool) -> Result<()> {
        if uniform {
            return self.mc(0, 0, 4, 4);
        }
        for q in 0..4usize {
            if mask & (1 << q) == 0 {
                continue;
            }
            let (qx, qy) = ((q & 1) * 2, (q >> 1) * 2);
            if self.sps.direct_8x8_inference {
                self.mc(qx, qy, 2, 2)?;
            } else {
                for k in 0..4 {
                    self.mc(qx + (k & 1), qy + (k >> 1), 1, 1)?;
                }
            }
        }
        Ok(())
    }

    /// Motion-compensated prediction of the block at 4x4 position (x4, y4), w4 x h4 blocks, from the motion
    /// stored for its top-left block, into the frame.
    fn mc(&mut self, x4: usize, y4: usize, w4: usize, h4: usize) -> Result<()> {
        let g = self.g4 + y4 * self.s4 + x4;
        let g8 = self.g8 + (y4 >> 1) * self.s8 + (x4 >> 1);
        let r = [self.f.refi[0][g8], self.f.refi[1][g8]];
        let (w, h) = (w4 * 4, h4 * 4);
        let (px, py) = ((self.mbx * 16 + x4 * 4) as i32, (self.mby * 16 + y4 * 4) as i32);
        let (ys, cs) = (self.ys, self.cs);
        let yo = self.yo + y4 * 4 * ys + x4 * 4;
        let co = self.co + y4 * 2 * cs + x4 * 2;
        let refs = self.refs;
        let wt = &refs.weights;
        let pic = |l: usize| -> Result<&'a Frame> {
            let e = refs.list[l].get(r[l] as usize).ok_or("damaged slice: reference index past the list")?;
            Ok(e.frame().ok_or("a reference picture is missing")?)
        };
        match (r[0] >= 0, r[1] >= 0) {
            (true, true) => {
                let (f0, f1) = (pic(0)?, pic(1)?);
                let (m0, m1) = (self.f.mv[0][g], self.f.mv[1][g]);
                let bi = wt.bi(r[0] as usize, r[1] as usize);
                if bi.is_none() && ((m0[0] | m0[1] | m1[0] | m1[1]) & 7) == 0 {
                    if let (Some(a), Some(b)) = (whole_luma(f0, px, py, m0, w, h), whole_luma(f1, px, py, m1, w, h)) {
                        let (cx, cy, cw, ch) = (px / 2, py / 2, w / 2, h / 2);
                        if let (Some(ua), Some(ub), Some(va), Some(vb)) =
                            (whole_chroma(f0, &f0.u, cx, cy, m0, cw, ch), whole_chroma(f1, &f1.u, cx, cy, m1, cw, ch), whole_chroma(f0, &f0.v, cx, cy, m0, cw, ch), whole_chroma(f1, &f1.v, cx, cy, m1, cw, ch))
                        {
                            simd::avg2(&mut self.f.y[yo..], ys, a, b, f0.ystride, w, h);
                            simd::avg2(&mut self.f.u[co..], cs, ua, ub, f0.cstride, cw, ch);
                            simd::avg2(&mut self.f.v[co..], cs, va, vb, f0.cstride, cw, ch);
                            return Ok(());
                        }
                    }
                }
                luma_pred(f0, px, py, m0, w, h, &mut self.f.y[yo..], ys, &mut self.emu);
                let (second, s2) = match whole_luma(f1, px, py, m1, w, h) {
                    Some(src) => (src, f1.ystride),
                    None => {
                        luma_pred(f1, px, py, m1, w, h, &mut self.tmp_y, 16, &mut self.emu);
                        (&self.tmp_y[..], 16)
                    }
                };
                match bi {
                    None => simd::avg(&mut self.f.y[yo..], ys, second, s2, w, h),
                    Some(b) => simd::weight2(&mut self.f.y[yo..], ys, second, s2, w, h, b.0, b.1, b.2, wt.log_l),
                }
                for c in 0..2 {
                    let (s0, s1) = if c == 0 { (&f0.u, &f1.u) } else { (&f0.v, &f1.v) };
                    let dst = if c == 0 { &mut self.f.u[co..] } else { &mut self.f.v[co..] };
                    chroma_pred(f0, s0, px / 2, py / 2, m0, w / 2, h / 2, dst, cs, &mut self.emu);
                    let (second, s2) = match whole_chroma(f1, s1, px / 2, py / 2, m1, w / 2, h / 2) {
                        Some(src) => (src, f1.cstride),
                        None => {
                            chroma_pred(f1, s1, px / 2, py / 2, m1, w / 2, h / 2, &mut self.tmp_c, 8, &mut self.emu);
                            (&self.tmp_c[..], 8)
                        }
                    };
                    match bi {
                        None => simd::avg(dst, cs, second, s2, w / 2, h / 2),
                        Some(b) => simd::weight2(dst, cs, second, s2, w / 2, h / 2, b.3[c], b.4[c], b.5[c], wt.log_c),
                    }
                }
            }
            (true, false) | (false, true) => {
                let l = (r[0] < 0) as usize;
                let rf = pic(l)?;
                let mv = self.f.mv[l][g];
                let weigh = wt.mode == 1 && wt.used[l].get(r[l] as usize).copied().unwrap_or(false);
                let sw = wt.single(l, r[l] as usize);
                luma_pred(rf, px, py, mv, w, h, &mut self.f.y[yo..], ys, &mut self.emu);
                if weigh {
                    simd::weight1(&mut self.f.y[yo..], ys, w, h, sw.0, sw.1, wt.log_l);
                }
                for c in 0..2 {
                    let src = if c == 0 { &rf.u } else { &rf.v };
                    let dst = if c == 0 { &mut self.f.u[co..] } else { &mut self.f.v[co..] };
                    chroma_pred(rf, src, px / 2, py / 2, mv, w / 2, h / 2, dst, cs, &mut self.emu);
                    if weigh {
                        simd::weight1(dst, cs, w / 2, h / 2, sw.2[c], sw.3[c], wt.log_c);
                    }
                }
            }
            _ => return Err("damaged slice: a partition with no prediction".into()),
        }
        Ok(())
    }

    // ---- residual -----------------------------------------------------------------------------------------------------
    #[inline]
    fn nz_a(&self, x: usize, y: usize) -> Option<u8> {
        if x > 0 || self.av[A] {
            Some(self.s.nzc[self.g4 + y * self.s4 + x - 1])
        } else {
            None
        }
    }

    #[inline]
    fn nz_b(&self, x: usize, y: usize) -> Option<u8> {
        if y > 0 || self.av[B] {
            Some(self.s.nzc[self.g4 + y * self.s4 + x - self.s4])
        } else {
            None
        }
    }

    #[inline]
    fn nzc_a(&self, c: usize, x: usize, y: usize) -> Option<u8> {
        if x > 0 || self.av[A] {
            Some(self.s.nzc_c[c][self.g8 + y * self.s8 + x - 1])
        } else {
            None
        }
    }

    #[inline]
    fn nzc_b(&self, c: usize, x: usize, y: usize) -> Option<u8> {
        if y > 0 || self.av[B] {
            Some(self.s.nzc_c[c][self.g8 + y * self.s8 + x - self.s8])
        } else {
            None
        }
    }

    /// coded_block_flag context increment from the two neighbouring blocks' flags (9.3.3.1.1.9).
    #[inline]
    fn cbf_inc(a: Option<u8>, b: Option<u8>, intra: bool) -> usize {
        let cond = |n: Option<u8>| n.map_or(intra, |v| v != 0) as usize;
        cond(a) + 2 * cond(b)
    }

    /// nC of 9.2.1 from the two neighbouring blocks' TotalCoeff.
    #[inline]
    fn nc(a: Option<u8>, b: Option<u8>) -> i32 {
        match (a, b) {
            (Some(a), Some(b)) => (a as i32 + b as i32 + 1) >> 1,
            (Some(a), None) => a as i32,
            (None, Some(b)) => b as i32,
            _ => 0,
        }
    }

    /// Context increment of the coded_block_flag of a DC block: bit 0 Intra_16x16 luma DC, 1 Cb, 2 Cr.
    fn cbf_dc_inc(&self, bit: u8, intra: bool) -> usize {
        let cond = |m: Option<&MbCtx>| m.map_or(intra, |m| (m.cbf_dc >> bit) & 1 != 0) as usize;
        cond(self.nb_mb(A)) + 2 * cond(self.nb_mb(B))
    }

    /// residual_block_cabac (7.3.5.3.3, 9.3.3.1.3): the coefficients' scan positions (ascending) and levels.
    #[inline]
    fn block_cabac(&mut self, cat: usize, cbf_inc: Option<usize>, max: usize, pos: &mut [u8; 64], lev: &mut [i32; 64]) -> usize {
        const CBF_OFF: [usize; 6] = [0, 4, 8, 12, 16, 0];
        const SIG_OFF: [usize; 6] = [105, 105 + 15, 105 + 29, 105 + 44, 105 + 47, 402];
        const LAST_OFF: [usize; 6] = [166, 166 + 15, 166 + 29, 166 + 44, 166 + 47, 417];
        const ABS_OFF: [usize; 6] = [227, 227 + 10, 227 + 20, 227 + 30, 227 + 39, 426];
        // the engine's registers in locals for the whole block
        let d = self.cab.d;
        let ctx = &mut self.cab.ctx;
        let mut e = self.cab.e;
        if let Some(inc) = cbf_inc {
            if e.decision(d, ctx, 85 + CBF_OFF[cat] + inc) == 0 {
                self.cab.e = e;
                return 0;
            }
        }
        let (sig, last, abs) = (SIG_OFF[cat], LAST_OFF[cat], ABS_OFF[cat]);
        let mut n = 0;
        let mut found = false;
        if cat == 5 {
            for i in 0..63 {
                if e.decision(d, ctx, sig + SIG8_FRAME[i] as usize) == 1 {
                    pos[n] = i as u8;
                    n += 1;
                    if e.decision(d, ctx, last + LAST8[i] as usize) == 1 {
                        found = true;
                        break;
                    }
                }
            }
        } else {
            // chroma DC (cat 3) has four coefficients, so its increments are the index too
            for i in 0..max - 1 {
                if e.decision(d, ctx, sig + i) == 1 {
                    pos[n & 63] = i as u8;
                    n += 1;
                    if e.decision(d, ctx, last + i) == 1 {
                        found = true;
                        break;
                    }
                }
            }
        }
        if !found {
            pos[n & 63] = (max - 1) as u8;
            n += 1;
        }
        let (mut eq1, mut gt1) = (0usize, 0usize);
        let cap = if cat == 3 { 3 } else { 4 };
        for k in (0..n).rev() {
            let inc0 = if gt1 != 0 { 0 } else { (1 + eq1).min(4) };
            let mut level = 1i32;
            if e.decision(d, ctx, abs + inc0) == 1 {
                let inc = abs + 5 + gt1.min(cap);
                let mut v: u32 = 1;
                while v < 14 && e.decision(d, ctx, inc) == 1 {
                    v += 1;
                }
                if v == 14 {
                    v = v.saturating_add(e.exp_golomb_bypass(d, 0));
                }
                level = (v.min(1 << 24) + 1) as i32;
                gt1 += 1;
            } else {
                eq1 += 1;
            }
            let neg = e.bypass(d) as i32;
            lev[k & 63] = (level ^ -neg) + neg;
        }
        self.cab.e = e;
        n
    }

    /// residual_block_cavlc for a block of `max` coefficients: positions and levels as `block_cabac`, and
    /// TotalCoeff.
    fn block_cavlc(&mut self, nc: i32, max: usize, pos: &mut [u8; 64], lev: &mut [i32; 64]) -> Result<usize> {
        let mut list = [0i32; 16];
        let n = residual_block(&mut self.rd, nc, 0, max - 1, max, &mut list)? as usize;
        if n > 0 {
            let mut k = 0;
            for (i, &v) in list.iter().enumerate().take(max) {
                if v != 0 {
                    pos[k] = i as u8;
                    lev[k] = v;
                    k += 1;
                }
            }
        }
        Ok(n)
    }

    fn residual(&mut self, s: &Syn, intra: bool) -> Result<()> {
        let co = &mut *self.co_;
        co.nz = 0;
        co.dc_only = 0;
        co.nz_c = 0;
        co.dc_only_c = 0;
        co.has_dc = false;
        co.has_cdc = [false; 2];
        let mut pos = [0u8; 64];
        let mut lev = [0i32; 64];
        let qp = self.qp as usize;
        if s.kind == K_I16 {
            // Intra16x16DCLevel
            let n = if self.cabac {
                let inc = self.cbf_dc_inc(0, true);
                self.block_cabac(0, Some(inc), 16, &mut pos, &mut lev)
            } else {
                let nc = Self::nc(self.nz_a(0, 0), self.nz_b(0, 0));
                self.block_cavlc(nc, 16, &mut pos, &mut lev)?
            };
            if n > 0 {
                self.cbf_dc |= 1;
                self.co_.has_dc = true;
                for k in 0..n {
                    self.co_.dc[ZIGZAG4[pos[k] as usize] as usize] = lev[k];
                }
            }
        }
        // luma
        let cbp_l = s.cbp & 15;
        for b8 in 0..4usize {
            if cbp_l & (1 << b8) == 0 {
                continue;
            }
            if s.t8x8 {
                let t = &self.scales.t8[(!intra) as usize][qp];
                let (add, sh) = dq8(qp);
                let base = b8 * 64;
                let (mut total, mut ac) = (0, false);
                if self.cabac {
                    let n = self.block_cabac(5, None, 64, &mut pos, &mut lev);
                    for k in 0..n {
                        let r = ZIGZAG8[pos[k] as usize] as usize;
                        self.co_.luma[base + r] = (lev[k].wrapping_mul(t[r]).wrapping_add(add) >> sh) as i16;
                    }
                    total = n;
                    ac = n > 1 || pos[0] != 0;
                    for k in 0..4 {
                        let r = BLK_RASTER[b8 * 4 + k];
                        self.s.nzc[self.g4 + (r >> 2) * self.s4 + (r & 3)] = 1;
                    }
                } else {
                    for i4 in 0..4 {
                        let r4 = BLK_RASTER[b8 * 4 + i4];
                        let (x, y) = (r4 & 3, r4 >> 2);
                        let nc = Self::nc(self.nz_a(x, y), self.nz_b(x, y));
                        let n = self.block_cavlc(nc, 16, &mut pos, &mut lev)?;
                        self.s.nzc[self.g4 + y * self.s4 + x] = n as u8;
                        for k in 0..n {
                            let scan = 4 * pos[k] as usize + i4;
                            let r = ZIGZAG8[scan] as usize;
                            self.co_.luma[base + r] = (lev[k].wrapping_mul(t[r]).wrapping_add(add) >> sh) as i16;
                            ac |= scan != 0;
                        }
                        total += n;
                    }
                }
                if total > 0 {
                    self.co_.nz |= 0xf << (b8 * 4);
                    if !ac {
                        self.co_.dc_only |= 0xf << (b8 * 4);
                    }
                }
            } else {
                let t = &self.scales.t4[if intra { 0 } else { 3 }][qp];
                let (add, sh) = dq4(qp);
                let (cat, start, max) = if s.kind == K_I16 { (1, 1, 15) } else { (2, 0, 16) };
                for i4 in 0..4 {
                    let blk = b8 * 4 + i4;
                    let r4 = BLK_RASTER[blk];
                    let (x, y) = (r4 & 3, r4 >> 2);
                    let n = if self.cabac {
                        let inc = Self::cbf_inc(self.nz_a(x, y), self.nz_b(x, y), intra);
                        self.block_cabac(cat, Some(inc), max, &mut pos, &mut lev)
                    } else {
                        let nc = Self::nc(self.nz_a(x, y), self.nz_b(x, y));
                        self.block_cavlc(nc, max, &mut pos, &mut lev)?
                    };
                    if n > 0 {
                        self.s.nzc[self.g4 + y * self.s4 + x] = n as u8;
                        for k in 0..n {
                            let r = ZIGZAG4[pos[k] as usize + start] as usize;
                            self.co_.luma[blk * 16 + r] = (lev[k].wrapping_mul(t[r]).wrapping_add(add) >> sh) as i16;
                        }
                        self.co_.nz |= 1 << blk;
                        if n == 1 && pos[0] as usize + start == 0 {
                            self.co_.dc_only |= 1 << blk;
                        }
                    }
                }
            }
        }
        // chroma
        let cbp_c = s.cbp >> 4;
        if cbp_c != 0 {
            for c in 0..2 {
                let n = if self.cabac {
                    let inc = self.cbf_dc_inc(1 + c as u8, intra);
                    self.block_cabac(3, Some(inc), 4, &mut pos, &mut lev)
                } else {
                    self.block_cavlc(-1, 4, &mut pos, &mut lev)?
                };
                if n > 0 {
                    self.cbf_dc |= 2 << c;
                    self.co_.has_cdc[c] = true;
                    for k in 0..n {
                        self.co_.cdc[c][pos[k] as usize] = lev[k];
                    }
                }
            }
        }
        if cbp_c == 2 {
            for c in 0..2 {
                let qpc = self.qpc(c) as usize;
                let t = &self.scales.t4[if intra { 1 + c } else { 4 + c }][qpc];
                let (add, sh) = dq4(qpc);
                for k4 in 0..4 {
                    let (x, y) = (k4 & 1, k4 >> 1);
                    let n = if self.cabac {
                        let inc = Self::cbf_inc(self.nzc_a(c, x, y), self.nzc_b(c, x, y), intra);
                        self.block_cabac(4, Some(inc), 15, &mut pos, &mut lev)
                    } else {
                        let nc = Self::nc(self.nzc_a(c, x, y), self.nzc_b(c, x, y));
                        self.block_cavlc(nc, 15, &mut pos, &mut lev)?
                    };
                    if n > 0 {
                        self.s.nzc_c[c][self.g8 + y * self.s8 + x] = n as u8;
                        for k in 0..n {
                            let r = ZIGZAG4[pos[k] as usize + 1] as usize;
                            self.co_.chroma[c * 64 + k4 * 16 + r] = (lev[k].wrapping_mul(t[r]).wrapping_add(add) >> sh) as i16;
                        }
                        self.co_.nz_c |= 1 << (c * 4 + k4);
                    }
                }
            }
        }
        Ok(())
    }

    // ---- reconstruction -------------------------------------------------------------------------------------------
    #[inline]
    fn qpc(&self, c: usize) -> i32 {
        let off = if c == 0 { self.pps.chroma_qp_index_offset } else { self.pps.second_chroma_qp_index_offset };
        chroma_qp(self.qp + off)
    }

    /// Chroma DC (8.5.11): each 4x4 chroma block gets its DC, then the blocks with coefficients are
    /// transformed and added.
    fn add_chroma_residual(&mut self, intra: bool) {
        for c in 0..2 {
            if !self.co_.has_cdc[c] {
                continue;
            }
            let qp = self.qpc(c);
            let ls = self.scales.dc[if intra { 1 + c } else { 4 + c }][(qp % 6) as usize];
            let v = self.co_.cdc[c];
            self.co_.cdc[c] = [0; 4];
            let f = [
                v[0].wrapping_add(v[1]).wrapping_add(v[2]).wrapping_add(v[3]),
                v[0].wrapping_sub(v[1]).wrapping_add(v[2]).wrapping_sub(v[3]),
                v[0].wrapping_add(v[1]).wrapping_sub(v[2]).wrapping_sub(v[3]),
                v[0].wrapping_sub(v[1]).wrapping_sub(v[2]).wrapping_add(v[3]),
            ];
            for (k, &fv) in f.iter().enumerate() {
                let dc = ((fv.wrapping_mul(ls) << (qp / 6)) >> 5) as i16;
                if dc != 0 {
                    let bit = 1 << (c * 4 + k);
                    self.co_.chroma[c * 64 + k * 16] = dc;
                    if self.co_.nz_c & bit == 0 {
                        self.co_.dc_only_c |= bit;
                    }
                    self.co_.nz_c |= bit;
                }
            }
        }
        if self.co_.nz_c == 0 {
            return;
        }
        let cs = self.cs;
        for c in 0..2 {
            let plane = if c == 0 { &mut self.f.u } else { &mut self.f.v };
            for k in 0..4 {
                let bit = 1 << (c * 4 + k);
                if self.co_.nz_c & bit == 0 {
                    continue;
                }
                let o = self.co + (k >> 1) * 4 * cs + (k & 1) * 4;
                let i = c * 64 + k * 16;
                if self.co_.dc_only_c & bit != 0 {
                    let dc = self.co_.chroma[i] as i32;
                    self.co_.chroma[i] = 0;
                    simd::dc_add(dc, 4, &mut plane[o..], cs);
                } else if let Ok(blk) = <&mut [i16; 16]>::try_from(&mut self.co_.chroma[i..i + 16]) {
                    simd::idct4_add(blk, &mut plane[o..], cs);
                }
            }
        }
    }

    /// Transforms and adds the luma blocks that have coefficients (not for Intra NxN, which does it block
    /// by block between the predictions).
    fn add_luma_residual(&mut self, t8x8: bool) {
        let ys = self.ys;
        if self.co_.nz == 0 {
            return;
        }
        if t8x8 {
            for b8 in 0..4 {
                if self.co_.nz & (1 << (b8 * 4)) != 0 {
                    let o = self.yo + (b8 >> 1) * 8 * ys + (b8 & 1) * 8;
                    self.add8(b8, o);
                }
            }
        } else {
            for blk in 0..16 {
                if self.co_.nz & (1 << blk) != 0 {
                    let r = BLK_RASTER[blk];
                    let o = self.yo + (r >> 2) * 4 * ys + (r & 3) * 4;
                    self.add4(blk, o);
                }
            }
        }
    }

    #[inline]
    fn add4(&mut self, blk: usize, o: usize) {
        let i = blk * 16;
        if self.co_.dc_only & (1 << blk) != 0 {
            let dc = self.co_.luma[i] as i32;
            self.co_.luma[i] = 0;
            simd::dc_add(dc, 4, &mut self.f.y[o..], self.ys);
        } else if let Ok(b) = <&mut [i16; 16]>::try_from(&mut self.co_.luma[i..i + 16]) {
            simd::idct4_add(b, &mut self.f.y[o..], self.ys);
        }
    }

    #[inline]
    fn add8(&mut self, b8: usize, o: usize) {
        let i = b8 * 64;
        if self.co_.dc_only & (1 << (b8 * 4)) != 0 {
            let dc = self.co_.luma[i] as i32;
            self.co_.luma[i] = 0;
            simd::dc_add(dc, 8, &mut self.f.y[o..], self.ys);
        } else if let Ok(b) = <&mut [i16; 64]>::try_from(&mut self.co_.luma[i..i + 64]) {
            simd::idct8_add(b, &mut self.f.y[o..], self.ys);
        }
    }

    fn add_residual_inter(&mut self, s: &Syn) {
        self.add_luma_residual(s.t8x8);
        self.add_chroma_residual(false);
    }

    /// Is neighbour `n` (A, B, C, D) usable for intra prediction (constrained_intra_pred)?
    #[inline]
    fn intra_av(&self, n: usize) -> bool {
        if !self.av[n] {
            return false;
        }
        if !self.cip {
            return true;
        }
        let m = match n {
            A => self.addr - 1,
            B => self.addr - self.mbw,
            C => self.addr - self.mbw + 1,
            _ => self.addr - self.mbw - 1,
        };
        self.s.mb[m].flags & F_INTRA != 0
    }

    /// Intra4x4PredMode / Intra8x8PredMode of the neighbouring block at (x, y) (4x4 units, -1 outside):
    /// -1 when the neighbour makes the predicted mode DC (not available, or inter with constrained intra).
    fn ipm_nb(&self, x: i32, y: i32) -> i32 {
        let n = if x < 0 {
            A
        } else if y < 0 {
            B
        } else {
            return self.s.ipm[self.g4 + y as usize * self.s4 + x as usize] as i32;
        };
        let Some(m) = self.nb_mb(n) else { return -1 };
        if m.flags & F_INXN != 0 {
            let g = (self.g4 as isize + y as isize * self.s4 as isize + x as isize) as usize;
            self.s.ipm[g] as i32
        } else if m.flags & F_INTRA == 0 && self.cip {
            -1
        } else {
            2
        }
    }

    /// Gathers the neighbouring samples of the luma block whose top-left sample is at `o`, size n (and the
    /// top right n more when `tr`).
    #[allow(clippy::too_many_arguments)]
    fn luma_edges(&self, o: usize, n: usize, top: bool, left: bool, tl: bool, tr: bool) -> Edges {
        let y = &self.f.y;
        let ys = self.ys;
        let mut e = Edges::new();
        e.has_top = top;
        e.has_left = left;
        e.has_top_left = tl;
        if top {
            let row = &y[o - ys..o - ys + 2 * n];
            for i in 0..n {
                e.top[1 + i] = row[i] as i32;
            }
            // the top-right samples (Intra_4x4 and Intra_8x8 only), or the last top sample repeated
            let end = (2 * n).min(16);
            for i in n..end {
                e.top[1 + i] = if tr { row[i] as i32 } else { row[n - 1] as i32 };
            }
        }
        if left {
            for i in 0..n {
                e.left[1 + i] = y[o + i * ys - 1] as i32;
            }
        }
        if tl {
            let v = y[o - ys - 1] as i32;
            e.top[0] = v;
            e.left[0] = v;
        }
        e
    }

    fn intra_recon(&mut self, s: &Syn) {
        let qp = self.qp as usize;
        let ys = self.ys;
        let (ia, ib, ic, id) = (self.intra_av(A), self.intra_av(B), self.intra_av(C), self.intra_av(D));
        match s.kind {
            K_INXN if s.t8x8 => {
                for b8 in 0..4usize {
                    let (bx, by) = ((b8 & 1) * 2, (b8 >> 1) * 2);
                    let (a, b) = (self.ipm_nb(bx as i32 - 1, by as i32), self.ipm_nb(bx as i32, by as i32 - 1));
                    let pred = if a < 0 || b < 0 { 2 } else { a.min(b) };
                    let r = s.rem[b8] as i32;
                    let mode = if r < 0 { pred } else if r < pred { r } else { r + 1 };
                    for k in 0..2 {
                        let g = self.g4 + (by + k) * self.s4 + bx;
                        self.s.ipm[g..g + 2].fill(mode as i8);
                    }
                    let top = by > 0 || ib;
                    let left = bx > 0 || ia;
                    let tl = match b8 {
                        0 => id,
                        1 => ib,
                        2 => ia,
                        _ => true,
                    };
                    let tr = match b8 {
                        0 => ib,
                        1 => ic,
                        2 => true,
                        _ => false,
                    };
                    let o = self.yo + by * 4 * ys + bx * 4;
                    let mut e = self.luma_edges(o, 8, top, left, tl, tr && top);
                    recon::filter_8x8_edges(&mut e);
                    recon::pred_nxn(8, mode as u8, &e, &mut self.f.y[o..], ys);
                    if self.co_.nz & (1 << (b8 * 4)) != 0 {
                        self.add8(b8, o);
                    }
                }
            }
            K_INXN => {
                for blk in 0..16usize {
                    let r4 = BLK_RASTER[blk];
                    let (bx, by) = (r4 & 3, r4 >> 2);
                    let (a, b) = (self.ipm_nb(bx as i32 - 1, by as i32), self.ipm_nb(bx as i32, by as i32 - 1));
                    let pred = if a < 0 || b < 0 { 2 } else { a.min(b) };
                    let rem = s.rem[blk] as i32;
                    let mode = if rem < 0 { pred } else if rem < pred { rem } else { rem + 1 };
                    self.s.ipm[self.g4 + by * self.s4 + bx] = mode as i8;
                    let top = by > 0 || ib;
                    let left = bx > 0 || ia;
                    let tl = match (bx > 0, by > 0) {
                        (true, true) => true,
                        (true, false) => ib,
                        (false, true) => ia,
                        _ => id,
                    };
                    let tr = if by == 0 {
                        if bx < 3 {
                            ib
                        } else {
                            ic
                        }
                    } else {
                        NO_TOP_RIGHT & (1 << r4) == 0
                    };
                    let o = self.yo + by * 4 * ys + bx * 4;
                    let e = self.luma_edges(o, 4, top, left, tl, tr && top);
                    recon::pred_nxn(4, mode as u8, &e, &mut self.f.y[o..], ys);
                    if self.co_.nz & (1 << blk) != 0 {
                        self.add4(blk, o);
                    }
                }
            }
            _ => {
                // Intra_16x16
                let e = self.luma_edges(self.yo, 16, ib, ia, id, false);
                recon::pred_large(16, s.i16_mode, &e, &mut self.f.y[self.yo..], ys);
                // DC (8.5.10)
                if self.co_.has_dc {
                    let ls = self.scales.dc[0][qp % 6];
                    let c = self.co_.dc;
                    self.co_.dc = [0; 16];
                    let mut t = [0i32; 16];
                    for i in 0..4 {
                        let r = &c[i * 4..i * 4 + 4];
                        t[i * 4] = r[0].wrapping_add(r[1]).wrapping_add(r[2]).wrapping_add(r[3]);
                        t[i * 4 + 1] = r[0].wrapping_add(r[1]).wrapping_sub(r[2]).wrapping_sub(r[3]);
                        t[i * 4 + 2] = r[0].wrapping_sub(r[1]).wrapping_sub(r[2]).wrapping_add(r[3]);
                        t[i * 4 + 3] = r[0].wrapping_sub(r[1]).wrapping_add(r[2]).wrapping_sub(r[3]);
                    }
                    let q6 = qp / 6;
                    for j in 0..4 {
                        let (a, b, cc, d) = (t[j], t[4 + j], t[8 + j], t[12 + j]);
                        let col = [
                            a.wrapping_add(b).wrapping_add(cc).wrapping_add(d),
                            a.wrapping_add(b).wrapping_sub(cc).wrapping_sub(d),
                            a.wrapping_sub(b).wrapping_sub(cc).wrapping_add(d),
                            a.wrapping_sub(b).wrapping_add(cc).wrapping_sub(d),
                        ];
                        for (i, &f) in col.iter().enumerate() {
                            let p = f.wrapping_mul(ls);
                            let v = if q6 >= 6 { p << (q6 - 6) } else { p.wrapping_add(1 << (5 - q6)) >> (6 - q6) } as i16;
                            // dcY[i][j] goes to the 4x4 block in row i, column j
                            if v != 0 {
                                let zi = (i >> 1) * 8 + (j >> 1) * 4 + (i & 1) * 2 + (j & 1);
                                self.co_.luma[zi * 16] = v;
                                if self.co_.nz & (1 << zi) == 0 {
                                    self.co_.dc_only |= 1 << zi;
                                }
                                self.co_.nz |= 1 << zi;
                            }
                        }
                    }
                }
                self.add_luma_residual(false);
            }
        }
        // chroma prediction
        let cs = self.cs;
        for c in 0..2 {
            let plane = if c == 0 { &mut self.f.u } else { &mut self.f.v };
            let o = self.co;
            let mut e = Edges::new();
            e.has_top = ib;
            e.has_left = ia;
            e.has_top_left = id;
            if ib {
                for i in 0..8 {
                    e.top[1 + i] = plane[o - cs + i] as i32;
                }
            }
            if ia {
                for i in 0..8 {
                    e.left[1 + i] = plane[o + i * cs - 1] as i32;
                }
            }
            if id {
                let v = plane[o - cs - 1] as i32;
                e.top[0] = v;
                e.left[0] = v;
            }
            match s.chroma_mode {
                0 => recon::pred_chroma_dc(&e, &mut plane[o..], cs),
                1 => recon::pred_large(8, 1, &e, &mut plane[o..], cs),
                2 => recon::pred_large(8, 0, &e, &mut plane[o..], cs),
                _ => recon::pred_large(8, 3, &e, &mut plane[o..], cs),
            }
        }
        self.add_chroma_residual(true);
    }
}

#[inline]
fn add_mv(p: [i16; 2], d: [i32; 2]) -> [i16; 2] {
    [(p[0] as i32).wrapping_add(d[0]) as i16, (p[1] as i32).wrapping_add(d[1]) as i16]
}

/// Bits (y * 4 + x) of the 4x4 blocks of a rectangle.
#[inline]
fn rect_mask(x: usize, y: usize, w: usize, h: usize) -> u16 {
    let row = ((1u16 << w) - 1) << x;
    let mut m = 0;
    for yy in y..y + h {
        m |= row << (yy * 4);
    }
    m
}

/// Partitions of a macroblock in 4x4 units (x, y, w, h).
fn part_rects(parts: u8) -> &'static [(usize, usize, usize, usize)] {
    match parts {
        0 => &[(0, 0, 4, 4)],
        1 => &[(0, 0, 4, 2), (0, 2, 4, 2)],
        2 => &[(0, 0, 2, 4), (2, 0, 2, 4)],
        _ => &[(0, 0, 2, 2), (2, 0, 2, 2), (0, 2, 2, 2), (2, 2, 2, 2)],
    }
}

/// Sub-macroblock partitions inside an 8x8 (4x4 units).
fn sub_rects(shape: u8) -> &'static [(usize, usize, usize, usize)] {
    match shape {
        0 => &[(0, 0, 2, 2)],
        1 => &[(0, 0, 2, 1), (0, 1, 2, 1)],
        2 => &[(0, 0, 1, 2), (1, 0, 1, 2)],
        _ => &[(0, 0, 1, 1), (1, 0, 1, 1), (0, 1, 1, 1), (1, 1, 1, 1)],
    }
}

/// The reference samples themselves when a block's luma vector is in whole samples and the block lies
/// inside the padded picture (nothing to interpolate).
#[inline]
fn whole_luma(f: &Frame, x: i32, y: i32, mv: [i16; 2], w: usize, h: usize) -> Option<&[u8]> {
    let (mx, my) = (mv[0] as i32, mv[1] as i32);
    if (mx | my) & 3 != 0 {
        return None;
    }
    let (xi, yi) = (x + (mx >> 2), y + (my >> 2));
    let pad = PAD as i32;
    if xi >= -pad && xi + w as i32 <= f.width as i32 + pad && yi >= -pad && yi + h as i32 <= f.height as i32 + pad {
        Some(&f.y[(yi + pad) as usize * f.ystride + (xi + pad) as usize..])
    } else {
        None
    }
}

/// The same for a chroma block (`mv` is the luma vector; chroma has eighth-sample fractions).
#[inline]
fn whole_chroma<'f>(f: &Frame, plane: &'f [u8], x: i32, y: i32, mv: [i16; 2], w: usize, h: usize) -> Option<&'f [u8]> {
    let (mx, my) = (mv[0] as i32, mv[1] as i32);
    if (mx | my) & 7 != 0 {
        return None;
    }
    let (xi, yi) = (x + (mx >> 3), y + (my >> 3));
    let pad = PAD as i32 / 2;
    if xi >= -pad && xi + w as i32 <= f.width as i32 / 2 + pad && yi >= -pad && yi + h as i32 <= f.height as i32 / 2 + pad {
        Some(&plane[(yi + pad) as usize * f.cstride + (xi + pad) as usize..])
    } else {
        None
    }
}

/// Luma prediction of a w x h block at picture position (x, y) with quarter-sample vector `mv` into
/// `dst`, reading past the picture edges as the clamped edge samples (8-239, 8-240).
#[allow(clippy::too_many_arguments)]
#[inline]
fn luma_pred(f: &Frame, x: i32, y: i32, mv: [i16; 2], w: usize, h: usize, dst: &mut [u8], ds: usize, emu: &mut [u8]) {
    let (mx, my) = (mv[0] as i32, mv[1] as i32);
    let xi = x + (mx >> 2);
    let yi = y + (my >> 2);
    let (fx, fy) = ((mx & 3) as u32, (my & 3) as u32);
    let (pw, ph) = (f.width as i32, f.height as i32);
    let pad = PAD as i32;
    if xi - 2 >= -pad && xi + w as i32 + 3 <= pw + pad && yi - 2 >= -pad && yi + h as i32 + 3 <= ph + pad {
        let base = ((yi - 2 + pad) as usize) * f.ystride + (xi - 2 + pad) as usize;
        simd::luma_mc(&f.y[base..], f.ystride, fx, fy, w, h, dst, ds);
    } else {
        // 24 columns per row leave room for the widest read of the vector code
        let (ew, eh) = (24, h + 5);
        for r in 0..eh {
            let sy = (yi - 2 + r as i32).clamp(0, ph - 1) as usize;
            let row = &f.y[(sy + PAD) * f.ystride + PAD..][..pw as usize];
            for (c, d) in emu[r * ew..r * ew + w + 5].iter_mut().enumerate() {
                *d = row[(xi - 2 + c as i32).clamp(0, pw - 1) as usize];
            }
        }
        simd::luma_mc(emu, ew, fx, fy, w, h, dst, ds);
    }
}

/// Chroma prediction of one component (4:2:0, eighth-sample vector from the luma vector): a w x h block
/// at chroma position (x, y) of `plane` into `dst`.
#[allow(clippy::too_many_arguments)]
#[inline]
fn chroma_pred(f: &Frame, plane: &[u8], x: i32, y: i32, mv: [i16; 2], w: usize, h: usize, dst: &mut [u8], ds: usize, emu: &mut [u8]) {
    let (mx, my) = (mv[0] as i32, mv[1] as i32);
    let xi = x + (mx >> 3);
    let yi = y + (my >> 3);
    let (fx, fy) = ((mx & 7) as u32, (my & 7) as u32);
    let (pw, ph) = (f.width as i32 / 2, f.height as i32 / 2);
    let pad = PAD as i32 / 2;
    if xi >= -pad && xi + (w as i32) < pw + pad && yi >= -pad && yi + (h as i32) < ph + pad {
        let base = ((yi + pad) as usize) * f.cstride + (xi + pad) as usize;
        simd::chroma_mc(&plane[base..], f.cstride, fx, fy, w, h, dst, ds);
    } else {
        let (ew, eh) = (24, h + 1);
        for r in 0..eh {
            let sy = (yi + r as i32).clamp(0, ph - 1) as usize;
            let row = &plane[(sy + PAD / 2) * f.cstride + PAD / 2..][..pw as usize];
            for (c, d) in emu[r * ew..r * ew + w + 1].iter_mut().enumerate() {
                *d = row[(xi + c as i32).clamp(0, pw - 1) as usize];
            }
        }
        simd::chroma_mc(emu, ew, fx, fy, w, h, dst, ds);
    }
}
