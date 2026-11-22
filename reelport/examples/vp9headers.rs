//! VP9 uncompressed headers as reelport's parser reads them, one line per frame, for comparing with another
//! reader (tools/vp9trace.py compares them with FFmpeg's trace_headers output):
//!
//!   vp9headers INPUT [--frames N]
//!
//! INPUT is an MP4, Matroska or WebM file with a VP9 track; N counts samples (packets). Each line is `pk=N`
//! (the sample) and then name=value pairs named as the syntax elements of the VP9 specification (derived
//! values with the specification's variable names). Frames before the first key frame are not listed (reelport
//! skips them). Exit code 0: done; 1: an error (printed).

use reelport::demux::{Codec, Demuxer};
use reelport::vp9::{self, Job};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{BufWriter, Write};

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("usage: vp9headers INPUT [--frames N]");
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
    if !matches!(video.codec, Codec::Vp9) {
        return Err(format!("{path}: not VP9 ({})", video.codec.name()));
    }
    let mut st = vp9::Vp9::default();
    let mut out = BufWriter::new(std::io::stdout().lock());
    let mut buf = Vec::new();
    let mut pk = 0u64;
    while pk < frames {
        buf.clear();
        if dm.next(&mut f, &mut buf)?.is_none() {
            break;
        }
        for job in st.sample(&buf)? {
            let line = match job {
                Job::Decode(frame) => describe(&frame.header),
                Job::Show { slot } => format!("show_existing_frame=1 frame_to_show_map_idx={slot}"),
            };
            writeln!(out, "pk={pk} {line}").map_err(|e| e.to_string())?;
        }
        pk += 1;
    }
    Ok(())
}

fn describe(h: &vp9::FrameHeader) -> String {
    let mut s = String::new();
    let mut put = |name: &str, v: i64| {
        let _ = write!(s, "{name}={v} ");
    };
    put("profile_low_bit", (h.profile & 1) as i64);
    put("profile_high_bit", (h.profile >> 1) as i64);
    put("show_existing_frame", 0);
    put("frame_type", h.frame_type as i64);
    put("show_frame", h.show_frame as i64);
    put("error_resilient_mode", h.error_resilient_mode as i64);
    put("intra_only", h.intra_only as i64);
    put("reset_frame_context", h.reset_frame_context as i64);
    put("BitDepth", h.bit_depth as i64);
    put("color_space", h.color_space as i64);
    put("color_range", h.color_range as i64);
    put("refresh_frame_flags", h.refresh_frame_flags as i64);
    put("FrameWidth", h.width as i64);
    put("FrameHeight", h.height as i64);
    put("render_width", h.render_width as i64);
    put("render_height", h.render_height as i64);
    if h.frame_type != vp9::KEY_FRAME && !h.intra_only {
        for i in 0..vp9::REFS_PER_FRAME {
            put(&format!("ref_frame_idx[{i}]"), h.ref_frame_idx[i] as i64);
            put(&format!("ref_frame_sign_bias[{}]", i + 1), h.ref_frame_sign_bias[i + 1] as i64);
        }
        let found = h.found_ref.map_or(vp9::REFS_PER_FRAME, |i| i as usize + 1);
        for i in 0..found.min(vp9::REFS_PER_FRAME) {
            put(&format!("found_ref[{i}]"), (h.found_ref == Some(i as u8)) as i64);
        }
        put("allow_high_precision_mv", h.allow_high_precision_mv as i64);
        put("interpolation_filter", h.interpolation_filter as i64);
    }
    put("refresh_frame_context", h.refresh_frame_context as i64);
    put("frame_parallel_decoding_mode", h.frame_parallel_decoding_mode as i64);
    put("frame_context_idx", h.frame_context_idx as i64);
    put("loop_filter_level", h.loop_filter_level as i64);
    put("loop_filter_sharpness", h.loop_filter_sharpness as i64);
    put("loop_filter_delta_enabled", h.loop_filter_delta_enabled as i64);
    put("loop_filter_delta_update", h.loop_filter_delta_update as i64);
    for i in 0..4 {
        put(&format!("update_ref_delta[{i}]"), h.update_ref_delta[i] as i64);
        put(&format!("loop_filter_ref_deltas[{i}]"), h.carried.ref_deltas[i] as i64);
    }
    for i in 0..2 {
        put(&format!("update_mode_delta[{i}]"), h.update_mode_delta[i] as i64);
        put(&format!("loop_filter_mode_deltas[{i}]"), h.carried.mode_deltas[i] as i64);
    }
    put("base_q_idx", h.base_q_idx as i64);
    put("delta_q_y_dc", h.delta_q_y_dc as i64);
    put("delta_q_uv_dc", h.delta_q_uv_dc as i64);
    put("delta_q_uv_ac", h.delta_q_uv_ac as i64);
    put("segmentation_enabled", h.segmentation_enabled as i64);
    if h.segmentation_enabled {
        put("segmentation_update_map", h.segmentation_update_map as i64);
        if h.segmentation_update_map {
            for i in 0..7 {
                put(&format!("segmentation_tree_probs[{i}]"), h.carried.tree_probs[i] as i64);
            }
            put("segmentation_temporal_update", h.segmentation_temporal_update as i64);
            for i in 0..3 {
                put(&format!("segmentation_pred_prob[{i}]"), h.carried.pred_probs[i] as i64);
            }
        }
        put("segmentation_update_data", h.segmentation_update_data as i64);
        if h.segmentation_update_data {
            put("segmentation_abs_or_delta_update", h.carried.abs_or_delta_update as i64);
        }
        for i in 0..vp9::MAX_SEGMENTS {
            for j in 0..vp9::SEG_LVL_MAX {
                put(&format!("FeatureEnabled[{i}][{j}]"), h.carried.feature_enabled[i][j] as i64);
                put(&format!("FeatureData[{i}][{j}]"), h.carried.feature_data[i][j] as i64);
            }
        }
    }
    put("tile_cols_log2", h.tile_cols_log2 as i64);
    put("tile_rows_log2", h.tile_rows_log2 as i64);
    put("header_size_in_bytes", h.header_size_in_bytes as i64);
    put("UncompressedHeaderSize", h.uncompressed_header_size as i64);
    put("UsePrevFrameMvs", h.use_prev_frame_mvs as i64);
    s.trim_end().to_string()
}
