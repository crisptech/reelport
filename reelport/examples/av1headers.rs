//! AV1 frame headers as reelport's parser reads them, one line per frame header, for comparing with another
//! reader (tools/av1trace.py compares them with FFmpeg's trace_headers output):
//!
//!   av1headers INPUT [--frames N]
//!
//! INPUT is an MP4, Matroska or WebM file with an AV1 track. Each line is `tu=N` (the temporal unit) and then
//! name=value pairs named as the syntax elements of the AV1 specification. Frames before the first key frame
//! are not listed (reelport skips them). Exit code 0: done; 1: an error (printed).

use reelport::av1::{self, Job};
use reelport::demux::{Codec, Demuxer};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufWriter, Write};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("usage: av1headers INPUT [--frames N]");
        std::process::exit(1);
    }
    let frames = args.iter().position(|a| a == "--frames").and_then(|i| args.get(i + 1)).and_then(|v| v.parse().ok()).unwrap_or(u64::MAX);
    if let Err(e) = run(&args[1], frames) {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

fn run(path: &str, frames: u64) -> Result<(), String> {
    let mut f = File::open(path).map_err(|e| format!("can't open {path}: {e}"))?;
    let (mut dm, video) = Demuxer::open(&mut f)?;
    if !matches!(video.codec, Codec::Av1) {
        return Err(format!("{path}: not AV1 ({})", video.codec.name()));
    }
    let mut buf = Vec::new();
    let mut first = Vec::new();
    let mut pending = dm.next(&mut f, &mut first)?.map(|_| first);
    let seq = match if video.config.is_empty() { None } else { av1::parse_av1c(&video.config)? } {
        Some(s) => s,
        None => av1::sequence_header_in(pending.as_deref().unwrap_or(&[]))?.ok_or("no sequence header")?,
    };
    let mut st = av1::Av1 { seq: Some(seq.clone()), ..Default::default() };
    let mut out = BufWriter::new(std::io::stdout().lock());
    let mut tu = 0u64;
    while tu < frames {
        let data = match pending.take() {
            Some(d) => d,
            None => {
                buf.clear();
                if dm.next(&mut f, &mut buf)?.is_none() {
                    break;
                }
                std::mem::take(&mut buf)
            }
        };
        for job in st.temporal_unit(&data)? {
            let line = match job {
                Job::Decode(frame) => describe(st.seq.as_ref().unwrap_or(&seq), &frame),
                Job::Show { slot, .. } => format!("show_existing_frame=1 frame_to_show_map_idx={slot}"),
            };
            writeln!(out, "tu={tu} {line}").map_err(|e| e.to_string())?;
        }
        tu += 1;
    }
    Ok(())
}

fn describe(seq: &av1::SequenceHeader, frame: &av1::Frame) -> String {
    let h = &frame.header;
    let mut s = String::new();
    let mut put = |name: &str, v: i64| {
        let _ = write!(s, "{name}={v} ");
    };
    put("show_existing_frame", 0);
    put("frame_type", h.frame_type as i64);
    put("show_frame", h.show_frame as i64);
    put("showable_frame", h.showable_frame as i64);
    put("error_resilient_mode", h.error_resilient_mode as i64);
    put("disable_cdf_update", h.disable_cdf_update as i64);
    put("allow_screen_content_tools", h.allow_screen_content_tools as i64);
    put("force_integer_mv", h.force_integer_mv as i64);
    put("order_hint", h.order_hint as i64);
    put("primary_ref_frame", h.primary_ref_frame as i64);
    put("refresh_frame_flags", h.refresh_frame_flags as i64);
    if !h.frame_is_intra {
        for (i, r) in h.ref_frame_idx.iter().enumerate() {
            put(&format!("ref_frame_idx[{i}]"), *r as i64);
        }
    }
    put("allow_intrabc", h.allow_intrabc as i64);
    put("allow_high_precision_mv", h.allow_high_precision_mv as i64);
    put("interpolation_filter", h.interpolation_filter as i64);
    put("is_motion_mode_switchable", h.is_motion_mode_switchable as i64);
    put("use_ref_frame_mvs", h.use_ref_frame_mvs as i64);
    put("disable_frame_end_update_cdf", h.disable_frame_end_update_cdf as i64);
    put("tile_cols_log2", h.tile_cols_log2 as i64);
    put("tile_rows_log2", h.tile_rows_log2 as i64);
    put("context_update_tile_id", h.context_update_tile_id as i64);
    put("tile_size_bytes_minus1", h.tile_size_bytes as i64 - 1);
    put("base_q_idx", h.base_q_idx as i64);
    put("DeltaQYDc", h.delta_q_y_dc as i64);
    put("DeltaQUDc", h.delta_q_u_dc as i64);
    put("DeltaQUAc", h.delta_q_u_ac as i64);
    put("DeltaQVDc", h.delta_q_v_dc as i64);
    put("DeltaQVAc", h.delta_q_v_ac as i64);
    put("using_qmatrix", h.using_qmatrix as i64);
    if h.using_qmatrix {
        put("qm_y", h.qm_y as i64);
        put("qm_u", h.qm_u as i64);
        put("qm_v", h.qm_v as i64);
    }
    put("segmentation_enabled", h.segmentation_enabled as i64);
    if h.segmentation_enabled {
        put("segmentation_update_map", h.segmentation_update_map as i64);
        put("segmentation_temporal_update", h.segmentation_temporal_update as i64);
        for i in 0..av1::MAX_SEGMENTS {
            for j in 0..av1::SEG_LVL_MAX {
                put(&format!("feature_enabled[{i}][{j}]"), h.feature_enabled[i][j] as i64);
                if h.feature_enabled[i][j] {
                    put(&format!("feature_value[{i}][{j}]"), h.feature_data[i][j] as i64);
                }
            }
        }
    }
    put("delta_q_present", h.delta_q_present as i64);
    put("delta_q_res", h.delta_q_res as i64);
    put("delta_lf_present", h.delta_lf_present as i64);
    put("delta_lf_res", h.delta_lf_res as i64);
    put("delta_lf_multi", h.delta_lf_multi as i64);
    for (i, l) in h.loop_filter_level.iter().enumerate() {
        put(&format!("loop_filter_level[{i}]"), *l as i64);
    }
    put("loop_filter_sharpness", h.loop_filter_sharpness as i64);
    put("loop_filter_delta_enabled", h.loop_filter_delta_enabled as i64);
    for (i, d) in h.loop_filter_ref_deltas.iter().enumerate() {
        put(&format!("LoopFilterRefDeltas[{i}]"), *d as i64);
    }
    for (i, d) in h.loop_filter_mode_deltas.iter().enumerate() {
        put(&format!("LoopFilterModeDeltas[{i}]"), *d as i64);
    }
    put("cdef_damping_minus_3", h.cdef_damping_minus_3 as i64);
    put("cdef_bits", h.cdef_bits as i64);
    for i in 0..1usize << h.cdef_bits {
        put(&format!("cdef_y_pri_strength[{i}]"), h.cdef_y[i].0 as i64);
        put(&format!("cdef_y_sec_strength[{i}]"), h.cdef_y[i].1 as i64);
        put(&format!("cdef_uv_pri_strength[{i}]"), h.cdef_uv[i].0 as i64);
        put(&format!("cdef_uv_sec_strength[{i}]"), h.cdef_uv[i].1 as i64);
    }
    for i in 0..3 {
        put(&format!("FrameRestorationType[{i}]"), h.lr_type[i] as i64);
        if h.lr_type.iter().any(|&t| t != 0) {
            put(&format!("LoopRestorationSize[{i}]"), 1i64 << h.lr_unit_log2[i]);
        }
    }
    put("tx_mode", h.tx_mode as i64);
    put("reference_select", h.reference_select as i64);
    put("skip_mode_present", h.skip_mode_present as i64);
    put("allow_warped_motion", h.allow_warped_motion as i64);
    put("reduced_tx_set", h.reduced_tx_set as i64);
    if !h.frame_is_intra {
        for i in 1..8 {
            put(&format!("is_global[{i}]"), (h.gm_type[i] != av1::IDENTITY) as i64);
        }
    }
    if seq.film_grain_params_present && (h.show_frame || h.showable_frame) {
        let g = &h.film_grain;
        put("apply_grain", g.apply as i64);
        if g.apply {
            put("grain_seed", g.seed as i64);
            put("num_y_points", g.points_y.len() as i64);
            for (i, p) in g.points_y.iter().enumerate() {
                put(&format!("point_y_value[{i}]"), p.0 as i64);
                put(&format!("point_y_scaling[{i}]"), p.1 as i64);
            }
            put("chroma_scaling_from_luma", g.chroma_scaling_from_luma as i64);
            put("num_cb_points", g.points_cb.len() as i64);
            for (i, p) in g.points_cb.iter().enumerate() {
                put(&format!("point_cb_value[{i}]"), p.0 as i64);
                put(&format!("point_cb_scaling[{i}]"), p.1 as i64);
            }
            put("num_cr_points", g.points_cr.len() as i64);
            for (i, p) in g.points_cr.iter().enumerate() {
                put(&format!("point_cr_value[{i}]"), p.0 as i64);
                put(&format!("point_cr_scaling[{i}]"), p.1 as i64);
            }
            put("grain_scaling_minus_8", g.scaling_minus_8 as i64);
            put("ar_coeff_lag", g.ar_coeff_lag as i64);
            for (i, c) in g.ar_y.iter().enumerate() {
                put(&format!("ar_coeffs_y_plus_128[{i}]"), *c as i64);
            }
            for (i, c) in g.ar_cb.iter().enumerate() {
                put(&format!("ar_coeffs_cb_plus_128[{i}]"), *c as i64);
            }
            for (i, c) in g.ar_cr.iter().enumerate() {
                put(&format!("ar_coeffs_cr_plus_128[{i}]"), *c as i64);
            }
            put("ar_coeff_shift_minus_6", g.ar_coeff_shift_minus_6 as i64);
            put("grain_scale_shift", g.grain_scale_shift as i64);
            if !g.points_cb.is_empty() {
                put("cb_mult", g.cb_mult as i64);
                put("cb_luma_mult", g.cb_luma_mult as i64);
                put("cb_offset", g.cb_offset as i64);
            }
            if !g.points_cr.is_empty() {
                put("cr_mult", g.cr_mult as i64);
                put("cr_luma_mult", g.cr_luma_mult as i64);
                put("cr_offset", g.cr_offset as i64);
            }
            put("overlap_flag", g.overlap as i64);
            put("clip_to_restricted_range", g.clip_to_restricted_range as i64);
        }
    }
    put("FrameWidth", h.frame_width as i64);
    put("FrameHeight", h.frame_height as i64);
    put("UpscaledWidth", h.upscaled_width as i64);
    put("tiles", frame.tiles.len() as i64);
    put("tile_bytes", frame.tiles.iter().map(|t| t.size as i64).sum());
    s.trim_end().to_string()
}
