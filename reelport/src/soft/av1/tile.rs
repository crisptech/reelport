//! A tile's syntax (5.11): partitions, mode info, palettes, transform sizes and types, coefficients, CDEF indices and
//! loop restoration units, with the CDF selection of 8.3.2; prediction and reconstruction are called block by block.

use super::cdf::{self, Cdfs};
use super::intra::{self, IntraParams, DC_PRED, H_PRED, SMOOTH_PRED, SMOOTH_H_PRED, SMOOTH_V_PRED, UV_CFL_PRED, V_PRED};
use super::symbol::Symbols;
use super::tables::*;
use super::*;

pub const MAX_MV_STACK: usize = 8;

/// The current block's syntax elements and derived values (the variables of 5.11.5 onwards).
#[derive(Clone, Default)]
pub struct Block {
    pub mi_row: usize,
    pub mi_col: usize,
    pub size: usize,
    pub bw4: usize,
    pub bh4: usize,
    pub has_chroma: bool,
    pub avail_u: bool,
    pub avail_l: bool,
    pub avail_u_chroma: bool,
    pub avail_l_chroma: bool,
    pub skip: bool,
    pub skip_mode: bool,
    pub is_inter: bool,
    pub use_intrabc: bool,
    pub segment_id: usize,
    pub lossless: bool,
    pub y_mode: u8,
    pub uv_mode: u8,
    pub angle_delta_y: i32,
    pub angle_delta_uv: i32,
    pub use_filter_intra: bool,
    pub filter_intra_mode: u8,
    pub cfl_alpha_u: i32,
    pub cfl_alpha_v: i32,
    pub palette_size_y: usize,
    pub palette_size_uv: usize,
    pub palette_y: [u16; 8],
    pub palette_u: [u16; 8],
    pub palette_v: [u16; 8],
    pub ref_frame: [i8; 2],
    pub mv: [[i32; 2]; 2],
    pub pred_mv: [[i32; 2]; 2],
    pub interp_filter: [u8; 2],
    pub motion_mode: u8,
    pub interintra: bool,
    pub interintra_mode: u8,
    pub wedge_interintra: bool,
    pub wedge_index: usize,
    pub wedge_sign: usize,
    pub mask_type: usize,
    pub compound_type: u8,
    pub comp_group_idx: u8,
    pub compound_idx: u8,
    pub ref_mv_idx: usize,
    pub tx_size: usize,
    pub max_luma_w: i32,
    pub max_luma_h: i32,
    pub left_ref: [i8; 2],
    pub above_ref: [i8; 2],
    pub left_intra: bool,
    pub above_intra: bool,
    pub left_single: bool,
    pub above_single: bool,
    pub local_valid: bool,
    pub local_warp: [i32; 6],
}

/// The motion vector prediction state of 7.10.2 for the current block.
#[derive(Clone, Default)]
pub struct MvStack {
    pub num_mv_found: usize,
    pub new_mv_count: usize,
    pub ref_stack_mv: [[[i32; 2]; 2]; MAX_MV_STACK + 1],
    pub weight_stack: [i32; MAX_MV_STACK + 1],
    pub global_mvs: [[i32; 2]; 2],
    pub found_match: bool,
    pub close_matches: usize,
    pub total_matches: usize,
    pub new_mv_ctx: usize,
    pub ref_mv_ctx: usize,
    pub zero_mv_ctx: usize,
    pub drl_ctx_stack: [usize; MAX_MV_STACK + 1],
    pub ref_id_count: [usize; 2],
    pub ref_diff_count: [usize; 2],
    pub ref_id_mvs: [[[i32; 2]; 2]; 2],
    pub ref_diff_mvs: [[[i32; 2]; 2]; 2],
    pub num_samples: usize,
    pub num_samples_scanned: usize,
    pub cand_list: [[i32; 4]; 8],
}

pub struct Tile<'a, P> {
    pub f: &'a FrameInfo<'a, P>,
    pub sd: Symbols<'a>,
    pub cdf: Cdfs,
    /// TileIntraFrameYModeCdf (always from the default).
    pub kf_y_mode: [[[u16; 14]; 5]; 5],
    pub row_start: usize,
    pub row_end: usize,
    pub col_start: usize,
    pub col_end: usize,
    pub current_q: i32,
    pub delta_lf: [i32; 4],
    pub ref_sgr_xqd: [[i32; 2]; 3],
    pub ref_lr_wiener: [[[i32; 3]; 2]; 3],
    pub read_deltas: bool,
    above_level: [Vec<u8>; 3],
    above_dc: [Vec<u8>; 3],
    left_level: [Vec<u8>; 3],
    left_dc: [Vec<u8>; 3],
    above_seg_pred: Vec<u8>,
    left_seg_pred: Vec<u8>,
    above_pal: [Vec<[u16; 8]>; 2],
    left_pal: [Vec<[u16; 8]>; 2],
    /// BlockDecoded[ plane ][ -1..=32 ][ -1..=32 ] (offset by one).
    block_decoded: [[[bool; 35]; 35]; 3],
    pub b: Block,
    pub s: MvStack,
    pub quant: Box<[i32; 1024]>,
    /// The coefficient levels of the block being read, padded (coeffs).
    levels: Vec<u8>,
    /// Scratch for the inverse transforms.
    pub itx: Box<super::itx::Scratch>,
    color_map_y: Box<[u8; 64 * 64]>,
    color_map_uv: Box<[u8; 64 * 64]>,
    /// Scratch for inter prediction (two predictions, masks, the above/left OBMC predictions).
    pub scratch: super::inter::Scratch,
    /// PlaneTxType of the transform block being read.
    pub plane_tx_type: u8,
}

/// A tile's larger scratch (about 400 KB), kept by the decoder from one frame to the next.
pub struct TileScratch {
    cdf: Option<Cdfs>,
    quant: Box<[i32; 1024]>,
    levels: Vec<u8>,
    itx: Box<super::itx::Scratch>,
    color_map_y: Box<[u8; 64 * 64]>,
    color_map_uv: Box<[u8; 64 * 64]>,
    inter: super::inter::Scratch,
}

impl TileScratch {
    fn new() -> TileScratch {
        TileScratch {
            cdf: None,
            quant: Box::new([0; 1024]),
            levels: vec![0; 36 * 36],
            itx: Box::default(),
            color_map_y: Box::new([0; 64 * 64]),
            color_map_uv: Box::new([0; 64 * 64]),
            inter: Default::default(),
        }
    }
}

/// decode_tile( ) for one tile; returns its final CDFs when it is the tile context_update_tile_id names. `scratch`:
/// the worker's scratch from an earlier tile (None: new), left there for the next.
pub fn decode_tile<P: Pixel>(f: &FrameInfo<P>, data: &[u8], tile_row: usize, tile_col: usize, cdfs: &Cdfs, save: bool, scratch: &mut Option<TileScratch>) -> Result<Option<Cdfs>> {
    let h = f.h;
    let shift = if f.sb128 { 5 } else { 4 };
    let start = |sizes: &[u16], i: usize, end: usize| -> usize { ((sizes.iter().take(i).map(|&s| s as usize).sum::<usize>()) << shift).min(end) };
    let (tc, tr) = (h.tile_cols as usize, h.tile_rows as usize);
    if tile_row >= tr || tile_col >= tc {
        return Err("damaged stream: a tile outside the frame".into());
    }
    let col_start = start(&h.tile_widths_sb, tile_col, f.mi_cols);
    let col_end = if tile_col + 1 == tc { f.mi_cols } else { start(&h.tile_widths_sb, tile_col + 1, f.mi_cols) };
    let row_start = start(&h.tile_heights_sb, tile_row, f.mi_rows);
    let row_end = if tile_row + 1 == tr { f.mi_rows } else { start(&h.tile_heights_sb, tile_row + 1, f.mi_rows) };
    let n = f.g.mi_stride;
    let rows = f.mi_rows.next_multiple_of(32);
    let mut sc = scratch.take().unwrap_or_else(TileScratch::new);
    // what is read before it is written starts at zero, as in a new scratch
    sc.quant.fill(0);
    sc.levels.fill(0);
    let cdf = match sc.cdf.take() {
        Some(mut c) if c.d.len() == cdfs.d.len() => {
            c.d.copy_from_slice(&cdfs.d);
            c
        }
        _ => cdfs.clone(),
    };
    let mut t = Tile {
        f,
        sd: Symbols::new(data, h.disable_cdf_update),
        cdf,
        kf_y_mode: DEFAULT_INTRA_FRAME_Y_MODE_CDF,
        row_start,
        row_end,
        col_start,
        col_end,
        current_q: h.base_q_idx as i32,
        delta_lf: [0; 4],
        ref_sgr_xqd: [SGRPROJ_XQD_MID; 3],
        ref_lr_wiener: [[WIENER_TAPS_MID; 2]; 3],
        read_deltas: false,
        above_level: [vec![0; n], vec![0; n], vec![0; n]],
        above_dc: [vec![0; n], vec![0; n], vec![0; n]],
        left_level: [vec![0; rows], vec![0; rows], vec![0; rows]],
        left_dc: [vec![0; rows], vec![0; rows], vec![0; rows]],
        above_seg_pred: vec![0; n],
        left_seg_pred: vec![0; rows],
        above_pal: [vec![[0; 8]; n], vec![[0; 8]; n]],
        left_pal: [vec![[0; 8]; rows], vec![[0; 8]; rows]],
        block_decoded: [[[false; 35]; 35]; 3],
        b: Block::default(),
        s: MvStack::default(),
        quant: sc.quant,
        levels: sc.levels,
        itx: sc.itx,
        color_map_y: sc.color_map_y,
        color_map_uv: sc.color_map_uv,
        scratch: sc.inter,
        plane_tx_type: 0,
    };
    t.decode();
    let (cdf, saved) = if save { (None, Some(t.cdf)) } else { (Some(t.cdf), None) };
    *scratch = Some(TileScratch { cdf, quant: t.quant, levels: t.levels, itx: t.itx, color_map_y: t.color_map_y, color_map_uv: t.color_map_uv, inter: t.scratch });
    Ok(saved)
}

fn neg_deinterleave(diff: i32, r: i32, max: i32) -> i32 {
    if r == 0 {
        return diff;
    }
    if r >= max - 1 {
        return max - diff - 1;
    }
    if 2 * r < max {
        if diff <= 2 * r {
            if diff & 1 != 0 {
                return r + ((diff + 1) >> 1);
            }
            return r - (diff >> 1);
        }
        diff
    } else {
        if diff <= 2 * (max - r - 1) {
            if diff & 1 != 0 {
                return r + ((diff + 1) >> 1);
            }
            return r - (diff >> 1);
        }
        max - (diff + 1)
    }
}

fn inverse_recenter(r: i32, v: i32) -> i32 {
    if v > 2 * r {
        v
    } else if v & 1 != 0 {
        r - ((v + 1) >> 1)
    } else {
        r + (v >> 1)
    }
}

pub fn get_tx_class(tx_type: u8) -> usize {
    match tx_type {
        V_DCT | V_ADST | V_FLIPADST => 2, // TX_CLASS_VERT
        H_DCT | H_ADST | H_FLIPADST => 1, // TX_CLASS_HORIZ
        _ => 0,
    }
}

fn find_tx_size(w: usize, h: usize) -> usize {
    (0..19).find(|&t| TX_WIDTH[t] as usize == w && TX_HEIGHT[t] as usize == h).unwrap_or(0)
}

impl<'a, P: Pixel> Tile<'a, P> {
    #[inline(always)]
    pub fn sym(&mut self, at: usize, k: usize) -> usize {
        self.sd.symbol(&mut self.cdf.d[at..at + k], k - 1)
    }

    #[inline(always)]
    fn lit(&mut self, n: u32) -> u32 {
        self.sd.literal(n)
    }

    #[inline(always)]
    pub fn is_inside(&self, r: isize, c: isize) -> bool {
        c >= self.col_start as isize && c < self.col_end as isize && r >= self.row_start as isize && r < self.row_end as isize
    }

    #[inline(always)]
    pub fn mi(&self, r: usize, c: usize) -> &Mi {
        self.f.g.mi(r, c)
    }

    fn sub(&self, plane: usize) -> (usize, usize) {
        self.f.sub(plane)
    }

    fn decode(&mut self) {
        let f = self.f;
        let sb4 = if f.sb128 { 32 } else { 16 };
        let sb_size = if f.sb128 { BLOCK_128X128 } else { BLOCK_64X64 };
        let mut r = self.row_start;
        while r < self.row_end {
            // clear_left_context( )
            for p in 0..3 {
                self.left_level[p].fill(0);
                self.left_dc[p].fill(0);
            }
            self.left_seg_pred.fill(0);
            let mut c = self.col_start;
            while c < self.col_end {
                self.read_deltas = f.h.delta_q_present;
                self.clear_cdef(r, c);
                self.clear_block_decoded(r, c, sb4);
                self.read_lr(r, c, sb_size);
                self.decode_partition(r, c, sb_size);
                c += sb4;
            }
            r += sb4;
        }
    }

    fn clear_block_decoded(&mut self, r: usize, c: usize, sb4: usize) {
        for plane in 0..self.f.num_planes {
            let (sx, sy) = self.sub(plane);
            let sbw4 = (self.col_end as isize - c as isize) >> sx;
            let sbh4 = (self.row_end as isize - r as isize) >> sy;
            let bd = &mut self.block_decoded[plane];
            for y in -1..=((sb4 >> sy) as isize) {
                for x in -1..=((sb4 >> sx) as isize) {
                    let v = if y < 0 && x < sbw4 {
                        true
                    } else {
                        x < 0 && y < sbh4
                    };
                    bd[(y + 1) as usize][(x + 1) as usize] = v;
                }
            }
            bd[(sb4 >> sy) + 1][0] = false;
        }
    }

    #[inline(always)]
    fn decoded(&self, plane: usize, y: isize, x: isize) -> bool {
        let (yy, xx) = (y + 1, x + 1);
        if !(0..35).contains(&yy) || !(0..35).contains(&xx) {
            return false;
        }
        self.block_decoded[plane][yy as usize][xx as usize]
    }

    fn clear_cdef(&mut self, r: usize, c: usize) {
        let g = &self.f.g;
        let set = |rr: usize, cc: usize| {
            let i = (rr >> 4) * g.cdef_stride + (cc >> 4);
            // SAFETY: rows and columns inside the 64x64 grid (rounded up to 128x128 superblocks)
            unsafe { *g.cdef_idx.add(i) = -1 };
        };
        set(r, c);
        if self.f.sb128 {
            set(r, c + 16);
            set(r + 16, c);
            set(r + 16, c + 16);
        }
    }

    fn read_cdef(&mut self) {
        let f = self.f;
        let h = f.h;
        if self.b.skip || h.coded_lossless || !f.seq.enable_cdef || h.allow_intrabc {
            return;
        }
        let g = f.g;
        let r = self.b.mi_row & !15;
        let c = self.b.mi_col & !15;
        let at = |rr: usize, cc: usize| (rr >> 4) * g.cdef_stride + (cc >> 4);
        // SAFETY: inside the 64x64 grid
        if unsafe { *g.cdef_idx.add(at(r, c)) } == -1 {
            let v = self.lit(h.cdef_bits as u32) as i8;
            let (w4, h4) = (self.b.bw4, self.b.bh4);
            let mut i = r;
            while i < r + h4 {
                let mut j = c;
                while j < c + w4 {
                    // SAFETY: inside the 64x64 grid (a block stays inside its superblock)
                    unsafe { *g.cdef_idx.add(at(i, j)) = v };
                    j += 16;
                }
                i += 16;
            }
        }
    }

    fn read_lr(&mut self, r: usize, c: usize, size: usize) {
        let f = self.f;
        let h = f.h;
        if h.allow_intrabc {
            return;
        }
        let w = NUM_4X4_BLOCKS_WIDE[size] as usize;
        let hh = NUM_4X4_BLOCKS_HIGH[size] as usize;
        for plane in 0..f.num_planes {
            if h.lr_type[plane] == RESTORE_NONE {
                continue;
            }
            let (sx, sy) = self.sub(plane);
            let unit = 1usize << h.lr_unit_log2[plane];
            let unit_rows = f.g.lr_rows[plane];
            let unit_cols = f.g.lr_cols[plane];
            let row_start = (r * (4 >> sy)).div_ceil(unit);
            let row_end = unit_rows.min(((r + hh) * (4 >> sy)).div_ceil(unit));
            let (num, den) = if h.use_superres { ((4 >> sx) * h.superres_denom as usize, unit * 8) } else { (4 >> sx, unit) };
            let col_start = (c * num).div_ceil(den);
            let col_end = unit_cols.min(((c + w) * num).div_ceil(den));
            for ur in row_start..row_end {
                for uc in col_start..col_end {
                    self.read_lr_unit(plane, ur, uc);
                }
            }
        }
    }

    fn subexp_bool(&mut self, num_syms: i32, k: i32) -> i32 {
        let mut i = 0;
        let mut mk = 0;
        loop {
            let b2 = if i > 0 { k + i - 1 } else { k };
            let a = 1 << b2;
            if num_syms <= mk + 3 * a {
                return self.sd.ns((num_syms - mk) as u32) as i32 + mk;
            }
            if self.lit(1) == 1 {
                i += 1;
                mk += a;
            } else {
                return self.lit(b2 as u32) as i32 + mk;
            }
        }
    }

    fn signed_subexp_with_ref(&mut self, low: i32, high: i32, k: i32, r: i32) -> i32 {
        let mx = high - low;
        let r = r - low;
        let v = self.subexp_bool(mx, k);
        let x = if (r << 1) <= mx { inverse_recenter(r, v) } else { mx - 1 - inverse_recenter(mx - 1 - r, v) };
        x + low
    }

    fn read_lr_unit(&mut self, plane: usize, ur: usize, uc: usize) {
        let f = self.f;
        let kind = match f.h.lr_type[plane] {
            RESTORE_WIENER => {
                if self.sym(cdf::USE_WIENER, 3) == 1 {
                    RESTORE_WIENER
                } else {
                    RESTORE_NONE
                }
            }
            RESTORE_SGRPROJ => {
                if self.sym(cdf::USE_SGRPROJ, 3) == 1 {
                    RESTORE_SGRPROJ
                } else {
                    RESTORE_NONE
                }
            }
            _ => self.sym(cdf::RESTORATION_TYPE, 4) as u8,
        };
        let mut u = LrUnit { kind, ..Default::default() };
        if kind == RESTORE_WIENER {
            for pass in 0..2 {
                let first = if plane > 0 { 1 } else { 0 };
                for j in first..3 {
                    let v = self.signed_subexp_with_ref(WIENER_TAPS_MIN[j], WIENER_TAPS_MAX[j] + 1, WIENER_TAPS_K[j], self.ref_lr_wiener[plane][pass][j]);
                    u.wiener[pass][j] = v as i8;
                    self.ref_lr_wiener[plane][pass][j] = v;
                }
            }
        } else if kind == RESTORE_SGRPROJ {
            let set = self.lit(4) as usize;
            u.sgr_set = set as u8;
            for i in 0..2 {
                let radius = SGR_PARAMS[set][i * 2];
                let (min, max) = (SGRPROJ_XQD_MIN[i], SGRPROJ_XQD_MAX[i]);
                let v = if radius != 0 {
                    self.signed_subexp_with_ref(min, max + 1, 4, self.ref_sgr_xqd[plane][i])
                } else if i == 1 {
                    ((1 << 7) - self.ref_sgr_xqd[plane][0]).clamp(min, max)
                } else {
                    0
                };
                u.sgr_xqd[i] = v as i16;
                self.ref_sgr_xqd[plane][i] = v;
            }
        }
        let g = f.g;
        if ur < g.lr_rows[plane] && uc < g.lr_cols[plane] {
            // SAFETY: inside the plane's unit array
            unsafe { *g.lr[plane].add(ur * g.lr_cols[plane] + uc) = u };
        }
    }

    fn partition_cdf(&self, r: usize, c: usize, bsize: usize) -> (usize, usize) {
        let bsl = MI_WIDTH_LOG2[bsize];
        let above = self.b.avail_u && MI_WIDTH_LOG2[self.mi(r - 1, c).size as usize] < bsl;
        let left = self.b.avail_l && MI_HEIGHT_LOG2[self.mi(r, c - 1).size as usize] < bsl;
        let ctx = left as usize * 2 + above as usize;
        match bsl {
            1 => (cdf::PARTITION_W8 + ctx * 5, 5),
            2 => (cdf::PARTITION_W16 + ctx * 11, 11),
            3 => (cdf::PARTITION_W32 + ctx * 11, 11),
            4 => (cdf::PARTITION_W64 + ctx * 11, 11),
            _ => (cdf::PARTITION_W128 + ctx * 9, 9),
        }
    }

    fn decode_partition(&mut self, r: usize, c: usize, bsize: usize) {
        let f = self.f;
        if r >= f.mi_rows || c >= f.mi_cols {
            return;
        }
        self.b.avail_u = self.is_inside(r as isize - 1, c as isize);
        self.b.avail_l = self.is_inside(r as isize, c as isize - 1);
        let num4x4 = NUM_4X4_BLOCKS_WIDE[bsize] as usize;
        let half = num4x4 >> 1;
        let quarter = half >> 1;
        let has_rows = r + half < f.mi_rows;
        let has_cols = c + half < f.mi_cols;
        let partition = if bsize < BLOCK_8X8 {
            PARTITION_NONE
        } else if has_rows && has_cols {
            let (at, k) = self.partition_cdf(r, c, bsize);
            self.sym(at, k)
        } else if has_cols {
            let (at, k) = self.partition_cdf(r, c, bsize);
            let p = &self.cdf.d[at..at + k];
            let pr = |i: usize| p[i] as i32 - if i > 0 { p[i - 1] as i32 } else { 0 };
            let mut psum = pr(PARTITION_VERT) + pr(PARTITION_SPLIT) + pr(PARTITION_HORZ_A) + pr(PARTITION_VERT_A) + pr(PARTITION_VERT_B);
            if bsize != BLOCK_128X128 {
                psum += pr(PARTITION_VERT_4);
            }
            // the spec's CDFs count up; the symbol decoder takes 32768 minus the probability of the rest
            let mut tmp = [((1 << 15) - psum).clamp(0, 32768) as u16, 1 << 15, 0];
            let split = self.sd.symbol(&mut tmp, 2) == 1;
            if split {
                PARTITION_SPLIT
            } else {
                PARTITION_HORZ
            }
        } else if has_rows {
            let (at, k) = self.partition_cdf(r, c, bsize);
            let p = &self.cdf.d[at..at + k];
            let pr = |i: usize| p[i] as i32 - if i > 0 { p[i - 1] as i32 } else { 0 };
            let mut psum = pr(PARTITION_HORZ) + pr(PARTITION_SPLIT) + pr(PARTITION_HORZ_A) + pr(PARTITION_HORZ_B) + pr(PARTITION_VERT_A);
            if bsize != BLOCK_128X128 {
                psum += pr(PARTITION_HORZ_4);
            }
            let mut tmp = [((1 << 15) - psum).clamp(0, 32768) as u16, 1 << 15, 0];
            let split = self.sd.symbol(&mut tmp, 2) == 1;
            if split {
                PARTITION_SPLIT
            } else {
                PARTITION_VERT
            }
        } else {
            PARTITION_SPLIT
        };
        let sub = PARTITION_SUBSIZE[partition][bsize] as usize;
        let split = PARTITION_SUBSIZE[PARTITION_SPLIT][bsize] as usize;
        if sub == BLOCK_INVALID || (partition != PARTITION_SPLIT && partition != PARTITION_NONE && split == BLOCK_INVALID) {
            // a partition no block size allows (a damaged stream): stop decoding this superblock
            return;
        }
        match partition {
            PARTITION_NONE => self.decode_block(r, c, sub),
            PARTITION_HORZ => {
                self.decode_block(r, c, sub);
                if has_rows {
                    self.decode_block(r + half, c, sub);
                }
            }
            PARTITION_VERT => {
                self.decode_block(r, c, sub);
                if has_cols {
                    self.decode_block(r, c + half, sub);
                }
            }
            PARTITION_SPLIT => {
                self.decode_partition(r, c, sub);
                self.decode_partition(r, c + half, sub);
                self.decode_partition(r + half, c, sub);
                self.decode_partition(r + half, c + half, sub);
            }
            PARTITION_HORZ_A => {
                self.decode_block(r, c, split);
                self.decode_block(r, c + half, split);
                self.decode_block(r + half, c, sub);
            }
            PARTITION_HORZ_B => {
                self.decode_block(r, c, sub);
                self.decode_block(r + half, c, split);
                self.decode_block(r + half, c + half, split);
            }
            PARTITION_VERT_A => {
                self.decode_block(r, c, split);
                self.decode_block(r + half, c, split);
                self.decode_block(r, c + half, sub);
            }
            PARTITION_VERT_B => {
                self.decode_block(r, c, sub);
                self.decode_block(r, c + half, split);
                self.decode_block(r + half, c + half, split);
            }
            PARTITION_HORZ_4 => {
                for i in 0..4 {
                    if i < 3 || r + quarter * 3 < f.mi_rows {
                        self.decode_block(r + quarter * i, c, sub);
                    }
                }
            }
            _ => {
                for i in 0..4 {
                    if i < 3 || c + quarter * 3 < f.mi_cols {
                        self.decode_block(r, c + quarter * i, sub);
                    }
                }
            }
        }
    }

    fn decode_block(&mut self, r: usize, c: usize, size: usize) {
        let f = self.f;
        let (sx, sy) = (f.seq.subsampling_x, f.seq.subsampling_y);
        let bw4 = NUM_4X4_BLOCKS_WIDE[size] as usize;
        let bh4 = NUM_4X4_BLOCKS_HIGH[size] as usize;
        let mut b = Block { mi_row: r, mi_col: c, size, bw4, bh4, ..Default::default() };
        b.has_chroma = if bh4 == 1 && sy && r & 1 == 0 || bw4 == 1 && sx && c & 1 == 0 { false } else { f.num_planes > 1 };
        b.avail_u = self.is_inside(r as isize - 1, c as isize);
        b.avail_l = self.is_inside(r as isize, c as isize - 1);
        b.avail_u_chroma = b.avail_u;
        b.avail_l_chroma = b.avail_l;
        if b.has_chroma {
            if sy && bh4 == 1 {
                b.avail_u_chroma = self.is_inside(r as isize - 2, c as isize);
            }
            if sx && bw4 == 1 {
                b.avail_l_chroma = self.is_inside(r as isize, c as isize - 2);
            }
        } else {
            b.avail_u_chroma = false;
            b.avail_l_chroma = false;
        }
        b.ref_frame = [INTRA_FRAME, NONE];
        self.b = b;
        if f.intra {
            self.intra_frame_mode_info();
        } else {
            self.inter_frame_mode_info();
        }
        super::cover::block(&self.b, f.num_planes);
        self.palette_tokens();
        self.read_block_tx_size();
        if self.b.skip {
            self.reset_block_context();
        }
        // the arrays of 5.11.5 (all of them here: prediction and the residual read only other blocks' entries, or
        // this block's RefFrames)
        let b = &self.b;
        let is_compound = b.ref_frame[1] > INTRA_FRAME;
        let stamp = f.stamp;
        let row_end = (r + bh4).min(f.mi_rows);
        let col_end = (c + bw4).min(f.mi_cols);
        let write_uv = b.ref_frame[0] == INTRA_FRAME && b.has_chroma;
        for y in r..row_end {
            for x in c..col_end {
                let m = f.g.mi_mut(y, x);
                let inter_tx = m.inter_tx;
                let uv = m.uv_mode;
                let mut n = Mi {
                    mv: m.mv,
                    ref_frame: b.ref_frame,
                    stamp,
                    size: size as u8,
                    y_mode: b.y_mode,
                    uv_mode: if write_uv { b.uv_mode } else { uv },
                    interp: m.interp,
                    is_inter: b.is_inter,
                    skip: b.skip,
                    skip_mode: b.skip_mode,
                    comp_group_idx: m.comp_group_idx,
                    compound_idx: m.compound_idx,
                    seg_id: b.segment_id as u8,
                    tx_size: b.tx_size as u8,
                    inter_tx,
                    palette_size: [b.palette_size_y as u8, b.palette_size_uv as u8],
                    delta_lf: [self.delta_lf[0] as i8, self.delta_lf[1] as i8, self.delta_lf[2] as i8, self.delta_lf[3] as i8],
                };
                if b.is_inter {
                    if !b.use_intrabc {
                        n.comp_group_idx = b.comp_group_idx;
                        n.compound_idx = b.compound_idx;
                    }
                    n.interp = b.interp_filter;
                    for l in 0..1 + is_compound as usize {
                        n.mv[l] = [b.mv[l][0] as i16, b.mv[l][1] as i16];
                    }
                }
                *m = n;
            }
        }
        // the palette colors the next blocks' caches read
        if b.palette_size_y > 0 || b.palette_size_uv > 0 {
            let (py, pu) = (b.palette_y, b.palette_u);
            for x in c..col_end {
                self.above_pal[0][x] = py;
                self.above_pal[1][x] = pu;
            }
            for y in r..row_end {
                self.left_pal[0][y] = py;
                self.left_pal[1][y] = pu;
            }
        }
        self.compute_prediction();
        self.residual();
    }

    fn reset_block_context(&mut self) {
        let b = &self.b;
        for plane in 0..1 + 2 * b.has_chroma as usize {
            let (sx, sy) = self.f.sub(plane);
            for i in (b.mi_col >> sx)..((b.mi_col + b.bw4) >> sx) {
                self.above_level[plane][i] = 0;
                self.above_dc[plane][i] = 0;
            }
            for i in (b.mi_row >> sy)..((b.mi_row + b.bh4) >> sy) {
                self.left_level[plane][i] = 0;
                self.left_dc[plane][i] = 0;
            }
        }
    }

    // ---- mode info -------------------------------------------------------------------------------------------------

    fn intra_frame_mode_info(&mut self) {
        let f = self.f;
        self.b.skip = false;
        if f.seg_pre_skip {
            self.intra_segment_id();
        }
        self.b.skip_mode = false;
        self.read_skip();
        if !f.seg_pre_skip {
            self.intra_segment_id();
        }
        self.read_cdef();
        self.read_delta_qindex();
        self.read_delta_lf();
        self.read_deltas = false;
        self.b.ref_frame = [INTRA_FRAME, NONE];
        self.b.use_intrabc = f.h.allow_intrabc && self.sym(cdf::INTRABC, 3) == 1;
        if self.b.use_intrabc {
            let b = &mut self.b;
            b.is_inter = true;
            b.y_mode = DC_PRED;
            b.uv_mode = DC_PRED;
            b.motion_mode = SIMPLE;
            b.compound_type = COMPOUND_AVERAGE;
            b.palette_size_y = 0;
            b.palette_size_uv = 0;
            b.interp_filter = [BILINEAR, BILINEAR];
            self.find_mv_stack(false);
            self.assign_mv(false);
        } else {
            self.b.is_inter = false;
            let (r, c) = (self.b.mi_row, self.b.mi_col);
            let above = if self.b.avail_u { self.mi(r - 1, c).y_mode } else { DC_PRED };
            let left = if self.b.avail_l { self.mi(r, c - 1).y_mode } else { DC_PRED };
            let a = INTRA_MODE_CONTEXT[above.min(12) as usize] as usize;
            let l = INTRA_MODE_CONTEXT[left.min(12) as usize] as usize;
            let mode = self.sd.symbol(&mut self.kf_y_mode[a][l], 13) as u8;
            self.b.y_mode = mode;
            self.intra_angle_info_y();
            if self.b.has_chroma {
                self.read_uv_mode();
            }
            self.b.palette_size_y = 0;
            self.b.palette_size_uv = 0;
            let s = self.b.size;
            if s >= BLOCK_8X8 && block_width(s) <= 64 && block_height(s) <= 64 && f.h.allow_screen_content_tools {
                self.palette_mode_info();
            }
            self.filter_intra_mode_info();
        }
    }

    fn read_uv_mode(&mut self) {
        let s = self.b.size;
        let cfl_allowed = if self.b.lossless && SUBSAMPLED_SIZE[s][self.f.seq.subsampling_x as usize][self.f.seq.subsampling_y as usize] as usize == BLOCK_4X4 {
            true
        } else {
            !self.b.lossless && block_width(s).max(block_height(s)) <= 32
        };
        let y = self.b.y_mode as usize;
        let mode = if cfl_allowed { self.sym(cdf::UV_MODE_CFL_ALLOWED + y * 15, 15) } else { self.sym(cdf::UV_MODE_CFL_NOT_ALLOWED + y * 14, 14) };
        self.b.uv_mode = mode as u8;
        if self.b.uv_mode == UV_CFL_PRED {
            self.read_cfl_alphas();
        }
        self.intra_angle_info_uv();
    }

    fn intra_angle_info_y(&mut self) {
        self.b.angle_delta_y = 0;
        if self.b.size >= BLOCK_8X8 && intra::is_directional(self.b.y_mode) {
            let m = (self.b.y_mode - V_PRED) as usize;
            self.b.angle_delta_y = self.sym(cdf::ANGLE_DELTA + m * 8, 8) as i32 - 3;
        }
    }

    fn intra_angle_info_uv(&mut self) {
        self.b.angle_delta_uv = 0;
        if self.b.size >= BLOCK_8X8 && intra::is_directional(self.b.uv_mode) {
            let m = (self.b.uv_mode - V_PRED) as usize;
            self.b.angle_delta_uv = self.sym(cdf::ANGLE_DELTA + m * 8, 8) as i32 - 3;
        }
    }

    fn read_cfl_alphas(&mut self) {
        let signs = self.sym(cdf::CFL_SIGN, 9) as i32;
        let sign_u = (signs + 1) / 3;
        let sign_v = (signs + 1) % 3;
        self.b.cfl_alpha_u = if sign_u != 0 {
            let ctx = ((sign_u - 1) * 3 + sign_v) as usize;
            let a = 1 + self.sym(cdf::CFL_ALPHA + ctx * 17, 17) as i32;
            if sign_u == 1 {
                -a
            } else {
                a
            }
        } else {
            0
        };
        self.b.cfl_alpha_v = if sign_v != 0 {
            let ctx = ((sign_v - 1) * 3 + sign_u) as usize;
            let a = 1 + self.sym(cdf::CFL_ALPHA + ctx * 17, 17) as i32;
            if sign_v == 1 {
                -a
            } else {
                a
            }
        } else {
            0
        };
    }

    fn intra_segment_id(&mut self) {
        if self.f.h.segmentation_enabled {
            self.read_segment_id();
        } else {
            self.b.segment_id = 0;
        }
        self.b.lossless = self.f.lossless[self.b.segment_id];
    }

    fn read_segment_id(&mut self) {
        let (r, c) = (self.b.mi_row, self.b.mi_col);
        let (au, al) = (self.b.avail_u, self.b.avail_l);
        let prev_ul = if au && al { self.mi(r - 1, c - 1).seg_id as i32 } else { -1 };
        let prev_u = if au { self.mi(r - 1, c).seg_id as i32 } else { -1 };
        let prev_l = if al { self.mi(r, c - 1).seg_id as i32 } else { -1 };
        let pred = if prev_u == -1 {
            if prev_l == -1 {
                0
            } else {
                prev_l
            }
        } else if prev_l == -1 || prev_ul == prev_u {
            prev_u
        } else {
            prev_l
        };
        if self.b.skip {
            self.b.segment_id = pred as usize;
        } else {
            let ctx = if prev_ul < 0 {
                0
            } else if prev_ul == prev_u && prev_ul == prev_l {
                2
            } else if prev_ul == prev_u || prev_ul == prev_l || prev_u == prev_l {
                1
            } else {
                0
            };
            let v = self.sym(cdf::SEGMENT_ID + ctx * 9, 9) as i32;
            let s = neg_deinterleave(v, pred, self.f.last_active_seg as i32 + 1);
            self.b.segment_id = s.clamp(0, 7) as usize;
        }
    }

    fn read_skip(&mut self) {
        let f = self.f;
        if f.seg_pre_skip && f.seg_feature(self.b.segment_id, SEG_LVL_SKIP) {
            self.b.skip = true;
        } else {
            let (r, c) = (self.b.mi_row, self.b.mi_col);
            let mut ctx = 0;
            if self.b.avail_u {
                ctx += self.mi(r - 1, c).skip as usize;
            }
            if self.b.avail_l {
                ctx += self.mi(r, c - 1).skip as usize;
            }
            self.b.skip = self.sym(cdf::SKIP + ctx * 3, 3) == 1;
        }
    }

    fn read_skip_mode(&mut self) {
        let f = self.f;
        let s = self.b.segment_id;
        let sz = self.b.size;
        if f.seg_feature(s, SEG_LVL_SKIP) || f.seg_feature(s, SEG_LVL_REF_FRAME) || f.seg_feature(s, SEG_LVL_GLOBALMV) || !f.h.skip_mode_present || block_width(sz) < 8 || block_height(sz) < 8 {
            self.b.skip_mode = false;
        } else {
            let (r, c) = (self.b.mi_row, self.b.mi_col);
            let mut ctx = 0;
            if self.b.avail_u {
                ctx += self.mi(r - 1, c).skip_mode as usize;
            }
            if self.b.avail_l {
                ctx += self.mi(r, c - 1).skip_mode as usize;
            }
            self.b.skip_mode = self.sym(cdf::SKIP_MODE + ctx * 3, 3) == 1;
        }
    }

    fn read_delta_qindex(&mut self) {
        let sb = if self.f.sb128 { BLOCK_128X128 } else { BLOCK_64X64 };
        if self.b.size == sb && self.b.skip {
            return;
        }
        if self.read_deltas {
            let mut abs = self.sym(cdf::DELTA_Q, 5) as i32;
            if abs == 3 {
                let rem = self.lit(3) + 1;
                abs = self.lit(rem) as i32 + (1 << rem) + 1;
            }
            if abs != 0 {
                let sign = self.lit(1) == 1;
                let reduced = if sign { -abs } else { abs };
                self.current_q = (self.current_q + (reduced << self.f.h.delta_q_res)).clamp(1, 255);
            }
        }
    }

    fn read_delta_lf(&mut self) {
        let f = self.f;
        let sb = if f.sb128 { BLOCK_128X128 } else { BLOCK_64X64 };
        if self.b.size == sb && self.b.skip {
            return;
        }
        if self.read_deltas && f.h.delta_lf_present {
            let count = if f.h.delta_lf_multi {
                if f.num_planes > 1 {
                    4
                } else {
                    2
                }
            } else {
                1
            };
            for i in 0..count {
                let at = if f.h.delta_lf_multi { cdf::DELTA_LF_MULTI + i * 5 } else { cdf::DELTA_LF };
                let mut abs = self.sym(at, 5) as i32;
                if abs == 3 {
                    let n = self.lit(3) + 1;
                    abs = self.lit(n) as i32 + (1 << n) + 1;
                }
                if abs != 0 {
                    let sign = self.lit(1) == 1;
                    let reduced = if sign { -abs } else { abs };
                    self.delta_lf[i] = (self.delta_lf[i] + (reduced << f.h.delta_lf_res)).clamp(-63, 63);
                }
            }
        }
    }

    fn read_tx_size(&mut self, allow_select: bool) {
        if self.b.lossless {
            self.b.tx_size = TX_4X4;
            return;
        }
        let s = self.b.size;
        let max_rect = MAX_TX_SIZE_RECT[s] as usize;
        let max_depth = MAX_TX_DEPTH[s] as usize;
        self.b.tx_size = max_rect;
        if s > BLOCK_4X4 && allow_select && self.f.h.tx_mode == 2 {
            // tx_depth's context
            let (r, c) = (self.b.mi_row, self.b.mi_col);
            let max_w = TX_WIDTH[max_rect] as usize;
            let max_h = TX_HEIGHT[max_rect] as usize;
            let above_w = if self.b.avail_u {
                let m = self.mi(r - 1, c);
                if m.is_inter {
                    block_width(m.size as usize)
                } else {
                    self.above_tx_width(r, c)
                }
            } else {
                0
            };
            let left_h = if self.b.avail_l {
                let m = self.mi(r, c - 1);
                if m.is_inter {
                    block_height(m.size as usize)
                } else {
                    self.left_tx_height(r, c)
                }
            } else {
                0
            };
            let ctx = (above_w >= max_w) as usize + (left_h >= max_h) as usize;
            let depth = match max_depth {
                4 => self.sym(cdf::TX_64X64 + ctx * 4, 4),
                3 => self.sym(cdf::TX_32X32 + ctx * 4, 4),
                2 => self.sym(cdf::TX_16X16 + ctx * 4, 4),
                _ => self.sym(cdf::TX_8X8 + ctx * 3, 3),
            };
            for _ in 0..depth {
                self.b.tx_size = SPLIT_TX_SIZE[self.b.tx_size] as usize;
            }
        }
    }

    fn above_tx_width(&self, row: usize, col: usize) -> usize {
        if row == self.b.mi_row {
            if !self.b.avail_u {
                return 64;
            }
            let m = self.mi(row - 1, col);
            if m.skip && m.is_inter {
                return block_width(m.size as usize);
            }
        }
        TX_WIDTH[self.mi(row - 1, col).inter_tx as usize] as usize
    }

    fn left_tx_height(&self, row: usize, col: usize) -> usize {
        if col == self.b.mi_col {
            if !self.b.avail_l {
                return 64;
            }
            let m = self.mi(row, col - 1);
            if m.skip && m.is_inter {
                return block_height(m.size as usize);
            }
        }
        TX_HEIGHT[self.mi(row, col - 1).inter_tx as usize] as usize
    }

    fn set_inter_tx(&self, row: usize, col: usize, h4: usize, w4: usize, tx: usize) {
        let f = self.f;
        for r in row..(row + h4).min(f.mi_rows) {
            for c in col..(col + w4).min(f.mi_cols) {
                f.g.mi_mut(r, c).inter_tx = tx as u8;
            }
        }
    }

    fn read_block_tx_size(&mut self) {
        let f = self.f;
        let b = &self.b;
        let (bw4, bh4) = (b.bw4, b.bh4);
        if f.h.tx_mode == 2 && b.size > BLOCK_4X4 && b.is_inter && !b.skip && !b.lossless {
            let max_tx = MAX_TX_SIZE_RECT[b.size] as usize;
            let tw4 = TX_WIDTH[max_tx] as usize / 4;
            let th4 = TX_HEIGHT[max_tx] as usize / 4;
            let (mr, mc) = (b.mi_row, b.mi_col);
            let mut row = mr;
            while row < mr + bh4 {
                let mut col = mc;
                while col < mc + bw4 {
                    self.read_var_tx_size(row, col, max_tx, 0);
                    col += tw4;
                }
                row += th4;
            }
        } else {
            let allow = !b.skip || !b.is_inter;
            self.read_tx_size(allow);
            let b = &self.b;
            self.set_inter_tx(b.mi_row, b.mi_col, bh4, bw4, b.tx_size);
        }
    }

    fn read_var_tx_size(&mut self, row: usize, col: usize, tx: usize, depth: usize) {
        let f = self.f;
        if row >= f.mi_rows || col >= f.mi_cols {
            return;
        }
        let split = if tx == TX_4X4 || depth == 2 {
            false
        } else {
            let above = self.above_tx_width(row, col) < TX_WIDTH[tx] as usize;
            let left = self.left_tx_height(row, col) < TX_HEIGHT[tx] as usize;
            let s = self.b.size;
            let size = 64.min(block_width(s).max(block_height(s)));
            let max_tx = find_tx_size(size, size);
            let sqr_up = TX_SIZE_SQR_UP[tx] as usize;
            let ctx = (sqr_up != max_tx) as usize * 3 + (TX_SIZES - 1 - max_tx) * 6 + above as usize + left as usize;
            self.sym(cdf::TXFM_SPLIT + ctx.min(20) * 3, 3) == 1
        };
        let w4 = TX_WIDTH[tx] as usize / 4;
        let h4 = TX_HEIGHT[tx] as usize / 4;
        if split {
            let sub = SPLIT_TX_SIZE[tx] as usize;
            let step_w = TX_WIDTH[sub] as usize / 4;
            let step_h = TX_HEIGHT[sub] as usize / 4;
            let mut i = 0;
            while i < h4 {
                let mut j = 0;
                while j < w4 {
                    self.read_var_tx_size(row + i, col + j, sub, depth + 1);
                    j += step_w;
                }
                i += step_h;
            }
        } else {
            self.set_inter_tx(row, col, h4, w4, tx);
            self.b.tx_size = tx;
        }
    }

    fn inter_frame_mode_info(&mut self) {
        let f = self.f;
        self.b.use_intrabc = false;
        let (r, c) = (self.b.mi_row, self.b.mi_col);
        let (au, al) = (self.b.avail_u, self.b.avail_l);
        self.b.left_ref = if al { self.mi(r, c - 1).ref_frame } else { [INTRA_FRAME, NONE] };
        self.b.above_ref = if au { self.mi(r - 1, c).ref_frame } else { [INTRA_FRAME, NONE] };
        self.b.left_intra = self.b.left_ref[0] <= INTRA_FRAME;
        self.b.above_intra = self.b.above_ref[0] <= INTRA_FRAME;
        self.b.left_single = self.b.left_ref[1] <= INTRA_FRAME;
        self.b.above_single = self.b.above_ref[1] <= INTRA_FRAME;
        self.b.skip = false;
        self.inter_segment_id(true);
        self.read_skip_mode();
        if self.b.skip_mode {
            self.b.skip = true;
        } else {
            self.read_skip();
        }
        if !f.seg_pre_skip {
            self.inter_segment_id(false);
        }
        self.b.lossless = f.lossless[self.b.segment_id];
        self.read_cdef();
        self.read_delta_qindex();
        self.read_delta_lf();
        self.read_deltas = false;
        self.read_is_inter();
        if self.b.is_inter {
            self.inter_block_mode_info();
        } else {
            self.intra_block_mode_info();
        }
    }

    fn get_segment_id(&self) -> usize {
        let f = self.f;
        let b = &self.b;
        let x_mis = (f.mi_cols - b.mi_col).min(b.bw4);
        let y_mis = (f.mi_rows - b.mi_row).min(b.bh4);
        let mut seg = 7u8;
        for y in 0..y_mis {
            for x in 0..x_mis {
                seg = seg.min(f.prev_seg[(b.mi_row + y) * f.g.mi_stride + b.mi_col + x]);
            }
        }
        seg as usize
    }

    fn inter_segment_id(&mut self, pre_skip: bool) {
        let f = self.f;
        let h = f.h;
        if !h.segmentation_enabled {
            self.b.segment_id = 0;
            return;
        }
        let predicted = self.get_segment_id();
        if !h.segmentation_update_map {
            self.b.segment_id = predicted;
            return;
        }
        if pre_skip && !f.seg_pre_skip {
            self.b.segment_id = 0;
            return;
        }
        let (r, c, bw4, bh4) = (self.b.mi_row, self.b.mi_col, self.b.bw4, self.b.bh4);
        if !pre_skip && self.b.skip {
            for i in 0..bw4 {
                if c + i < self.above_seg_pred.len() {
                    self.above_seg_pred[c + i] = 0;
                }
            }
            for i in 0..bh4 {
                if r + i < self.left_seg_pred.len() {
                    self.left_seg_pred[r + i] = 0;
                }
            }
            self.read_segment_id();
            return;
        }
        if h.segmentation_temporal_update {
            let ctx = self.left_seg_pred[r] as usize + self.above_seg_pred[c] as usize;
            let pred = self.sym(cdf::SEGMENT_ID_PREDICTED + ctx * 3, 3) as u8;
            if pred == 1 {
                self.b.segment_id = predicted;
            } else {
                self.read_segment_id();
            }
            for i in 0..bw4 {
                if c + i < self.above_seg_pred.len() {
                    self.above_seg_pred[c + i] = pred;
                }
            }
            for i in 0..bh4 {
                if r + i < self.left_seg_pred.len() {
                    self.left_seg_pred[r + i] = pred;
                }
            }
        } else {
            self.read_segment_id();
        }
    }

    fn read_is_inter(&mut self) {
        let f = self.f;
        let s = self.b.segment_id;
        self.b.is_inter = if self.b.skip_mode {
            true
        } else if f.seg_feature(s, SEG_LVL_REF_FRAME) {
            f.h.feature_data[s][SEG_LVL_REF_FRAME] != 0
        } else if f.seg_feature(s, SEG_LVL_GLOBALMV) {
            true
        } else {
            let b = &self.b;
            let ctx = if b.avail_u && b.avail_l {
                if b.left_intra && b.above_intra {
                    3
                } else {
                    (b.left_intra || b.above_intra) as usize
                }
            } else if b.avail_u || b.avail_l {
                2 * (if b.avail_u { b.above_intra } else { b.left_intra }) as usize
            } else {
                0
            };
            self.sym(cdf::IS_INTER + ctx * 3, 3) == 1
        };
    }

    fn intra_block_mode_info(&mut self) {
        let f = self.f;
        self.b.ref_frame = [INTRA_FRAME, NONE];
        let ctx = SIZE_GROUP[self.b.size] as usize;
        self.b.y_mode = self.sym(cdf::Y_MODE + ctx * 14, 14) as u8;
        self.intra_angle_info_y();
        if self.b.has_chroma {
            self.read_uv_mode();
        }
        self.b.palette_size_y = 0;
        self.b.palette_size_uv = 0;
        let s = self.b.size;
        if s >= BLOCK_8X8 && block_width(s) <= 64 && block_height(s) <= 64 && f.h.allow_screen_content_tools {
            self.palette_mode_info();
        }
        self.filter_intra_mode_info();
    }

    fn filter_intra_mode_info(&mut self) {
        self.b.use_filter_intra = false;
        let s = self.b.size;
        if self.f.seq.enable_filter_intra && self.b.y_mode == DC_PRED && self.b.palette_size_y == 0 && block_width(s).max(block_height(s)) <= 32 {
            self.b.use_filter_intra = self.sym(cdf::FILTER_INTRA + s * 3, 3) == 1;
            if self.b.use_filter_intra {
                self.b.filter_intra_mode = self.sym(cdf::FILTER_INTRA_MODE, 6) as u8;
            }
        }
    }

    fn count_refs(&self, frame: i8) -> usize {
        let b = &self.b;
        let mut c = 0;
        if b.avail_u {
            c += (b.above_ref[0] == frame) as usize + (b.above_ref[1] == frame) as usize;
        }
        if b.avail_l {
            c += (b.left_ref[0] == frame) as usize + (b.left_ref[1] == frame) as usize;
        }
        c
    }

    fn ref_count_ctx(a: usize, b: usize) -> usize {
        if a < b {
            0
        } else if a == b {
            1
        } else {
            2
        }
    }

    // the contexts of the reference syntax elements
    fn ctx_comp_ref(&self) -> usize {
        Self::ref_count_ctx(self.count_refs(LAST_FRAME) + self.count_refs(LAST2_FRAME), self.count_refs(LAST3_FRAME) + self.count_refs(GOLDEN_FRAME))
    }
    fn ctx_comp_ref_p1(&self) -> usize {
        Self::ref_count_ctx(self.count_refs(LAST_FRAME), self.count_refs(LAST2_FRAME))
    }
    fn ctx_comp_ref_p2(&self) -> usize {
        Self::ref_count_ctx(self.count_refs(LAST3_FRAME), self.count_refs(GOLDEN_FRAME))
    }
    fn ctx_comp_bwdref(&self) -> usize {
        Self::ref_count_ctx(self.count_refs(BWDREF_FRAME) + self.count_refs(ALTREF2_FRAME), self.count_refs(ALTREF_FRAME))
    }
    fn ctx_comp_bwdref_p1(&self) -> usize {
        Self::ref_count_ctx(self.count_refs(BWDREF_FRAME), self.count_refs(ALTREF2_FRAME))
    }
    fn ctx_single_ref_p1(&self) -> usize {
        let fwd = self.count_refs(LAST_FRAME) + self.count_refs(LAST2_FRAME) + self.count_refs(LAST3_FRAME) + self.count_refs(GOLDEN_FRAME);
        let bwd = self.count_refs(BWDREF_FRAME) + self.count_refs(ALTREF2_FRAME) + self.count_refs(ALTREF_FRAME);
        Self::ref_count_ctx(fwd, bwd)
    }
    fn ctx_uni_comp_ref_p1(&self) -> usize {
        Self::ref_count_ctx(self.count_refs(LAST2_FRAME), self.count_refs(LAST3_FRAME) + self.count_refs(GOLDEN_FRAME))
    }

    fn ctx_comp_mode(&self) -> usize {
        let b = &self.b;
        let back = |r: i8| (BWDREF_FRAME..=ALTREF_FRAME).contains(&r);
        if b.avail_u && b.avail_l {
            if b.above_single && b.left_single {
                (back(b.above_ref[0]) ^ back(b.left_ref[0])) as usize
            } else if b.above_single {
                2 + (back(b.above_ref[0]) || b.above_intra) as usize
            } else if b.left_single {
                2 + (back(b.left_ref[0]) || b.left_intra) as usize
            } else {
                4
            }
        } else if b.avail_u {
            if b.above_single {
                back(b.above_ref[0]) as usize
            } else {
                3
            }
        } else if b.avail_l {
            if b.left_single {
                back(b.left_ref[0]) as usize
            } else {
                3
            }
        } else {
            1
        }
    }

    fn ctx_comp_ref_type(&self) -> usize {
        let b = &self.b;
        let (above0, above1, left0, left1) = (b.above_ref[0], b.above_ref[1], b.left_ref[0], b.left_ref[1]);
        let samedir = |a: i8, c: i8| (a >= BWDREF_FRAME) == (c >= BWDREF_FRAME);
        let above_comp = b.avail_u && !b.above_intra && !b.above_single;
        let left_comp = b.avail_l && !b.left_intra && !b.left_single;
        let above_uni = above_comp && samedir(above0, above1);
        let left_uni = left_comp && samedir(left0, left1);
        if b.avail_u && !b.above_intra && b.avail_l && !b.left_intra {
            let sd = samedir(above0, left0) as usize;
            if !above_comp && !left_comp {
                1 + 2 * sd
            } else if !above_comp {
                if !left_uni {
                    1
                } else {
                    3 + sd
                }
            } else if !left_comp {
                if !above_uni {
                    1
                } else {
                    3 + sd
                }
            } else if !above_uni && !left_uni {
                0
            } else if !above_uni || !left_uni {
                2
            } else {
                3 + ((above0 == BWDREF_FRAME) == (left0 == BWDREF_FRAME)) as usize
            }
        } else if b.avail_u && b.avail_l {
            if above_comp {
                1 + 2 * above_uni as usize
            } else if left_comp {
                1 + 2 * left_uni as usize
            } else {
                2
            }
        } else if above_comp {
            4 * above_uni as usize
        } else if left_comp {
            4 * left_uni as usize
        } else {
            2
        }
    }

    fn read_ref_frames(&mut self) {
        let f = self.f;
        let s = self.b.segment_id;
        if self.b.skip_mode {
            self.b.ref_frame = f.skip_mode_frame;
            return;
        }
        if f.seg_feature(s, SEG_LVL_REF_FRAME) {
            self.b.ref_frame = [f.h.feature_data[s][SEG_LVL_REF_FRAME].clamp(0, 7) as i8, NONE];
            return;
        }
        if f.seg_feature(s, SEG_LVL_SKIP) || f.seg_feature(s, SEG_LVL_GLOBALMV) {
            self.b.ref_frame = [LAST_FRAME, NONE];
            return;
        }
        let comp = f.h.reference_select && self.b.bw4.min(self.b.bh4) >= 2 && {
            let ctx = self.ctx_comp_mode();
            self.sym(cdf::COMP_MODE + ctx * 3, 3) == 1
        };
        if comp {
            let ctx = self.ctx_comp_ref_type();
            let unidir = self.sym(cdf::COMP_REF_TYPE + ctx * 3, 3) == 0;
            if unidir {
                let ctx = self.ctx_single_ref_p1();
                if self.sym(cdf::UNI_COMP_REF + ctx * 9, 3) == 1 {
                    self.b.ref_frame = [BWDREF_FRAME, ALTREF_FRAME];
                } else {
                    let ctx1 = self.ctx_uni_comp_ref_p1();
                    if self.sym(cdf::UNI_COMP_REF + ctx1 * 9 + 3, 3) == 1 {
                        let ctx2 = self.ctx_comp_ref_p2();
                        if self.sym(cdf::UNI_COMP_REF + ctx2 * 9 + 6, 3) == 1 {
                            self.b.ref_frame = [LAST_FRAME, GOLDEN_FRAME];
                        } else {
                            self.b.ref_frame = [LAST_FRAME, LAST3_FRAME];
                        }
                    } else {
                        self.b.ref_frame = [LAST_FRAME, LAST2_FRAME];
                    }
                }
            } else {
                let ctx = self.ctx_comp_ref();
                let r0 = if self.sym(cdf::COMP_REF + ctx * 9, 3) == 0 {
                    let ctx = self.ctx_comp_ref_p1();
                    if self.sym(cdf::COMP_REF + ctx * 9 + 3, 3) == 1 {
                        LAST2_FRAME
                    } else {
                        LAST_FRAME
                    }
                } else {
                    let ctx = self.ctx_comp_ref_p2();
                    if self.sym(cdf::COMP_REF + ctx * 9 + 6, 3) == 1 {
                        GOLDEN_FRAME
                    } else {
                        LAST3_FRAME
                    }
                };
                let ctx = self.ctx_comp_bwdref();
                let r1 = if self.sym(cdf::COMP_BWD_REF + ctx * 6, 3) == 0 {
                    let ctx = self.ctx_comp_bwdref_p1();
                    if self.sym(cdf::COMP_BWD_REF + ctx * 6 + 3, 3) == 1 {
                        ALTREF2_FRAME
                    } else {
                        BWDREF_FRAME
                    }
                } else {
                    ALTREF_FRAME
                };
                self.b.ref_frame = [r0, r1];
            }
        } else {
            let ctx = self.ctx_single_ref_p1();
            let r0 = if self.sym(cdf::SINGLE_REF + ctx * 18, 3) == 1 {
                let ctx = self.ctx_comp_bwdref();
                if self.sym(cdf::SINGLE_REF + ctx * 18 + 3, 3) == 0 {
                    let ctx = self.ctx_comp_bwdref_p1();
                    if self.sym(cdf::SINGLE_REF + ctx * 18 + 15, 3) == 1 {
                        ALTREF2_FRAME
                    } else {
                        BWDREF_FRAME
                    }
                } else {
                    ALTREF_FRAME
                }
            } else {
                let ctx = self.ctx_comp_ref();
                if self.sym(cdf::SINGLE_REF + ctx * 18 + 6, 3) == 1 {
                    let ctx = self.ctx_comp_ref_p2();
                    if self.sym(cdf::SINGLE_REF + ctx * 18 + 12, 3) == 1 {
                        GOLDEN_FRAME
                    } else {
                        LAST3_FRAME
                    }
                } else {
                    let ctx = self.ctx_comp_ref_p1();
                    if self.sym(cdf::SINGLE_REF + ctx * 18 + 9, 3) == 1 {
                        LAST2_FRAME
                    } else {
                        LAST_FRAME
                    }
                }
            };
            self.b.ref_frame = [r0, NONE];
        }
    }

    fn inter_block_mode_info(&mut self) {
        let f = self.f;
        self.b.palette_size_y = 0;
        self.b.palette_size_uv = 0;
        self.read_ref_frames();
        let is_compound = self.b.ref_frame[1] > INTRA_FRAME;
        self.find_mv_stack(is_compound);
        let s = self.b.segment_id;
        if self.b.skip_mode {
            self.b.y_mode = NEAREST_NEARESTMV;
        } else if f.seg_feature(s, SEG_LVL_SKIP) || f.seg_feature(s, SEG_LVL_GLOBALMV) {
            self.b.y_mode = GLOBALMV;
        } else if is_compound {
            let ctx = COMPOUND_MODE_CTX_MAP[self.s.ref_mv_ctx >> 1][self.s.new_mv_ctx.min(4)] as usize;
            self.b.y_mode = NEAREST_NEARESTMV + self.sym(cdf::COMPOUND_MODE + ctx * 9, 9) as u8;
        } else {
            let ctx = self.s.new_mv_ctx;
            if self.sym(cdf::NEW_MV + ctx * 3, 3) == 0 {
                self.b.y_mode = NEWMV;
            } else {
                let ctx = self.s.zero_mv_ctx;
                if self.sym(cdf::ZERO_MV + ctx * 3, 3) == 0 {
                    self.b.y_mode = GLOBALMV;
                } else {
                    let ctx = self.s.ref_mv_ctx;
                    self.b.y_mode = if self.sym(cdf::REF_MV + ctx * 3, 3) == 0 { NEARESTMV } else { NEARMV };
                }
            }
        }
        self.b.ref_mv_idx = 0;
        let y = self.b.y_mode;
        if y == NEWMV || y == NEW_NEWMV {
            for idx in 0..2 {
                if self.s.num_mv_found > idx + 1 {
                    let ctx = self.s.drl_ctx_stack[idx];
                    if self.sym(cdf::DRL_MODE + ctx * 3, 3) == 0 {
                        self.b.ref_mv_idx = idx;
                        break;
                    }
                    self.b.ref_mv_idx = idx + 1;
                }
            }
        } else if matches!(y, NEARMV | NEAR_NEARMV | NEAR_NEWMV | NEW_NEARMV) {
            self.b.ref_mv_idx = 1;
            for idx in 1..3 {
                if self.s.num_mv_found > idx + 1 {
                    let ctx = self.s.drl_ctx_stack[idx];
                    if self.sym(cdf::DRL_MODE + ctx * 3, 3) == 0 {
                        self.b.ref_mv_idx = idx;
                        break;
                    }
                    self.b.ref_mv_idx = idx + 1;
                }
            }
        }
        self.assign_mv(is_compound);
        self.read_interintra_mode(is_compound);
        self.read_motion_mode(is_compound);
        self.read_compound_type(is_compound);
        if f.h.interpolation_filter == SWITCHABLE {
            let dirs = if f.seq.enable_dual_filter { 2 } else { 1 };
            for dir in 0..dirs {
                if self.needs_interp_filter() {
                    let ctx = self.ctx_interp_filter(dir);
                    self.b.interp_filter[dir] = self.sym(cdf::INTERP_FILTER + ctx * 4, 4) as u8;
                } else {
                    self.b.interp_filter[dir] = EIGHTTAP;
                }
            }
            if !f.seq.enable_dual_filter {
                self.b.interp_filter[1] = self.b.interp_filter[0];
            }
        } else {
            self.b.interp_filter = [f.h.interpolation_filter; 2];
        }
    }

    fn needs_interp_filter(&self) -> bool {
        let b = &self.b;
        let f = self.f;
        let large = block_width(b.size).min(block_height(b.size)) >= 8;
        if b.skip_mode || b.motion_mode == LOCALWARP {
            false
        } else if large && b.y_mode == GLOBALMV {
            f.h.gm_type[b.ref_frame[0] as usize] == TRANSLATION
        } else if large && b.y_mode == GLOBAL_GLOBALMV {
            f.h.gm_type[b.ref_frame[0] as usize] == TRANSLATION || f.h.gm_type[b.ref_frame[1] as usize] == TRANSLATION
        } else {
            true
        }
    }

    fn ctx_interp_filter(&self, dir: usize) -> usize {
        let b = &self.b;
        let mut ctx = ((dir & 1) * 2 + (b.ref_frame[1] > INTRA_FRAME) as usize) * 4;
        let (r, c) = (b.mi_row, b.mi_col);
        let mut left = 3;
        let mut above = 3;
        if b.avail_l {
            let m = self.mi(r, c - 1);
            if m.ref_frame[0] == b.ref_frame[0] || m.ref_frame[1] == b.ref_frame[0] {
                left = m.interp[dir] as usize;
            }
        }
        if b.avail_u {
            let m = self.mi(r - 1, c);
            if m.ref_frame[0] == b.ref_frame[0] || m.ref_frame[1] == b.ref_frame[0] {
                above = m.interp[dir] as usize;
            }
        }
        if left == above {
            ctx += left;
        } else if left == 3 {
            ctx += above;
        } else if above == 3 {
            ctx += left;
        } else {
            ctx += 3;
        }
        ctx.min(15)
    }

    fn get_mode(&self, list: usize) -> u8 {
        let y = self.b.y_mode;
        if list == 0 {
            if y < NEAREST_NEARESTMV {
                y
            } else if matches!(y, NEW_NEWMV | NEW_NEARESTMV | NEW_NEARMV) {
                NEWMV
            } else if matches!(y, NEAREST_NEARESTMV | NEAREST_NEWMV) {
                NEARESTMV
            } else if matches!(y, NEAR_NEARMV | NEAR_NEWMV) {
                NEARMV
            } else {
                GLOBALMV
            }
        } else if matches!(y, NEW_NEWMV | NEAREST_NEWMV | NEAR_NEWMV) {
            NEWMV
        } else if matches!(y, NEAREST_NEARESTMV | NEW_NEARESTMV) {
            NEARESTMV
        } else if matches!(y, NEAR_NEARMV | NEW_NEARMV) {
            NEARMV
        } else {
            GLOBALMV
        }
    }

    fn assign_mv(&mut self, is_compound: bool) {
        let f = self.f;
        for i in 0..1 + is_compound as usize {
            let comp_mode = if self.b.use_intrabc { NEWMV } else { self.get_mode(i) };
            if self.b.use_intrabc {
                self.b.pred_mv[0] = self.s.ref_stack_mv[0][0];
                if self.b.pred_mv[0] == [0, 0] {
                    self.b.pred_mv[0] = self.s.ref_stack_mv[1][0];
                }
                if self.b.pred_mv[0] == [0, 0] {
                    let sb4 = if f.sb128 { 32 } else { 16 };
                    if (self.b.mi_row as isize) - (sb4 as isize) < self.row_start as isize {
                        self.b.pred_mv[0] = [0, -((sb4 * 4 + 256) * 8)];
                    } else {
                        self.b.pred_mv[0] = [-(sb4 * 4 * 8), 0];
                    }
                }
            } else if comp_mode == GLOBALMV {
                self.b.pred_mv[i] = self.s.global_mvs[i];
            } else {
                let mut pos = if comp_mode == NEARESTMV { 0 } else { self.b.ref_mv_idx };
                if comp_mode == NEWMV && self.s.num_mv_found <= 1 {
                    pos = 0;
                }
                self.b.pred_mv[i] = self.s.ref_stack_mv[pos.min(MAX_MV_STACK)][i];
            }
            if comp_mode == NEWMV {
                self.read_mv(i);
            } else {
                self.b.mv[i] = self.b.pred_mv[i];
            }
        }
    }

    fn read_mv(&mut self, r: usize) {
        let ctx = if self.b.use_intrabc { 1 } else { 0 };
        let mut diff = [0i32; 2];
        let joint = self.sym(cdf::MV_JOINT + ctx * 5, 5);
        if joint == 2 || joint == 3 {
            diff[0] = self.read_mv_component(ctx, 0);
        }
        if joint == 1 || joint == 3 {
            diff[1] = self.read_mv_component(ctx, 1);
        }
        self.b.mv[r] = [self.b.pred_mv[r][0] + diff[0], self.b.pred_mv[r][1] + diff[1]];
    }

    fn read_mv_component(&mut self, ctx: usize, comp: usize) -> i32 {
        let h = self.f.h;
        let cc = ctx * 2 + comp;
        let sign = self.sym(cdf::MV_SIGN + cc * 3, 3) == 1;
        let class = self.sym(cdf::MV_CLASS + cc * 12, 12);
        let mag = if class == 0 {
            let bit = self.sym(cdf::MV_CLASS0_BIT + cc * 3, 3) as i32;
            let fr = if h.force_integer_mv { 3 } else { self.sym(cdf::MV_CLASS0_FR + (cc * 2 + bit as usize) * 5, 5) as i32 };
            let hp = if h.allow_high_precision_mv { self.sym(cdf::MV_CLASS0_HP + cc * 3, 3) as i32 } else { 1 };
            ((bit << 3) | (fr << 1) | hp) + 1
        } else {
            let mut d = 0i32;
            for i in 0..class {
                let bit = self.sym(cdf::MV_BIT + (cc * 10 + i) * 3, 3) as i32;
                d |= bit << i;
            }
            let mut mag = 2 << (class + 2);
            let fr = if h.force_integer_mv { 3 } else { self.sym(cdf::MV_FR + cc * 5, 5) as i32 };
            let hp = if h.allow_high_precision_mv { self.sym(cdf::MV_HP + cc * 3, 3) as i32 } else { 1 };
            mag += ((d << 3) | (fr << 1) | hp) + 1;
            mag
        };
        if sign {
            -mag
        } else {
            mag
        }
    }

    fn read_interintra_mode(&mut self, is_compound: bool) {
        let f = self.f;
        let s = self.b.size;
        if !self.b.skip_mode && f.seq.enable_interintra_compound && !is_compound && (BLOCK_8X8..=BLOCK_32X32).contains(&s) {
            let ctx = SIZE_GROUP[s] as usize - 1;
            self.b.interintra = self.sym(cdf::INTER_INTRA + ctx * 3, 3) == 1;
            if self.b.interintra {
                self.b.interintra_mode = self.sym(cdf::INTER_INTRA_MODE + ctx * 5, 5) as u8;
                self.b.ref_frame[1] = INTRA_FRAME;
                self.b.angle_delta_y = 0;
                self.b.angle_delta_uv = 0;
                self.b.use_filter_intra = false;
                self.b.wedge_interintra = self.sym(cdf::WEDGE_INTER_INTRA + s * 3, 3) == 1;
                if self.b.wedge_interintra {
                    self.b.wedge_index = self.sym(cdf::WEDGE_INDEX + s * 17, 17);
                    self.b.wedge_sign = 0;
                }
            }
        } else {
            self.b.interintra = false;
        }
    }

    fn read_motion_mode(&mut self, is_compound: bool) {
        let f = self.f;
        let h = f.h;
        self.b.motion_mode = SIMPLE;
        let b = &self.b;
        let s = b.size;
        if b.skip_mode || !h.is_motion_mode_switchable || block_width(s).min(block_height(s)) < 8 {
            return;
        }
        if !h.force_integer_mv && (b.y_mode == GLOBALMV || b.y_mode == GLOBAL_GLOBALMV) && h.gm_type[b.ref_frame[0] as usize] > TRANSLATION {
            return;
        }
        if is_compound || b.ref_frame[1] == INTRA_FRAME || !self.has_overlappable_candidates() {
            return;
        }
        self.find_warp_samples();
        let scaled = f.refs[self.b.ref_frame[0] as usize].as_ref().is_some_and(|r| r.scaled());
        if h.force_integer_mv || self.s.num_samples == 0 || !h.allow_warped_motion || scaled {
            let obmc = self.sym(cdf::USE_OBMC + s * 3, 3) == 1;
            self.b.motion_mode = if obmc { OBMC } else { SIMPLE };
        } else {
            self.b.motion_mode = self.sym(cdf::MOTION_MODE + s * 4, 4) as u8;
        }
    }

    fn read_compound_type(&mut self, is_compound: bool) {
        let f = self.f;
        let s = self.b.size;
        self.b.comp_group_idx = 0;
        self.b.compound_idx = 1;
        if self.b.skip_mode {
            self.b.compound_type = COMPOUND_AVERAGE;
            return;
        }
        if is_compound {
            let n = WEDGE_BITS[s];
            if f.seq.enable_masked_compound {
                let ctx = self.ctx_comp_group_idx();
                self.b.comp_group_idx = self.sym(cdf::COMP_GROUP_IDX + ctx * 3, 3) as u8;
            }
            if self.b.comp_group_idx == 0 {
                if f.seq.enable_jnt_comp {
                    let ctx = self.ctx_compound_idx();
                    self.b.compound_idx = self.sym(cdf::COMPOUND_IDX + ctx * 3, 3) as u8;
                    self.b.compound_type = if self.b.compound_idx == 1 { COMPOUND_AVERAGE } else { COMPOUND_DISTANCE };
                } else {
                    self.b.compound_type = COMPOUND_AVERAGE;
                }
            } else if n == 0 {
                self.b.compound_type = COMPOUND_DIFFWTD;
            } else {
                self.b.compound_type = self.sym(cdf::COMPOUND_TYPE + s * 3, 3) as u8;
            }
            if self.b.compound_type == COMPOUND_WEDGE {
                self.b.wedge_index = self.sym(cdf::WEDGE_INDEX + s * 17, 17);
                self.b.wedge_sign = self.lit(1) as usize;
            } else if self.b.compound_type == COMPOUND_DIFFWTD {
                self.b.mask_type = self.lit(1) as usize;
            }
        } else if self.b.interintra {
            self.b.compound_type = if self.b.wedge_interintra { COMPOUND_WEDGE } else { COMPOUND_INTRA };
        } else {
            self.b.compound_type = COMPOUND_AVERAGE;
        }
    }

    fn ctx_comp_group_idx(&self) -> usize {
        let b = &self.b;
        let (r, c) = (b.mi_row, b.mi_col);
        let mut ctx = 0;
        if b.avail_u {
            if !b.above_single {
                ctx += self.mi(r - 1, c).comp_group_idx as usize;
            } else if b.above_ref[0] == ALTREF_FRAME {
                ctx += 3;
            }
        }
        if b.avail_l {
            if !b.left_single {
                ctx += self.mi(r, c - 1).comp_group_idx as usize;
            } else if b.left_ref[0] == ALTREF_FRAME {
                ctx += 3;
            }
        }
        ctx.min(5)
    }

    fn ctx_compound_idx(&self) -> usize {
        let f = self.f;
        let b = &self.b;
        let dist = |a: u32, c: u32| crate::av1::get_relative_dist(f.seq, a, c);
        let fwd = dist(f.order_hints[b.ref_frame[0] as usize], f.h.order_hint).abs();
        let bck = dist(f.order_hints[b.ref_frame[1] as usize], f.h.order_hint).abs();
        let mut ctx = if fwd == bck { 3 } else { 0 };
        let (r, c) = (b.mi_row, b.mi_col);
        if b.avail_u {
            if !b.above_single {
                ctx += self.mi(r - 1, c).compound_idx as usize;
            } else if b.above_ref[0] == ALTREF_FRAME {
                ctx += 1;
            }
        }
        if b.avail_l {
            if !b.left_single {
                ctx += self.mi(r, c - 1).compound_idx as usize;
            } else if b.left_ref[0] == ALTREF_FRAME {
                ctx += 1;
            }
        }
        ctx.min(5)
    }

    // ---- palettes --------------------------------------------------------------------------------------------------

    fn get_palette_cache(&self, plane: usize, cache: &mut [u16; 16]) -> usize {
        let b = &self.b;
        let (r, c) = (b.mi_row, b.mi_col);
        let above_n = if (r * 4) % 64 != 0 && b.avail_u { self.mi(r - 1, c).palette_size[plane] as usize } else { 0 };
        let left_n = if b.avail_l { self.mi(r, c - 1).palette_size[plane] as usize } else { 0 };
        let above = &self.above_pal[plane][c];
        let left = &self.left_pal[plane][r];
        let (mut ai, mut li, mut n) = (0, 0, 0);
        while ai < above_n && li < left_n {
            let (ac, lc) = (above[ai], left[li]);
            if lc < ac {
                if n == 0 || lc != cache[n - 1] {
                    cache[n] = lc;
                    n += 1;
                }
                li += 1;
            } else {
                if n == 0 || ac != cache[n - 1] {
                    cache[n] = ac;
                    n += 1;
                }
                ai += 1;
                if lc == ac {
                    li += 1;
                }
            }
        }
        while ai < above_n {
            let v = above[ai];
            ai += 1;
            if n == 0 || v != cache[n - 1] {
                cache[n] = v;
                n += 1;
            }
        }
        while li < left_n {
            let v = left[li];
            li += 1;
            if n == 0 || v != cache[n - 1] {
                cache[n] = v;
                n += 1;
            }
        }
        n
    }

    fn palette_mode_info(&mut self) {
        let f = self.f;
        let bd = f.bd;
        let s = self.b.size;
        let bsize_ctx = MI_WIDTH_LOG2[s] as usize + MI_HEIGHT_LOG2[s] as usize - 2;
        let (r, c) = (self.b.mi_row, self.b.mi_col);
        let clip = |v: i32| v.clamp(0, (1 << bd) - 1) as u16;
        if self.b.y_mode == DC_PRED {
            let mut ctx = 0;
            if self.b.avail_u && self.mi(r - 1, c).palette_size[0] > 0 {
                ctx += 1;
            }
            if self.b.avail_l && self.mi(r, c - 1).palette_size[0] > 0 {
                ctx += 1;
            }
            if self.sym(cdf::PALETTE_Y_MODE + (bsize_ctx * 3 + ctx) * 3, 3) == 1 {
                let n = self.sym(cdf::PALETTE_Y_SIZE + bsize_ctx * 8, 8) + 2;
                self.b.palette_size_y = n;
                let mut cache = [0u16; 16];
                let cache_n = self.get_palette_cache(0, &mut cache);
                let mut colors = [0u16; 8];
                let mut idx = 0;
                let mut i = 0;
                while i < cache_n && idx < n {
                    if self.lit(1) == 1 {
                        colors[idx] = cache[i];
                        idx += 1;
                    }
                    i += 1;
                }
                if idx < n {
                    colors[idx] = self.lit(bd) as u16;
                    idx += 1;
                }
                let mut bits = 0;
                if idx < n {
                    bits = bd - 3 + self.lit(2);
                }
                while idx < n {
                    let delta = self.lit(bits) as i32 + 1;
                    colors[idx] = clip(colors[idx - 1] as i32 + delta);
                    let range = (1i32 << bd) - colors[idx] as i32 - 1;
                    bits = bits.min(ceil_log2(range.max(0) as u32));
                    idx += 1;
                }
                colors[..n].sort_unstable();
                self.b.palette_y = colors;
            }
        }
        if self.b.has_chroma && self.b.uv_mode == DC_PRED {
            let ctx = (self.b.palette_size_y > 0) as usize;
            if self.sym(cdf::PALETTE_UV_MODE + ctx * 3, 3) == 1 {
                let n = self.sym(cdf::PALETTE_UV_SIZE + bsize_ctx * 8, 8) + 2;
                self.b.palette_size_uv = n;
                let mut cache = [0u16; 16];
                let cache_n = self.get_palette_cache(1, &mut cache);
                let mut colors = [0u16; 8];
                let mut idx = 0;
                let mut i = 0;
                while i < cache_n && idx < n {
                    if self.lit(1) == 1 {
                        colors[idx] = cache[i];
                        idx += 1;
                    }
                    i += 1;
                }
                if idx < n {
                    colors[idx] = self.lit(bd) as u16;
                    idx += 1;
                }
                let mut bits = 0;
                if idx < n {
                    bits = bd - 3 + self.lit(2);
                }
                while idx < n {
                    let delta = self.lit(bits) as i32;
                    colors[idx] = clip(colors[idx - 1] as i32 + delta);
                    let range = (1i32 << bd) - colors[idx] as i32;
                    bits = bits.min(ceil_log2(range.max(0) as u32));
                    idx += 1;
                }
                colors[..n].sort_unstable();
                self.b.palette_u = colors;
                let mut v = [0u16; 8];
                if self.lit(1) == 1 {
                    let min_bits = bd - 4;
                    let max_val = 1i32 << bd;
                    let bits = min_bits + self.lit(2);
                    v[0] = self.lit(bd) as u16;
                    for idx in 1..n {
                        let mut delta = self.lit(bits) as i32;
                        if delta != 0 && self.lit(1) == 1 {
                            delta = -delta;
                        }
                        let mut val = v[idx - 1] as i32 + delta;
                        if val < 0 {
                            val += max_val;
                        }
                        if val >= max_val {
                            val -= max_val;
                        }
                        v[idx] = clip(val);
                    }
                } else {
                    for idx in 0..n {
                        v[idx] = self.lit(bd) as u16;
                    }
                }
                self.b.palette_v = v;
            }
        }
    }

    fn palette_tokens(&mut self) {
        let f = self.f;
        let b = &self.b;
        let mut bh = block_height(b.size);
        let mut bw = block_width(b.size);
        let mut on_h = bh.min((f.mi_rows - b.mi_row) * 4);
        let mut on_w = bw.min((f.mi_cols - b.mi_col) * 4);
        let (ny, nuv) = (b.palette_size_y, b.palette_size_uv);
        if ny > 0 {
            let mut map = std::mem::replace(&mut self.color_map_y, Box::new([0; 4096]));
            self.color_map(&mut map, ny, 0, bw, bh, on_w, on_h);
            self.color_map_y = map;
        }
        if nuv > 0 {
            let (sx, sy) = (f.seq.subsampling_x as usize, f.seq.subsampling_y as usize);
            bh >>= sy;
            bw >>= sx;
            on_h >>= sy;
            on_w >>= sx;
            if bw < 4 {
                bw += 2;
                on_w += 2;
            }
            if bh < 4 {
                bh += 2;
                on_h += 2;
            }
            let mut map = std::mem::replace(&mut self.color_map_uv, Box::new([0; 4096]));
            self.color_map(&mut map, nuv, 1, bw, bh, on_w, on_h);
            self.color_map_uv = map;
        }
    }

    fn color_map(&mut self, map: &mut [u8; 4096], n: usize, plane: usize, bw: usize, bh: usize, on_w: usize, on_h: usize) {
        if on_w == 0 || on_h == 0 || bw > 64 || bh > 64 {
            return;
        }
        map[0] = self.sd.ns(n as u32) as u8;
        let (table, k) = if plane == 0 { cdf::PALETTE_Y[n - 2] } else { cdf::PALETTE_UV[n - 2] };
        for i in 1..on_h + on_w - 1 {
            let lo = i.saturating_sub(on_h - 1);
            let mut j = i.min(on_w - 1) as isize;
            while j >= lo as isize {
                let jj = j as usize;
                let rr = i - jj;
                // get_palette_color_context( )
                let mut scores = [0i32; 8];
                let mut order = [0u8, 1, 2, 3, 4, 5, 6, 7];
                if jj > 0 {
                    scores[map[rr * 64 + jj - 1] as usize & 7] += 2;
                }
                if rr > 0 && jj > 0 {
                    scores[map[(rr - 1) * 64 + jj - 1] as usize & 7] += 1;
                }
                if rr > 0 {
                    scores[map[(rr - 1) * 64 + jj] as usize & 7] += 2;
                }
                for a in 0..3 {
                    let mut max_score = scores[a];
                    let mut max_idx = a;
                    for b in a + 1..n {
                        if scores[b] > max_score {
                            max_score = scores[b];
                            max_idx = b;
                        }
                    }
                    if max_idx != a {
                        let ms = scores[max_idx];
                        let mo = order[max_idx];
                        let mut kk = max_idx;
                        while kk > a {
                            scores[kk] = scores[kk - 1];
                            order[kk] = order[kk - 1];
                            kk -= 1;
                        }
                        scores[a] = ms;
                        order[a] = mo;
                    }
                }
                let hash = scores[0] * PALETTE_COLOR_HASH_MULTIPLIERS[0] as i32 + scores[1] * PALETTE_COLOR_HASH_MULTIPLIERS[1] as i32 + scores[2] * PALETTE_COLOR_HASH_MULTIPLIERS[2] as i32;
                let ctx = PALETTE_COLOR_CONTEXT.get(hash as usize).copied().unwrap_or(0).max(0) as usize;
                let idx = self.sym(table + ctx.min(4) * k, k);
                map[rr * 64 + jj] = order[idx.min(7)];
                j -= 1;
            }
        }
        for i in 0..on_h {
            for j in on_w..bw {
                map[i * 64 + j] = map[i * 64 + on_w - 1];
            }
        }
        for i in on_h..bh {
            for j in 0..bw {
                map[i * 64 + j] = map[(on_h - 1) * 64 + j];
            }
        }
    }

    // ---- prediction and residual -----------------------------------------------------------------------------------

    fn compute_prediction(&mut self) {
        let f = self.f;
        let b = self.b.clone();
        let sb_mask = if f.sb128 { 31 } else { 15 };
        let sub_row = b.mi_row & sb_mask;
        let sub_col = b.mi_col & sb_mask;
        for plane in 0..1 + 2 * b.has_chroma as usize {
            let (sx, sy) = self.sub(plane);
            let plane_sz = SUBSAMPLED_SIZE[b.size][sx][sy] as usize;
            if plane_sz == BLOCK_INVALID {
                continue;
            }
            let n4w = NUM_4X4_BLOCKS_WIDE[plane_sz] as usize;
            let n4h = NUM_4X4_BLOCKS_HIGH[plane_sz] as usize;
            let log2w = 2 + MI_WIDTH_LOG2[plane_sz] as u32;
            let log2h = 2 + MI_HEIGHT_LOG2[plane_sz] as u32;
            let base_x = (b.mi_col >> sx) * 4;
            let base_y = (b.mi_row >> sy) * 4;
            let mut cand_row = (b.mi_row >> sy) << sy;
            let mut cand_col = (b.mi_col >> sx) << sx;
            let is_ii = b.is_inter && b.ref_frame[1] == INTRA_FRAME;
            if is_ii {
                let mode = match b.interintra_mode {
                    0 => DC_PRED,
                    1 => V_PRED,
                    2 => H_PRED,
                    _ => SMOOTH_PRED,
                };
                let ar = self.decoded(plane, (sub_row >> sy) as isize - 1, ((sub_col >> sx) + n4w) as isize);
                let bl = self.decoded(plane, ((sub_row >> sy) + n4h) as isize, (sub_col >> sx) as isize - 1);
                let (hl, ha) = if plane == 0 { (b.avail_l, b.avail_u) } else { (b.avail_l_chroma, b.avail_u_chroma) };
                self.predict_intra(plane, base_x, base_y, hl, ha, ar, bl, mode, log2w, log2h);
            }
            if b.is_inter {
                let mut pred_w = block_width(b.size) >> sx;
                let mut pred_h = block_height(b.size) >> sy;
                let mut some_use_intra = false;
                for r in 0..(n4h << sy) {
                    for c in 0..(n4w << sx) {
                        let (rr, cc) = (cand_row + r, cand_col + c);
                        if rr < f.mi_rows && cc < f.mi_cols && self.mi(rr, cc).ref_frame[0] == INTRA_FRAME {
                            some_use_intra = true;
                        }
                    }
                }
                if some_use_intra {
                    pred_w = n4w * 4;
                    pred_h = n4h * 4;
                    cand_row = b.mi_row;
                    cand_col = b.mi_col;
                }
                let mut r = 0;
                let mut y = 0;
                while y < n4h * 4 {
                    let mut c = 0;
                    let mut x = 0;
                    while x < n4w * 4 {
                        self.predict_inter(plane, base_x + x, base_y + y, pred_w, pred_h, cand_row + r, cand_col + c);
                        x += pred_w;
                        c += 1;
                    }
                    y += pred_h;
                    r += 1;
                }
            }
        }
    }

    /// predict_intra( ) with the block's modes and edge settings.
    pub fn predict_intra(&mut self, plane: usize, x: usize, y: usize, have_left: bool, have_above: bool, have_above_right: bool, have_below_left: bool, mode: u8, log2w: u32, log2h: u32) {
        let f = self.f;
        let b = &self.b;
        let (sx, sy) = self.sub(plane);
        let p = IntraParams {
            have_left,
            have_above,
            have_above_right,
            have_below_left,
            mode,
            log2w,
            log2h,
            max_x: (((f.mi_cols * 4) >> sx) - 1) as i32,
            max_y: (((f.mi_rows * 4) >> sy) - 1) as i32,
            bit_depth: f.bd,
            filter_intra: if plane == 0 && b.use_filter_intra { Some(b.filter_intra_mode) } else { None },
            angle_delta: if plane == 0 { b.angle_delta_y } else { b.angle_delta_uv },
            edge_filter: f.seq.enable_intra_edge_filter,
            filter_type: if f.seq.enable_intra_edge_filter { self.get_filter_type(plane) } else { false },
        };
        intra::predict(f.g.plane(plane), 0, f.g.stride[plane], x as i32, y as i32, &p);
    }

    fn get_filter_type(&self, plane: usize) -> bool {
        let f = self.f;
        let b = &self.b;
        let (sx, sy) = (f.seq.subsampling_x, f.seq.subsampling_y);
        let smooth = |m: u8| m == SMOOTH_PRED || m == SMOOTH_V_PRED || m == SMOOTH_H_PRED;
        let is_smooth = |r: isize, c: isize| -> bool {
            if r < 0 || c < 0 {
                return false;
            }
            let m = self.mi(r as usize, c as usize);
            if plane == 0 {
                smooth(m.y_mode)
            } else {
                m.ref_frame[0] <= INTRA_FRAME && smooth(m.uv_mode)
            }
        };
        let (mr, mc) = (b.mi_row as isize, b.mi_col as isize);
        let mut above = false;
        let mut left = false;
        if if plane == 0 { b.avail_u } else { b.avail_u_chroma } {
            let mut r = mr - 1;
            let mut c = mc;
            if plane > 0 {
                if sx && mc & 1 == 0 {
                    c += 1;
                }
                if sy && mr & 1 == 1 {
                    r -= 1;
                }
            }
            above = is_smooth(r, c);
        }
        if if plane == 0 { b.avail_l } else { b.avail_l_chroma } {
            let mut r = mr;
            let mut c = mc - 1;
            if plane > 0 {
                if sx && mc & 1 == 1 {
                    c -= 1;
                }
                if sy && mr & 1 == 0 {
                    r += 1;
                }
            }
            left = is_smooth(r, c);
        }
        above || left
    }

    fn residual(&mut self) {
        let f = self.f;
        let sb_mask = if f.sb128 { 31 } else { 15 };
        let _ = sb_mask;
        let b = self.b.clone();
        let width_chunks = (block_width(b.size) >> 6).max(1);
        let height_chunks = (block_height(b.size) >> 6).max(1);
        let size_chunk = if width_chunks > 1 || height_chunks > 1 { BLOCK_64X64 } else { b.size };
        for chunk_y in 0..height_chunks {
            for chunk_x in 0..width_chunks {
                let row_chunk = b.mi_row + (chunk_y << 4);
                let col_chunk = b.mi_col + (chunk_x << 4);
                for plane in 0..1 + 2 * b.has_chroma as usize {
                    let tx = if b.lossless { TX_4X4 } else { self.get_tx_size(plane, b.tx_size) };
                    let step_x = TX_WIDTH[tx] as usize >> 2;
                    let step_y = TX_HEIGHT[tx] as usize >> 2;
                    let (sx, sy) = self.sub(plane);
                    let plane_sz = SUBSAMPLED_SIZE[size_chunk][sx][sy] as usize;
                    if plane_sz == BLOCK_INVALID {
                        continue;
                    }
                    let n4w = NUM_4X4_BLOCKS_WIDE[plane_sz] as usize;
                    let n4h = NUM_4X4_BLOCKS_HIGH[plane_sz] as usize;
                    let base_x = (col_chunk >> sx) * 4;
                    let base_y = (row_chunk >> sy) * 4;
                    if b.is_inter && !b.lossless && plane == 0 {
                        self.transform_tree(base_x, base_y, n4w * 4, n4h * 4);
                    } else {
                        let bxb = (b.mi_col >> sx) * 4;
                        let byb = (b.mi_row >> sy) * 4;
                        let mut y = 0;
                        while y < n4h {
                            let mut x = 0;
                            while x < n4w {
                                self.transform_block(plane, bxb, byb, tx, x + ((chunk_x << 4) >> sx), y + ((chunk_y << 4) >> sy));
                                x += step_x;
                            }
                            y += step_y;
                        }
                    }
                }
            }
        }
    }

    fn get_tx_size(&self, plane: usize, tx: usize) -> usize {
        if plane == 0 {
            return tx;
        }
        let (sx, sy) = self.sub(plane);
        let ps = SUBSAMPLED_SIZE[self.b.size][sx][sy] as usize;
        if ps == BLOCK_INVALID {
            return TX_4X4;
        }
        let uv = MAX_TX_SIZE_RECT[ps] as usize;
        if TX_WIDTH[uv] == 64 || TX_HEIGHT[uv] == 64 {
            if TX_WIDTH[uv] == 16 {
                return TX_16X32;
            }
            if TX_HEIGHT[uv] == 16 {
                return TX_32X16;
            }
            return TX_32X32;
        }
        uv
    }

    fn transform_tree(&mut self, sx: usize, sy: usize, w: usize, h: usize) {
        let f = self.f;
        if sx >= f.mi_cols * 4 || sy >= f.mi_rows * 4 {
            return;
        }
        let luma_tx = self.mi(sy >> 2, sx >> 2).inter_tx as usize;
        let (lw, lh) = (TX_WIDTH[luma_tx] as usize, TX_HEIGHT[luma_tx] as usize);
        if w <= lw && h <= lh {
            let tx = find_tx_size(w, h);
            self.transform_block(0, sx, sy, tx, 0, 0);
        } else if w > h {
            self.transform_tree(sx, sy, w / 2, h);
            self.transform_tree(sx + w / 2, sy, w / 2, h);
        } else if w < h {
            self.transform_tree(sx, sy, w, h / 2);
            self.transform_tree(sx, sy + h / 2, w, h / 2);
        } else {
            self.transform_tree(sx, sy, w / 2, h / 2);
            self.transform_tree(sx + w / 2, sy, w / 2, h / 2);
            self.transform_tree(sx, sy + h / 2, w / 2, h / 2);
            self.transform_tree(sx + w / 2, sy + h / 2, w / 2, h / 2);
        }
    }

    fn transform_block(&mut self, plane: usize, base_x: usize, base_y: usize, tx: usize, x: usize, y: usize) {
        let f = self.f;
        let start_x = base_x + 4 * x;
        let start_y = base_y + 4 * y;
        let (sx, sy) = self.sub(plane);
        let row = (start_y << sy) >> 2;
        let col = (start_x << sx) >> 2;
        let sb_mask = if f.sb128 { 31 } else { 15 };
        let sub_row = row & sb_mask;
        let sub_col = col & sb_mask;
        if (TX_WIDTH[tx] == 64 || TX_HEIGHT[tx] == 64) && super::cover::enabled() {
            super::cover::add("tx_64");
        }
        let step_x = TX_WIDTH[tx] as usize >> 2;
        let step_y = TX_HEIGHT[tx] as usize >> 2;
        let max_x = (f.mi_cols * 4) >> sx;
        let max_y = (f.mi_rows * 4) >> sy;
        if start_x >= max_x || start_y >= max_y {
            return;
        }
        let b = &self.b;
        if !b.is_inter {
            if (plane == 0 && b.palette_size_y > 0) || (plane != 0 && b.palette_size_uv > 0) {
                self.predict_palette(plane, start_x, start_y, x, y, tx);
            } else {
                let is_cfl = plane > 0 && b.uv_mode == UV_CFL_PRED;
                let mode = if plane == 0 {
                    b.y_mode
                } else if is_cfl {
                    DC_PRED
                } else {
                    b.uv_mode
                };
                let log2w = TX_WIDTH_LOG2[tx] as u32;
                let log2h = TX_HEIGHT_LOG2[tx] as u32;
                let hl = (if plane == 0 { b.avail_l } else { b.avail_l_chroma }) || x > 0;
                let ha = (if plane == 0 { b.avail_u } else { b.avail_u_chroma }) || y > 0;
                let ar = self.decoded(plane, (sub_row >> sy) as isize - 1, ((sub_col >> sx) + step_x) as isize);
                let bl = self.decoded(plane, ((sub_row >> sy) + step_y) as isize, (sub_col >> sx) as isize - 1);
                self.predict_intra(plane, start_x, start_y, hl, ha, ar, bl, mode, log2w, log2h);
                if is_cfl {
                    let alpha = if plane == 1 { self.b.cfl_alpha_u } else { self.b.cfl_alpha_v };
                    let (luma, l_stride) = (f.g.plane(0), f.g.stride[0]);
                    let chroma = f.g.plane(plane);
                    intra::cfl(
                        chroma,
                        0,
                        f.g.stride[plane],
                        luma,
                        0,
                        l_stride,
                        start_x as i32,
                        start_y as i32,
                        log2w,
                        log2h,
                        sx as u32,
                        sy as u32,
                        (self.b.max_luma_w, self.b.max_luma_h),
                        alpha,
                        f.bd,
                    );
                }
            }
            if plane == 0 {
                self.b.max_luma_w = (start_x + step_x * 4) as i32;
                self.b.max_luma_h = (start_y + step_y * 4) as i32;
            }
        }
        if !self.b.skip {
            let eob = self.coeffs(plane, start_x, start_y, tx);
            if eob > 0 {
                self.reconstruct(plane, start_x, start_y, tx, eob);
            }
        }
        let g = f.g;
        for i in 0..step_y {
            for j in 0..step_x {
                let (rr, cc) = ((row >> sy) + i, (col >> sx) + j);
                if rr < f.mi_rows.next_multiple_of(32) && cc < g.mi_stride {
                    // SAFETY: inside the grid
                    unsafe { *g.lf_tx[plane].add(rr * g.mi_stride + cc) = tx as u8 };
                }
                let (dy, dx) = ((sub_row >> sy) + i + 1, (sub_col >> sx) + j + 1);
                if dy < 35 && dx < 35 {
                    self.block_decoded[plane][dy][dx] = true;
                }
            }
        }
    }

    fn predict_palette(&mut self, plane: usize, start_x: usize, start_y: usize, x: usize, y: usize, tx: usize) {
        let f = self.f;
        let w = TX_WIDTH[tx] as usize;
        let h = TX_HEIGHT[tx] as usize;
        let palette = match plane {
            0 => self.b.palette_y,
            1 => self.b.palette_u,
            _ => self.b.palette_v,
        };
        let map = if plane == 0 { &self.color_map_y } else { &self.color_map_uv };
        let buf = f.g.plane(plane);
        let stride = f.g.stride[plane];
        for i in 0..h {
            for j in 0..w {
                let (mi, mj) = (y * 4 + i, x * 4 + j);
                let idx = if mi < 64 && mj < 64 { map[mi * 64 + mj] as usize & 7 } else { 0 };
                buf[(start_y + i) * stride + start_x + j] = P::from_i32(palette[idx] as i32);
            }
        }
    }

    // ---- transform type and coefficients ---------------------------------------------------------------------------

    fn get_tx_set(&self, tx: usize) -> usize {
        let sqr = TX_SIZE_SQR[tx] as usize;
        let sqr_up = TX_SIZE_SQR_UP[tx] as usize;
        if sqr_up > TX_32X32 {
            return 0;
        }
        let reduced = self.f.h.reduced_tx_set;
        if self.b.is_inter {
            if reduced || sqr_up == TX_32X32 {
                3
            } else if sqr == TX_16X16 {
                2
            } else {
                1
            }
        } else if sqr_up == TX_32X32 {
            0
        } else if reduced || sqr == TX_16X16 {
            2
        } else {
            1
        }
    }

    fn in_set(&self, set: usize, tx_type: u8) -> bool {
        if self.b.is_inter {
            TX_TYPE_IN_SET_INTER[set][tx_type as usize & 15] == 1
        } else {
            TX_TYPE_IN_SET_INTRA[set.min(2)][tx_type as usize & 15] == 1
        }
    }

    fn tx_type_at(&self, y4: usize, x4: usize) -> u8 {
        let g = self.f.g;
        // SAFETY: inside the grid (positions of this block)
        unsafe { *g.tx_types.add(y4.min(self.f.mi_rows.next_multiple_of(32) - 1) * g.mi_stride + x4.min(g.mi_stride - 1)) }
    }

    fn set_tx_types(&self, x4: usize, y4: usize, tx: usize, t: u8) {
        let g = self.f.g;
        let rows = self.f.mi_rows.next_multiple_of(32);
        for j in 0..(TX_HEIGHT[tx] as usize >> 2) {
            for i in 0..(TX_WIDTH[tx] as usize >> 2) {
                let (r, c) = (y4 + j, x4 + i);
                if r < rows && c < g.mi_stride {
                    // SAFETY: inside the grid
                    unsafe { *g.tx_types.add(r * g.mi_stride + c) = t };
                }
            }
        }
    }

    fn compute_tx_type(&self, plane: usize, tx: usize, bx: usize, by: usize) -> u8 {
        let f = self.f;
        let b = &self.b;
        if b.lossless || TX_SIZE_SQR_UP[tx] as usize > TX_32X32 {
            return DCT_DCT;
        }
        let set = self.get_tx_set(tx);
        if plane == 0 {
            return self.tx_type_at(by, bx);
        }
        if b.is_inter {
            let x4 = b.mi_col.max(bx << f.seq.subsampling_x as usize);
            let y4 = b.mi_row.max(by << f.seq.subsampling_y as usize);
            let t = self.tx_type_at(y4, x4);
            if !self.in_set(set, t) {
                return DCT_DCT;
            }
            return t;
        }
        let t = MODE_TO_TXFM[b.uv_mode.min(13) as usize];
        if !self.in_set(set, t) {
            return DCT_DCT;
        }
        t
    }

    fn transform_type(&mut self, x4: usize, y4: usize, tx: usize) {
        let f = self.f;
        let set = self.get_tx_set(tx);
        let q = if f.h.segmentation_enabled { f.qindex(true, self.b.segment_id, self.current_q) } else { f.h.base_q_idx as i32 };
        let t = if set > 0 && q > 0 {
            let sqr = TX_SIZE_SQR[tx] as usize;
            if self.b.is_inter {
                match set {
                    1 => TX_TYPE_INTER_INV_SET1[self.sym(cdf::INTER_TX_SET1 + sqr.min(1) * 17, 17)],
                    2 => TX_TYPE_INTER_INV_SET2[self.sym(cdf::INTER_TX_SET2, 13)],
                    _ => TX_TYPE_INTER_INV_SET3[self.sym(cdf::INTER_TX_SET3 + sqr.min(3) * 3, 3)],
                }
            } else {
                let dir = if self.b.use_filter_intra { FILTER_INTRA_MODE_TO_INTRA_DIR[self.b.filter_intra_mode as usize] } else { self.b.y_mode } as usize;
                let dir = dir.min(12);
                if set == 1 {
                    TX_TYPE_INTRA_INV_SET1[self.sym(cdf::INTRA_TX_SET1 + (sqr.min(1) * 13 + dir) * 8, 8)]
                } else {
                    TX_TYPE_INTRA_INV_SET2[self.sym(cdf::INTRA_TX_SET2 + (sqr.min(2) * 13 + dir) * 6, 6)]
                }
            }
        } else {
            DCT_DCT
        };
        self.set_tx_types(x4, y4, tx, t);
    }

    fn get_scan(tx: usize, t: u8) -> &'static [u16] {
        if tx == TX_16X64 {
            return &DEFAULT_SCAN_16X32;
        }
        if tx == TX_64X16 {
            return &DEFAULT_SCAN_32X16;
        }
        if TX_SIZE_SQR_UP[tx] as usize == TX_64X64 {
            return &DEFAULT_SCAN_32X32;
        }
        let row = matches!(t, V_DCT | V_ADST | V_FLIPADST);
        let col = matches!(t, H_DCT | H_ADST | H_FLIPADST);
        if t != IDTX && row {
            match tx {
                0 => return &MROW_SCAN_4X4,
                5 => return &MROW_SCAN_4X8,
                6 => return &MROW_SCAN_8X4,
                1 => return &MROW_SCAN_8X8,
                7 => return &MROW_SCAN_8X16,
                8 => return &MROW_SCAN_16X8,
                2 => return &MROW_SCAN_16X16,
                13 => return &MROW_SCAN_4X16,
                14 => return &MROW_SCAN_16X4,
                _ => {}
            }
        } else if t != IDTX && col {
            match tx {
                0 => return &MCOL_SCAN_4X4,
                5 => return &MCOL_SCAN_4X8,
                6 => return &MCOL_SCAN_8X4,
                1 => return &MCOL_SCAN_8X8,
                7 => return &MCOL_SCAN_8X16,
                8 => return &MCOL_SCAN_16X8,
                2 => return &MCOL_SCAN_16X16,
                13 => return &MCOL_SCAN_4X16,
                14 => return &MCOL_SCAN_16X4,
                _ => {}
            }
        }
        match tx {
            0 => &DEFAULT_SCAN_4X4,
            5 => &DEFAULT_SCAN_4X8,
            6 => &DEFAULT_SCAN_8X4,
            1 => &DEFAULT_SCAN_8X8,
            7 => &DEFAULT_SCAN_8X16,
            8 => &DEFAULT_SCAN_16X8,
            2 => &DEFAULT_SCAN_16X16,
            9 => &DEFAULT_SCAN_16X32,
            10 => &DEFAULT_SCAN_32X16,
            13 => &DEFAULT_SCAN_4X16,
            14 => &DEFAULT_SCAN_16X4,
            15 => &DEFAULT_SCAN_8X32,
            16 => &DEFAULT_SCAN_32X8,
            _ => &DEFAULT_SCAN_32X32,
        }
    }

    /// coeffs( ): returns eob; leaves the levels (signed) in `quant` and the plane's transform type in `plane_tx_type`.
    fn coeffs(&mut self, plane: usize, start_x: usize, start_y: usize, tx: usize) -> usize {
        let f = self.f;
        let x4 = start_x >> 2;
        let y4 = start_y >> 2;
        let w4 = TX_WIDTH[tx] as usize >> 2;
        let h4 = TX_HEIGHT[tx] as usize >> 2;
        let tx_ctx = (TX_SIZE_SQR[tx] as usize + TX_SIZE_SQR_UP[tx] as usize + 1) >> 1;
        let ptype = (plane > 0) as usize;
        let seg_eob = if tx == TX_16X64 || tx == TX_64X16 { 512 } else { 1024.min(TX_WIDTH[tx] as usize * TX_HEIGHT[tx] as usize) };
        // `quant` is all zero here: reconstruct clears what it reads, and an all-zero block writes nothing
        let mut eob = 0usize;
        let mut cul_level = 0u32;
        let mut dc_category = 0u8;
        // all_zero's context
        let (sx, sy) = self.sub(plane);
        let max_x4 = f.mi_cols >> sx;
        let max_y4 = f.mi_rows >> sy;
        let w = TX_WIDTH[tx] as usize;
        let h = TX_HEIGHT[tx] as usize;
        let ctx = {
            let bsize = SUBSAMPLED_SIZE[self.b.size][sx][sy] as usize;
            let (bw, bh) = if bsize == BLOCK_INVALID { (w, h) } else { (block_width(bsize), block_height(bsize)) };
            if plane == 0 {
                let mut top = 0u8;
                let mut left = 0u8;
                for k in 0..w4 {
                    if x4 + k < max_x4 {
                        top = top.max(self.above_level[plane][x4 + k]);
                    }
                }
                for k in 0..h4 {
                    if y4 + k < max_y4 {
                        left = left.max(self.left_level[plane][y4 + k]);
                    }
                }
                if bw == w && bh == h {
                    0
                } else if top == 0 && left == 0 {
                    1
                } else if top == 0 || left == 0 {
                    2 + (top.max(left) > 3) as usize
                } else if top.max(left) <= 3 {
                    4
                } else if top.min(left) <= 3 {
                    5
                } else {
                    6
                }
            } else {
                let mut above = 0u8;
                let mut left = 0u8;
                for i in 0..w4 {
                    if x4 + i < max_x4 {
                        above |= self.above_level[plane][x4 + i] | self.above_dc[plane][x4 + i];
                    }
                }
                for i in 0..h4 {
                    if y4 + i < max_y4 {
                        left |= self.left_level[plane][y4 + i] | self.left_dc[plane][y4 + i];
                    }
                }
                let mut c = (above != 0) as usize + (left != 0) as usize + 7;
                if bw * bh > w * h {
                    c += 3;
                }
                c
            }
        };
        let all_zero = self.sym(cdf::TXB_SKIP + (tx_ctx * 13 + ctx) * 3, 3) == 1;
        let mut plane_tx_type = DCT_DCT;
        if all_zero {
            if plane == 0 {
                self.set_tx_types(x4, y4, tx, DCT_DCT);
            }
        } else {
            if plane == 0 {
                self.transform_type(x4, y4, tx);
            }
            plane_tx_type = self.compute_tx_type(plane, tx, x4, y4);
            let tx_class = get_tx_class(plane_tx_type);
            let scan = Self::get_scan(tx, plane_tx_type);
            let multisize = (TX_WIDTH_LOG2[tx] as usize).min(5) + (TX_HEIGHT_LOG2[tx] as usize).min(5) - 4;
            let ectx = (tx_class != 0) as usize;
            let eob_pt = 1 + match multisize {
                0 => self.sym(cdf::EOB_PT_16 + (ptype * 2 + ectx) * 6, 6),
                1 => self.sym(cdf::EOB_PT_32 + (ptype * 2 + ectx) * 7, 7),
                2 => self.sym(cdf::EOB_PT_64 + (ptype * 2 + ectx) * 8, 8),
                3 => self.sym(cdf::EOB_PT_128 + (ptype * 2 + ectx) * 9, 9),
                4 => self.sym(cdf::EOB_PT_256 + (ptype * 2 + ectx) * 10, 10),
                5 => self.sym(cdf::EOB_PT_512 + ptype * 11, 11),
                _ => self.sym(cdf::EOB_PT_1024 + ptype * 12, 12),
            };
            eob = if eob_pt < 2 { eob_pt } else { (1 << (eob_pt - 2)) + 1 };
            let eob_shift = eob_pt as i32 - 3;
            if eob_shift >= 0 {
                let at = cdf::EOB_EXTRA + ((tx_ctx * 2 + ptype) * 9 + (eob_pt - 3).min(8)) * 3;
                if self.sym(at, 3) == 1 {
                    eob += 1 << eob_shift;
                }
                for i in 1..(eob_pt as i32 - 2).max(0) {
                    let shift = (eob_pt as i32 - 2).max(0) - 1 - i;
                    if self.lit(1) == 1 {
                        eob += 1 << shift;
                    }
                }
            }
            eob = eob.min(seg_eob);
            let adj = ADJUSTED_TX_SIZE[tx] as usize;
            let bwl = TX_WIDTH_LOG2[adj] as usize;
            let width = 1usize << bwl;
            let height = TX_HEIGHT[adj] as usize;
            let br_tx_ctx = tx_ctx.min(3);
            // the levels read so far (at most 15 at this point), with four zero columns and rows after them: the
            // contexts look only right and down
            let ls = width + 4;
            let mut level_buf = std::mem::take(&mut self.levels);
            let levels = &mut level_buf[..(height + 4) * ls];
            levels.fill(0);
            for c in (0..eob).rev() {
                let pos = scan[c] as usize;
                let row = pos >> bwl;
                let col = pos - (row << bwl);
                let mut level = if c == eob - 1 {
                    let cctx = if c == 0 {
                        0
                    } else if c <= (height << bwl) / 8 {
                        1
                    } else if c <= (height << bwl) / 4 {
                        2
                    } else {
                        3
                    };
                    self.sym(cdf::COEFF_BASE_EOB + ((tx_ctx * 2 + ptype) * 4 + cctx) * 4, 4) as i32 + 1
                } else {
                    // get_coeff_base_ctx( )
                    let mut mag = 0;
                    for idx in 0..5 {
                        let rr = row + SIG_REF_DIFF_OFFSET[tx_class][idx][0] as usize;
                        let cc = col + SIG_REF_DIFF_OFFSET[tx_class][idx][1] as usize;
                        mag += levels[rr * ls + cc].min(3) as i32;
                    }
                    let base = ((mag + 1) >> 1).min(4) as usize;
                    let cctx = if tx_class == 0 {
                        if row == 0 && col == 0 {
                            0
                        } else {
                            base + COEFF_BASE_CTX_OFFSET[tx][row.min(4)][col.min(4)] as usize
                        }
                    } else {
                        let idx = if tx_class == 2 { row } else { col };
                        base + COEFF_BASE_POS_CTX_OFFSET[idx.min(2)] as usize
                    };
                    self.sym(cdf::COEFF_BASE + ((tx_ctx * 2 + ptype) * 42 + cctx.min(41)) * 5, 5) as i32
                };
                if level > 2 {
                    // coeff_br's context
                    let mut mag = 0;
                    for idx in 0..3 {
                        let rr = row + MAG_REF_OFFSET_WITH_TX_CLASS[tx_class][idx][0] as usize;
                        let cc = col + MAG_REF_OFFSET_WITH_TX_CLASS[tx_class][idx][1] as usize;
                        mag += levels[rr * ls + cc].min(15) as i32;
                    }
                    let mag = ((mag + 1) >> 1).min(6) as usize;
                    let bctx = if pos == 0 {
                        mag
                    } else if tx_class == 0 {
                        if row < 2 && col < 2 {
                            mag + 7
                        } else {
                            mag + 14
                        }
                    } else if tx_class == 1 {
                        if col == 0 {
                            mag + 7
                        } else {
                            mag + 14
                        }
                    } else if row == 0 {
                        mag + 7
                    } else {
                        mag + 14
                    };
                    let at = cdf::COEFF_BR + ((br_tx_ctx * 2 + ptype) * 21 + bctx) * 5;
                    for _ in 0..4 {
                        let br = self.sym(at, 5) as i32;
                        level += br;
                        if br < 3 {
                            break;
                        }
                    }
                }
                self.quant[pos] = level;
                levels[row * ls + col] = level as u8;
            }
            self.levels = level_buf;
            for c in 0..eob {
                let pos = scan[c] as usize;
                let mut sign = false;
                if self.quant[pos] != 0 {
                    if c == 0 {
                        // dc_sign's context
                        let mut dc_sign = 0i32;
                        for k in 0..w4 {
                            if x4 + k < max_x4 {
                                match self.above_dc[plane][x4 + k] {
                                    1 => dc_sign -= 1,
                                    2 => dc_sign += 1,
                                    _ => {}
                                }
                            }
                        }
                        for k in 0..h4 {
                            if y4 + k < max_y4 {
                                match self.left_dc[plane][y4 + k] {
                                    1 => dc_sign -= 1,
                                    2 => dc_sign += 1,
                                    _ => {}
                                }
                            }
                        }
                        let dctx = if dc_sign < 0 {
                            1
                        } else if dc_sign > 0 {
                            2
                        } else {
                            0
                        };
                        sign = self.sym(cdf::DC_SIGN + (ptype * 3 + dctx) * 3, 3) == 1;
                    } else {
                        sign = self.lit(1) == 1;
                    }
                }
                if self.quant[pos] > 14 {
                    let mut length = 0;
                    loop {
                        length += 1;
                        if self.lit(1) == 1 {
                            break;
                        }
                        if length >= 32 {
                            break;
                        }
                    }
                    let mut x: u32 = 1;
                    for _ in 0..length - 1 {
                        x = (x << 1) | self.lit(1);
                    }
                    self.quant[pos] = (x as i64 + 14).min(i32::MAX as i64) as i32;
                }
                if pos == 0 && self.quant[pos] > 0 {
                    dc_category = if sign { 1 } else { 2 };
                }
                self.quant[pos] &= 0xFFFFF;
                cul_level += self.quant[pos] as u32;
                if sign {
                    self.quant[pos] = -self.quant[pos];
                }
            }
            cul_level = cul_level.min(63);
            eob = eob.max(1);
        }
        for i in 0..w4 {
            if x4 + i < self.above_level[plane].len() {
                self.above_level[plane][x4 + i] = cul_level as u8;
                self.above_dc[plane][x4 + i] = dc_category;
            }
        }
        for i in 0..h4 {
            if y4 + i < self.left_level[plane].len() {
                self.left_level[plane][y4 + i] = cul_level as u8;
                self.left_dc[plane][y4 + i] = dc_category;
            }
        }
        self.plane_tx_type = plane_tx_type;
        if all_zero {
            0
        } else {
            eob
        }
    }

    fn reconstruct(&mut self, plane: usize, x: usize, y: usize, tx: usize, eob: usize) {
        let f = self.f;
        let h = f.h;
        let seg = self.b.segment_id;
        let q = f.qindex(false, seg, self.current_q);
        let qi = ((f.bd - 8) >> 1) as usize;
        let (dc_delta, ac_delta) = match plane {
            0 => (h.delta_q_y_dc as i32, 0),
            1 => (h.delta_q_u_dc as i32, h.delta_q_u_ac as i32),
            _ => (h.delta_q_v_dc as i32, h.delta_q_v_ac as i32),
        };
        let dc_q = DC_QLOOKUP[qi][(q + dc_delta).clamp(0, 255) as usize];
        let ac_q = AC_QLOOKUP[qi][(q + ac_delta).clamp(0, 255) as usize];
        let qm = if h.using_qmatrix && self.plane_tx_type < IDTX && f.qm_level[plane][seg] < 15 { Some((f.qm_level[plane][seg] as usize, (plane > 0) as usize)) } else { None };
        let buf = f.g.plane(plane);
        let stride = f.g.stride[plane];
        super::itx::reconstruct(buf, y * stride + x, stride, tx, self.plane_tx_type, &mut self.quant, eob, dc_q, ac_q, qm, self.b.lossless, f.bd, &mut self.itx);
    }
}

const TX_SIZES: usize = 5;
