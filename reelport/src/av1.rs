//! AV1 (AOMedia "AV1 Bitstream & Decoding Process Specification") syntax for an accelerator that decodes the
//! pixels: open bitstream units (5.3), the sequence header (5.5), the uncompressed frame header (5.9) with the
//! reference state it reads (RefValid, RefOrderHint, frame sizes, saved global motion parameters, loop filter
//! deltas, segmentation features and film grain parameters: the parts of the reference frame update and
//! loading processes 7.20 and 7.21 that headers depend on), the set frame refs process (7.8), and tile group
//! headers (5.11.1) to find each tile's data. Also the AV1CodecConfigurationRecord of MP4 (av1C) and Matroska
//! (CodecPrivate), read as those files carry it: 4 octets, then OBUs.
//!
//! Main profile only (seq_profile 0: 4:2:0 or monochrome, 8 or 10 bits) is what the accelerator is asked for;
//! the other profiles, spatial layers and tile list OBUs are refused by name. Portable: no Windows types; bad
//! input gives an error, never a panic.

use crate::h264::Bits;

pub type Result<T> = std::result::Result<T, String>;

pub const OBU_SEQUENCE_HEADER: u8 = 1;
pub const OBU_TEMPORAL_DELIMITER: u8 = 2;
pub const OBU_FRAME_HEADER: u8 = 3;
pub const OBU_TILE_GROUP: u8 = 4;
pub const OBU_FRAME: u8 = 6;
pub const OBU_REDUNDANT_FRAME_HEADER: u8 = 7;
pub const OBU_TILE_LIST: u8 = 8;

pub const KEY_FRAME: u8 = 0;
pub const INTER_FRAME: u8 = 1;
pub const INTRA_ONLY_FRAME: u8 = 2;
pub const SWITCH_FRAME: u8 = 3;

pub const NUM_REF_FRAMES: usize = 8;
pub const REFS_PER_FRAME: usize = 7;
const TOTAL_REFS_PER_FRAME: usize = 8;
pub const PRIMARY_REF_NONE: u8 = 7;
const SUPERRES_NUM: u32 = 8;
const SUPERRES_DENOM_MIN: u32 = 9;
const SUPERRES_DENOM_BITS: u32 = 3;
const MAX_TILE_WIDTH: u32 = 4096;
const MAX_TILE_AREA: u32 = 4096 * 2304;
const MAX_TILE_ROWS: u32 = 64;
const MAX_TILE_COLS: u32 = 64;
pub const MAX_SEGMENTS: usize = 8;
pub const SEG_LVL_MAX: usize = 8;
const MAX_LOOP_FILTER: i32 = 63;
const RESTORATION_TILESIZE_MAX: u32 = 256;
const WARPEDMODEL_PREC_BITS: u32 = 16;
const GM_ABS_ALPHA_BITS: u32 = 12;
const GM_ALPHA_PREC_BITS: u32 = 15;
const GM_ABS_TRANS_ONLY_BITS: u32 = 9;
const GM_TRANS_ONLY_PREC_BITS: u32 = 3;
const GM_ABS_TRANS_BITS: u32 = 12;
const GM_TRANS_PREC_BITS: u32 = 6;
const WARP_PARAM_REDUCE_BITS: u32 = 6;
const DIV_LUT_BITS: u32 = 8;
const DIV_LUT_PREC_BITS: u32 = 14;
const SELECT_SCREEN_CONTENT_TOOLS: u32 = 2;
const SELECT_INTEGER_MV: u32 = 2;
// global motion types and the reference frame names (LAST_FRAME = 1 .. ALTREF_FRAME = 7)
pub const IDENTITY: u8 = 0;
pub const TRANSLATION: u8 = 1;
pub const ROTZOOM: u8 = 2;
pub const AFFINE: u8 = 3;
const LAST_FRAME: usize = 1;
const LAST2_FRAME: usize = 2;
const LAST3_FRAME: usize = 3;
const GOLDEN_FRAME: usize = 4;
const BWDREF_FRAME: usize = 5;
const ALTREF2_FRAME: usize = 6;
const ALTREF_FRAME: usize = 7;
// segmentation feature tables (5.9.14)
const SEG_FEATURE_BITS: [u32; SEG_LVL_MAX] = [8, 6, 6, 6, 6, 3, 0, 0];
const SEG_FEATURE_SIGNED: [bool; SEG_LVL_MAX] = [true, true, true, true, true, false, false, false];
const SEG_FEATURE_MAX: [i32; SEG_LVL_MAX] = [255, MAX_LOOP_FILTER, MAX_LOOP_FILTER, MAX_LOOP_FILTER, MAX_LOOP_FILTER, 7, 0, 0];
// Remap_Lr_Type: RESTORE_NONE, RESTORE_SWITCHABLE, RESTORE_WIENER, RESTORE_SGRPROJ (0, 3, 1, 2)
const REMAP_LR_TYPE: [u8; 4] = [0, 3, 1, 2];
/// Div_Lut of the resolve divisor process (7.11.3.7).
const DIV_LUT: [i32; 257] = [
    16384, 16320, 16257, 16194, 16132, 16070, 16009, 15948, 15888, 15828, 15768, 15709, 15650, 15592, 15534, 15477,
    15420, 15364, 15308, 15252, 15197, 15142, 15087, 15033, 14980, 14926, 14873, 14821, 14769, 14717, 14665, 14614,
    14564, 14513, 14463, 14413, 14364, 14315, 14266, 14218, 14170, 14122, 14075, 14028, 13981, 13935, 13888, 13843,
    13797, 13752, 13707, 13662, 13618, 13574, 13530, 13487, 13443, 13400, 13358, 13315, 13273, 13231, 13190, 13148,
    13107, 13066, 13026, 12985, 12945, 12906, 12866, 12827, 12788, 12749, 12710, 12672, 12633, 12596, 12558, 12520,
    12483, 12446, 12409, 12373, 12336, 12300, 12264, 12228, 12193, 12157, 12122, 12087, 12053, 12018, 11984, 11950,
    11916, 11882, 11848, 11815, 11782, 11749, 11716, 11683, 11651, 11619, 11586, 11555, 11523, 11491, 11460, 11429,
    11398, 11367, 11336, 11305, 11275, 11245, 11215, 11185, 11155, 11125, 11096, 11067, 11038, 11009, 10980, 10951,
    10923, 10894, 10866, 10838, 10810, 10782, 10755, 10727, 10700, 10673, 10645, 10618, 10592, 10565, 10538, 10512,
    10486, 10460, 10434, 10408, 10382, 10356, 10331, 10305, 10280, 10255, 10230, 10205, 10180, 10156, 10131, 10107,
    10082, 10058, 10034, 10010, 9986, 9963, 9939, 9916, 9892, 9869, 9846, 9823, 9800, 9777, 9754, 9732, 9709, 9687,
    9664, 9642, 9620, 9598, 9576, 9554, 9533, 9511, 9489, 9468, 9447, 9425, 9404, 9383, 9362, 9341, 9321, 9300, 9279,
    9259, 9239, 9218, 9198, 9178, 9158, 9138, 9118, 9098, 9079, 9059, 9039, 9020, 9001, 8981, 8962, 8943, 8924, 8905,
    8886, 8867, 8849, 8830, 8812, 8793, 8775, 8756, 8738, 8720, 8702, 8684, 8666, 8648, 8630, 8613, 8595, 8577, 8560,
    8542, 8525, 8508, 8490, 8473, 8456, 8439, 8422, 8405, 8389, 8372, 8355, 8339, 8322, 8306, 8289, 8273, 8257, 8240,
    8224, 8208, 8192,
];

/// The descriptors of section 4.10 over a byte slice.
struct R<'a> {
    b: Bits<'a>,
}

impl<'a> R<'a> {
    fn new(d: &'a [u8]) -> Self {
        R { b: Bits::new(d) }
    }
    fn f(&mut self, n: u32) -> Result<u32> {
        self.b.u(n)
    }
    fn flag(&mut self) -> Result<bool> {
        Ok(self.f(1)? == 1)
    }
    fn su(&mut self, n: u32) -> Result<i32> {
        let v = self.f(n)? as i64;
        let sign = 1i64 << (n - 1);
        Ok(if v & sign != 0 { v - 2 * sign } else { v } as i32)
    }
    fn ns(&mut self, n: u32) -> Result<u32> {
        if n <= 1 {
            return Ok(0);
        }
        let w = 32 - n.leading_zeros(); // FloorLog2(n) + 1
        let m = (1u32 << w) - n;
        let v = self.f(w - 1)?;
        if v < m {
            return Ok(v);
        }
        let extra = self.f(1)?;
        Ok((v << 1) - m + extra)
    }
    fn uvlc(&mut self) -> Result<u32> {
        let mut zeros = 0u32;
        while !self.flag()? {
            zeros += 1;
        }
        if zeros >= 32 {
            return Ok(u32::MAX);
        }
        Ok((self.f(zeros)? as u64 + (1u64 << zeros) - 1) as u32)
    }
    fn pos(&self) -> usize {
        self.b.pos()
    }
}

/// leb128() at the start of `d`: (value, octets).
pub fn leb128(d: &[u8]) -> Result<(u64, usize)> {
    let mut v = 0u64;
    for i in 0..8 {
        let b = *d.get(i).ok_or("damaged stream: an OBU size is cut off")?;
        v |= ((b & 0x7f) as u64) << (i * 7);
        if b & 0x80 == 0 {
            return Ok((v, i + 1));
        }
    }
    Err("damaged stream: an OBU size longer than 8 octets".into())
}

/// One OBU: its type, temporal and spatial layer, and payload.
#[derive(Clone, Copy, Debug)]
pub struct Obu<'a> {
    pub kind: u8,
    pub temporal_id: u8,
    pub spatial_id: u8,
    pub extension: bool,
    pub payload: &'a [u8],
    /// Offset of the payload in the buffer the OBUs were split from.
    pub at: usize,
}

/// Splits a buffer of OBUs (each with its size field, as MP4, Matroska and the av1C record carry them; an OBU
/// without one runs to the end of the buffer).
pub fn obus(d: &[u8]) -> Result<Vec<Obu<'_>>> {
    let mut out = Vec::new();
    let mut p = 0;
    while p < d.len() {
        let h = d[p];
        if h & 0x80 != 0 {
            return Err("damaged stream: obu_forbidden_bit set".into());
        }
        let kind = (h >> 3) & 15;
        let extension = h & 4 != 0;
        let has_size = h & 2 != 0;
        let mut q = p + 1;
        let (mut tid, mut sid) = (0, 0);
        if extension {
            let e = *d.get(q).ok_or("damaged stream: an OBU extension header is cut off")?;
            tid = e >> 5;
            sid = (e >> 3) & 3;
            q += 1;
        }
        let size = if has_size {
            let (v, n) = leb128(d.get(q..).unwrap_or(&[]))?;
            q += n;
            usize::try_from(v).map_err(|_| "damaged stream: an OBU size is too large")?
        } else {
            d.len().saturating_sub(q)
        };
        let payload = d.get(q..q.saturating_add(size)).ok_or("damaged stream: an OBU is longer than its sample")?;
        out.push(Obu { kind, temporal_id: tid, spatial_id: sid, extension, payload, at: q });
        p = q + size;
    }
    Ok(out)
}

// ---- the sequence header (5.5) ------------------------------------------------------------------------------------
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SequenceHeader {
    pub profile: u8,
    pub still_picture: bool,
    pub reduced_still_picture_header: bool,
    pub operating_point_idc: u32,
    pub decoder_model_info_present: bool,
    pub equal_picture_interval: bool,
    pub buffer_removal_time_length: u32,
    pub frame_presentation_time_length: u32,
    /// decoder_model_present_for_this_op and operating_point_idc of each operating point.
    pub op_decoder_model: Vec<(bool, u32)>,
    pub frame_width_bits: u32,
    pub frame_height_bits: u32,
    pub max_width: u32,
    pub max_height: u32,
    pub frame_id_numbers_present: bool,
    pub delta_frame_id_length_minus_2: u32,
    pub additional_frame_id_length_minus_1: u32,
    pub use_128x128_superblock: bool,
    pub enable_filter_intra: bool,
    pub enable_intra_edge_filter: bool,
    pub enable_interintra_compound: bool,
    pub enable_masked_compound: bool,
    pub enable_warped_motion: bool,
    pub enable_dual_filter: bool,
    pub enable_order_hint: bool,
    pub enable_jnt_comp: bool,
    pub enable_ref_frame_mvs: bool,
    pub seq_force_screen_content_tools: u32,
    pub seq_force_integer_mv: u32,
    pub order_hint_bits: u32,
    pub enable_superres: bool,
    pub enable_cdef: bool,
    pub enable_restoration: bool,
    pub bit_depth: u32,
    pub mono_chrome: bool,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    pub color_primaries: u8,
    pub transfer_characteristics: u8,
    pub matrix_coefficients: u8,
    pub color_range: bool,
    /// chroma_sample_position is CSP_COLOCATED: colour samples lie on the upper left pixel, not between two rows.
    pub colocated: bool,
    pub separate_uv_delta_q: bool,
    pub film_grain_params_present: bool,
}

impl SequenceHeader {
    pub fn num_planes(&self) -> usize {
        if self.mono_chrome {
            1
        } else {
            3
        }
    }
}

pub fn parse_sequence_header(d: &[u8]) -> Result<SequenceHeader> {
    let mut r = R::new(d);
    let mut s = SequenceHeader { profile: r.f(3)? as u8, still_picture: r.flag()?, reduced_still_picture_header: r.flag()?, ..Default::default() };
    if s.reduced_still_picture_header {
        r.f(5)?; // seq_level_idx[ 0 ]
        s.op_decoder_model.push((false, 0));
    } else {
        let mut buffer_delay_length = 0;
        if r.flag()? {
            // timing_info( )
            r.f(32)?;
            r.f(32)?;
            s.equal_picture_interval = r.flag()?;
            if s.equal_picture_interval {
                r.uvlc()?;
            }
            s.decoder_model_info_present = r.flag()?;
            if s.decoder_model_info_present {
                // decoder_model_info( )
                buffer_delay_length = r.f(5)? + 1;
                r.f(32)?;
                s.buffer_removal_time_length = r.f(5)? + 1;
                s.frame_presentation_time_length = r.f(5)? + 1;
            }
        }
        let initial_display_delay_present = r.flag()?;
        let count = r.f(5)? as usize + 1;
        for _ in 0..count {
            let idc = r.f(12)?;
            if r.f(5)? > 7 {
                r.f(1)?; // seq_tier
            }
            let mut present = false;
            if s.decoder_model_info_present {
                present = r.flag()?;
                if present {
                    // operating_parameters_info( )
                    r.f(buffer_delay_length)?;
                    r.f(buffer_delay_length)?;
                    r.f(1)?;
                }
            }
            if initial_display_delay_present && r.flag()? {
                r.f(4)?;
            }
            s.op_decoder_model.push((present, idc));
        }
    }
    // choose_operating_point( ): 0, the first (the whole stream)
    s.operating_point_idc = s.op_decoder_model.first().map_or(0, |o| o.1);
    s.frame_width_bits = r.f(4)? + 1;
    s.frame_height_bits = r.f(4)? + 1;
    s.max_width = r.f(s.frame_width_bits)? + 1;
    s.max_height = r.f(s.frame_height_bits)? + 1;
    s.frame_id_numbers_present = !s.reduced_still_picture_header && r.flag()?;
    if s.frame_id_numbers_present {
        s.delta_frame_id_length_minus_2 = r.f(4)?;
        s.additional_frame_id_length_minus_1 = r.f(3)?;
    }
    s.use_128x128_superblock = r.flag()?;
    s.enable_filter_intra = r.flag()?;
    s.enable_intra_edge_filter = r.flag()?;
    if s.reduced_still_picture_header {
        s.seq_force_screen_content_tools = SELECT_SCREEN_CONTENT_TOOLS;
        s.seq_force_integer_mv = SELECT_INTEGER_MV;
    } else {
        s.enable_interintra_compound = r.flag()?;
        s.enable_masked_compound = r.flag()?;
        s.enable_warped_motion = r.flag()?;
        s.enable_dual_filter = r.flag()?;
        s.enable_order_hint = r.flag()?;
        if s.enable_order_hint {
            s.enable_jnt_comp = r.flag()?;
            s.enable_ref_frame_mvs = r.flag()?;
        }
        s.seq_force_screen_content_tools = if r.flag()? { SELECT_SCREEN_CONTENT_TOOLS } else { r.f(1)? };
        s.seq_force_integer_mv = if s.seq_force_screen_content_tools > 0 {
            if r.flag()? {
                SELECT_INTEGER_MV
            } else {
                r.f(1)?
            }
        } else {
            SELECT_INTEGER_MV
        };
        if s.enable_order_hint {
            s.order_hint_bits = r.f(3)? + 1;
        }
    }
    s.enable_superres = r.flag()?;
    s.enable_cdef = r.flag()?;
    s.enable_restoration = r.flag()?;
    // color_config( )
    let high_bitdepth = r.flag()?;
    s.bit_depth = if s.profile == 2 && high_bitdepth {
        if r.flag()? {
            12
        } else {
            10
        }
    } else if high_bitdepth {
        10
    } else {
        8
    };
    s.mono_chrome = s.profile != 1 && r.flag()?;
    let (mut primaries, mut transfer, mut matrix) = (2u32, 2u32, 2u32);
    if r.flag()? {
        primaries = r.f(8)?;
        transfer = r.f(8)?;
        matrix = r.f(8)?;
    }
    (s.color_primaries, s.transfer_characteristics, s.matrix_coefficients) = (primaries as u8, transfer as u8, matrix as u8);
    if s.mono_chrome {
        s.color_range = r.flag()?;
        s.subsampling_x = true;
        s.subsampling_y = true;
    } else if primaries == 1 && transfer == 13 && matrix == 0 {
        // CP_BT_709, TC_SRGB, MC_IDENTITY: 4:4:4, full range
        s.color_range = true;
    } else {
        s.color_range = r.flag()?;
        match s.profile {
            0 => {
                s.subsampling_x = true;
                s.subsampling_y = true;
            }
            1 => {}
            _ => {
                if s.bit_depth == 12 {
                    s.subsampling_x = r.flag()?;
                    s.subsampling_y = s.subsampling_x && r.flag()?;
                } else {
                    s.subsampling_x = true;
                }
            }
        }
        if s.subsampling_x && s.subsampling_y {
            s.colocated = r.f(2)? == 2;
        }
    }
    if !s.mono_chrome {
        s.separate_uv_delta_q = r.flag()?;
    }
    s.film_grain_params_present = r.flag()?;
    Ok(s)
}

/// Refuses what the accelerator is not asked for: profile 0 (main: 4:2:0 or monochrome at 8 or 10 bits) only,
/// and no spatial layers (temporal layers are all decoded: operating point 0).
pub fn check_supported(s: &SequenceHeader) -> Result<()> {
    check_main(s)?;
    if s.mono_chrome {
        return Err("monochrome AV1 is not supported".into());
    }
    Ok(())
}

/// Profile 0 without spatial layers (what reelport's own decoder takes, monochrome included).
pub fn check_main(s: &SequenceHeader) -> Result<()> {
    if s.profile != 0 {
        return Err(format!("AV1 profile {} is not supported (main profile 0: 4:2:0 at 8 or 10 bits)", s.profile));
    }
    if (s.operating_point_idc >> 8) & !1 != 0 {
        return Err("AV1 with spatial layers is not supported".into());
    }
    Ok(())
}

/// av1C (MP4) or Matroska's CodecPrivate for V_AV1: 4 octets, then the configuration OBUs (a sequence header,
/// which may be missing: then it is in the first sample).
pub fn parse_av1c(d: &[u8]) -> Result<Option<SequenceHeader>> {
    if d.len() < 4 || d[0] & 0x80 == 0 {
        return Err("damaged file: the AV1 configuration record is too short or has no marker".into());
    }
    for o in obus(&d[4..])? {
        if o.kind == OBU_SEQUENCE_HEADER {
            return Ok(Some(parse_sequence_header(o.payload)?));
        }
    }
    Ok(None)
}

/// The first sequence header among a sample's OBUs.
pub fn sequence_header_in(sample: &[u8]) -> Result<Option<SequenceHeader>> {
    for o in obus(sample)? {
        if o.kind == OBU_SEQUENCE_HEADER {
            return Ok(Some(parse_sequence_header(o.payload)?));
        }
    }
    Ok(None)
}

// ---- film grain (5.9.30) ---------------------------------------------------------------------------------------------
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FilmGrain {
    pub apply: bool,
    pub seed: u16,
    pub update: bool,
    pub points_y: Vec<(u8, u8)>,
    pub chroma_scaling_from_luma: bool,
    pub points_cb: Vec<(u8, u8)>,
    pub points_cr: Vec<(u8, u8)>,
    pub scaling_minus_8: u8,
    pub ar_coeff_lag: u8,
    pub ar_y: Vec<u8>,
    pub ar_cb: Vec<u8>,
    pub ar_cr: Vec<u8>,
    pub ar_coeff_shift_minus_6: u8,
    pub grain_scale_shift: u8,
    pub cb_mult: u8,
    pub cb_luma_mult: u8,
    pub cb_offset: u16,
    pub cr_mult: u8,
    pub cr_luma_mult: u8,
    pub cr_offset: u16,
    pub overlap: bool,
    pub clip_to_restricted_range: bool,
}

// ---- reference state -----------------------------------------------------------------------------------------------
/// What a reference slot keeps that later frame headers read (7.20).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Slot {
    pub valid: bool,
    pub frame_id: u32,
    pub upscaled_width: u32,
    pub frame_width: u32,
    pub frame_height: u32,
    pub render_width: u32,
    pub render_height: u32,
    pub frame_type: u8,
    pub order_hint: u32,
    pub gm_params: [[i32; 6]; 8],
    pub lf_ref_deltas: [i8; TOTAL_REFS_PER_FRAME],
    pub lf_mode_deltas: [i8; 2],
    pub feature_enabled: [[bool; SEG_LVL_MAX]; MAX_SEGMENTS],
    pub feature_data: [[i16; SEG_LVL_MAX]; MAX_SEGMENTS],
    pub grain: FilmGrain,
    pub showable: bool,
}

fn default_gm() -> [[i32; 6]; 8] {
    let mut g = [[0i32; 6]; 8];
    for row in &mut g {
        row[2] = 1 << WARPEDMODEL_PREC_BITS;
        row[5] = 1 << WARPEDMODEL_PREC_BITS;
    }
    g
}

/// setup_past_independence's loop filter deltas: INTRA 1, LAST..LAST3 0, GOLDEN -1, BWDREF 0, ALTREF2 -1, ALTREF -1.
const DEFAULT_LF_REF_DELTAS: [i8; 8] = [1, 0, 0, 0, -1, 0, -1, -1];

impl Default for Slot {
    fn default() -> Self {
        Slot {
            valid: false,
            frame_id: 0,
            upscaled_width: 0,
            frame_width: 0,
            frame_height: 0,
            render_width: 0,
            render_height: 0,
            frame_type: KEY_FRAME,
            order_hint: 0,
            gm_params: default_gm(),
            lf_ref_deltas: DEFAULT_LF_REF_DELTAS,
            lf_mode_deltas: [0; 2],
            feature_enabled: [[false; SEG_LVL_MAX]; MAX_SEGMENTS],
            feature_data: [[0; SEG_LVL_MAX]; MAX_SEGMENTS],
            grain: FilmGrain::default(),
            showable: false,
        }
    }
}

// ---- the frame header (5.9) ------------------------------------------------------------------------------------------
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FrameHeader {
    pub show_existing_frame: bool,
    pub frame_to_show_map_idx: usize,
    pub frame_type: u8,
    pub frame_is_intra: bool,
    pub show_frame: bool,
    pub showable_frame: bool,
    pub error_resilient_mode: bool,
    pub disable_cdf_update: bool,
    pub allow_screen_content_tools: bool,
    pub force_integer_mv: bool,
    pub current_frame_id: u32,
    pub order_hint: u32,
    pub primary_ref_frame: u8,
    pub refresh_frame_flags: u8,
    pub ref_frame_idx: [usize; REFS_PER_FRAME],
    pub frame_width: u32,
    pub frame_height: u32,
    pub upscaled_width: u32,
    pub render_width: u32,
    pub render_height: u32,
    pub use_superres: bool,
    pub superres_denom: u32,
    pub mi_cols: u32,
    pub mi_rows: u32,
    pub allow_intrabc: bool,
    pub allow_high_precision_mv: bool,
    pub interpolation_filter: u8,
    pub is_motion_mode_switchable: bool,
    pub use_ref_frame_mvs: bool,
    pub disable_frame_end_update_cdf: bool,
    // tile info
    pub tile_cols: u32,
    pub tile_rows: u32,
    pub tile_cols_log2: u32,
    pub tile_rows_log2: u32,
    pub tile_widths_sb: Vec<u16>,
    pub tile_heights_sb: Vec<u16>,
    pub context_update_tile_id: u32,
    pub tile_size_bytes: u32,
    // quantization
    pub base_q_idx: u8,
    pub delta_q_y_dc: i8,
    pub delta_q_u_dc: i8,
    pub delta_q_u_ac: i8,
    pub delta_q_v_dc: i8,
    pub delta_q_v_ac: i8,
    pub using_qmatrix: bool,
    pub qm_y: u8,
    pub qm_u: u8,
    pub qm_v: u8,
    // segmentation
    pub segmentation_enabled: bool,
    pub segmentation_update_map: bool,
    pub segmentation_temporal_update: bool,
    pub segmentation_update_data: bool,
    pub feature_enabled: [[bool; SEG_LVL_MAX]; MAX_SEGMENTS],
    pub feature_data: [[i16; SEG_LVL_MAX]; MAX_SEGMENTS],
    pub delta_q_present: bool,
    pub delta_q_res: u8,
    pub delta_lf_present: bool,
    pub delta_lf_res: u8,
    pub delta_lf_multi: bool,
    pub coded_lossless: bool,
    pub all_lossless: bool,
    // loop filter
    pub loop_filter_level: [u8; 4],
    pub loop_filter_sharpness: u8,
    pub loop_filter_delta_enabled: bool,
    pub loop_filter_delta_update: bool,
    pub loop_filter_ref_deltas: [i8; TOTAL_REFS_PER_FRAME],
    pub loop_filter_mode_deltas: [i8; 2],
    // CDEF: damping - 3, bits, and each strength as coded (the secondary 0..3 before 3 becomes 4)
    pub cdef_damping_minus_3: u8,
    pub cdef_bits: u8,
    pub cdef_y: [(u8, u8); 8],
    pub cdef_uv: [(u8, u8); 8],
    // loop restoration: FrameRestorationType and log2 of LoopRestorationSize per plane
    pub lr_type: [u8; 3],
    pub lr_unit_log2: [u16; 3],
    pub tx_mode: u8,
    pub reference_select: bool,
    pub skip_mode_present: bool,
    pub allow_warped_motion: bool,
    pub reduced_tx_set: bool,
    pub gm_type: [u8; 8],
    pub gm_params: [[i32; 6]; 8],
    pub film_grain: FilmGrain,
}

/// The decoder's view of the stream between frames: the sequence header and the eight reference slots.
#[derive(Clone, Debug, Default)]
pub struct Av1 {
    pub seq: Option<SequenceHeader>,
    pub slots: [Slot; NUM_REF_FRAMES],
    /// A key frame has been seen since the last reset (decoding starts there; frames before it are skipped).
    pub started: bool,
    /// For reelport's own decoder: monochrome sequences are taken too.
    pub software: bool,
}

/// A tile's data: offset and size in the sample, and its place in the frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tile {
    pub offset: usize,
    pub size: usize,
    pub row: u16,
    pub col: u16,
}

/// A frame to decode: its header, its tiles, and the coded size of each reference it names (as they were when
/// it was read: a later frame of the same temporal unit may refresh those slots).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub header: FrameHeader,
    pub tiles: Vec<Tile>,
    pub ref_sizes: [(u32, u32); REFS_PER_FRAME],
}

/// What a temporal unit asks for, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Job {
    /// Decode a frame (header and tiles), then refresh the slots in its refresh_frame_flags; shown when its
    /// show_frame is set.
    Decode(Box<Frame>),
    /// Show the frame in a slot again (show_existing_frame); a key frame shown so refreshes every slot. `grain`:
    /// the film grain the frame asks for (applied only when the accelerator applied it at decoding).
    Show { slot: usize, key: bool, grain: bool },
}

/// What the reference bookkeeping needs from a decoder: surfaces with reference counts, and decoding a frame
/// into one (with the surface of each slot to refer to).
pub trait Target {
    fn acquire(&mut self) -> Option<u32>;
    fn retain(&mut self, id: u32);
    fn release(&mut self, id: u32);
    fn decode(&mut self, frame: &Frame, id: u32, slots: &[Option<u32>; NUM_REF_FRAMES]) -> Result<()>;
}

/// What one temporal unit gave: the surface to show, the surfaces held for it (the caller releases them once
/// the shown one is queued), and the frames decoded and skipped.
#[derive(Debug, Default)]
pub struct Played {
    pub shown: Option<u32>,
    pub held: Vec<u32>,
    pub decoded: u64,
    pub skipped: u64,
}

/// Carries out a temporal unit's jobs: each frame decoded into a new surface that the slots in its
/// refresh_frame_flags then hold (each slot holds one reference to its surface), shown frames and shown slots
/// picked out. `skip`: frames not to decode (nothing will refer to them). On an error the surfaces taken so far
/// are still accounted for (in `held` or the slots).
pub fn play<T: Target>(jobs: Vec<Job>, slots: &mut [Option<u32>; NUM_REF_FRAMES], t: &mut T, skip: &dyn Fn(&FrameHeader) -> bool) -> (Played, Result<()>) {
    let mut p = Played::default();
    for job in jobs {
        match job {
            Job::Decode(frame) => {
                let h = &frame.header;
                if skip(h) {
                    p.skipped += 1;
                    continue;
                }
                if h.frame_type == KEY_FRAME && h.show_frame {
                    // a shown key frame: no earlier frame is referred to again
                    for s in slots.iter_mut() {
                        if let Some(id) = s.take() {
                            t.release(id);
                        }
                    }
                }
                let Some(id) = t.acquire() else { return (p, Err("no free decode surface".into())) };
                if let Err(e) = t.decode(&frame, id, slots) {
                    t.release(id);
                    return (p, Err(e));
                }
                p.decoded += 1;
                for (i, s) in slots.iter_mut().enumerate() {
                    if (h.refresh_frame_flags >> i) & 1 == 1 {
                        t.retain(id);
                        if let Some(old) = s.replace(id) {
                            t.release(old);
                        }
                    }
                }
                // held until the unit is done: a later frame of the unit may refresh the slots it went to
                p.held.push(id);
                if h.show_frame {
                    p.shown = Some(id);
                }
            }
            Job::Show { slot, key, .. } => {
                let Some(id) = slots[slot] else { return (p, Err("damaged stream: shows a frame that is not there".into())) };
                t.retain(id);
                p.held.push(id);
                if key {
                    // 7.21 then 7.20: every slot takes the key frame
                    for s in slots.iter_mut() {
                        t.retain(id);
                        if let Some(old) = s.replace(id) {
                            t.release(old);
                        }
                    }
                }
                p.shown = Some(id);
            }
        }
    }
    (p, Ok(()))
}

pub fn get_relative_dist(seq: &SequenceHeader, a: u32, b: u32) -> i32 {
    if !seq.enable_order_hint {
        return 0;
    }
    let diff = a as i32 - b as i32;
    let m = 1i32 << (seq.order_hint_bits - 1);
    (diff & (m - 1)) - (diff & m)
}

fn tile_log2(blk: u32, target: u32) -> u32 {
    let mut k = 0;
    while (blk << k) < target {
        k += 1;
    }
    k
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

fn decode_subexp(r: &mut R, num_syms: i32) -> Result<i32> {
    let (mut i, mut mk, k) = (0, 0i32, 3);
    loop {
        let b2 = if i > 0 { k + i - 1 } else { k };
        let a = 1i32 << b2;
        if num_syms <= mk + 3 * a {
            return Ok(r.ns((num_syms - mk) as u32)? as i32 + mk);
        }
        if r.flag()? {
            i += 1;
            mk += a;
            if i > 24 {
                return Err("damaged stream: a global motion parameter does not end".into());
            }
        } else {
            return Ok(r.f(b2 as u32)? as i32 + mk);
        }
    }
}

fn decode_signed_subexp_with_ref(r: &mut R, low: i32, high: i32, reference: i32) -> Result<i32> {
    let mx = high - low;
    let rr = reference - low;
    let v = decode_subexp(r, mx)?;
    let x = if (rr << 1) <= mx { inverse_recenter(rr, v) } else { mx - 1 - inverse_recenter(mx - 1 - rr, v) };
    Ok(x + low)
}

/// read_global_param( type, ref, idx ) (5.9.25).
fn read_global_param(r: &mut R, kind: u8, high_precision: bool, prev: i32, idx: usize) -> Result<i32> {
    let (mut abs_bits, mut prec_bits) = (GM_ABS_ALPHA_BITS, GM_ALPHA_PREC_BITS);
    if idx < 2 {
        if kind == TRANSLATION {
            let hp = !high_precision as u32;
            abs_bits = GM_ABS_TRANS_ONLY_BITS - hp;
            prec_bits = GM_TRANS_ONLY_PREC_BITS - hp;
        } else {
            abs_bits = GM_ABS_TRANS_BITS;
            prec_bits = GM_TRANS_PREC_BITS;
        }
    }
    let prec_diff = WARPEDMODEL_PREC_BITS - prec_bits;
    let round = if idx % 3 == 2 { 1i32 << WARPEDMODEL_PREC_BITS } else { 0 };
    let sub = if idx % 3 == 2 { 1i32 << prec_bits } else { 0 };
    let mx = 1i32 << abs_bits;
    let reference = (prev >> prec_diff) - sub;
    Ok((decode_signed_subexp_with_ref(r, -mx, mx + 1, reference)? << prec_diff) + round)
}

fn round2(x: i64, n: u32) -> i64 {
    if n == 0 {
        x
    } else {
        (x + (1 << (n - 1))) >> n
    }
}

fn round2_signed(x: i64, n: u32) -> i64 {
    if x >= 0 {
        round2(x, n)
    } else {
        -round2(-x, n)
    }
}

/// The setup shear process (7.11.3.6) for a set of global motion parameters: whether a warp with them is valid.
pub fn shear_valid(p: &[i32; 6]) -> bool {
    let alpha0 = (p[2] as i64 - (1 << WARPEDMODEL_PREC_BITS)).clamp(-32768, 32767);
    let beta0 = (p[3] as i64).clamp(-32768, 32767);
    // resolve divisor (7.11.3.7) of p[2]
    let d = p[2] as i64;
    if d == 0 {
        return false;
    }
    let n = 63 - d.unsigned_abs().leading_zeros();
    let e = d.abs() - (1 << n);
    let f = if n > DIV_LUT_BITS { round2(e, n - DIV_LUT_BITS) } else { e << (DIV_LUT_BITS - n) };
    let div_shift = n + DIV_LUT_PREC_BITS;
    let div_factor = if d < 0 { -DIV_LUT[f as usize] } else { DIV_LUT[f as usize] } as i64;
    let v = (p[4] as i64) << WARPEDMODEL_PREC_BITS;
    let gamma0 = round2_signed(v * div_factor, div_shift).clamp(-32768, 32767);
    let w = p[3] as i64 * p[4] as i64;
    let delta0 = (p[5] as i64 - round2_signed(w * div_factor, div_shift) - (1 << WARPEDMODEL_PREC_BITS)).clamp(-32768, 32767);
    let reduce = |x: i64| round2_signed(x, WARP_PARAM_REDUCE_BITS) << WARP_PARAM_REDUCE_BITS;
    let (alpha, beta, gamma, delta) = (reduce(alpha0), reduce(beta0), reduce(gamma0), reduce(delta0));
    4 * alpha.abs() + 7 * beta.abs() < (1 << WARPEDMODEL_PREC_BITS) && 4 * gamma.abs() + 4 * delta.abs() < (1 << WARPEDMODEL_PREC_BITS)
}

/// trailing_bits( ) (5.3.4) after `bits` of a payload: a one, then zeros to the end.
fn trailing_bits_ok(d: &[u8], bits: usize) -> bool {
    if bits >= d.len() * 8 {
        return false;
    }
    let mut r = R::new(d);
    for _ in 0..bits {
        if r.f(1).is_err() {
            return false;
        }
    }
    if r.f(1) != Ok(1) {
        return false;
    }
    (bits + 1..d.len() * 8).all(|_| r.f(1) == Ok(0))
}

impl Av1 {
    /// Forgets the reference slots (a seek): decoding starts again at the next key frame.
    pub fn reset(&mut self) {
        self.slots = Default::default();
        self.started = false;
    }

    /// Reads one temporal unit (a sample): the frames to decode and to show, in order. Applies each frame's
    /// reference update to the slots' header state as it goes (the caller places the surfaces). Frames before
    /// the first key frame (after a reset) are skipped.
    pub fn temporal_unit(&mut self, data: &[u8]) -> Result<Vec<Job>> {
        let mut jobs = Vec::new();
        let mut pending: Option<Box<Frame>> = None;
        // a frame being skipped (decoding has not started): its tile groups are skipped too
        let mut skipping = false;
        for o in obus(data)? {
            if o.kind != OBU_SEQUENCE_HEADER && o.kind != OBU_TEMPORAL_DELIMITER && o.extension {
                if let Some(seq) = &self.seq {
                    let idc = seq.operating_point_idc;
                    if idc != 0 && ((idc >> o.temporal_id) & 1 == 0 || (idc >> (o.spatial_id + 8)) & 1 == 0) {
                        continue; // drop_obu( )
                    }
                }
            }
            match o.kind {
                OBU_SEQUENCE_HEADER => {
                    let s = parse_sequence_header(o.payload)?;
                    if self.software {
                        check_main(&s)?;
                    } else {
                        check_supported(&s)?;
                    }
                    if let Some(old) = &self.seq {
                        if (old.max_width, old.max_height, old.bit_depth) != (s.max_width, s.max_height, s.bit_depth) {
                            return Err(format!("the AV1 sequence changes to {}x{} at {} bits inside the stream (not supported yet)", s.max_width, s.max_height, s.bit_depth));
                        }
                    }
                    self.seq = Some(s);
                }
                OBU_TEMPORAL_DELIMITER => {
                    if pending.is_some() {
                        return Err("damaged stream: a temporal unit ends inside a frame".into());
                    }
                    skipping = false;
                }
                // frame_header_copy( ): a copy of the header of the frame whose tiles are coming
                OBU_REDUNDANT_FRAME_HEADER => {}
                OBU_FRAME_HEADER | OBU_FRAME => {
                    if pending.is_some() {
                        if o.kind == OBU_FRAME {
                            return Err("damaged stream: a frame starts before the last one's tiles are complete".into());
                        }
                        continue; // frame_header_copy( )
                    }
                    if skipping && o.kind == OBU_FRAME_HEADER && !self.is_key_frame_header(o.payload) {
                        continue; // a copy of the skipped frame's header, or another frame before the first key frame
                    }
                    let Some(header) = self.frame_header(o.payload, o.temporal_id, o.spatial_id)? else {
                        // before the first key frame: skip this frame and its tile groups
                        skipping = o.kind != OBU_FRAME;
                        continue;
                    };
                    let (h, header_bits) = header;
                    skipping = false;
                    if o.kind != OBU_FRAME && !trailing_bits_ok(o.payload, header_bits) {
                        return Err("damaged stream: a frame header does not end with its trailing bits".into());
                    }
                    if h.show_existing_frame {
                        if o.kind == OBU_FRAME {
                            return Err("damaged stream: a frame OBU with show_existing_frame".into());
                        }
                        let slot = h.frame_to_show_map_idx;
                        let key = h.frame_type == KEY_FRAME;
                        if key {
                            // 7.21 loading, then the update of every slot with this frame
                            let s = self.slots[slot].clone();
                            for i in 0..NUM_REF_FRAMES {
                                self.slots[i] = s.clone();
                            }
                        }
                        jobs.push(Job::Show { slot, key, grain: h.film_grain.apply });
                        continue;
                    }
                    let mut ref_sizes = [(0, 0); REFS_PER_FRAME];
                    if !h.frame_is_intra {
                        for (i, size) in ref_sizes.iter_mut().enumerate() {
                            let s = &self.slots[h.ref_frame_idx[i]];
                            // RefFrameWidth (the coded width before superres upscaling), as the accelerator
                            // wants it: with RefUpscaledWidth every inter frame of a superres stream came out wrong
                            // on the RTX 4060 (key frames were right)
                            *size = (s.frame_width, s.frame_height);
                        }
                    }
                    let mut frame = Box::new(Frame { header: h, tiles: Vec::new(), ref_sizes });
                    if o.kind == OBU_FRAME {
                        // byte_alignment( ), then the tile group
                        let header_bytes = header_bits.div_ceil(8);
                        let rest = o.payload.get(header_bytes..).ok_or("damaged stream: a frame OBU ends in its header")?;
                        if tile_group(&mut frame, rest, o.at + header_bytes)? {
                            self.update(&frame.header);
                            jobs.push(Job::Decode(frame));
                            continue;
                        }
                    }
                    pending = Some(frame);
                }
                OBU_TILE_GROUP => {
                    if skipping {
                        continue;
                    }
                    let Some(mut frame) = pending.take() else { return Err("damaged stream: a tile group without its frame header".into()) };
                    if tile_group(&mut frame, o.payload, o.at)? {
                        self.update(&frame.header);
                        jobs.push(Job::Decode(frame));
                    } else {
                        pending = Some(frame);
                    }
                }
                OBU_TILE_LIST => return Err("large scale tile decoding (tile list OBUs) is not supported".into()),
                _ => {}
            }
        }
        if pending.is_some() {
            return Err("damaged stream: a frame's tiles are missing".into());
        }
        Ok(jobs)
    }

    /// Whether an uncompressed header starts a key frame (show_existing_frame 0, frame_type KEY_FRAME).
    fn is_key_frame_header(&self, d: &[u8]) -> bool {
        if self.seq.as_ref().is_some_and(|s| s.reduced_still_picture_header) {
            return true;
        }
        let mut r = R::new(d);
        r.f(1) == Ok(0) && r.f(2) == Ok(KEY_FRAME as u32)
    }

    /// 7.20 for what headers read later: the slots in refresh_frame_flags take this frame's state.
    fn update(&mut self, h: &FrameHeader) {
        for i in 0..NUM_REF_FRAMES {
            if (h.refresh_frame_flags >> i) & 1 == 1 {
                self.slots[i] = Slot {
                    valid: true,
                    frame_id: h.current_frame_id,
                    upscaled_width: h.upscaled_width,
                    frame_width: h.frame_width,
                    frame_height: h.frame_height,
                    render_width: h.render_width,
                    render_height: h.render_height,
                    frame_type: h.frame_type,
                    order_hint: h.order_hint,
                    gm_params: h.gm_params,
                    lf_ref_deltas: h.loop_filter_ref_deltas,
                    lf_mode_deltas: h.loop_filter_mode_deltas,
                    feature_enabled: h.feature_enabled,
                    feature_data: h.feature_data,
                    grain: h.film_grain.clone(),
                    showable: h.showable_frame,
                };
            }
        }
    }

    /// set_frame_refs( ) (7.8): ref_frame_idx from last_frame_idx and gold_frame_idx and the slots' order hints.
    fn set_frame_refs(&self, seq: &SequenceHeader, h: &mut FrameHeader, last: usize, gold: usize) {
        let mut idx = [-1i32; REFS_PER_FRAME];
        idx[0] = last as i32;
        idx[GOLDEN_FRAME - LAST_FRAME] = gold as i32;
        let mut used = [false; NUM_REF_FRAMES];
        used[last] = true;
        used[gold] = true;
        let cur = 1i32 << (seq.order_hint_bits - 1);
        let shifted: Vec<i32> = self.slots.iter().map(|s| cur + get_relative_dist(seq, s.order_hint, h.order_hint)).collect();
        // find_latest_backward, find_earliest_backward (twice), then find_latest_forward for the rest
        let pick = |used: &[bool; NUM_REF_FRAMES], backward: bool, latest: bool| -> Option<usize> {
            let mut found: Option<(usize, i32)> = None;
            for (i, &hint) in shifted.iter().enumerate() {
                let side = if backward { hint >= cur } else { hint < cur };
                if !used[i] && side && found.is_none_or(|(_, best)| if latest { hint >= best } else { hint < best }) {
                    found = Some((i, hint));
                }
            }
            found.map(|f| f.0)
        };
        if let Some(r) = pick(&used, true, true) {
            idx[ALTREF_FRAME - LAST_FRAME] = r as i32;
            used[r] = true;
        }
        if let Some(r) = pick(&used, true, false) {
            idx[BWDREF_FRAME - LAST_FRAME] = r as i32;
            used[r] = true;
        }
        if let Some(r) = pick(&used, true, false) {
            idx[ALTREF2_FRAME - LAST_FRAME] = r as i32;
            used[r] = true;
        }
        for rf in [LAST2_FRAME, LAST3_FRAME, BWDREF_FRAME, ALTREF2_FRAME, ALTREF_FRAME] {
            if idx[rf - LAST_FRAME] < 0 {
                if let Some(r) = pick(&used, false, true) {
                    idx[rf - LAST_FRAME] = r as i32;
                    used[r] = true;
                }
            }
        }
        // any left: the slot with the smallest output order
        let mut earliest: Option<(usize, i32)> = None;
        for (i, &hint) in shifted.iter().enumerate() {
            if earliest.is_none_or(|(_, e)| hint < e) {
                earliest = Some((i, hint));
            }
        }
        let fill = earliest.map_or(0, |e| e.0);
        for (i, v) in idx.iter().enumerate() {
            h.ref_frame_idx[i] = if *v < 0 { fill } else { *v as usize };
        }
    }

    /// uncompressed_header( ) (5.9.2): the header and the number of bits it took; None for a frame before the
    /// first key frame (skipped).
    fn frame_header(&mut self, d: &[u8], temporal_id: u8, spatial_id: u8) -> Result<Option<(FrameHeader, usize)>> {
        let seq = self.seq.clone().ok_or("damaged stream: a frame before the sequence header")?;
        let mut r = R::new(d);
        let mut h = FrameHeader { primary_ref_frame: PRIMARY_REF_NONE, superres_denom: SUPERRES_NUM, ..Default::default() };
        let id_len = if seq.frame_id_numbers_present { seq.additional_frame_id_length_minus_1 + seq.delta_frame_id_length_minus_2 + 3 } else { 0 };
        if id_len > 16 {
            return Err("damaged stream: frame ids longer than 16 bits".into());
        }
        let all_frames = 0xFFu8;
        if seq.reduced_still_picture_header {
            h.frame_type = KEY_FRAME;
            h.frame_is_intra = true;
            h.show_frame = true;
        } else {
            h.show_existing_frame = r.flag()?;
            if h.show_existing_frame {
                h.frame_to_show_map_idx = r.f(3)? as usize;
                if seq.decoder_model_info_present && !seq.equal_picture_interval {
                    r.f(seq.frame_presentation_time_length)?;
                }
                if seq.frame_id_numbers_present {
                    r.f(id_len)?;
                }
                if !self.started {
                    return Ok(None);
                }
                let slot = &self.slots[h.frame_to_show_map_idx];
                if !slot.valid {
                    return Err("damaged stream: shows a frame that was never decoded".into());
                }
                h.frame_type = slot.frame_type;
                if h.frame_type == KEY_FRAME {
                    h.refresh_frame_flags = all_frames;
                }
                if seq.film_grain_params_present {
                    h.film_grain = slot.grain.clone(); // load_grain_params( frame_to_show_map_idx )
                }
                h.show_frame = true;
                return Ok(Some((h, r.pos())));
            }
            h.frame_type = r.f(2)? as u8;
            h.frame_is_intra = h.frame_type == INTRA_ONLY_FRAME || h.frame_type == KEY_FRAME;
            h.show_frame = r.flag()?;
            if h.show_frame && seq.decoder_model_info_present && !seq.equal_picture_interval {
                r.f(seq.frame_presentation_time_length)?;
            }
            h.showable_frame = if h.show_frame { h.frame_type != KEY_FRAME } else { r.flag()? };
            h.error_resilient_mode = if h.frame_type == SWITCH_FRAME || (h.frame_type == KEY_FRAME && h.show_frame) { true } else { r.flag()? };
        }
        if h.frame_type == KEY_FRAME {
            self.started = true;
        } else if !self.started {
            return Ok(None);
        }
        let frame_is_intra = h.frame_is_intra;
        if h.frame_type == KEY_FRAME && h.show_frame {
            for s in &mut self.slots {
                s.valid = false;
                s.order_hint = 0;
            }
        }
        h.disable_cdf_update = r.flag()?;
        h.allow_screen_content_tools = if seq.seq_force_screen_content_tools == SELECT_SCREEN_CONTENT_TOOLS { r.flag()? } else { seq.seq_force_screen_content_tools == 1 };
        h.force_integer_mv = if h.allow_screen_content_tools {
            if seq.seq_force_integer_mv == SELECT_INTEGER_MV {
                r.flag()?
            } else {
                seq.seq_force_integer_mv == 1
            }
        } else {
            false
        };
        if frame_is_intra {
            h.force_integer_mv = true;
        }
        if seq.frame_id_numbers_present {
            h.current_frame_id = r.f(id_len)?;
            // mark_ref_frames( idLen )
            let diff_len = seq.delta_frame_id_length_minus_2 + 2;
            let cur = h.current_frame_id as i64;
            for s in &mut self.slots {
                let id = s.frame_id as i64;
                if cur > (1 << diff_len) {
                    if id > cur || id < cur - (1 << diff_len) {
                        s.valid = false;
                    }
                } else if id > cur && id < (1i64 << id_len) + cur - (1 << diff_len) {
                    s.valid = false;
                }
            }
        }
        let frame_size_override = if h.frame_type == SWITCH_FRAME {
            true
        } else if seq.reduced_still_picture_header {
            false
        } else {
            r.flag()?
        };
        h.order_hint = r.f(seq.order_hint_bits)?;
        h.primary_ref_frame = if frame_is_intra || h.error_resilient_mode { PRIMARY_REF_NONE } else { r.f(3)? as u8 };
        if seq.decoder_model_info_present && r.flag()? {
            // buffer_removal_time for the operating points this frame is in
            for &(present, idc) in &seq.op_decoder_model {
                if present {
                    let in_t = (idc >> temporal_id) & 1 == 1;
                    let in_s = (idc >> (spatial_id + 8)) & 1 == 1;
                    if idc == 0 || (in_t && in_s) {
                        r.f(seq.buffer_removal_time_length)?;
                    }
                }
            }
        }
        h.refresh_frame_flags = if h.frame_type == SWITCH_FRAME || (h.frame_type == KEY_FRAME && h.show_frame) { all_frames } else { r.f(8)? as u8 };
        if (!frame_is_intra || h.refresh_frame_flags != all_frames) && h.error_resilient_mode && seq.enable_order_hint {
            for s in &mut self.slots {
                let hint = r.f(seq.order_hint_bits)?;
                if hint != s.order_hint {
                    s.valid = false;
                }
            }
        }
        if frame_is_intra {
            frame_size(&mut r, &mut h, &seq, frame_size_override)?;
            render_size(&mut r, &mut h)?;
            if h.allow_screen_content_tools && h.upscaled_width == h.frame_width {
                h.allow_intrabc = r.flag()?;
            }
        } else {
            let short_signaling = seq.enable_order_hint && r.flag()?;
            if short_signaling {
                let last = r.f(3)? as usize;
                let gold = r.f(3)? as usize;
                self.set_frame_refs(&seq, &mut h, last, gold);
            }
            for i in 0..REFS_PER_FRAME {
                if !short_signaling {
                    h.ref_frame_idx[i] = r.f(3)? as usize;
                }
                if seq.frame_id_numbers_present {
                    r.f(seq.delta_frame_id_length_minus_2 + 2)?;
                }
                if !self.slots[h.ref_frame_idx[i]].valid {
                    return Err("damaged stream: an inter frame refers to an empty reference slot".into());
                }
            }
            if frame_size_override && !h.error_resilient_mode {
                // frame_size_with_refs( )
                let mut found = false;
                for i in 0..REFS_PER_FRAME {
                    if r.flag()? {
                        let s = &self.slots[h.ref_frame_idx[i]];
                        h.upscaled_width = s.upscaled_width;
                        h.frame_width = h.upscaled_width;
                        h.frame_height = s.frame_height;
                        h.render_width = s.render_width;
                        h.render_height = s.render_height;
                        found = true;
                        break;
                    }
                }
                if found {
                    superres(&mut r, &mut h, &seq)?;
                } else {
                    frame_size(&mut r, &mut h, &seq, frame_size_override)?;
                    render_size(&mut r, &mut h)?;
                }
            } else {
                frame_size(&mut r, &mut h, &seq, frame_size_override)?;
                render_size(&mut r, &mut h)?;
            }
            h.allow_high_precision_mv = if h.force_integer_mv { false } else { r.flag()? };
            h.interpolation_filter = if r.flag()? { 4 } else { r.f(2)? as u8 };
            h.is_motion_mode_switchable = r.flag()?;
            h.use_ref_frame_mvs = if h.error_resilient_mode || !seq.enable_ref_frame_mvs { false } else { r.flag()? };
        }
        h.disable_frame_end_update_cdf = if seq.reduced_still_picture_header || h.disable_cdf_update { true } else { r.flag()? };
        // setup_past_independence( ) or load_previous( )
        let prev_gm = if h.primary_ref_frame == PRIMARY_REF_NONE {
            h.loop_filter_ref_deltas = DEFAULT_LF_REF_DELTAS;
            h.loop_filter_mode_deltas = [0; 2];
            h.loop_filter_delta_enabled = true;
            default_gm()
        } else {
            let p = &self.slots[h.ref_frame_idx[h.primary_ref_frame as usize]];
            h.loop_filter_ref_deltas = p.lf_ref_deltas;
            h.loop_filter_mode_deltas = p.lf_mode_deltas;
            h.feature_enabled = p.feature_enabled;
            h.feature_data = p.feature_data;
            p.gm_params
        };
        tile_info(&mut r, &mut h, &seq)?;
        // quantization_params( )
        h.base_q_idx = r.f(8)? as u8;
        let delta_q = |r: &mut R| -> Result<i8> { Ok(if r.flag()? { r.su(7)? as i8 } else { 0 }) };
        h.delta_q_y_dc = delta_q(&mut r)?;
        if seq.num_planes() > 1 {
            let diff_uv = seq.separate_uv_delta_q && r.flag()?;
            h.delta_q_u_dc = delta_q(&mut r)?;
            h.delta_q_u_ac = delta_q(&mut r)?;
            if diff_uv {
                h.delta_q_v_dc = delta_q(&mut r)?;
                h.delta_q_v_ac = delta_q(&mut r)?;
            } else {
                h.delta_q_v_dc = h.delta_q_u_dc;
                h.delta_q_v_ac = h.delta_q_u_ac;
            }
        }
        h.using_qmatrix = r.flag()?;
        if h.using_qmatrix {
            h.qm_y = r.f(4)? as u8;
            h.qm_u = r.f(4)? as u8;
            h.qm_v = if !seq.separate_uv_delta_q { h.qm_u } else { r.f(4)? as u8 };
        }
        // segmentation_params( )
        h.segmentation_enabled = r.flag()?;
        if h.segmentation_enabled {
            if h.primary_ref_frame == PRIMARY_REF_NONE {
                h.segmentation_update_map = true;
                h.segmentation_update_data = true;
            } else {
                h.segmentation_update_map = r.flag()?;
                if h.segmentation_update_map {
                    h.segmentation_temporal_update = r.flag()?;
                }
                h.segmentation_update_data = r.flag()?;
            }
            if h.segmentation_update_data {
                for i in 0..MAX_SEGMENTS {
                    for j in 0..SEG_LVL_MAX {
                        let enabled = r.flag()?;
                        h.feature_enabled[i][j] = enabled;
                        let mut clipped = 0;
                        if enabled {
                            let bits = SEG_FEATURE_BITS[j];
                            let limit = SEG_FEATURE_MAX[j];
                            clipped = if SEG_FEATURE_SIGNED[j] { r.su(1 + bits)?.clamp(-limit, limit) } else { (r.f(bits)? as i32).clamp(0, limit) };
                        }
                        h.feature_data[i][j] = clipped as i16;
                    }
                }
            }
        } else {
            h.feature_enabled = [[false; SEG_LVL_MAX]; MAX_SEGMENTS];
            h.feature_data = [[0; SEG_LVL_MAX]; MAX_SEGMENTS];
        }
        // delta_q_params( ), delta_lf_params( )
        if h.base_q_idx > 0 {
            h.delta_q_present = r.flag()?;
        }
        if h.delta_q_present {
            h.delta_q_res = r.f(2)? as u8;
            if !h.allow_intrabc {
                h.delta_lf_present = r.flag()?;
            }
            if h.delta_lf_present {
                h.delta_lf_res = r.f(2)? as u8;
                h.delta_lf_multi = r.flag()?;
            }
        }
        // CodedLossless and AllLossless (get_qindex( 1, segmentId ))
        h.coded_lossless = (0..MAX_SEGMENTS).all(|s| {
            let q = if h.segmentation_enabled && h.feature_enabled[s][0] { (h.base_q_idx as i32 + h.feature_data[s][0] as i32).clamp(0, 255) } else { h.base_q_idx as i32 };
            q == 0 && h.delta_q_y_dc == 0 && h.delta_q_u_ac == 0 && h.delta_q_u_dc == 0 && h.delta_q_v_ac == 0 && h.delta_q_v_dc == 0
        });
        h.all_lossless = h.coded_lossless && h.frame_width == h.upscaled_width;
        // loop_filter_params( )
        if h.coded_lossless || h.allow_intrabc {
            h.loop_filter_ref_deltas = DEFAULT_LF_REF_DELTAS;
            h.loop_filter_mode_deltas = [0; 2];
        } else {
            h.loop_filter_level[0] = r.f(6)? as u8;
            h.loop_filter_level[1] = r.f(6)? as u8;
            if seq.num_planes() > 1 && (h.loop_filter_level[0] != 0 || h.loop_filter_level[1] != 0) {
                h.loop_filter_level[2] = r.f(6)? as u8;
                h.loop_filter_level[3] = r.f(6)? as u8;
            }
            h.loop_filter_sharpness = r.f(3)? as u8;
            h.loop_filter_delta_enabled = r.flag()?;
            if h.loop_filter_delta_enabled {
                h.loop_filter_delta_update = r.flag()?;
                if h.loop_filter_delta_update {
                    for i in 0..TOTAL_REFS_PER_FRAME {
                        if r.flag()? {
                            h.loop_filter_ref_deltas[i] = r.su(7)? as i8;
                        }
                    }
                    for i in 0..2 {
                        if r.flag()? {
                            h.loop_filter_mode_deltas[i] = r.su(7)? as i8;
                        }
                    }
                }
            }
        }
        // cdef_params( )
        if !(h.coded_lossless || h.allow_intrabc || !seq.enable_cdef) {
            h.cdef_damping_minus_3 = r.f(2)? as u8;
            h.cdef_bits = r.f(2)? as u8;
            for i in 0..(1usize << h.cdef_bits) {
                h.cdef_y[i] = (r.f(4)? as u8, r.f(2)? as u8);
                if seq.num_planes() > 1 {
                    h.cdef_uv[i] = (r.f(4)? as u8, r.f(2)? as u8);
                }
            }
        }
        // lr_params( )
        if !(h.all_lossless || h.allow_intrabc || !seq.enable_restoration) {
            let mut uses_lr = false;
            let mut uses_chroma_lr = false;
            for i in 0..seq.num_planes() {
                h.lr_type[i] = REMAP_LR_TYPE[r.f(2)? as usize];
                if h.lr_type[i] != 0 {
                    uses_lr = true;
                    uses_chroma_lr |= i > 0;
                }
            }
            if uses_lr {
                let mut shift = r.f(1)?;
                if seq.use_128x128_superblock {
                    shift += 1;
                } else if shift == 1 {
                    shift += r.f(1)?;
                }
                let size0 = RESTORATION_TILESIZE_MAX >> (2 - shift);
                let uv_shift = if seq.subsampling_x && seq.subsampling_y && uses_chroma_lr { r.f(1)? } else { 0 };
                let log0 = size0.trailing_zeros() as u16;
                h.lr_unit_log2 = [log0, log0 - uv_shift as u16, log0 - uv_shift as u16];
            }
        }
        // read_tx_mode( ): ONLY_4X4 0, TX_MODE_LARGEST 1, TX_MODE_SELECT 2
        h.tx_mode = if h.coded_lossless {
            0
        } else if r.flag()? {
            2
        } else {
            1
        };
        // frame_reference_mode( ), skip_mode_params( )
        h.reference_select = if frame_is_intra { false } else { r.flag()? };
        let skip_allowed = !(frame_is_intra || !h.reference_select || !seq.enable_order_hint) && self.skip_mode_allowed(&seq, &h);
        h.skip_mode_present = skip_allowed && r.flag()?;
        h.allow_warped_motion = if frame_is_intra || h.error_resilient_mode || !seq.enable_warped_motion { false } else { r.flag()? };
        h.reduced_tx_set = r.flag()?;
        // global_motion_params( )
        h.gm_params = default_gm();
        if !frame_is_intra {
            for (rf, prev) in prev_gm.iter().enumerate().take(ALTREF_FRAME + 1).skip(LAST_FRAME) {
                let kind = if r.flag()? {
                    if r.flag()? {
                        ROTZOOM
                    } else if r.flag()? {
                        TRANSLATION
                    } else {
                        AFFINE
                    }
                } else {
                    IDENTITY
                };
                h.gm_type[rf] = kind;
                let hp = h.allow_high_precision_mv;
                if kind >= ROTZOOM {
                    h.gm_params[rf][2] = read_global_param(&mut r, kind, hp, prev[2], 2)?;
                    h.gm_params[rf][3] = read_global_param(&mut r, kind, hp, prev[3], 3)?;
                    if kind == AFFINE {
                        h.gm_params[rf][4] = read_global_param(&mut r, kind, hp, prev[4], 4)?;
                        h.gm_params[rf][5] = read_global_param(&mut r, kind, hp, prev[5], 5)?;
                    } else {
                        h.gm_params[rf][4] = -h.gm_params[rf][3];
                        h.gm_params[rf][5] = h.gm_params[rf][2];
                    }
                }
                if kind >= TRANSLATION {
                    h.gm_params[rf][0] = read_global_param(&mut r, kind, hp, prev[0], 0)?;
                    h.gm_params[rf][1] = read_global_param(&mut r, kind, hp, prev[1], 1)?;
                }
            }
        }
        // film_grain_params( )
        if seq.film_grain_params_present && (h.show_frame || h.showable_frame) && r.flag()? {
            h.film_grain = self.film_grain(&mut r, &seq, h.frame_type)?;
        }
        Ok(Some((h, r.pos())))
    }

    /// skip_mode_params( ) (5.9.22) up to skipModeAllowed.
    fn skip_mode_allowed(&self, seq: &SequenceHeader, h: &FrameHeader) -> bool {
        let hint = |i: usize| self.slots[h.ref_frame_idx[i]].order_hint;
        let (mut fwd, mut bwd): (Option<u32>, Option<u32>) = (None, None);
        for i in 0..REFS_PER_FRAME {
            let rh = hint(i);
            if get_relative_dist(seq, rh, h.order_hint) < 0 {
                if fwd.is_none_or(|fh| get_relative_dist(seq, rh, fh) > 0) {
                    fwd = Some(rh);
                }
            } else if get_relative_dist(seq, rh, h.order_hint) > 0 && bwd.is_none_or(|bh| get_relative_dist(seq, rh, bh) < 0) {
                bwd = Some(rh);
            }
        }
        match (fwd, bwd) {
            (None, _) => false,
            (Some(_), Some(_)) => true,
            (Some(fh), None) => (0..REFS_PER_FRAME).any(|i| get_relative_dist(seq, hint(i), fh) < 0),
        }
    }

    /// film_grain_params( ) after apply_grain (5.9.30).
    fn film_grain(&self, r: &mut R, seq: &SequenceHeader, frame_type: u8) -> Result<FilmGrain> {
        let seed = r.f(16)? as u16;
        let update = if frame_type == INTER_FRAME { r.flag()? } else { true };
        if !update {
            // load_grain_params( film_grain_params_ref_idx ), keeping this frame's seed
            let idx = r.f(3)? as usize;
            let mut g = self.slots[idx].grain.clone();
            g.seed = seed;
            return Ok(g);
        }
        let mut g = FilmGrain { apply: true, seed, update, ..Default::default() };
        let n = r.f(4)? as usize;
        for _ in 0..n {
            g.points_y.push((r.f(8)? as u8, r.f(8)? as u8));
        }
        g.chroma_scaling_from_luma = !seq.mono_chrome && r.flag()?;
        if !(seq.mono_chrome || g.chroma_scaling_from_luma || (seq.subsampling_x && seq.subsampling_y && n == 0)) {
            for _ in 0..r.f(4)? {
                g.points_cb.push((r.f(8)? as u8, r.f(8)? as u8));
            }
            for _ in 0..r.f(4)? {
                g.points_cr.push((r.f(8)? as u8, r.f(8)? as u8));
            }
        }
        if g.points_y.len() > 14 || g.points_cb.len() > 10 || g.points_cr.len() > 10 {
            return Err("damaged stream: too many film grain points".into());
        }
        g.scaling_minus_8 = r.f(2)? as u8;
        g.ar_coeff_lag = r.f(2)? as u8;
        let lag = g.ar_coeff_lag as usize;
        let pos_luma = 2 * lag * (lag + 1);
        let pos_chroma = if n > 0 {
            for _ in 0..pos_luma {
                g.ar_y.push(r.f(8)? as u8);
            }
            pos_luma + 1
        } else {
            pos_luma
        };
        if g.chroma_scaling_from_luma || !g.points_cb.is_empty() {
            for _ in 0..pos_chroma {
                g.ar_cb.push(r.f(8)? as u8);
            }
        }
        if g.chroma_scaling_from_luma || !g.points_cr.is_empty() {
            for _ in 0..pos_chroma {
                g.ar_cr.push(r.f(8)? as u8);
            }
        }
        g.ar_coeff_shift_minus_6 = r.f(2)? as u8;
        g.grain_scale_shift = r.f(2)? as u8;
        if !g.points_cb.is_empty() {
            g.cb_mult = r.f(8)? as u8;
            g.cb_luma_mult = r.f(8)? as u8;
            g.cb_offset = r.f(9)? as u16;
        }
        if !g.points_cr.is_empty() {
            g.cr_mult = r.f(8)? as u8;
            g.cr_luma_mult = r.f(8)? as u8;
            g.cr_offset = r.f(9)? as u16;
        }
        g.overlap = r.flag()?;
        g.clip_to_restricted_range = r.flag()?;
        Ok(g)
    }
}

/// frame_size( ) (5.9.5) with superres_params( ) and compute_image_size( ).
fn frame_size(r: &mut R, h: &mut FrameHeader, seq: &SequenceHeader, frame_size_override: bool) -> Result<()> {
    if frame_size_override {
        h.frame_width = r.f(seq.frame_width_bits)? + 1;
        h.frame_height = r.f(seq.frame_height_bits)? + 1;
    } else {
        h.frame_width = seq.max_width;
        h.frame_height = seq.max_height;
    }
    superres(r, h, seq)
}

/// render_size( ) (5.9.6).
fn render_size(r: &mut R, h: &mut FrameHeader) -> Result<()> {
    if r.flag()? {
        h.render_width = r.f(16)? + 1;
        h.render_height = r.f(16)? + 1;
    } else {
        h.render_width = h.upscaled_width;
        h.render_height = h.frame_height;
    }
    Ok(())
}

/// superres_params( ) and compute_image_size( ).
fn superres(r: &mut R, h: &mut FrameHeader, seq: &SequenceHeader) -> Result<()> {
    h.use_superres = seq.enable_superres && r.flag()?;
    h.superres_denom = if h.use_superres { r.f(SUPERRES_DENOM_BITS)? + SUPERRES_DENOM_MIN } else { SUPERRES_NUM };
    h.upscaled_width = h.frame_width;
    h.frame_width = (h.upscaled_width * SUPERRES_NUM + h.superres_denom / 2) / h.superres_denom;
    h.mi_cols = 2 * ((h.frame_width + 7) >> 3);
    h.mi_rows = 2 * ((h.frame_height + 7) >> 3);
    Ok(())
}

/// tile_info( ) (5.9.15): the tile grid in superblocks.
fn tile_info(r: &mut R, h: &mut FrameHeader, seq: &SequenceHeader) -> Result<()> {
    let (sb_cols, sb_rows, sb_shift) = if seq.use_128x128_superblock { ((h.mi_cols + 31) >> 5, (h.mi_rows + 31) >> 5, 5) } else { ((h.mi_cols + 15) >> 4, (h.mi_rows + 15) >> 4, 4) };
    let sb_size = sb_shift + 2;
    let max_tile_width_sb = MAX_TILE_WIDTH >> sb_size;
    let mut max_tile_area_sb = MAX_TILE_AREA >> (2 * sb_size);
    let min_log2_tile_cols = tile_log2(max_tile_width_sb, sb_cols);
    let max_log2_tile_cols = tile_log2(1, sb_cols.min(MAX_TILE_COLS));
    let max_log2_tile_rows = tile_log2(1, sb_rows.min(MAX_TILE_ROWS));
    let min_log2_tiles = min_log2_tile_cols.max(tile_log2(max_tile_area_sb, sb_rows * sb_cols));
    let mut col_starts = Vec::new();
    let mut row_starts = Vec::new();
    if r.flag()? {
        // uniform_tile_spacing_flag
        h.tile_cols_log2 = min_log2_tile_cols;
        while h.tile_cols_log2 < max_log2_tile_cols && r.flag()? {
            h.tile_cols_log2 += 1;
        }
        let w = (sb_cols + (1 << h.tile_cols_log2) - 1) >> h.tile_cols_log2;
        let mut s = 0;
        while s < sb_cols {
            col_starts.push(s);
            s += w;
        }
        h.tile_rows_log2 = min_log2_tiles.saturating_sub(h.tile_cols_log2);
        while h.tile_rows_log2 < max_log2_tile_rows && r.flag()? {
            h.tile_rows_log2 += 1;
        }
        let hgt = (sb_rows + (1 << h.tile_rows_log2) - 1) >> h.tile_rows_log2;
        let mut s = 0;
        while s < sb_rows {
            row_starts.push(s);
            s += hgt;
        }
    } else {
        let mut widest = 0;
        let mut s = 0;
        while s < sb_cols {
            if col_starts.len() >= MAX_TILE_COLS as usize {
                return Err("damaged stream: more than 64 tile columns".into());
            }
            col_starts.push(s);
            let size = r.ns((sb_cols - s).min(max_tile_width_sb))? + 1;
            widest = widest.max(size);
            s += size;
        }
        h.tile_cols_log2 = tile_log2(1, col_starts.len() as u32);
        max_tile_area_sb = if min_log2_tiles > 0 { (sb_rows * sb_cols) >> (min_log2_tiles + 1) } else { sb_rows * sb_cols };
        let max_tile_height_sb = (max_tile_area_sb / widest.max(1)).max(1);
        let mut s = 0;
        while s < sb_rows {
            if row_starts.len() >= MAX_TILE_ROWS as usize {
                return Err("damaged stream: more than 64 tile rows".into());
            }
            row_starts.push(s);
            s += r.ns((sb_rows - s).min(max_tile_height_sb))? + 1;
        }
        h.tile_rows_log2 = tile_log2(1, row_starts.len() as u32);
    }
    h.tile_cols = col_starts.len() as u32;
    h.tile_rows = row_starts.len() as u32;
    if h.tile_cols > MAX_TILE_COLS || h.tile_rows > MAX_TILE_ROWS || h.tile_cols == 0 || h.tile_rows == 0 {
        return Err("damaged stream: no tiles, or more than 64 tile columns or rows".into());
    }
    let sizes = |starts: &[u32], end: u32| -> Vec<u16> { starts.iter().zip(starts.iter().skip(1).chain(std::iter::once(&end))).map(|(a, b)| (b - a) as u16).collect() };
    h.tile_widths_sb = sizes(&col_starts, sb_cols);
    h.tile_heights_sb = sizes(&row_starts, sb_rows);
    if h.tile_cols_log2 > 0 || h.tile_rows_log2 > 0 {
        h.context_update_tile_id = r.f(h.tile_rows_log2 + h.tile_cols_log2)?;
        h.tile_size_bytes = r.f(2)? + 1;
        if h.context_update_tile_id >= h.tile_cols * h.tile_rows {
            return Err("damaged stream: context_update_tile_id out of range".into());
        }
    } else {
        h.context_update_tile_id = 0;
        h.tile_size_bytes = 4;
    }
    Ok(())
}

/// tile_group_obu( sz ) (5.11.1): adds the group's tiles (offsets in the sample: `at` is where `d` starts);
/// true when the frame's last tile is in it.
fn tile_group(frame: &mut Frame, d: &[u8], at: usize) -> Result<bool> {
    let h = &frame.header;
    let num_tiles = h.tile_cols * h.tile_rows;
    let mut r = R::new(d);
    let present = num_tiles > 1 && r.flag()?;
    let (start, end) = if !present {
        (0, num_tiles - 1)
    } else {
        let bits = h.tile_cols_log2 + h.tile_rows_log2;
        (r.f(bits)?, r.f(bits)?)
    };
    if end < start || end >= num_tiles || start as usize != frame.tiles.len() {
        return Err("damaged stream: tile group numbers out of order".into());
    }
    let mut p = r.pos().div_ceil(8); // byte_alignment( )
    for n in start..=end {
        let size = if n == end {
            d.len().checked_sub(p).ok_or("damaged stream: a tile group is cut off")?
        } else {
            let b = h.tile_size_bytes as usize;
            let bytes = d.get(p..p + b).ok_or("damaged stream: a tile size is cut off")?;
            p += b;
            bytes.iter().rev().fold(0usize, |v, &x| v << 8 | x as usize) + 1
        };
        if size == 0 || p + size > d.len() {
            return Err("damaged stream: a tile is empty or longer than its tile group".into());
        }
        frame.tiles.push(Tile { offset: at + p, size, row: (n / h.tile_cols) as u16, col: (n % h.tile_cols) as u16 });
        p += size;
    }
    Ok(end == num_tiles - 1)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::demux::{Codec, Demuxer};
    use std::io::Cursor;

    // made with FFmpeg (work\fixturegen\make.ps1): libaom 128x72 with two tile columns in two tile groups (frame
    // header OBUs), libaom 10 bits 72x40 in Matroska, SVT-AV1 64x64 with film grain in WebM, and that WebM
    // copied as a live Matroska recording
    pub(crate) const A64_MP4: &[u8] = include_bytes!("../fixtures/a64.mp4");
    pub(crate) const A64_10_MKV: &[u8] = include_bytes!("../fixtures/a64-10.mkv");
    pub(crate) const A64_GRAIN: &[u8] = include_bytes!("../fixtures/a64-grain.webm");
    pub(crate) const A64_LIVE: &[u8] = include_bytes!("../fixtures/a64-live.mkv");

    /// A file's temporal units through the parser.
    #[derive(Debug, Default)]
    struct Walk {
        seq: SequenceHeader,
        units: usize,
        headers: usize,
        shown: usize,
        tiles: Vec<usize>,
        grain: usize,
        frames: Vec<(Frame, Vec<u8>)>,
    }

    fn walk(file: &[u8]) -> Result<Walk> {
        let mut cur = Cursor::new(file);
        let (mut dm, video) = Demuxer::open(&mut cur)?;
        assert!(matches!(video.codec, Codec::Av1));
        let seq = parse_av1c(&video.config)?.ok_or("no sequence header in the configuration record")?;
        let mut a = Av1 { seq: Some(seq.clone()), ..Default::default() };
        let mut w = Walk { seq, ..Default::default() };
        let mut buf = Vec::new();
        loop {
            buf.clear();
            if dm.next(&mut cur, &mut buf)?.is_none() {
                break;
            }
            w.units += 1;
            let mut shown = 0;
            for job in a.temporal_unit(&buf)? {
                w.headers += 1;
                match job {
                    Job::Decode(f) => {
                        let mut sum = 0;
                        for t in &f.tiles {
                            assert!(t.size > 0 && t.offset + t.size <= buf.len(), "tile outside its sample");
                            sum += t.size;
                        }
                        assert!(sum < buf.len());
                        assert_eq!(f.tiles.len() as u32, f.header.tile_cols * f.header.tile_rows);
                        w.tiles.push(f.tiles.len());
                        w.grain += f.header.film_grain.apply as usize;
                        shown += f.header.show_frame as usize;
                        if w.frames.len() < 4 {
                            w.frames.push((*f, buf.clone()));
                        }
                    }
                    Job::Show { .. } => shown += 1,
                }
            }
            assert_eq!(shown, 1, "one shown frame in temporal unit {}", w.units - 1);
            w.shown += shown;
        }
        Ok(w)
    }

    /// The fixtures as FFmpeg reads them: temporal units (ffprobe -count_packets), frame headers, tiles and frames
    /// with film grain (`-bsf:v trace_headers`; tools/av1trace.py compares every syntax element).
    #[test]
    fn fixtures_read_as_ffmpeg_reads_them() {
        for (name, file, units, headers, size, tiles, grain) in [
            ("a64.mp4", A64_MP4, 30, 40, (128, 72, 8), 2, 0),
            ("a64-10.mkv", A64_10_MKV, 20, 28, (72, 40, 10), 1, 0),
            ("a64-grain.webm", A64_GRAIN, 24, 34, (64, 64, 8), 1, 24),
            ("a64-live.mkv", A64_LIVE, 24, 34, (64, 64, 8), 1, 24),
        ] {
            let w = walk(file).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!((w.units, w.headers, w.shown, w.grain), (units, headers, units, grain), "{name}");
            assert_eq!((w.seq.max_width, w.seq.max_height, w.seq.bit_depth), size, "{name}");
            assert!(w.tiles.iter().all(|&t| t == tiles), "{name}: {:?}", w.tiles);
        }
    }

    /// DXVA_PicParams_AV1 fields at the offsets of the dxva.h layout, for a key frame and the inter frame after it.
    #[test]
    fn picture_parameters_follow_the_dxva_layout() {
        use crate::dxva::{av1_pic_params, AV1_PIC_ENTRY_SIZE, AV1_PIC_PARAMS_SIZE};
        let w = walk(A64_MP4).unwrap();
        let u16at = |p: &[u8], o: usize| u16::from_le_bytes([p[o], p[o + 1]]);
        let u32at = |p: &[u8], o: usize| u32::from_le_bytes([p[o], p[o + 1], p[o + 2], p[o + 3]]);
        let mut slots = [None; NUM_REF_FRAMES];
        slots[2] = Some(9);
        let (key, _) = &w.frames[0];
        let h = &key.header;
        assert_eq!((h.frame_type, h.show_frame), (KEY_FRAME, true));
        let p = av1_pic_params(&w.seq, key, 5, &slots, 0x0102_0304);
        assert_eq!(p.len(), AV1_PIC_PARAMS_SIZE);
        assert_eq!((u32at(&p, 0), u32at(&p, 4), u32at(&p, 8), u32at(&p, 12)), (128, 72, 128, 72));
        assert_eq!(&p[16..22], &[5, 8, 8, 0, 2, 1], "target, superres_denom, bit depth, profile, tile columns and rows");
        assert_eq!((u16at(&p, 24), u16at(&p, 26), u16at(&p, 28), u16at(&p, 152), u16at(&p, 154)), (1, 1, 0, 2, 0));
        assert_eq!(u32at(&p, 280) >> 26 & 1, 1, "reference_frame_update");
        assert_eq!(u32at(&p, 280) >> 9 & 1, w.seq.enable_cdef as u32);
        assert_eq!(p[284], 0b0011_0100, "key frame, shown, 4:2:0");
        assert_eq!((p[285], p[286]), (PRIMARY_REF_NONE, h.order_hint as u8));
        for i in 0..REFS_PER_FRAME {
            let e = 288 + i * AV1_PIC_ENTRY_SIZE;
            assert_eq!((u32at(&p, e), p[e + 33]), (0, 0xff), "an intra frame names no reference");
        }
        assert_eq!(&p[540..548], &[0xff, 0xff, 9, 0xff, 0xff, 0xff, 0xff, 0xff]);
        assert_eq!(&p[548..552], &h.loop_filter_level[..]);
        assert_eq!(p[577], h.base_q_idx);
        assert_eq!(&p[583..586], &[0xff; 3], "no quantiser matrix");
        assert_eq!(p[588], h.cdef_damping_minus_3 | h.cdef_bits << 2);
        assert_eq!(p[605], h.interpolation_filter);
        assert_eq!(u32at(&p, 908), 0x0102_0304, "StatusReportFeedbackNumber");
        // the next frame refers to the key frame through the slots
        let (inter, _) = &w.frames[1];
        let h = &inter.header;
        assert!(!h.frame_is_intra);
        let p = av1_pic_params(&w.seq, inter, 6, &[Some(0); NUM_REF_FRAMES], 0);
        assert_eq!(p[284] & 3, INTER_FRAME);
        for i in 0..REFS_PER_FRAME {
            let e = 288 + i * AV1_PIC_ENTRY_SIZE;
            assert_eq!((u32at(&p, e), u32at(&p, e + 4), p[e + 33]), (128, 72, h.ref_frame_idx[i] as u8));
        }
        assert_eq!(&p[540..548], &[0; 8]);
        let ten = walk(A64_10_MKV).unwrap();
        assert_eq!(av1_pic_params(&ten.seq, &ten.frames[0].0, 0, &slots, 0)[18], 10);
    }

    #[test]
    fn descriptors_follow_section_4_10() {
        // ns(5): 0 -> 00, 1 -> 01, 2 -> 10, 3 -> 110, 4 -> 111
        let d = [0b0001_1011, 0b0111_0000];
        let mut r = R::new(&d);
        assert_eq!((r.ns(5), r.ns(5), r.ns(5), r.ns(5), r.ns(5)), (Ok(0), Ok(1), Ok(2), Ok(3), Ok(4)));
        // su(7): 0b1111110 = -2, 0b0000011 = 3
        let d = [0b1111_1100, 0b0000_1100];
        let mut r = R::new(&d);
        assert_eq!((r.su(7), r.su(7)), (Ok(-2), Ok(3)));
        // uvlc: 1 -> 0, 010 -> 1, 011 -> 2, 00100 -> 3; 32 zeros then a one -> 2^32 - 1 without value bits
        let d = [0b1010_0110, 0b0100_0000];
        let mut r = R::new(&d);
        assert_eq!((r.uvlc(), r.uvlc(), r.uvlc(), r.uvlc()), (Ok(0), Ok(1), Ok(2), Ok(3)));
        let d = [0, 0, 0, 0, 0b1000_0000];
        assert_eq!(R::new(&d).uvlc(), Ok(u32::MAX));
        assert!(R::new(&[0, 0]).uvlc().is_err(), "runs out of bits");
        assert_eq!(leb128(&[0x96, 0x01]), Ok((150, 2)));
        assert!(leb128(&[0x80; 9]).is_err());
        assert_eq!(inverse_recenter(5, 12), 12);
        assert_eq!((inverse_recenter(5, 3), inverse_recenter(5, 4)), (3, 7));
        assert!(trailing_bits_ok(&[0b1010_0000], 2) && !trailing_bits_ok(&[0b1010_0001], 2) && !trailing_bits_ok(&[0b1000_0000], 1));
    }

    #[test]
    fn obus_split_with_sizes_and_extensions() {
        // a temporal delimiter (type 2, size 0), then a padding OBU with an extension header (tid 1, sid 0)
        let d = [0x12, 0x00, 0x7E, 0x20, 0x02, 0xAA, 0xBB];
        let o = obus(&d).unwrap();
        assert_eq!(o.len(), 2);
        assert_eq!((o[0].kind, o[0].payload.len()), (OBU_TEMPORAL_DELIMITER, 0));
        assert_eq!((o[1].kind, o[1].temporal_id, o[1].payload, o[1].at), (15, 1, &[0xAA, 0xBB][..], 5));
        assert!(obus(&[0x12, 0x05, 0x00]).is_err(), "longer than the sample");
        assert!(obus(&[0x92, 0x00]).is_err(), "forbidden bit");
        // no size field: to the end of the buffer
        let o = obus(&[0x78, 1, 2, 3]).unwrap();
        assert_eq!((o[0].kind, o[0].payload), (15, &[1u8, 2, 3][..]));
    }

    #[test]
    fn global_motion_shear_follows_7_11_3_6() {
        let identity = default_gm()[1];
        assert!(shear_valid(&identity));
        // a small rotation and zoom is valid; a shear of a quarter is not (4 * |alpha| reaches 1 << 16)
        assert!(shear_valid(&[0, 0, 65536 + 1024, 512, -512, 65536 + 1024]));
        assert!(!shear_valid(&[0, 0, 65536 + 16384, 0, 0, 65536]));
        assert!(!shear_valid(&[0, 0, 0, 0, 0, 0]));
        assert_eq!(DIV_LUT.iter().zip(DIV_LUT.iter().skip(1)).filter(|(a, b)| a <= b).count(), 0);
    }

    #[test]
    fn set_frame_refs_follows_7_8() {
        // slots 0..7 with order hints 0, 2, .. 14; current frame at hint 7 (4 bits): forward 6, 4, 2, 0; backward 8.. 14
        let seq = SequenceHeader { enable_order_hint: true, order_hint_bits: 4, ..Default::default() };
        let mut a = Av1::default();
        for (i, s) in a.slots.iter_mut().enumerate() {
            s.valid = true;
            s.order_hint = 2 * i as u32;
        }
        let mut h = FrameHeader { order_hint: 7, ..Default::default() };
        a.set_frame_refs(&seq, &mut h, 3, 0);
        // LAST = slot 3 (hint 6), GOLDEN = slot 0; ALTREF = latest backward (14: slot 7), BWDREF = earliest backward
        // (8: slot 4), ALTREF2 = next earliest (10: slot 5), then LAST2, LAST3 = latest forward left (4: slot 2,
        // 2: slot 1)
        assert_eq!(h.ref_frame_idx, [3, 2, 1, 0, 4, 5, 7]);
    }
}
