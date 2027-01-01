//! What the streams decoded used (a test aid, off unless `on` is called): frames of each kind and the coding tools
//! of their blocks, counted, so a stress set can show which parts of the decoder it reached.

use super::tile::Block;
use super::*;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

pub const NAMES: [&str; 48] = [
    "frame_key",
    "frame_inter",
    "frame_intra_only",
    "frame_switch",
    "show_existing",
    "hidden",
    "error_resilient",
    "sb128",
    "tiles_many",
    "superres",
    "scaled_reference",
    "lr_wiener",
    "lr_sgrproj",
    "lr_switchable",
    "cdef",
    "loop_filter",
    "film_grain",
    "lossless",
    "qmatrix",
    "segmentation",
    "delta_q",
    "delta_lf",
    "reduced_tx_set",
    "tx_select",
    "ref_frame_mvs",
    "global_motion",
    "ten_bit",
    "monochrome",
    "screen_content",
    "block_intrabc",
    "block_palette_y",
    "block_palette_uv",
    "block_filter_intra",
    "block_cfl",
    "block_angle_delta",
    "block_single_ref",
    "block_compound",
    "compound_distance",
    "compound_wedge",
    "compound_diffwtd",
    "interintra",
    "interintra_wedge",
    "obmc",
    "local_warp",
    "global_mv_block",
    "skip_mode",
    "dual_filter",
    "tx_64",
];

static ON: AtomicBool = AtomicBool::new(false);
static COUNTS: [AtomicU64; 48] = [const { AtomicU64::new(0) }; 48];

pub fn on(v: bool) {
    ON.store(v, Ordering::Relaxed);
}

/// The counts so far, by name.
pub fn counts() -> Vec<(&'static str, u64)> {
    NAMES.iter().zip(COUNTS.iter()).map(|(n, c)| (*n, c.load(Ordering::Relaxed))).collect()
}

#[inline]
pub fn enabled() -> bool {
    ON.load(Ordering::Relaxed)
}

#[inline]
pub fn add(name: &str) {
    if let Some(i) = NAMES.iter().position(|n| *n == name) {
        COUNTS[i].fetch_add(1, Ordering::Relaxed);
    }
}

/// One frame's header.
pub fn frame(seq: &SequenceHeader, h: &FrameHeader, scaled: bool) {
    if !enabled() {
        return;
    }
    let c = |b: bool, n: &str| {
        if b {
            add(n)
        }
    };
    c(h.frame_type == 0, "frame_key");
    c(h.frame_type == 1, "frame_inter");
    c(h.frame_type == 2, "frame_intra_only");
    c(h.frame_type == 3, "frame_switch");
    c(!h.show_frame, "hidden");
    c(h.error_resilient_mode, "error_resilient");
    c(seq.use_128x128_superblock, "sb128");
    c(h.tile_cols * h.tile_rows > 1, "tiles_many");
    c(h.use_superres && h.upscaled_width != h.frame_width, "superres");
    c(scaled, "scaled_reference");
    c(h.lr_type.contains(&RESTORE_WIENER), "lr_wiener");
    c(h.lr_type.contains(&RESTORE_SGRPROJ), "lr_sgrproj");
    c(h.lr_type.contains(&RESTORE_SWITCHABLE), "lr_switchable");
    c(seq.enable_cdef && !h.coded_lossless && !h.allow_intrabc && (h.cdef_bits > 0 || h.cdef_y[0] != (0, 0) || h.cdef_uv[0] != (0, 0)), "cdef");
    c(h.loop_filter_level[0] != 0 || h.loop_filter_level[1] != 0, "loop_filter");
    c(seq.film_grain_params_present && h.film_grain.apply, "film_grain");
    c(h.coded_lossless, "lossless");
    c(h.using_qmatrix, "qmatrix");
    c(h.segmentation_enabled, "segmentation");
    c(h.delta_q_present, "delta_q");
    c(h.delta_lf_present, "delta_lf");
    c(h.reduced_tx_set, "reduced_tx_set");
    c(h.tx_mode == 2, "tx_select");
    c(h.use_ref_frame_mvs, "ref_frame_mvs");
    c(h.gm_type[1..].iter().any(|&t| t != 0), "global_motion");
    c(seq.bit_depth > 8, "ten_bit");
    c(seq.mono_chrome, "monochrome");
    c(h.allow_screen_content_tools, "screen_content");
}

/// One block's mode info.
pub fn block(b: &Block, num_planes: usize) {
    if !enabled() {
        return;
    }
    let c = |v: bool, n: &str| {
        if v {
            add(n)
        }
    };
    c(b.use_intrabc, "block_intrabc");
    c(b.palette_size_y > 0, "block_palette_y");
    c(b.palette_size_uv > 0, "block_palette_uv");
    c(!b.is_inter && b.use_filter_intra, "block_filter_intra");
    c(!b.is_inter && num_planes > 1 && b.has_chroma && b.uv_mode == intra::UV_CFL_PRED, "block_cfl");
    c(!b.is_inter && (b.angle_delta_y != 0 || b.angle_delta_uv != 0), "block_angle_delta");
    if b.is_inter && !b.use_intrabc {
        let comp = b.ref_frame[1] > INTRA_FRAME;
        c(!comp, "block_single_ref");
        c(comp, "block_compound");
        c(comp && b.compound_type == COMPOUND_DISTANCE, "compound_distance");
        c(comp && b.compound_type == COMPOUND_WEDGE, "compound_wedge");
        c(comp && b.compound_type == COMPOUND_DIFFWTD, "compound_diffwtd");
        c(b.interintra, "interintra");
        c(b.interintra && b.wedge_interintra, "interintra_wedge");
        c(b.motion_mode == OBMC, "obmc");
        c(b.motion_mode == LOCALWARP, "local_warp");
        c(b.y_mode == GLOBALMV || b.y_mode == GLOBAL_GLOBALMV, "global_mv_block");
        c(b.skip_mode, "skip_mode");
        c(b.interp_filter[0] != b.interp_filter[1], "dual_filter");
    }
}
