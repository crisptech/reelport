//! HEVC (H.265) decoding on the processor, written from Rec. ITU-T H.265 (01/2026). It started from pixport's HEVC
//! decoder (Crisp Tech's own, for the intra pictures HEIF stores: CABAC, the coding quadtree, intra prediction, the
//! transforms, deblocking and SAO), and adds everything inter pictures need: P and B slices, reference picture lists
//! with list modification, merge and AMVP motion vector prediction with temporal candidates, the 8-tap luma and 4-tap
//! chroma interpolation, default and explicit weighted prediction, and deblocking strengths from motion. The
//! parameter sets, the slice header up to slice_temporal_mvp_enabled_flag and the decoded picture buffer (picture
//! order count, reference picture set marking, output order with bumping, RASL skipping) are `crate::hevc`'s, the
//! parser the graphics card path uses; `slice` reads the rest of the slice header.
//!
//! Main, Main 10 and Main Still Picture streams are decoded (4:2:0 and monochrome, 8 to 10 bits). Refused by name,
//! for FFmpeg to play: 4:2:2 and 4:4:4, more than 10 bits, the range extension and screen content tools, more than one
//! layer, separate colour planes and field pictures (field_seq_flag). Damaged streams never panic: every read is
//! bounded, a picture larger than 8192 x 4352 samples (or 16888 on a side, or with a buffer of pictures larger than
//! the memory cap) is refused before anything is allocated for it, and a picture that breaks off is kept with its
//! missing part taken from a reference picture (counted as damaged).
//!
//! Threads: the rows of a wavefront picture and the tiles of a tiled one are decoded on several threads; otherwise one
//! thread parses while another reconstructs. Deblocking and SAO run in bands of rows on all threads. Vector code,
//! picked at run time: `simd` has SSE2 and AVX2 interpolation filters and AVX2 builds of weighted prediction and
//! SAO's edge offsets, each tested against its plain Rust reference; the inverse transforms have an AVX2 build too.

// indices here name the standard's blocks, lists, rows and columns; iterators would hide them
#![allow(clippy::needless_range_loop, clippy::too_many_arguments)]

pub mod bits;
pub mod cabac;
pub mod ctu;
pub mod ctxinit;
pub mod decoder;
pub mod filter;
pub mod inter;
pub mod intra;
pub mod mv;
pub mod picture;
pub mod pipe;
pub mod sei;
pub mod simd;
pub mod slice;
pub mod tables;
pub mod transform;

use std::sync::atomic::{AtomicBool, Ordering};

pub type Result<T> = std::result::Result<T, String>;

pub fn bad(msg: &str) -> String {
    format!("damaged stream: {msg}")
}

/// Whether reelport decodes HEVC the graphics card can't decode itself when nothing says otherwise (the M12 rule: our
/// decoder is used only where it measures at least as fast as VLC's). Off: FFmpeg decodes it when FFmpeg is set, and
/// reelport's decoder only when it isn't (the last resort).
pub const ON_BY_DEFAULT: bool = false;

/// Why an HEVC track the graphics card can't decode goes to FFmpeg while reelport's decoder is off.
pub const OFF: &str = "HEVC is decoded by FFmpeg (reelport's own HEVC decoder is turned off)";

/// Why an HEVC track goes to FFmpeg with the test switch REELPORT_TEST_HEVC=ffmpeg.
pub const FFMPEG_ONLY: &str = "HEVC is decoded by FFmpeg (test switch REELPORT_TEST_HEVC=ffmpeg)";

/// Who decodes HEVC, as the test switch REELPORT_TEST_HEVC asks: "own" (reelport's decoder, never the graphics card),
/// "gpu" (the graphics card, else FFmpeg) or "ffmpeg" (FFmpeg); None: the graphics card, then reelport's decoder when
/// ON_BY_DEFAULT, then FFmpeg when it is set, then reelport's decoder (the last resort).
pub fn forced() -> Option<&'static str> {
    match std::env::var("REELPORT_TEST_HEVC").as_deref() {
        Ok("own") => Some("own"),
        Ok("gpu") => Some("gpu"),
        Ok("ffmpeg") => Some("ffmpeg"),
        _ => None,
    }
}

/// Whether reelport's own decoder takes HEVC the graphics card doesn't (or, with REELPORT_TEST_HEVC=own, all HEVC).
pub fn enabled() -> bool {
    match forced() {
        Some("own") => true,
        Some(_) => false,
        None => ON_BY_DEFAULT,
    }
}

/// Test switch REELPORT_TEST_HEVC_NO_CARD=1: the graphics card's HEVC decoder is taken as missing.
pub fn card_left_out() -> bool {
    std::env::var("REELPORT_TEST_HEVC_NO_CARD").as_deref() == Ok("1")
}

static NO_DEBLOCK: AtomicBool = AtomicBool::new(false);
static NO_SAO: AtomicBool = AtomicBool::new(false);

/// Test switches (controls for the exactness checks): deblocking and SAO left out.
pub fn test_leave_out(deblock: bool, sao: bool) {
    NO_DEBLOCK.store(deblock, Ordering::Relaxed);
    NO_SAO.store(sao, Ordering::Relaxed);
}

pub(crate) fn deblock_left_out() -> bool {
    NO_DEBLOCK.load(Ordering::Relaxed)
}

pub(crate) fn sao_left_out() -> bool {
    NO_SAO.load(Ordering::Relaxed)
}

/// The largest picture decoded (level 6.2's 8192 x 4352 in samples, and 16888 on a side, as the level allows).
pub const MAX_AREA: usize = 8192 * 4352;
pub const MAX_SIDE: usize = 16888;
/// The most sample memory the decoded picture buffer may take (all pictures it holds and the one being decoded):
/// seven of the largest pictures, as level 6.2 allows at its largest size.
pub const MAX_DPB_BYTES: usize = 7 * MAX_AREA * 3;

/// Refuses, by name, what this decoder does not do (for FFmpeg to play), and pictures too large to decode.
pub fn check_sps(sps: &crate::hevc::Sps) -> Result<()> {
    let what = if sps.chroma_format_idc == 2 {
        Some("4:2:2")
    } else if sps.chroma_format_idc == 3 {
        Some("4:4:4")
    } else if sps.separate_colour_plane {
        Some("separate colour planes")
    } else if sps.bit_depth_luma > 10 || sps.bit_depth_chroma > 10 {
        Some("more than 10 bits")
    } else if sps.range_tools {
        Some("the range extension tools")
    } else if sps.scc {
        Some("the screen content coding tools")
    } else if sps.field_seq {
        Some("field pictures")
    } else {
        None
    };
    if let Some(w) = what {
        return Err(format!("HEVC with {w} is not decoded by reelport (FFmpeg plays it)"));
    }
    if let Some(e) = &sps.tail_error {
        return Err(format!("HEVC whose sequence parameter set can't be read to its end is not decoded by reelport ({e})"));
    }
    let (w, h) = (sps.width as usize, sps.height as usize);
    if w == 0 || h == 0 || w > MAX_SIDE || h > MAX_SIDE || w * h > MAX_AREA {
        return Err(format!("an HEVC picture of {w} x {h} is larger than reelport decodes (8192 x 4352 samples)"));
    }
    let ctb = 1usize << sps.ctb_log2();
    let padded = w.div_ceil(ctb) * ctb * h.div_ceil(ctb) * ctb;
    if padded * 3 * (sps.dpb_frames() as usize + 1) > MAX_DPB_BYTES {
        return Err(format!("an HEVC stream of {w} x {h} with {} pictures buffered needs more memory than reelport gives it", sps.dpb_frames()));
    }
    Ok(())
}

/// Refuses the picture parameter set tools this decoder does not do.
pub fn check_pps(pps: &crate::hevc::Pps) -> Result<()> {
    if pps.range_tools {
        return Err("HEVC with the range extension tools is not decoded by reelport (FFmpeg plays it)".into());
    }
    if pps.scc {
        return Err("HEVC with the screen content coding tools is not decoded by reelport (FFmpeg plays it)".into());
    }
    if let Some(e) = &pps.tail_error {
        return Err(format!("HEVC whose picture parameter set can't be read to its end is not decoded by reelport ({e})"));
    }
    Ok(())
}

/// Runs `job(i)` for i in 0..n on up to `threads` threads (this one and threads - 1 started for the call).
pub fn par_for(threads: usize, n: usize, job: &(dyn Fn(usize) + Sync)) {
    super::av1::par_for(threads, n, job)
}
