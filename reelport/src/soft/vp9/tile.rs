//! A tile's blocks (6.4, 6.5): partitions, mode info with the contexts of 9.3.2, motion vector prediction, the
//! coefficient tokens, and the prediction and reconstruction they call for (8.5, 8.6).
//!
//! Tiles of one tile column are decoded in order by one thread; tile columns may run on threads of their own. A tile
//! column writes only its own columns of the frame, the mode info grid and the above contexts, and reads nothing of
//! another tile column's (intra prediction and motion vector candidates stay inside the tile's columns: 6.5.2,
//! 7.4.4), so the pointers in `Shared` are written at disjoint places.

use super::probs::{Counts, Probs};
use super::recon::{self, Edges};
use super::tables::*;
use super::*;
use crate::soft::vp8::coder::BoolDecoder;

/// A motion vector in 1/8 samples (row, column).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mv {
    pub row: i16,
    pub col: i16,
}

impl Mv {
    #[inline]
    fn new(row: i32, col: i32) -> Mv {
        Mv { row: row as i16, col: col as i16 }
    }
}

/// What the next frame's motion vector prediction reads of this one (PrevMvs, PrevRefFrames).
#[derive(Clone, Copy, Debug, Default)]
pub struct MvRef {
    pub refs: [i8; 2],
    pub mv: [Mv; 2],
}

/// A reference frame as a frame's blocks predict from it.
pub struct RefPlanes<'a, P> {
    pub planes: [&'a [P]; 3],
    /// Index of sample (0, 0) in each plane, and the row strides.
    pub origin: [usize; 3],
    pub stride: [usize; 3],
    /// Readable around the picture (the padding filled from its edge samples), in each plane.
    pub pad: [usize; 3],
    /// Columns and rows each plane holds before the padding (whole superblocks).
    pub alloc: [(usize, usize); 3],
    /// RefFrameWidth and RefFrameHeight.
    pub width: usize,
    pub height: usize,
    /// xScale and yScale (8.5.2.3), 1 << 14 at the frame's own size.
    pub x_scale: i64,
    pub y_scale: i64,
}

/// The frame-level values a tile reads.
pub struct FrameCtx<'a, P> {
    pub probs: &'a Probs,
    pub mi_cols: usize,
    pub mi_rows: usize,
    pub width: usize,
    pub height: usize,
    pub intra: bool,
    pub lossless: bool,
    pub bd: u32,
    pub tx_mode: u8,
    pub reference_mode: u8,
    pub comp_fixed_ref: i8,
    pub comp_var_ref: [i8; 2],
    pub interp_filter: u8,
    pub allow_hp: bool,
    pub sign_bias: [bool; 4],
    pub seg_enabled: bool,
    pub seg_update_map: bool,
    pub seg_temporal: bool,
    pub seg_tree: [u8; 7],
    pub seg_pred: [u8; 3],
    pub seg_feature_enabled: [[bool; 4]; 8],
    pub seg_feature_data: [[i16; 4]; 8],
    /// Dequantisation per segment: [segment][plane > 0][dc, ac].
    pub dq: [[[i32; 2]; 2]; 8],
    /// LAST, GOLDEN, ALTREF at 1..3.
    pub refs: [Option<RefPlanes<'a, P>>; 4],
    /// PrevMvs and PrevRefFrames when UsePrevFrameMvs.
    pub prev: Option<&'a [MvRef]>,
    pub prev_seg: &'a [u8],
    /// Count what is decoded (for the backward adaptation).
    pub counting: bool,
    /// The loop filter level by segment, reference and mode type (8.8.1; all 0 when the frame is not filtered).
    pub lf_lvl: [[[u8; 2]; 4]; 8],
}

/// Where a frame being decoded lives: its planes, mode info grid, segment ids and above contexts. Tile columns
/// write disjoint parts of each (see the module's documentation).
#[derive(Clone, Copy)]
pub struct Shared<P> {
    /// Sample (0, 0) of each plane, the strides, and how far each plane may be read and written around (0, 0):
    /// columns -pad..alloc_w + pad, rows -pad..alloc_h + pad.
    pub planes: [*mut P; 3],
    pub stride: [usize; 3],
    pub pad: [usize; 3],
    pub alloc: [(usize, usize); 3],
    pub mi: *mut Mi,
    pub mvs: *mut MvRef,
    pub seg: *mut u8,
    /// What the loop filter reads of each 8x8 (`filter::lf_info`).
    pub lf: *mut [u8; 2],
    pub above_nz: [*mut u8; 3],
    pub above_part: *mut u8,
    pub above_seg: *mut u8,
    /// Entries of the above context arrays (luma nonzero: 16 a superblock, chroma 8, partition and segment 8).
    pub above_len: usize,
}

// SAFETY: the pointers go to buffers that outlive every tile decoded with them; tile columns write disjoint parts.
unsafe impl<P> Send for Shared<P> {}
unsafe impl<P> Sync for Shared<P> {}

impl<P: Pixel> Shared<P> {
    #[inline]
    fn mi_at(&self, i: usize, n: usize) -> Mi {
        if i < n {
            // SAFETY: inside the grid; written by this tile column only (or above it, in its own columns)
            unsafe { *self.mi.add(i) }
        } else {
            Mi::default()
        }
    }

    /// A block of samples at (x, y) of `plane`, w x h, if it lies inside what the plane may be written at.
    #[inline]
    fn block(&self, plane: usize, x: isize, y: isize, w: usize, h: usize) -> Option<*mut P> {
        let pad = self.pad[plane] as isize;
        let (aw, ah) = self.alloc[plane];
        if x < -pad || y < -pad || x + w as isize > aw as isize + pad || y + h as isize > ah as isize + pad {
            return None;
        }
        // SAFETY: inside the padded plane
        Some(unsafe { self.planes[plane].offset(y * self.stride[plane] as isize + x) })
    }
}

/// The state of the block being decoded (MiRow, MiCol, MiSize and the syntax elements of 6.4).
#[derive(Clone, Copy, Default)]
struct Blk {
    row: usize,
    col: usize,
    size: u8,
    avail_u: bool,
    avail_l: bool,
    seg: u8,
    skip: bool,
    is_inter: bool,
    tx: u8,
    y_mode: u8,
    sub_modes: [u8; 4],
    uv_mode: u8,
    refs: [i8; 2],
    filter: u8,
    mvs: [[Mv; 4]; 2],
    left_ref: [i8; 2],
    above_ref: [i8; 2],
    left_intra: bool,
    above_intra: bool,
    left_single: bool,
    above_single: bool,
}

/// One scan order with its neighbours (9.3.2, more_coefs) and bands.
pub struct Scan {
    pub scan: &'static [u16],
    pub nb: Vec<[u16; 2]>,
    pub band: Vec<u8>,
}

/// The scans by transform size and kind (0: default, 1: row scan for ADST_DCT, 2: column scan for DCT_ADST).
pub fn scans() -> &'static [[Scan; 3]; 4] {
    static S: std::sync::OnceLock<[[Scan; 3]; 4]> = std::sync::OnceLock::new();
    S.get_or_init(|| {
        let make = |tx: usize, kind: usize| {
            let scan: &'static [u16] = match (tx, kind) {
                (0, 1) => &ROW_SCAN_4X4,
                (0, 2) => &COL_SCAN_4X4,
                (0, _) => &DEFAULT_SCAN_4X4,
                (1, 1) => &ROW_SCAN_8X8,
                (1, 2) => &COL_SCAN_8X8,
                (1, _) => &DEFAULT_SCAN_8X8,
                (2, 1) => &ROW_SCAN_16X16,
                (2, 2) => &COL_SCAN_16X16,
                (2, _) => &DEFAULT_SCAN_16X16,
                _ => &DEFAULT_SCAN_32X32,
            };
            let n = 4usize << tx;
            let mut nb = Vec::with_capacity(scan.len());
            let mut band = Vec::with_capacity(scan.len());
            for (c, &pos) in scan.iter().enumerate() {
                let pos = pos as usize;
                let (i, j) = (pos / n, pos % n);
                let v = if c == 0 {
                    [0, 0]
                } else if i > 0 && j > 0 {
                    let a = ((i - 1) * n + j) as u16;
                    let a2 = (i * n + j - 1) as u16;
                    // the transform type: kind 2 is DCT_ADST (neighbours above), kind 1 ADST_DCT (left)
                    match kind {
                        2 => [a, a],
                        1 => [a2, a2],
                        _ => [a, a2],
                    }
                } else if i > 0 {
                    let a = ((i - 1) * n + j) as u16;
                    [a, a]
                } else {
                    let a = (i * n + j - 1) as u16;
                    [a, a]
                };
                nb.push(v);
                band.push(if tx == 0 { [0, 1, 1, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 5, 5, 5][c] } else { COEFBAND_8X8PLUS[c] });
            }
            Scan { scan, nb, band }
        };
        std::array::from_fn(|tx| std::array::from_fn(|kind| make(tx, kind)))
    })
}

/// pareto( node, prob ) for nodes 2..9 of the token tree, by prob (9.3.2).
fn pareto() -> &'static [[u8; 8]; 256] {
    static P: std::sync::OnceLock<[[u8; 8]; 256]> = std::sync::OnceLock::new();
    P.get_or_init(|| {
        let mut t = [[0u8; 8]; 256];
        for (prob, row) in t.iter_mut().enumerate() {
            let x = ((prob as i32 - 1) / 2).clamp(0, 127) as usize;
            for (k, v) in row.iter_mut().enumerate() {
                *v = if prob & 1 == 1 || x >= 127 { PARETO_TABLE[x][k] } else { ((PARETO_TABLE[x][k] as u32 + PARETO_TABLE[x + 1][k] as u32) >> 1) as u8 };
            }
        }
        t
    })
}

const ENERGY_CLASS: [u8; 12] = [0, 1, 2, 3, 3, 4, 4, 5, 5, 5, 5, 5];
const MODE2TXFM: [u8; 14] = [0, 1, 2, 0, 3, 1, 2, 2, 1, 3, 0, 0, 0, 0];
const MV_REF_BLOCKS: [[[i8; 2]; 8]; 13] = [
    [[-1, 0], [0, -1], [-1, -1], [-2, 0], [0, -2], [-2, -1], [-1, -2], [-2, -2]],
    [[-1, 0], [0, -1], [-1, -1], [-2, 0], [0, -2], [-2, -1], [-1, -2], [-2, -2]],
    [[-1, 0], [0, -1], [-1, -1], [-2, 0], [0, -2], [-2, -1], [-1, -2], [-2, -2]],
    [[-1, 0], [0, -1], [-1, -1], [-2, 0], [0, -2], [-2, -1], [-1, -2], [-2, -2]],
    [[0, -1], [-1, 0], [1, -1], [-1, -1], [0, -2], [-2, 0], [-2, -1], [-1, -2]],
    [[-1, 0], [0, -1], [-1, 1], [-1, -1], [-2, 0], [0, -2], [-1, -2], [-2, -1]],
    [[-1, 0], [0, -1], [-1, 1], [1, -1], [-1, -1], [-3, 0], [0, -3], [-3, -3]],
    [[0, -1], [-1, 0], [2, -1], [-1, -1], [-1, 1], [0, -3], [-3, 0], [-3, -3]],
    [[-1, 0], [0, -1], [-1, 2], [-1, -1], [1, -1], [-3, 0], [0, -3], [-3, -3]],
    [[-1, 1], [1, -1], [-1, 2], [2, -1], [-1, -1], [-3, 0], [0, -3], [-3, -3]],
    [[0, -1], [-1, 0], [4, -1], [-1, 2], [-1, -1], [0, -3], [-3, 0], [2, -1]],
    [[-1, 0], [0, -1], [-1, 4], [2, -1], [-1, -1], [-3, 0], [0, -3], [-1, 2]],
    [[-1, 3], [3, -1], [-1, 4], [4, -1], [-1, -1], [-1, 0], [0, -1], [-1, 6]],
];
const MODE_2_COUNTER: [u8; 14] = [9, 9, 9, 9, 9, 9, 9, 9, 9, 9, 0, 0, 3, 1];
const COUNTER_TO_CONTEXT: [u8; 19] = [2, 3, 4, 1, 3, 9, 0, 9, 9, 5, 5, 9, 5, 9, 9, 9, 9, 9, 6];
const IDX_N_COLUMN_TO_SUBBLOCK: [[usize; 2]; 4] = [[1, 2], [1, 3], [3, 2], [3, 3]];
const MV_BORDER: i32 = 128;
const BORDERINPIXELS: i32 = 160;
const INTERP_EXTEND: i32 = 4;
const COMPANDED_MVREF_THRESH: i32 = 8;
const CAT_PROBS: [&[u8]; 7] = [&[], &[159], &[165, 145], &[173, 148, 140], &[176, 155, 140, 135], &[180, 157, 141, 134, 130], &[254, 254, 254, 252, 249, 243, 230, 196, 177, 153, 140, 133, 130, 129]];
const EXTRA_BITS: [[i32; 3]; 11] = [[0, 0, 0], [0, 0, 1], [0, 0, 2], [0, 0, 3], [0, 0, 4], [1, 1, 5], [2, 2, 7], [3, 3, 11], [4, 4, 19], [5, 5, 35], [6, 14, 67]];

/// A tile's decoder: its bool decoder, counts and left contexts, and the scratch of one transform block.
pub struct Tile<'a, 'b, P> {
    f: &'b FrameCtx<'a, P>,
    s: Shared<P>,
    bd: BoolDecoder<'b>,
    pub counts: Counts,
    col_start: usize,
    col_end: usize,
    left_nz: [[u8; 16]; 3],
    left_part: [u8; 8],
    left_seg: [u8; 8],
    coef: Vec<i32>,
    /// The inverse transform's output, and the rows of `coef` the last tokens( ) filled (from the top).
    res: Vec<i32>,
    rows: usize,
    token_cache: Vec<u8>,
    pareto: &'static [[u8; 8]; 256],
    scans: &'static [[Scan; 3]; 4],
    /// RefListMv and the mode context of the last find_mv_refs.
    ref_list: [Mv; 2],
    mode_ctx: [u8; 4],
    nearest: [Mv; 2],
    near: [Mv; 2],
    best: [Mv; 2],
    eob_total: u32,
    /// A prediction from a scaled reference (64 x 64, rows 64 apart), and the second prediction of a compound block.
    pred: Vec<i32>,
    tmp: Vec<P>,
}

#[inline(always)]
fn tree(bd: &mut BoolDecoder, t: &[i8], p: impl Fn(usize) -> u8) -> u8 {
    let mut n = 0usize;
    loop {
        let bit = bd.read(p(n >> 1)) as usize;
        let v = t.get(n + bit).copied().unwrap_or(0);
        if v <= 0 {
            return (-v) as u8;
        }
        n = v as usize;
    }
}

impl<'a, 'b, P: Pixel> Tile<'a, 'b, P> {
    pub fn new(f: &'b FrameCtx<'a, P>, s: Shared<P>, data: &'b [u8], col_start: usize, col_end: usize) -> Tile<'a, 'b, P> {
        let mut bd = BoolDecoder::new(data);
        // init_bool's marker bit
        bd.read(128);
        Tile {
            f,
            s,
            bd,
            counts: Counts::default(),
            col_start,
            col_end,
            left_nz: [[0; 16]; 3],
            left_part: [0; 8],
            left_seg: [0; 8],
            coef: vec![0; 1024],
            res: vec![0; 1024],
            rows: 0,
            token_cache: vec![0; 1024],
            pareto: pareto(),
            scans: scans(),
            ref_list: [Mv::default(); 2],
            mode_ctx: [0; 4],
            nearest: [Mv::default(); 2],
            near: [Mv::default(); 2],
            best: [Mv::default(); 2],
            eob_total: 0,
            pred: vec![0; 64 * 64],
            tmp: vec![P::default(); 64 * 64],
        }
    }

    /// decode_tile( ) (6.4.2) over the tile's rows; `row_done` is told after each superblock row.
    pub fn decode(&mut self, row_start: usize, row_end: usize, row_done: &mut dyn FnMut(usize)) {
        let mut r = row_start;
        while r < row_end {
            self.decode_row(r);
            row_done(r);
            r += 8;
        }
    }

    /// One superblock row of the tile, at MiRow `r` (the body of decode_tile( )'s loop).
    pub fn decode_row(&mut self, r: usize) {
        self.left_nz = [[0; 16]; 3];
        self.left_part = [0; 8];
        self.left_seg = [0; 8];
        let mut c = self.col_start;
        while c < self.col_end {
            self.partition(r, c, BLOCK_64X64);
            c += 8;
        }
    }

    fn above(&self, arr: *mut u8, i: usize) -> u8 {
        if i < self.s.above_len {
            // SAFETY: inside the array; this tile column's entries
            unsafe { *arr.add(i) }
        } else {
            0
        }
    }

    fn set_above(&self, arr: *mut u8, i: usize, v: u8) {
        if i < self.s.above_len {
            // SAFETY: as above
            unsafe { *arr.add(i) = v }
        }
    }

    /// decode_partition( ) (6.4.3).
    fn partition(&mut self, r: usize, c: usize, bsize: u8) {
        let f = self.f;
        if r >= f.mi_rows || c >= f.mi_cols {
            return;
        }
        let num8x8 = NUM_8X8_WIDE[bsize as usize] as usize;
        let half = num8x8 >> 1;
        let has_rows = (r + half) < f.mi_rows;
        let has_cols = (c + half) < f.mi_cols;
        // the context (9.3.2)
        let bsl = MI_WIDTH_LOG2[bsize as usize] as usize;
        let boffset = 3 - bsl;
        let (mut above, mut left) = (0u8, 0u8);
        for i in 0..num8x8 {
            above |= self.above(self.s.above_part, c + i);
            left |= self.left_part[(r + i) & 7];
        }
        let above = (above & (1 << boffset)) > 0;
        let left = (left & (1 << boffset)) > 0;
        let ctx = bsl * 4 + left as usize * 2 + above as usize;
        let probs = if f.intra { &KF_PARTITION_PROBS[ctx] } else { &f.probs.partition[ctx] };
        let partition = if has_rows && has_cols {
            tree(&mut self.bd, &probs::PARTITION_TREE, |n: usize| probs[n])
        } else if has_cols {
            if self.bd.read(probs[1]) {
                PARTITION_SPLIT
            } else {
                PARTITION_HORZ
            }
        } else if has_rows {
            if self.bd.read(probs[2]) {
                PARTITION_SPLIT
            } else {
                PARTITION_VERT
            }
        } else {
            PARTITION_SPLIT
        };
        if f.counting && !f.intra {
            self.counts.partition[ctx][partition as usize] += 1;
        }
        let subsize = SUBSIZE[partition as usize][bsize as usize];
        if subsize < BLOCK_8X8 || partition == PARTITION_NONE {
            self.block(r, c, subsize);
        } else if partition == PARTITION_HORZ {
            self.block(r, c, subsize);
            if has_rows {
                self.block(r + half, c, subsize);
            }
        } else if partition == PARTITION_VERT {
            self.block(r, c, subsize);
            if has_cols {
                self.block(r, c + half, subsize);
            }
        } else {
            self.partition(r, c, subsize);
            self.partition(r, c + half, subsize);
            self.partition(r + half, c, subsize);
            self.partition(r + half, c + half, subsize);
        }
        if bsize == BLOCK_8X8 || partition != PARTITION_SPLIT {
            let a = 15 >> B_WIDTH_LOG2[subsize as usize];
            let l = 15 >> B_HEIGHT_LOG2[subsize as usize];
            for i in 0..num8x8 {
                self.set_above(self.s.above_part, c + i, a);
                self.left_part[(r + i) & 7] = l;
            }
        }
    }

    fn mi(&self, r: usize, c: usize) -> Mi {
        self.s.mi_at(r * self.f.mi_cols + c, self.f.mi_cols * self.f.mi_rows)
    }

    /// decode_block( ) (6.4.4).
    fn block(&mut self, r: usize, c: usize, size: u8) {
        let f = self.f;
        let mut b = Blk { row: r, col: c, size, avail_u: r > 0, avail_l: c > self.col_start, ..Default::default() };
        if f.intra {
            self.intra_frame_mode_info(&mut b);
        } else {
            self.inter_frame_mode_info(&mut b);
        }
        self.eob_total = 0;
        self.residual(&b);
        if b.is_inter && size >= BLOCK_8X8 && self.eob_total == 0 {
            b.skip = true;
        }
        let m = Mi {
            size,
            skip: b.skip,
            tx: b.tx,
            y_mode: b.y_mode,
            uv_mode: b.uv_mode,
            sub_modes: b.sub_modes,
            seg: b.seg,
            refs: b.refs,
            filter: b.filter,
            mv: b.mvs,
        };
        let mv = MvRef { refs: b.refs, mv: [b.mvs[0][3], b.mvs[1][3]] };
        let lf = filter::lf_info(&f.lf_lvl, size, b.tx, b.skip, b.seg, b.refs[0], b.y_mode);
        let h = (NUM_8X8_HIGH[size as usize] as usize).min(f.mi_rows - r);
        let w = (NUM_8X8_WIDE[size as usize] as usize).min(f.mi_cols - c);
        for y in 0..h {
            let i = (r + y) * f.mi_cols + c;
            let top = if y == 0 { filter::LF_TOP } else { 0 };
            for x in 0..w {
                let left = if x == 0 { filter::LF_LEFT } else { 0 };
                // SAFETY: inside the grids (r + y < MiRows, c + x < MiCols); this tile's columns
                unsafe {
                    *self.s.mi.add(i + x) = m;
                    *self.s.mvs.add(i + x) = mv;
                    *self.s.seg.add(i + x) = b.seg;
                    *self.s.lf.add(i + x) = [lf[0], lf[1] | top | left];
                }
            }
        }
    }

    fn seg_feature(&self, b: &Blk, feature: usize) -> bool {
        self.f.seg_enabled && self.f.seg_feature_enabled[b.seg as usize & 7][feature]
    }

    fn read_segment_id(&mut self) -> u8 {
        let t = self.f.seg_tree;
        tree(&mut self.bd, &probs::SEGMENT_TREE, |n: usize| t[n.min(6)])
    }

    /// intra_frame_mode_info( ) (6.4.6).
    fn intra_frame_mode_info(&mut self, b: &mut Blk) {
        let f = self.f;
        b.seg = if f.seg_enabled && f.seg_update_map { self.read_segment_id() } else { 0 };
        self.read_skip(b);
        self.read_tx_size(b, true);
        b.refs = [INTRA_FRAME, NONE];
        b.is_inter = false;
        let above_mi = if b.avail_u { Some(self.mi(b.row - 1, b.col)) } else { None };
        let left_mi = if b.avail_l { Some(self.mi(b.row, b.col - 1)) } else { None };
        if b.size >= BLOCK_8X8 {
            let a = above_mi.map_or(DC_PRED, |m| m.sub_modes[2]);
            let l = left_mi.map_or(DC_PRED, |m| m.sub_modes[1]);
            let p = &KF_Y_MODE_PROBS[a as usize % 10][l as usize % 10];
            let m = tree(&mut self.bd, &probs::INTRA_MODE_TREE, |n: usize| p[n]);
            b.y_mode = m;
            b.sub_modes = [m; 4];
        } else {
            let w4 = NUM_4X4_WIDE[b.size as usize] as usize;
            let h4 = NUM_4X4_HIGH[b.size as usize] as usize;
            let mut m = DC_PRED;
            let mut idy = 0;
            while idy < 2 {
                let mut idx = 0;
                while idx < 2 {
                    let a = if idy > 0 { b.sub_modes[idx] } else { above_mi.map_or(DC_PRED, |am| am.sub_modes[2 + idx]) };
                    let l = if idx > 0 { b.sub_modes[idy * 2] } else { left_mi.map_or(DC_PRED, |lm| lm.sub_modes[1 + idy * 2]) };
                    let p = &KF_Y_MODE_PROBS[a as usize % 10][l as usize % 10];
                    m = tree(&mut self.bd, &probs::INTRA_MODE_TREE, |n: usize| p[n]);
                    for y2 in 0..h4 {
                        for x2 in 0..w4 {
                            b.sub_modes[(idy + y2) * 2 + idx + x2] = m;
                        }
                    }
                    idx += w4;
                }
                idy += h4;
            }
            b.y_mode = m;
        }
        let p = &KF_UV_MODE_PROBS[b.y_mode as usize % 10];
        b.uv_mode = tree(&mut self.bd, &probs::INTRA_MODE_TREE, |n: usize| p[n]);
    }

    /// read_skip( ) (6.4.8).
    fn read_skip(&mut self, b: &mut Blk) {
        if self.seg_feature(b, SEG_LVL_SKIP) {
            b.skip = true;
            return;
        }
        let mut ctx = 0;
        if b.avail_u {
            ctx += self.mi(b.row - 1, b.col).skip as usize;
        }
        if b.avail_l {
            ctx += self.mi(b.row, b.col - 1).skip as usize;
        }
        b.skip = self.bd.read(self.f.probs.skip[ctx]);
        if self.f.counting {
            self.counts.skip[ctx][b.skip as usize] += 1;
        }
    }

    /// read_tx_size( allowSelect ) (6.4.10).
    fn read_tx_size(&mut self, b: &mut Blk, allow_select: bool) {
        let f = self.f;
        let max_tx = MAX_TXSIZE[b.size as usize];
        if allow_select && f.tx_mode == TX_MODE_SELECT && b.size >= BLOCK_8X8 {
            let mut above = max_tx;
            let mut left = max_tx;
            if b.avail_u {
                let m = self.mi(b.row - 1, b.col);
                if !m.skip {
                    above = m.tx;
                }
            }
            if b.avail_l {
                let m = self.mi(b.row, b.col - 1);
                if !m.skip {
                    left = m.tx;
                }
            }
            if !b.avail_l {
                left = above;
            }
            if !b.avail_u {
                above = left;
            }
            let ctx = ((above + left) > max_tx) as usize;
            let p = &f.probs.tx[max_tx as usize][ctx];
            let t: &[i8] = match max_tx {
                3 => &probs::TX_SIZE_32_TREE,
                2 => &probs::TX_SIZE_16_TREE,
                _ => &probs::TX_SIZE_8_TREE,
            };
            b.tx = tree(&mut self.bd, t, |n: usize| p[n.min(2)]);
            if f.counting {
                self.counts.tx[max_tx as usize][ctx][b.tx as usize & 3] += 1;
            }
        } else {
            b.tx = max_tx.min(TX_MODE_TO_BIGGEST[f.tx_mode as usize & 7]);
        }
    }

    /// inter_frame_mode_info( ) (6.4.11).
    fn inter_frame_mode_info(&mut self, b: &mut Blk) {
        if b.avail_l {
            let m = self.mi(b.row, b.col - 1);
            b.left_ref = m.refs;
        } else {
            b.left_ref = [INTRA_FRAME, NONE];
        }
        if b.avail_u {
            let m = self.mi(b.row - 1, b.col);
            b.above_ref = m.refs;
        } else {
            b.above_ref = [INTRA_FRAME, NONE];
        }
        b.left_intra = b.left_ref[0] <= INTRA_FRAME;
        b.above_intra = b.above_ref[0] <= INTRA_FRAME;
        b.left_single = b.left_ref[1] <= NONE;
        b.above_single = b.above_ref[1] <= NONE;
        self.inter_segment_id(b);
        self.read_skip(b);
        self.read_is_inter(b);
        self.read_tx_size(b, !b.skip || !b.is_inter);
        if b.is_inter {
            self.inter_block_mode_info(b);
        } else {
            self.intra_block_mode_info(b);
        }
    }

    /// get_segment_id( ) (6.4.14): the smallest of the previous map over the block.
    fn predicted_segment_id(&self, b: &Blk) -> u8 {
        let f = self.f;
        let bw = NUM_8X8_WIDE[b.size as usize] as usize;
        let bh = NUM_8X8_HIGH[b.size as usize] as usize;
        let xmis = (f.mi_cols - b.col).min(bw);
        let ymis = (f.mi_rows - b.row).min(bh);
        let mut seg = 7;
        for y in 0..ymis {
            for x in 0..xmis {
                seg = seg.min(f.prev_seg.get((b.row + y) * f.mi_cols + b.col + x).copied().unwrap_or(0));
            }
        }
        seg
    }

    /// inter_segment_id( ) (6.4.12).
    fn inter_segment_id(&mut self, b: &mut Blk) {
        let f = self.f;
        if !f.seg_enabled {
            b.seg = 0;
            return;
        }
        let predicted = self.predicted_segment_id(b);
        if !f.seg_update_map {
            b.seg = predicted;
            return;
        }
        if f.seg_temporal {
            let ctx = self.left_seg[b.row & 7] as usize + self.above(self.s.above_seg, b.col) as usize;
            let pred = self.bd.read(f.seg_pred[ctx.min(2)]);
            b.seg = if pred { predicted } else { self.read_segment_id() };
            for i in 0..NUM_8X8_WIDE[b.size as usize] as usize {
                self.set_above(self.s.above_seg, b.col + i, pred as u8);
            }
            for i in 0..NUM_8X8_HIGH[b.size as usize] as usize {
                self.left_seg[(b.row + i) & 7] = pred as u8;
            }
        } else {
            b.seg = self.read_segment_id();
        }
    }

    /// read_is_inter( ) (6.4.13).
    fn read_is_inter(&mut self, b: &mut Blk) {
        if self.seg_feature(b, SEG_LVL_REF_FRAME) {
            b.is_inter = self.f.seg_feature_data[b.seg as usize & 7][SEG_LVL_REF_FRAME] != INTRA_FRAME as i16;
            return;
        }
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
        b.is_inter = self.bd.read(self.f.probs.is_inter[ctx]);
        if self.f.counting {
            self.counts.is_inter[ctx][b.is_inter as usize] += 1;
        }
    }

    /// intra_block_mode_info( ) (6.4.15).
    fn intra_block_mode_info(&mut self, b: &mut Blk) {
        let f = self.f;
        b.refs = [INTRA_FRAME, NONE];
        if b.size >= BLOCK_8X8 {
            let ctx = SIZE_GROUP[b.size as usize] as usize;
            let p = &f.probs.y_mode[ctx];
            let m = tree(&mut self.bd, &probs::INTRA_MODE_TREE, |n: usize| p[n]);
            if f.counting {
                self.counts.intra_mode[ctx][m as usize] += 1;
            }
            b.y_mode = m;
            b.sub_modes = [m; 4];
        } else {
            let w4 = NUM_4X4_WIDE[b.size as usize] as usize;
            let h4 = NUM_4X4_HIGH[b.size as usize] as usize;
            let mut m = DC_PRED;
            let p = &f.probs.y_mode[0];
            let mut idy = 0;
            while idy < 2 {
                let mut idx = 0;
                while idx < 2 {
                    m = tree(&mut self.bd, &probs::INTRA_MODE_TREE, |n: usize| p[n]);
                    if f.counting {
                        self.counts.intra_mode[0][m as usize] += 1;
                    }
                    for y2 in 0..h4 {
                        for x2 in 0..w4 {
                            b.sub_modes[(idy + y2) * 2 + idx + x2] = m;
                        }
                    }
                    idx += w4;
                }
                idy += h4;
            }
            b.y_mode = m;
        }
        let p = &f.probs.uv_mode[b.y_mode as usize % 10];
        b.uv_mode = tree(&mut self.bd, &probs::INTRA_MODE_TREE, |n: usize| p[n]);
        if f.counting {
            self.counts.uv_mode[b.y_mode as usize % 10][b.uv_mode as usize] += 1;
        }
    }

    /// inter_block_mode_info( ) (6.4.16).
    fn inter_block_mode_info(&mut self, b: &mut Blk) {
        let f = self.f;
        self.read_ref_frames(b);
        let mut nearest = [Mv::default(); 2];
        let mut near = [Mv::default(); 2];
        let mut best = [Mv::default(); 2];
        for j in 0..2 {
            if b.refs[j] > INTRA_FRAME {
                self.find_mv_refs(b, b.refs[j], -1);
                self.find_best_ref_mvs(b);
                nearest[j] = self.ref_list[0];
                near[j] = self.ref_list[1];
                best[j] = self.ref_list[0];
            }
        }
        self.nearest = nearest;
        self.near = near;
        self.best = best;
        let compound = b.refs[1] > INTRA_FRAME;
        if self.seg_feature(b, SEG_LVL_SKIP) {
            b.y_mode = ZEROMV;
        } else if b.size >= BLOCK_8X8 {
            b.y_mode = NEARESTMV + self.read_inter_mode(b);
        }
        b.filter = if f.interp_filter == SWITCHABLE { self.read_interp_filter(b) } else { f.interp_filter };
        if b.size < BLOCK_8X8 {
            let w4 = NUM_4X4_WIDE[b.size as usize] as usize;
            let h4 = NUM_4X4_HIGH[b.size as usize] as usize;
            let mut idy = 0;
            while idy < 2 {
                let mut idx = 0;
                while idx < 2 {
                    b.y_mode = NEARESTMV + self.read_inter_mode(b);
                    if b.y_mode == NEARESTMV || b.y_mode == NEARMV {
                        for j in 0..1 + compound as usize {
                            self.append_sub8x8_mvs(b, idy * 2 + idx, j);
                        }
                    }
                    let mv = self.assign_mv(b, compound);
                    for y2 in 0..h4 {
                        for x2 in 0..w4 {
                            let block = (idy + y2) * 2 + idx + x2;
                            for l in 0..1 + compound as usize {
                                b.mvs[l][block] = mv[l];
                            }
                        }
                    }
                    idx += w4;
                }
                idy += h4;
            }
        } else {
            let mv = self.assign_mv(b, compound);
            for l in 0..1 + compound as usize {
                b.mvs[l] = [mv[l]; 4];
            }
        }
    }

    fn read_inter_mode(&mut self, b: &Blk) -> u8 {
        let ctx = (self.mode_ctx[b.refs[0].clamp(0, 3) as usize] as usize).min(6);
        let p = &self.f.probs.inter_mode[ctx];
        let v = tree(&mut self.bd, &probs::INTER_MODE_TREE, |n: usize| p[n.min(2)]);
        if self.f.counting {
            self.counts.inter_mode[ctx][v as usize & 3] += 1;
        }
        v
    }

    fn read_interp_filter(&mut self, b: &Blk) -> u8 {
        let left = if b.avail_l && b.left_ref[0] > INTRA_FRAME { self.mi(b.row, b.col - 1).filter } else { 3 };
        let above = if b.avail_u && b.above_ref[0] > INTRA_FRAME { self.mi(b.row - 1, b.col).filter } else { 3 };
        let ctx = if left == above {
            left
        } else if left == 3 && above != 3 {
            above
        } else if left != 3 && above == 3 {
            left
        } else {
            3
        } as usize;
        let ctx = ctx.min(3);
        let p = &self.f.probs.interp_filter[ctx];
        let v = tree(&mut self.bd, &probs::INTERP_FILTER_TREE, |n: usize| p[n.min(1)]);
        if self.f.counting {
            self.counts.interp_filter[ctx][v as usize % 3] += 1;
        }
        v
    }

    /// read_ref_frames( ) (6.4.17) with the contexts of 9.3.2.
    fn read_ref_frames(&mut self, b: &mut Blk) {
        let f = self.f;
        if self.seg_feature(b, SEG_LVL_REF_FRAME) {
            b.refs = [f.seg_feature_data[b.seg as usize & 7][SEG_LVL_REF_FRAME].clamp(0, 3) as i8, NONE];
            return;
        }
        let comp_mode = if f.reference_mode == REFERENCE_MODE_SELECT {
            let ctx = self.comp_mode_ctx(b);
            let v = self.bd.read(f.probs.comp_mode[ctx]);
            if f.counting {
                self.counts.comp_mode[ctx][v as usize] += 1;
            }
            if v {
                COMPOUND_REFERENCE
            } else {
                SINGLE_REFERENCE
            }
        } else {
            f.reference_mode
        };
        if comp_mode == COMPOUND_REFERENCE {
            let idx = f.sign_bias[f.comp_fixed_ref.clamp(0, 3) as usize] as usize;
            let ctx = self.comp_ref_ctx(b);
            let v = self.bd.read(f.probs.comp_ref[ctx]);
            if f.counting {
                self.counts.comp_ref[ctx][v as usize] += 1;
            }
            b.refs[idx] = f.comp_fixed_ref;
            b.refs[1 - idx] = f.comp_var_ref[v as usize];
        } else {
            let ctx = self.single_ref_p1_ctx(b);
            let p1 = self.bd.read(f.probs.single_ref[ctx][0]);
            if f.counting {
                self.counts.single_ref[ctx][0][p1 as usize] += 1;
            }
            b.refs[0] = if p1 {
                let ctx = self.single_ref_p2_ctx(b);
                let p2 = self.bd.read(f.probs.single_ref[ctx][1]);
                if f.counting {
                    self.counts.single_ref[ctx][1][p2 as usize] += 1;
                }
                if p2 {
                    ALTREF_FRAME
                } else {
                    GOLDEN_FRAME
                }
            } else {
                LAST_FRAME
            };
            b.refs[1] = NONE;
        }
    }

    fn comp_mode_ctx(&self, b: &Blk) -> usize {
        let fixed = self.f.comp_fixed_ref;
        let (ar, lr) = (b.above_ref, b.left_ref);
        if b.avail_u && b.avail_l {
            if b.above_single && b.left_single {
                ((ar[0] == fixed) ^ (lr[0] == fixed)) as usize
            } else if b.above_single {
                2 + (ar[0] == fixed || b.above_intra) as usize
            } else if b.left_single {
                2 + (lr[0] == fixed || b.left_intra) as usize
            } else {
                4
            }
        } else if b.avail_u {
            if b.above_single {
                (ar[0] == fixed) as usize
            } else {
                3
            }
        } else if b.avail_l {
            if b.left_single {
                (lr[0] == fixed) as usize
            } else {
                3
            }
        } else {
            1
        }
    }

    fn comp_ref_ctx(&self, b: &Blk) -> usize {
        let f = self.f;
        let fix_ref_idx = f.sign_bias[f.comp_fixed_ref.clamp(0, 3) as usize] as usize;
        let var_ref_idx = 1 - fix_ref_idx;
        let var1 = f.comp_var_ref[1];
        let var0 = f.comp_var_ref[0];
        let (ar, lr) = (b.above_ref, b.left_ref);
        if b.avail_u && b.avail_l {
            if b.above_intra && b.left_intra {
                2
            } else if b.left_intra {
                if b.above_single {
                    1 + 2 * (ar[0] != var1) as usize
                } else {
                    1 + 2 * (ar[var_ref_idx] != var1) as usize
                }
            } else if b.above_intra {
                if b.left_single {
                    1 + 2 * (lr[0] != var1) as usize
                } else {
                    1 + 2 * (lr[var_ref_idx] != var1) as usize
                }
            } else {
                let vrfa = if b.above_single { ar[0] } else { ar[var_ref_idx] };
                let vrfl = if b.left_single { lr[0] } else { lr[var_ref_idx] };
                if vrfa == vrfl && var1 == vrfa {
                    0
                } else if b.left_single && b.above_single {
                    if (vrfa == f.comp_fixed_ref && vrfl == var0) || (vrfl == f.comp_fixed_ref && vrfa == var0) {
                        4
                    } else if vrfa == vrfl {
                        3
                    } else {
                        1
                    }
                } else if b.left_single || b.above_single {
                    let vrfc = if b.left_single { vrfa } else { vrfl };
                    let rfs = if b.above_single { vrfa } else { vrfl };
                    if vrfc == var1 && rfs != var1 {
                        1
                    } else if rfs == var1 && vrfc != var1 {
                        2
                    } else {
                        4
                    }
                } else if vrfa == vrfl {
                    4
                } else {
                    2
                }
            }
        } else if b.avail_u {
            if b.above_intra {
                2
            } else if b.above_single {
                3 * (ar[0] != var1) as usize
            } else {
                4 * (ar[var_ref_idx] != var1) as usize
            }
        } else if b.avail_l {
            if b.left_intra {
                2
            } else if b.left_single {
                3 * (lr[0] != var1) as usize
            } else {
                4 * (lr[var_ref_idx] != var1) as usize
            }
        } else {
            2
        }
    }

    fn single_ref_p1_ctx(&self, b: &Blk) -> usize {
        let (ar, lr) = (b.above_ref, b.left_ref);
        const L: i8 = LAST_FRAME;
        if b.avail_u && b.avail_l {
            if b.above_intra && b.left_intra {
                2
            } else if b.left_intra {
                if b.above_single {
                    4 * (ar[0] == L) as usize
                } else {
                    1 + (ar[0] == L || ar[1] == L) as usize
                }
            } else if b.above_intra {
                if b.left_single {
                    4 * (lr[0] == L) as usize
                } else {
                    1 + (lr[0] == L || lr[1] == L) as usize
                }
            } else if b.above_single && b.left_single {
                2 * (ar[0] == L) as usize + 2 * (lr[0] == L) as usize
            } else if !b.above_single && !b.left_single {
                1 + (ar[0] == L || ar[1] == L || lr[0] == L || lr[1] == L) as usize
            } else {
                let rfs = if b.above_single { ar[0] } else { lr[0] };
                let crf1 = if b.above_single { lr[0] } else { ar[0] };
                let crf2 = if b.above_single { lr[1] } else { ar[1] };
                if rfs == L {
                    3 + (crf1 == L || crf2 == L) as usize
                } else {
                    (crf1 == L || crf2 == L) as usize
                }
            }
        } else if b.avail_u {
            if b.above_intra {
                2
            } else if b.above_single {
                4 * (ar[0] == L) as usize
            } else {
                1 + (ar[0] == L || ar[1] == L) as usize
            }
        } else if b.avail_l {
            if b.left_intra {
                2
            } else if b.left_single {
                4 * (lr[0] == L) as usize
            } else {
                1 + (lr[0] == L || lr[1] == L) as usize
            }
        } else {
            2
        }
    }

    fn single_ref_p2_ctx(&self, b: &Blk) -> usize {
        let (ar, lr) = (b.above_ref, b.left_ref);
        const L: i8 = LAST_FRAME;
        const G: i8 = GOLDEN_FRAME;
        const A: i8 = ALTREF_FRAME;
        if b.avail_u && b.avail_l {
            if b.above_intra && b.left_intra {
                2
            } else if b.left_intra {
                if b.above_single {
                    if ar[0] == L {
                        3
                    } else {
                        4 * (ar[0] == G) as usize
                    }
                } else {
                    1 + 2 * (ar[0] == G || ar[1] == G) as usize
                }
            } else if b.above_intra {
                if b.left_single {
                    if lr[0] == L {
                        3
                    } else {
                        4 * (lr[0] == G) as usize
                    }
                } else {
                    1 + 2 * (lr[0] == G || lr[1] == G) as usize
                }
            } else if b.above_single && b.left_single {
                if ar[0] == L && lr[0] == L {
                    3
                } else if ar[0] == L {
                    4 * (lr[0] == G) as usize
                } else if lr[0] == L {
                    4 * (ar[0] == G) as usize
                } else {
                    2 * (ar[0] == G) as usize + 2 * (lr[0] == G) as usize
                }
            } else if !b.above_single && !b.left_single {
                if ar[0] == lr[0] && ar[1] == lr[1] {
                    3 * (ar[0] == G || ar[1] == G) as usize
                } else {
                    2
                }
            } else {
                let rfs = if b.above_single { ar[0] } else { lr[0] };
                let crf1 = if b.above_single { lr[0] } else { ar[0] };
                let crf2 = if b.above_single { lr[1] } else { ar[1] };
                if rfs == G {
                    3 + (crf1 == G || crf2 == G) as usize
                } else if rfs == A {
                    (crf1 == G || crf2 == G) as usize
                } else {
                    1 + 2 * (crf1 == G || crf2 == G) as usize
                }
            }
        } else if b.avail_u {
            if b.above_intra || (ar[0] == L && b.above_single) {
                2
            } else if b.above_single {
                4 * (ar[0] == G) as usize
            } else {
                3 * (ar[0] == G || ar[1] == G) as usize
            }
        } else if b.avail_l {
            if b.left_intra || (lr[0] == L && b.left_single) {
                2
            } else if b.left_single {
                4 * (lr[0] == G) as usize
            } else {
                3 * (lr[0] == G || lr[1] == G) as usize
            }
        } else {
            2
        }
    }

    // ---- motion vector prediction (6.5) ----

    fn is_inside(&self, r: isize, c: isize) -> bool {
        r >= 0 && (r as usize) < self.f.mi_rows && c >= self.col_start as isize && (c as usize) < self.col_end
    }

    fn clamp_row(&self, b: &Blk, v: i32, border: i32) -> i32 {
        let bh = NUM_8X8_HIGH[b.size as usize] as i32;
        let top = -((b.row as i32 * 8) * 8);
        let bottom = ((self.f.mi_rows as i32 - bh - b.row as i32) * 8) * 8;
        v.clamp(top - border, (bottom + border).max(top - border))
    }

    fn clamp_col(&self, b: &Blk, v: i32, border: i32) -> i32 {
        let bw = NUM_8X8_WIDE[b.size as usize] as i32;
        let left = -((b.col as i32 * 8) * 8);
        let right = ((self.f.mi_cols as i32 - bw - b.col as i32) * 8) * 8;
        v.clamp(left - border, (right + border).max(left - border))
    }

    /// find_mv_refs( refFrame, block ) (6.5.1): RefListMv in `ref_list`, ModeContext[ refFrame ]. Once two vectors
    /// are in the list every later add is a no-op, so the search stops there (after the first two candidates, which
    /// also give the mode context).
    fn find_mv_refs(&mut self, b: &Blk, ref_frame: i8, block: i32) {
        let f = self.f;
        let mut list = [Mv::default(); 2];
        let mut count = 0usize;
        let add = |list: &mut [Mv; 2], count: &mut usize, mv: Mv| {
            if *count >= 2 {
                return;
            }
            if *count > 0 && mv == list[0] {
                return;
            }
            list[*count] = mv;
            *count += 1;
        };
        let search = &MV_REF_BLOCKS[b.size as usize % 13];
        // the candidates inside the tile, read in place
        let mut cand: [Option<&Mi>; 8] = [None; 8];
        for (i, s) in search.iter().enumerate() {
            let (cr, cc) = (b.row as isize + s[0] as isize, b.col as isize + s[1] as isize);
            if self.is_inside(cr, cc) {
                // SAFETY: inside the grid (is_inside: 0 <= cr < MiRows, 0 <= col_start <= cc < col_end <= MiCols),
                // a block of this tile column decoded before this one: nothing writes it meanwhile
                cand[i] = Some(unsafe { &*self.s.mi.add(cr as usize * f.mi_cols + cc as usize) });
            }
        }
        let mut different_ref_found = false;
        let mut context_counter = 0usize;
        for i in 0..2 {
            if let Some(m) = cand[i] {
                different_ref_found = true;
                context_counter += MODE_2_COUNTER[m.y_mode as usize % 14] as usize;
                for j in 0..2 {
                    if m.refs[j] == ref_frame {
                        let idx = if block >= 0 { IDX_N_COLUMN_TO_SUBBLOCK[block as usize & 3][(search[i][1] == 0) as usize] } else { 3 };
                        add(&mut list, &mut count, m.mv[j][idx]);
                        break;
                    }
                }
            }
        }
        'search: {
            if count >= 2 {
                break 'search;
            }
            for m in cand.iter().skip(2).flatten() {
                different_ref_found = true;
                for j in 0..2 {
                    if m.refs[j] == ref_frame {
                        add(&mut list, &mut count, m.mv[j][3]);
                        break;
                    }
                }
            }
            if count >= 2 {
                break 'search;
            }
            let prev = f.prev.and_then(|p| p.get(b.row * f.mi_cols + b.col).copied());
            if let Some(p) = prev {
                for j in 0..2 {
                    if p.refs[j] == ref_frame {
                        add(&mut list, &mut count, p.mv[j]);
                        break;
                    }
                }
            }
            let diff = |list: &mut [Mv; 2], count: &mut usize, refs: [i8; 2], mvs: [Mv; 2]| {
                let mvs_same = mvs[0] == mvs[1];
                let scale = |mv: Mv, cand: i8| {
                    if f.sign_bias[cand.clamp(0, 3) as usize] != f.sign_bias[ref_frame.clamp(0, 3) as usize] {
                        Mv::new(-(mv.row as i32), -(mv.col as i32))
                    } else {
                        mv
                    }
                };
                if refs[0] > INTRA_FRAME && refs[0] != ref_frame {
                    add(list, count, scale(mvs[0], refs[0]));
                }
                if refs[1] > INTRA_FRAME && refs[1] != ref_frame && !mvs_same {
                    add(list, count, scale(mvs[1], refs[1]));
                }
            };
            if different_ref_found {
                for m in cand.iter().flatten() {
                    diff(&mut list, &mut count, m.refs, [m.mv[0][3], m.mv[1][3]]);
                }
            }
            if let Some(p) = prev {
                diff(&mut list, &mut count, p.refs, p.mv);
            }
        }
        self.mode_ctx[ref_frame.clamp(0, 3) as usize] = COUNTER_TO_CONTEXT[context_counter.min(18)];
        for mv in list.iter_mut() {
            *mv = Mv::new(self.clamp_row(b, mv.row as i32, MV_BORDER), self.clamp_col(b, mv.col as i32, MV_BORDER));
        }
        self.ref_list = list;
    }

    /// find_best_ref_mvs( ) (6.5.12) on `ref_list`.
    fn find_best_ref_mvs(&mut self, b: &Blk) {
        let border = (BORDERINPIXELS - INTERP_EXTEND) << 3;
        for i in 0..2 {
            let mut r = self.ref_list[i].row as i32;
            let mut c = self.ref_list[i].col as i32;
            if !self.f.allow_hp || !use_mv_hp(self.ref_list[i]) {
                if r & 1 != 0 {
                    r += if r > 0 { -1 } else { 1 };
                }
                if c & 1 != 0 {
                    c += if c > 0 { -1 } else { 1 };
                }
            }
            self.ref_list[i] = Mv::new(self.clamp_row(b, r, border), self.clamp_col(b, c, border));
        }
    }

    /// append_sub8x8_mvs( block, refList ) (6.5.14).
    fn append_sub8x8_mvs(&mut self, b: &Blk, block: usize, list: usize) {
        self.find_mv_refs(b, b.refs[list], block as i32);
        let mut sub = [Mv::default(); 2];
        let mut dst: usize;
        let rl = self.ref_list;
        if block == 0 {
            sub = rl;
            dst = 2;
        } else if block <= 2 {
            sub[0] = b.mvs[list][0];
            dst = 1;
        } else {
            sub[0] = b.mvs[list][2];
            dst = 1;
            for idx in (0..2).rev() {
                if dst >= 2 {
                    break;
                }
                if b.mvs[list][idx] != sub[0] {
                    sub[dst] = b.mvs[list][idx];
                    dst += 1;
                }
            }
        }
        for n in 0..2 {
            if dst >= 2 {
                break;
            }
            if rl[n] != sub[0] {
                sub[dst] = rl[n];
                dst += 1;
            }
        }
        if dst < 2 {
            sub[dst] = Mv::default();
        }
        self.nearest[list] = sub[0];
        self.near[list] = sub[1];
    }

    /// assign_mv( isCompound ) (6.4.18).
    fn assign_mv(&mut self, b: &Blk, compound: bool) -> [Mv; 2] {
        let mut mv = [Mv::default(); 2];
        for i in 0..1 + compound as usize {
            mv[i] = match b.y_mode {
                NEWMV => self.read_mv(i),
                NEARESTMV => self.nearest[i],
                NEARMV => self.near[i],
                _ => Mv::default(),
            };
        }
        mv
    }

    /// read_mv( ref ) (6.4.19).
    fn read_mv(&mut self, r: usize) -> Mv {
        let f = self.f;
        let use_hp = f.allow_hp && use_mv_hp(self.best[r]);
        let p = &f.probs.mv_joint;
        let joint = tree(&mut self.bd, &probs::MV_JOINT_TREE, |n: usize| p[n.min(2)]);
        if f.counting {
            self.counts.mv_joint[joint as usize & 3] += 1;
        }
        let mut diff = [0i32; 2];
        if joint == 2 || joint == 3 {
            diff[0] = self.read_mv_component(0, use_hp);
        }
        if joint == 1 || joint == 3 {
            diff[1] = self.read_mv_component(1, use_hp);
        }
        Mv::new(self.best[r].row as i32 + diff[0], self.best[r].col as i32 + diff[1])
    }

    /// read_mv_component( comp ) (6.4.20).
    fn read_mv_component(&mut self, comp: usize, use_hp: bool) -> i32 {
        let f = self.f;
        let p = f.probs;
        let sign = self.bd.read(p.mv_sign[comp]);
        let pc = &p.mv_class[comp];
        let class = tree(&mut self.bd, &probs::MV_CLASS_TREE, |n: usize| pc[n.min(9)]) as usize;
        let mag;
        if class == 0 {
            let bit = self.bd.read(p.mv_class0_bit[comp]) as usize;
            let pf = &p.mv_class0_fr[comp][bit];
            let fr = tree(&mut self.bd, &probs::MV_FR_TREE, |n: usize| pf[n.min(2)]) as usize;
            let hp = if use_hp { self.bd.read(p.mv_class0_hp[comp]) as usize } else { 1 };
            mag = (((bit << 3) | (fr << 1) | hp) + 1) as i32;
            if f.counting {
                self.counts.mv_class0_bit[comp][bit] += 1;
                self.counts.mv_class0_fr[comp][bit][fr] += 1;
                self.counts.mv_class0_hp[comp][hp] += 1;
            }
        } else {
            let mut d = 0usize;
            for i in 0..class.min(10) {
                let bit = self.bd.read(p.mv_bits[comp][i]) as usize;
                d |= bit << i;
                if f.counting {
                    self.counts.mv_bits[comp][i][bit] += 1;
                }
            }
            let base = (2usize) << (class + 2);
            let pf = &p.mv_fr[comp];
            let fr = tree(&mut self.bd, &probs::MV_FR_TREE, |n: usize| pf[n.min(2)]) as usize;
            let hp = if use_hp { self.bd.read(p.mv_hp[comp]) as usize } else { 1 };
            mag = (base + ((d << 3) | (fr << 1) | hp) + 1) as i32;
            if f.counting {
                self.counts.mv_fr[comp][fr] += 1;
                self.counts.mv_hp[comp][hp] += 1;
            }
        }
        if f.counting {
            self.counts.mv_sign[comp][sign as usize] += 1;
            self.counts.mv_class[comp][class.min(10)] += 1;
        }
        if sign {
            -mag
        } else {
            mag
        }
    }

    // ---- residual (6.4.21 to 6.4.26) and reconstruction ----

    fn residual(&mut self, b: &Blk) {
        let f = self.f;
        let bsize = if b.size < BLOCK_8X8 { BLOCK_8X8 } else { b.size };
        for plane in 0..3 {
            let tx = if plane > 0 { filter::uv_tx(b.size, b.tx) } else { b.tx };
            let step = 1usize << tx;
            let psize = if plane > 0 { UV_SIZE[bsize as usize] } else { bsize };
            let w4 = NUM_4X4_WIDE[psize as usize] as usize;
            let h4 = NUM_4X4_HIGH[psize as usize] as usize;
            let ss = (plane > 0) as usize;
            let base_x = (b.col * 8) >> ss;
            let base_y = (b.row * 8) >> ss;
            if b.is_inter {
                if b.size < BLOCK_8X8 {
                    for y in 0..h4 {
                        for x in 0..w4 {
                            self.predict_inter(b, plane, base_x + 4 * x, base_y + 4 * y, 4, 4, y * w4 + x);
                        }
                    }
                } else {
                    self.predict_inter(b, plane, base_x, base_y, w4 * 4, h4 * 4, 0);
                }
            }
            let max_x = (f.mi_cols * 8) >> ss;
            let max_y = (f.mi_rows * 8) >> ss;
            let mut block_idx = 0;
            let mut y = 0;
            while y < h4 {
                let mut x = 0;
                while x < w4 {
                    let sx = base_x + 4 * x;
                    let sy = base_y + 4 * y;
                    let mut nonzero = false;
                    if sx < max_x && sy < max_y {
                        if !b.is_inter {
                            self.predict_intra(b, plane, sx, sy, b.avail_l || x > 0, b.avail_u || y > 0, x + step < w4, tx, block_idx);
                        }
                        if !b.skip {
                            let tx_type = self.tx_type(b, plane, tx, block_idx);
                            let eob = self.tokens(b, plane, sx, sy, tx, tx_type);
                            nonzero = eob > 0;
                            if nonzero {
                                self.reconstruct(b, plane, sx, sy, tx, tx_type, eob);
                            }
                        }
                    }
                    let nzv = nonzero as u8;
                    for i in 0..step {
                        self.set_above(self.s.above_nz[plane], (sx >> 2) + i, nzv);
                        self.left_nz[plane][((sy >> 2) + i) & 15] = nzv;
                    }
                    block_idx += 1;
                    x += step;
                }
                y += step;
            }
        }
    }

    /// TxType (get_scan( ), 6.4.25).
    fn tx_type(&self, b: &Blk, plane: usize, tx: u8, block_idx: usize) -> u8 {
        if plane > 0 || tx == TX_32X32 {
            recon::DCT_DCT
        } else if tx == TX_4X4 {
            if self.f.lossless || b.is_inter {
                recon::DCT_DCT
            } else {
                MODE2TXFM[if b.size < BLOCK_8X8 { b.sub_modes[block_idx & 3] } else { b.y_mode } as usize % 14]
            }
        } else {
            MODE2TXFM[b.y_mode as usize % 14]
        }
    }

    /// tokens( ) (6.4.24): the coefficients, dequantised, into `coef`; returns the count read (0: none).
    fn tokens(&mut self, b: &Blk, plane: usize, sx: usize, sy: usize, tx: u8, tx_type: u8) -> usize {
        let f = self.f;
        let seg_eob = 16usize << (tx << 1);
        let kind = match tx_type {
            recon::ADST_DCT if tx < 3 => 1,
            recon::DCT_ADST if tx < 3 => 2,
            _ => 0,
        };
        let sc = &self.scans[tx as usize][kind];
        let ss = (plane > 0) as usize;
        // the first coefficient's context (9.3.2, more_coefs with c == 0)
        let max_x = (2 * f.mi_cols) >> ss;
        let max_y = (2 * f.mi_rows) >> ss;
        let n = 1usize << tx;
        let (x4, y4) = (sx >> 2, sy >> 2);
        let (mut above, mut left) = (0u8, 0u8);
        for i in 0..n {
            if x4 + i < max_x {
                above |= self.above(self.s.above_nz[plane], x4 + i);
            }
            if y4 + i < max_y {
                left |= self.left_nz[plane][(y4 + i) & 15];
            }
        }
        let mut ctx = (above + left) as usize;
        let ref_type = b.is_inter as usize;
        let ptype = (plane > 0) as usize;
        let probs = &f.probs.coef[tx as usize][ptype][ref_type];
        let dq = f.dq[b.seg as usize & 7][ptype];
        let dq_shift = (tx == TX_32X32) as i32;
        let pareto = self.pareto;
        let mut c = 0usize;
        let mut check_eob = true;
        let row_shift = 2 + tx as usize;
        let mut rows = 0usize;
        while c < seg_eob {
            let pos = sc.scan[c] as usize;
            let band = sc.band[c] as usize;
            if c > 0 {
                let nb = sc.nb[c];
                ctx = (1 + self.token_cache[nb[0] as usize] as usize + self.token_cache[nb[1] as usize] as usize) >> 1;
            }
            let p = &probs[band][ctx.min(5)];
            if check_eob {
                let more = self.bd.read(p[0]);
                if f.counting {
                    self.counts.more_coefs[tx as usize][ptype][ref_type][band][ctx.min(5)][more as usize] += 1;
                }
                if !more {
                    break;
                }
            }
            let token: usize = if !self.bd.read(p[1]) {
                0
            } else if !self.bd.read(p[2]) {
                1
            } else {
                let pp = &pareto[p[2] as usize];
                if !self.bd.read(pp[0]) {
                    if !self.bd.read(pp[1]) {
                        2
                    } else if !self.bd.read(pp[2]) {
                        3
                    } else {
                        4
                    }
                } else if !self.bd.read(pp[3]) {
                    if !self.bd.read(pp[4]) {
                        5
                    } else {
                        6
                    }
                } else if !self.bd.read(pp[5]) {
                    if !self.bd.read(pp[6]) {
                        7
                    } else {
                        8
                    }
                } else if !self.bd.read(pp[7]) {
                    9
                } else {
                    10
                }
            };
            if f.counting {
                self.counts.token[tx as usize][ptype][ref_type][band][ctx.min(5)][token.min(2)] += 1;
            }
            self.token_cache[pos] = ENERGY_CLASS[token];
            if token == 0 {
                check_eob = false;
            } else {
                let coef = self.read_coef(token);
                let neg = self.bd.bit();
                let v = if neg { -coef } else { coef };
                let q = if c == 0 { dq[0] } else { dq[1] };
                let d = v.wrapping_mul(q);
                self.coef[pos] = if dq_shift == 1 { d / 2 } else { d };
                rows = rows.max((pos >> row_shift) + 1);
                check_eob = true;
            }
            c += 1;
        }
        if c > 0 {
            self.eob_total += 1;
        }
        self.rows = rows;
        c
    }

    /// read_coef( token ) (6.4.26).
    fn read_coef(&mut self, token: usize) -> i32 {
        let [cat, extra, base] = EXTRA_BITS[token.min(10)];
        let mut coef = base;
        let bd = self.f.bd as i32;
        if token == 10 {
            for e in 0..(bd - 8) {
                let high = self.bd.read(255) as i32;
                coef += high << (5 + bd - e);
            }
        }
        let probs = CAT_PROBS[cat as usize];
        for e in 0..extra {
            let bit = self.bd.read(probs[e as usize]) as i32;
            coef += bit << (extra - 1 - e);
        }
        coef
    }

    /// The reconstruction process (8.6.2) of the coefficients read (the first `eob` in scan order); `coef` is all
    /// zeros again afterwards.
    #[allow(clippy::too_many_arguments)]
    fn reconstruct(&mut self, _b: &Blk, plane: usize, sx: usize, sy: usize, tx: u8, tx_type: u8, eob: usize) {
        let n = 2 + tx as u32;
        let n0 = 1usize << n;
        let max = (1i32 << self.f.bd) - 1;
        let lossless = self.f.lossless;
        let dst = self.s.block(plane, sx as isize, sy as isize, n0, n0);
        if eob == 1 && tx_type == recon::DCT_DCT && !lossless {
            let v = recon::dc_only(self.coef[0], n);
            self.coef[0] = 0;
            if let Some(dst) = dst {
                // SAFETY: `block` checked the square lies inside the plane
                unsafe { super::simd::add_value(dst, self.s.stride[plane], v, n0, max) };
            }
            return;
        }
        let rows = self.rows.clamp(1, n0);
        super::simd::inverse_transform(&self.coef[..n0 * n0], &mut self.res[..n0 * n0], n, tx_type, lossless, rows, self.f.bd);
        self.coef[..rows * n0].fill(0);
        if let Some(dst) = dst {
            // SAFETY: as above
            unsafe { super::simd::add_residue(dst, self.s.stride[plane], &self.res[..n0 * n0], n0, max) };
        }
    }

    /// predict_intra( ) (8.5.1): gathers the edges from the frame, then predicts.
    #[allow(clippy::too_many_arguments)]
    fn predict_intra(&mut self, b: &Blk, plane: usize, x: usize, y: usize, have_left: bool, have_above: bool, not_on_right: bool, tx: u8, block_idx: usize) {
        let f = self.f;
        let mode = if plane > 0 {
            b.uv_mode
        } else if b.size >= BLOCK_8X8 {
            b.y_mode
        } else {
            b.sub_modes[block_idx & 3]
        };
        let log2 = tx as u32 + 2;
        let size = 1usize << log2;
        let ss = (plane > 0) as usize;
        let max_x = ((f.mi_cols * 8) >> ss) as isize - 1;
        let max_y = ((f.mi_rows * 8) >> ss) as isize - 1;
        let base = 1i32 << (f.bd - 1);
        let s = self.s;
        let stride = s.stride[plane] as isize;
        let p0 = s.planes[plane];
        // SAFETY: the samples read are inside the plane: above/left of a block inside the picture, columns and
        // rows clamped to the picture's last (maxX, maxY)
        let at = |yy: isize, xx: isize| -> i32 { unsafe { (*p0.offset(yy * stride + xx)).to_i32() } };
        let mut e = Edges { above: [0; 65], left: [0; 32] };
        let (xi, yi) = (x as isize, y as isize);
        for i in 0..size {
            e.above[1 + i] = if have_above { at(yi - 1, max_x.min(xi + i as isize)) } else { base - 1 };
        }
        for i in size..2 * size {
            e.above[1 + i] = if have_above && not_on_right && tx == 0 { at(yi - 1, max_x.min(xi + i as isize)) } else { e.above[size] };
        }
        e.above[0] = if have_above && have_left {
            at(yi - 1, max_x.min(xi - 1))
        } else if have_above {
            base + 1
        } else {
            base - 1
        };
        for i in 0..size {
            e.left[i] = if have_left { at(max_y.min(yi + i as isize), xi - 1) } else { base + 1 };
        }
        if let Some(dst) = s.block(plane, xi, yi, size, size) {
            // SAFETY: `block` checked the square lies inside the plane
            unsafe { recon::predict_intra(dst, s.stride[plane], mode, log2, &e, have_left, have_above, f.bd) };
        }
    }

    /// predict_inter( ) (8.5.2) of a w x h region at (x, y) of `plane`.
    #[allow(clippy::too_many_arguments)]
    fn predict_inter(&mut self, b: &Blk, plane: usize, x: usize, y: usize, w: usize, h: usize, block_idx: usize) {
        let f = self.f;
        let compound = b.refs[1] > INTRA_FRAME;
        let max = (1i32 << f.bd) - 1;
        let Some(dst) = self.s.block(plane, x as isize, y as isize, w, h) else { return };
        let dstride = self.s.stride[plane];
        let mut tmp = std::mem::take(&mut self.tmp);
        let ss = (plane > 0) as i32;
        for list in 0..1 + compound as usize {
            // the first prediction goes to the frame, the second beside it, then the two are averaged
            let (target, tstride) = if list == 0 { (dst, dstride) } else { (tmp.as_mut_ptr(), 64) };
            let Some(r) = f.refs.get(b.refs[list].clamp(0, 3) as usize).and_then(|r| r.as_ref()) else { continue };
            // 8.5.2.1: the vector (chroma of blocks below 8x8: the average of the four)
            let mv = if plane == 0 || b.size >= BLOCK_8X8 {
                b.mvs[list][block_idx & 3]
            } else {
                let m = &b.mvs[list];
                let q4 = |v: i32| (if v < 0 { v - 2 } else { v + 2 }) / 4;
                Mv::new(
                    q4(m[0].row as i32 + m[1].row as i32 + m[2].row as i32 + m[3].row as i32),
                    q4(m[0].col as i32 + m[1].col as i32 + m[2].col as i32 + m[3].col as i32),
                )
            };
            // 8.5.2.2
            let bh = NUM_8X8_HIGH[b.size as usize] as i32;
            let bw = NUM_8X8_WIDE[b.size as usize] as i32;
            let to_top = -((b.row as i32 * 8) * 16) >> ss;
            let to_bottom = (((f.mi_rows as i32 - bh - b.row as i32) * 8) * 16) >> ss;
            let to_left = -((b.col as i32 * 8) * 16) >> ss;
            let to_right = (((f.mi_cols as i32 - bw - b.col as i32) * 8) * 16) >> ss;
            let spel_left = (INTERP_EXTEND + ((bw * 8) >> ss)) << 4;
            let spel_right = spel_left - 16;
            let spel_top = (INTERP_EXTEND + ((bh * 8) >> ss)) << 4;
            let spel_bottom = spel_top - 16;
            let cmv_row = ((2 * mv.row as i32) >> ss).clamp(to_top - spel_top, (to_bottom + spel_bottom).max(to_top - spel_top));
            let cmv_col = ((2 * mv.col as i32) >> ss).clamp(to_left - spel_left, (to_right + spel_right).max(to_left - spel_left));
            // 8.5.2.3
            let (xs, ys) = (r.x_scale, r.y_scale);
            let base_x = (x as i64 * xs) >> 14;
            let base_y = (y as i64 * ys) >> 14;
            let luma_x = (x as i64) << ss;
            let luma_y = (y as i64) << ss;
            let frac_x = ((16 * luma_x * xs) >> 14) & 15;
            let frac_y = ((16 * luma_y * ys) >> 14) & 15;
            let dx = ((cmv_col as i64 * xs) >> 14) + frac_x;
            let dy = ((cmv_row as i64 * ys) >> 14) + frac_y;
            let step_x = ((16 * xs) >> 14) as i32;
            let step_y = ((16 * ys) >> 14) as i32;
            let start_x = (base_x << 4) + dx;
            let start_y = (base_y << 4) + dy;
            let filter = b.filter as usize;
            let p = plane;
            let last_x = (((r.width + ss as usize) >> ss) as i32) - 1;
            let last_y = (((r.height + ss as usize) >> ss) as i32) - 1;
            let (ix, iy) = ((start_x >> 4) as isize, (start_y >> 4) as isize);
            let pad = r.pad[p] as isize;
            let (aw, ah) = r.alloc[p];
            let unscaled = step_x == 16 && step_y == 16;
            if unscaled && ix - 3 >= -pad && iy - 3 >= -pad && ix + w as isize + 4 <= aw as isize + pad && iy + h as isize + 4 <= ah as isize + pad {
                let o = (r.origin[p] as isize + iy * r.stride[p] as isize + ix) as usize;
                // SAFETY: the block and the filters' reach lie inside the padded reference plane (checked above); the
                // target holds w x h (`block` checked the frame's, `tmp` is 64 x 64)
                unsafe { super::simd::predict_unscaled(target, tstride, r.planes[p].as_ptr().add(o), r.stride[p], (start_x & 15) as usize, (start_y & 15) as usize, w, h, filter, max) };
            } else {
                let plane_s = r.planes[p];
                let (org, st) = (r.origin[p], r.stride[p]);
                let get = |yy: i32, xx: i32| plane_s.get(org + yy as usize * st + xx as usize).map_or(0, |v| v.to_i32());
                let out = &mut self.pred[..];
                recon::predict_scaled(out, &get, last_x, last_y, start_x as i32, start_y as i32, step_x, step_y, w, h, filter, max);
                // SAFETY: as above
                unsafe {
                    for rr in 0..h {
                        for c in 0..w {
                            *target.add(rr * tstride + c) = P::from_i32(out[rr * 64 + c]);
                        }
                    }
                }
            }
        }
        if compound {
            // SAFETY: `block` checked the frame's region; `tmp` holds 64 x 64
            unsafe { super::simd::average(dst, dstride, tmp.as_ptr(), 64, w, h) };
        }
        self.tmp = tmp;
    }
}

/// use_mv_hp( deltaMv ) (6.5.13).
fn use_mv_hp(mv: Mv) -> bool {
    ((mv.row as i32).abs() >> 3) < COMPANDED_MVREF_THRESH && ((mv.col as i32).abs() >> 3) < COMPANDED_MVREF_THRESH
}
