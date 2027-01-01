//! HEVC (ITU-T H.265) syntax and the decoding process around the pixels, for an accelerator that decodes the
//! pixels: NAL unit headers (7.3.1.2), sequence and picture parameter sets with their scaling lists (7.3.2.2,
//! 7.3.2.3, 7.3.4), slice segment headers as far as the reference picture set (7.3.6.1, 7.3.7), picture order
//! count (8.3.1), the reference picture set and picture marking (8.3.2), and output order with the bumping
//! process (C.5.2). Also the HEVCDecoderConfigurationRecord of MP4 (hvcC) and Matroska (CodecPrivate), read
//! as those files carry it.
//!
//! Main and Main 10 (4:2:0, 8 or 10 bits) are what the accelerator is asked for; other chroma formats and bit
//! depths are refused by name. Portable: no Windows types. Every read is bounds-checked; bad input gives an
//! error, never a panic.

use crate::h264::{unescape, Bits};

pub type Result<T> = std::result::Result<T, String>;

// Table 7-1
pub const RASL_N: u8 = 8;
pub const RASL_R: u8 = 9;
pub const RADL_N: u8 = 6;
pub const RADL_R: u8 = 7;
pub const BLA_W_LP: u8 = 16;
pub const BLA_N_LP: u8 = 18;
pub const IDR_W_RADL: u8 = 19;
pub const IDR_N_LP: u8 = 20;
pub const CRA_NUT: u8 = 21;
pub const RSV_IRAP_VCL23: u8 = 23;
pub const VPS_NUT: u8 = 32;
pub const SPS_NUT: u8 = 33;
pub const PPS_NUT: u8 = 34;
pub const EOS_NUT: u8 = 36;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NalHeader {
    pub kind: u8,
    pub layer: u8,
    /// TemporalId (nuh_temporal_id_plus1 - 1).
    pub tid: u8,
}

impl NalHeader {
    pub fn is_irap(&self) -> bool {
        (BLA_W_LP..=RSV_IRAP_VCL23).contains(&self.kind)
    }
    pub fn is_idr(&self) -> bool {
        self.kind == IDR_W_RADL || self.kind == IDR_N_LP
    }
    pub fn is_rasl(&self) -> bool {
        self.kind == RASL_N || self.kind == RASL_R
    }
    pub fn is_radl(&self) -> bool {
        self.kind == RADL_N || self.kind == RADL_R
    }
    /// A sub-layer non-reference picture: an even type up to RSV_VCL_N14.
    pub fn is_slnr(&self) -> bool {
        self.kind <= 14 && self.kind.is_multiple_of(2)
    }
    /// A coded slice segment (the VCL types this decoder knows: 0 to 9 and 16 to 21).
    pub fn is_slice(&self) -> bool {
        self.kind <= RASL_R || (BLA_W_LP..=CRA_NUT).contains(&self.kind)
    }
}

pub fn nal_header(nal: &[u8]) -> Result<NalHeader> {
    let b = nal.get(..2).ok_or("damaged stream: a NAL unit shorter than its header")?;
    if b[0] & 0x80 != 0 {
        return Err("damaged stream: forbidden_zero_bit set".into());
    }
    let tid1 = b[1] & 7;
    if tid1 == 0 {
        return Err("damaged stream: nuh_temporal_id_plus1 is 0".into());
    }
    Ok(NalHeader { kind: (b[0] >> 1) & 0x3f, layer: ((b[0] & 1) << 5) | (b[1] >> 3), tid: tid1 - 1 })
}

// ---- scaling lists (7.3.4, Tables 7-5 and 7-6) ------------------------------------------------------------------
/// Table 7-6, coded order i = 0..63: matrixId 0..2 (intra) and 3..5 (inter).
const DEFAULT_8X8_INTRA: [u8; 64] = [
    16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 17, 16, 17, 16, 17, 18, 17, 18, 18, 17, 18, 21, 19, 20, 21, 20, 19, 21, 24, 22, 22, 24, 24, 22, 22, 24, 25, 25, 27, 30, 27, 25, 25, 29, 31, 35, 35, 31, 29, 36, 41, 44, 41, 36, 47, 54, 54, 47, 65, 70, 65, 88, 88, 115,
];
const DEFAULT_8X8_INTER: [u8; 64] = [
    16, 16, 16, 16, 16, 16, 16, 16, 16, 16, 17, 17, 17, 17, 17, 18, 18, 18, 18, 18, 18, 20, 20, 20, 20, 20, 20, 20, 24, 24, 24, 24, 24, 24, 24, 24, 25, 25, 25, 25, 25, 25, 25, 28, 28, 28, 28, 28, 28, 33, 33, 33, 33, 33, 41, 41, 41, 41, 54, 54, 54, 71, 71, 91,
];

/// ScalingList[ sizeId ][ matrixId ][ i ] in coded order, and the DC values of the 16x16 and 32x32 lists.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scaling {
    pub l4: [[u8; 16]; 6],
    pub l8: [[[u8; 64]; 6]; 3],
    pub dc16: [u8; 6],
    pub dc32: [u8; 6],
}

impl Default for Scaling {
    /// The default lists (Table 7-5: flat 16 for 4x4; Table 7-6 for the others; DC 16).
    fn default() -> Self {
        let mut l8 = [[[0u8; 64]; 6]; 3];
        for size in &mut l8 {
            for (m, list) in size.iter_mut().enumerate() {
                *list = if m < 3 { DEFAULT_8X8_INTRA } else { DEFAULT_8X8_INTER };
            }
        }
        Scaling { l4: [[16; 16]; 6], l8, dc16: [16; 6], dc32: [16; 6] }
    }
}

fn scaling_list_data(b: &mut Bits) -> Result<Scaling> {
    let mut s = Scaling::default();
    for size in 0..4usize {
        let step = if size == 3 { 3 } else { 1 };
        let mut m = 0usize;
        while m < 6 {
            let n = if size == 0 { 16 } else { 64 };
            if !b.flag()? {
                // scaling_list_pred_matrix_id_delta: 0 = the default list, else a copy of an earlier one
                let delta = b.ue_max((m / step) as u32, "scaling_list_pred_matrix_id_delta")? as usize;
                if delta == 0 {
                    let d = Scaling::default();
                    if size == 0 {
                        s.l4[m] = d.l4[m];
                    } else {
                        s.l8[size - 1][m] = d.l8[size - 1][m];
                    }
                    if size == 2 {
                        s.dc16[m] = 16;
                    } else if size == 3 {
                        s.dc32[m] = 16;
                    }
                } else {
                    let r = m - delta * step;
                    if size == 0 {
                        s.l4[m] = s.l4[r];
                    } else {
                        s.l8[size - 1][m] = s.l8[size - 1][r];
                    }
                    if size == 2 {
                        s.dc16[m] = s.dc16[r];
                    } else if size == 3 {
                        s.dc32[m] = s.dc32[r];
                    }
                }
            } else {
                let mut next = 8i32;
                if size > 1 {
                    let dc = b.se_range(-7, 247, "scaling_list_dc_coef_minus8")? + 8;
                    next = dc;
                    if size == 2 {
                        s.dc16[m] = dc as u8;
                    } else {
                        s.dc32[m] = dc as u8;
                    }
                }
                for i in 0..n {
                    let delta = b.se_range(-128, 127, "scaling_list_delta_coef")?;
                    next = (next + delta + 256) % 256;
                    if size == 0 {
                        s.l4[m][i] = next as u8;
                    } else {
                        s.l8[size - 1][m][i] = next as u8;
                    }
                }
            }
            m += step;
        }
    }
    Ok(s)
}

// ---- short-term reference picture sets (7.3.7, 7.4.8) ------------------------------------------------------------
/// One candidate short-term RPS: (DeltaPocS0, UsedByCurrPicS0) entries in order, then the S1 ones.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StRps {
    pub neg: Vec<(i32, bool)>,
    pub pos: Vec<(i32, bool)>,
}

impl StRps {
    pub fn num_delta_pocs(&self) -> usize {
        self.neg.len() + self.pos.len()
    }
}

/// st_ref_pic_set( idx ); `sets` are the SPS's candidates before it. Returns the set and, when it is predicted
/// from another, NumDeltaPocs of that one.
fn st_ref_pic_set(b: &mut Bits, idx: usize, sets: &[StRps], num_sets: usize, max: usize) -> Result<(StRps, usize)> {
    let inter = idx != 0 && b.flag()?;
    if inter {
        let delta_idx = if idx == num_sets { b.ue_max(idx as u32 - 1, "delta_idx_minus1")? as usize + 1 } else { 1 };
        let r = idx.checked_sub(delta_idx).ok_or("damaged stream: an RPS predicted from one that does not exist")?;
        let reference = sets.get(r).ok_or("damaged stream: an RPS predicted from one that does not exist")?;
        let sign = b.flag()?;
        let abs = b.ue_max((1 << 15) - 1, "abs_delta_rps_minus1")? as i32 + 1;
        let delta_rps = if sign { -abs } else { abs };
        let n = reference.num_delta_pocs();
        let mut used = vec![false; n + 1];
        let mut use_delta = vec![true; n + 1];
        for j in 0..=n {
            used[j] = b.flag()?;
            if !used[j] {
                use_delta[j] = b.flag()?;
            }
        }
        let (rn, rp) = (reference.neg.len(), reference.pos.len());
        let mut s = StRps::default();
        // (7-61)
        for j in (0..rp).rev() {
            let d = reference.pos[j].0 + delta_rps;
            if d < 0 && use_delta[rn + j] {
                s.neg.push((d, used[rn + j]));
            }
        }
        if delta_rps < 0 && use_delta[n] {
            s.neg.push((delta_rps, used[n]));
        }
        for j in 0..rn {
            let d = reference.neg[j].0 + delta_rps;
            if d < 0 && use_delta[j] {
                s.neg.push((d, used[j]));
            }
        }
        // (7-62)
        for j in (0..rn).rev() {
            let d = reference.neg[j].0 + delta_rps;
            if d > 0 && use_delta[j] {
                s.pos.push((d, used[j]));
            }
        }
        if delta_rps > 0 && use_delta[n] {
            s.pos.push((delta_rps, used[n]));
        }
        for j in 0..rp {
            let d = reference.pos[j].0 + delta_rps;
            if d > 0 && use_delta[rn + j] {
                s.pos.push((d, used[rn + j]));
            }
        }
        if s.num_delta_pocs() > max {
            return Err("damaged stream: a reference picture set larger than the DPB".into());
        }
        return Ok((s, n));
    }
    let neg = b.ue_max(max as u32, "num_negative_pics")? as usize;
    let pos = b.ue_max(max.saturating_sub(neg) as u32, "num_positive_pics")? as usize;
    let mut s = StRps::default();
    let mut poc = 0i32;
    for _ in 0..neg {
        poc -= b.ue_max((1 << 15) - 1, "delta_poc_s0_minus1")? as i32 + 1;
        s.neg.push((poc, b.flag()?));
    }
    poc = 0;
    for _ in 0..pos {
        poc += b.ue_max((1 << 15) - 1, "delta_poc_s1_minus1")? as i32 + 1;
        s.pos.push((poc, b.flag()?));
    }
    Ok((s, 0))
}

// ---- parameter sets ----------------------------------------------------------------------------------------------
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Sps {
    pub id: u32,
    pub max_sub_layers_minus1: u8,
    pub profile_idc: u8,
    pub level_idc: u8,
    pub chroma_format_idc: u32,
    pub separate_colour_plane: bool,
    pub width: u32,
    pub height: u32,
    /// Conformance window offsets in luma samples: left, right, top, bottom.
    pub crop: (u32, u32, u32, u32),
    pub bit_depth_luma: u8,
    pub bit_depth_chroma: u8,
    pub log2_max_poc_lsb: u8,
    /// For the highest sub-layer.
    pub max_dec_pic_buffering_minus1: u32,
    pub max_num_reorder: u32,
    pub max_latency_increase_plus1: u32,
    pub log2_min_cb_minus3: u32,
    pub log2_diff_max_min_cb: u32,
    pub log2_min_tb_minus2: u32,
    pub log2_diff_max_min_tb: u32,
    pub max_th_depth_inter: u32,
    pub max_th_depth_intra: u32,
    pub scaling_list_enabled: bool,
    /// The SPS's lists (signalled, or the defaults when scaling is on and none are signalled).
    pub scaling: Option<Scaling>,
    pub amp: bool,
    pub sao: bool,
    /// pcm: bit depths minus 1 (luma, chroma), log2_min_pcm_luma_coding_block_size_minus3,
    /// log2_diff_max_min_pcm_luma_coding_block_size, pcm_loop_filter_disabled_flag.
    pub pcm: Option<(u8, u8, u32, u32, bool)>,
    pub st_rps: Vec<StRps>,
    pub long_term_present: bool,
    /// lt_ref_pic_poc_lsb_sps and used_by_curr_pic_lt_sps_flag.
    pub lt_sps: Vec<(u32, bool)>,
    pub temporal_mvp: bool,
    pub strong_intra_smoothing: bool,
    /// From the VUI: matrix_coeffs (2 = unspecified) and video_full_range_flag, and whether it gives the range at
    /// all (video_signal_type_present_flag).
    pub matrix: u8,
    pub full_range: bool,
    /// transfer_characteristics (2 = unspecified).
    pub transfer: u8,
    pub range_given: bool,
    /// chroma_sample_loc_type_top_field: where a colour sample lies (0, in line with the left pixel, when absent).
    pub siting: u8,
    /// From the VUI: the sample aspect ratio (aspect_ratio_idc, Table E.1; None when unspecified).
    pub sar: Option<crate::shape::Sar>,
    /// Read for reelport's own decoder (the card is not asked about them): the VUI's field_seq_flag (each picture a
    /// field), range extension tools in use, screen content coding tools in use, and why the VUI or the extension
    /// flags could not be read (None: they could).
    pub field_seq: bool,
    pub range_tools: bool,
    pub scc: bool,
    pub tail_error: Option<String>,
}

impl Sps {
    pub fn min_cb(&self) -> u32 {
        1 << (self.log2_min_cb_minus3 + 3)
    }
    pub fn ctb_log2(&self) -> u32 {
        self.log2_min_cb_minus3 + 3 + self.log2_diff_max_min_cb
    }
    pub fn width_in_ctbs(&self) -> u32 {
        self.width.div_ceil(1 << self.ctb_log2())
    }
    pub fn height_in_ctbs(&self) -> u32 {
        self.height.div_ceil(1 << self.ctb_log2())
    }
    /// The visible part of the decoded picture: x, y, width, height.
    pub fn visible(&self) -> (u32, u32, u32, u32) {
        let (l, r, t, b) = self.crop;
        (l, t, self.width.saturating_sub(l + r).max(2), self.height.saturating_sub(t + b).max(2))
    }
    /// Pictures the DPB holds (sps_max_dec_pic_buffering_minus1 + 1 of the highest sub-layer).
    pub fn dpb_frames(&self) -> u32 {
        self.max_dec_pic_buffering_minus1 + 1
    }
    pub fn max_poc_lsb(&self) -> i32 {
        1 << self.log2_max_poc_lsb
    }
}

/// Reads profile_tier_level( 1, max_sub_layers_minus1 ): (general_profile_idc, general_level_idc).
fn profile_tier_level(b: &mut Bits, max_sub_layers_minus1: u8) -> Result<(u8, u8)> {
    b.u(2)?; // general_profile_space
    b.u(1)?; // general_tier_flag
    let profile = b.u(5)? as u8;
    let compat = b.u(32)?;
    b.u(4)?; // progressive, interlaced, non-packed, frame-only
    b.u(32)?;
    b.u(11)?; // the 43 constraint and reserved bits
    b.u(1)?; // general_inbld_flag or reserved
    let level = b.u(8)? as u8;
    let n = max_sub_layers_minus1 as usize;
    let mut present = Vec::with_capacity(n);
    for _ in 0..n {
        present.push((b.flag()?, b.flag()?));
    }
    if n > 0 {
        for _ in n..8 {
            b.u(2)?;
        }
    }
    for (profile_present, level_present) in present {
        if profile_present {
            b.u(32)?;
            b.u(32)?;
            b.u(24)?; // 88 bits: space, tier, idc, 32 compatibility flags, 4 flags, 43 + 1 bits
        }
        if level_present {
            b.u(8)?;
        }
    }
    // a stream may say Main or Main 10 through a compatibility flag rather than its own idc
    let profile = if profile == 0 && compat & (1 << 30) != 0 { 1 } else { profile };
    Ok((profile, level))
}

pub fn parse_sps(nal: &[u8]) -> Result<Sps> {
    let rbsp = unescape(nal.get(2..).ok_or("damaged stream: an empty SPS")?);
    let mut b = Bits::new(&rbsp);
    let mut s = Sps { matrix: 2, transfer: 2, ..Default::default() };
    b.u(4)?; // sps_video_parameter_set_id
    s.max_sub_layers_minus1 = b.u(3)? as u8;
    if s.max_sub_layers_minus1 > 6 {
        return Err("damaged stream: sps_max_sub_layers_minus1 above 6".into());
    }
    b.u(1)?; // sps_temporal_id_nesting_flag
    let (profile, level) = profile_tier_level(&mut b, s.max_sub_layers_minus1)?;
    s.profile_idc = profile;
    s.level_idc = level;
    s.id = b.ue_max(15, "sps_seq_parameter_set_id")?;
    s.chroma_format_idc = b.ue_max(3, "chroma_format_idc")?;
    if s.chroma_format_idc == 3 {
        s.separate_colour_plane = b.flag()?;
    }
    s.width = b.ue_max(16888, "pic_width_in_luma_samples")?;
    s.height = b.ue_max(16888, "pic_height_in_luma_samples")?;
    if s.width == 0 || s.height == 0 {
        return Err("damaged stream: a picture size of 0".into());
    }
    if b.flag()? {
        let (sw, sh) = match s.chroma_format_idc {
            1 => (2, 2),
            2 => (2, 1),
            _ => (1, 1),
        };
        let mut off = [0u32; 4];
        for o in &mut off {
            *o = b.ue_max(16888, "conf_win offset")?;
        }
        s.crop = (off[0] * sw, off[1] * sw, off[2] * sh, off[3] * sh);
        if s.crop.0 + s.crop.1 >= s.width || s.crop.2 + s.crop.3 >= s.height {
            return Err("damaged stream: a conformance window larger than the picture".into());
        }
    }
    s.bit_depth_luma = b.ue_max(8, "bit_depth_luma_minus8")? as u8 + 8;
    s.bit_depth_chroma = b.ue_max(8, "bit_depth_chroma_minus8")? as u8 + 8;
    s.log2_max_poc_lsb = b.ue_max(12, "log2_max_pic_order_cnt_lsb_minus4")? as u8 + 4;
    let all = b.flag()?;
    let first = if all { 0 } else { s.max_sub_layers_minus1 };
    for _ in first..=s.max_sub_layers_minus1 {
        s.max_dec_pic_buffering_minus1 = b.ue_max(15, "sps_max_dec_pic_buffering_minus1")?;
        s.max_num_reorder = b.ue_max(s.max_dec_pic_buffering_minus1, "sps_max_num_reorder_pics")?;
        s.max_latency_increase_plus1 = b.ue()?;
    }
    s.log2_min_cb_minus3 = b.ue_max(3, "log2_min_luma_coding_block_size_minus3")?;
    s.log2_diff_max_min_cb = b.ue_max(3, "log2_diff_max_min_luma_coding_block_size")?;
    s.log2_min_tb_minus2 = b.ue_max(3, "log2_min_luma_transform_block_size_minus2")?;
    s.log2_diff_max_min_tb = b.ue_max(3, "log2_diff_max_min_luma_transform_block_size")?;
    s.max_th_depth_inter = b.ue_max(6, "max_transform_hierarchy_depth_inter")?;
    s.max_th_depth_intra = b.ue_max(6, "max_transform_hierarchy_depth_intra")?;
    if !s.width.is_multiple_of(s.min_cb()) || !s.height.is_multiple_of(s.min_cb()) {
        return Err("damaged stream: a picture size that is not a whole number of coding blocks".into());
    }
    s.scaling_list_enabled = b.flag()?;
    if s.scaling_list_enabled {
        s.scaling = Some(if b.flag()? { scaling_list_data(&mut b)? } else { Scaling::default() });
    }
    s.amp = b.flag()?;
    s.sao = b.flag()?;
    if b.flag()? {
        let luma = b.u(4)? as u8;
        let chroma = b.u(4)? as u8;
        let min = b.ue_max(2, "log2_min_pcm_luma_coding_block_size_minus3")?;
        let diff = b.ue_max(3, "log2_diff_max_min_pcm_luma_coding_block_size")?;
        s.pcm = Some((luma, chroma, min, diff, b.flag()?));
    }
    let sets = b.ue_max(64, "num_short_term_ref_pic_sets")? as usize;
    for i in 0..sets {
        let (set, _) = st_ref_pic_set(&mut b, i, &s.st_rps, sets, s.max_dec_pic_buffering_minus1 as usize)?;
        s.st_rps.push(set);
    }
    s.long_term_present = b.flag()?;
    if s.long_term_present {
        let n = b.ue_max(32, "num_long_term_ref_pics_sps")?;
        for _ in 0..n {
            let lsb = b.u(s.log2_max_poc_lsb as u32)?;
            s.lt_sps.push((lsb, b.flag()?));
        }
    }
    s.temporal_mvp = b.flag()?;
    s.strong_intra_smoothing = b.flag()?;
    let vui = b.flag()?;
    if vui {
        // vui_parameters( ), as far as the colour description (E.2.1)
        if b.flag()? {
            let idc = b.u(8)? as u8;
            let ext = if idc == 255 { (b.u(16)?, b.u(16)?) } else { (0, 0) };
            s.sar = crate::shape::sar_of_idc(idc, ext);
        }
        if b.flag()? {
            b.flag()?;
        }
        if b.flag()? {
            b.u(3)?;
            s.range_given = true;
            s.full_range = b.flag()?;
            if b.flag()? {
                b.u(8)?;
                s.transfer = b.u(8)? as u8;
                s.matrix = b.u(8)? as u8;
            }
        }
    }
    // the rest is read for reelport's own decoder only (what it refuses); a damaged tail never stops the card
    if let Err(e) = sps_tail(&mut b, &mut s, vui) {
        s.tail_error = Some(e);
    }
    Ok(s)
}

/// The rest of vui_parameters( ) after the colour description (E.2.1) and the SPS extension flags (7.3.2.2.1): the
/// field indication and the range extension and screen content tools in use. Main, Main 10 and Main Still Picture
/// streams made to the first edition may carry any bits after the VUI (sps_extension_data_flag, which decoders
/// ignore); other profiles are read as today's edition lays the extensions out.
fn sps_tail(b: &mut Bits, s: &mut Sps, vui: bool) -> Result<()> {
    if vui {
        if b.flag()? {
            s.siting = b.ue()?.min(5) as u8;
            b.ue()?;
        }
        b.flag()?; // neutral_chroma_indication_flag
        s.field_seq = b.flag()?;
        b.flag()?; // frame_field_info_present_flag
        if b.flag()? {
            for _ in 0..4 {
                b.ue()?; // default display window offsets
            }
        }
        if b.flag()? {
            b.u(32)?; // vui_num_units_in_tick
            b.u(32)?; // vui_time_scale
            if b.flag()? {
                b.ue()?; // vui_num_ticks_poc_diff_one_minus1
            }
            if b.flag()? {
                hrd_parameters(b, true, s.max_sub_layers_minus1 as u32)?;
            }
        }
        if b.flag()? {
            b.u(3)?; // tiles_fixed_structure, motion_vectors_over_pic_boundaries, restricted_ref_pic_lists
            for _ in 0..5 {
                b.ue()?;
            }
        }
    }
    if b.flag()? && !(1..=3).contains(&s.profile_idc) {
        let range = b.flag()?;
        b.flag()?; // sps_multilayer_extension_flag: only other layers than the base one
        b.flag()?; // sps_3d_extension_flag: likewise
        s.scc = b.flag()?;
        b.u(4)?;
        if range {
            // sps_range_extension( ): nine flags, all off for the tools of Main and Main 10
            s.range_tools = b.u(9)? != 0;
        }
    }
    Ok(())
}

fn sub_layer_hrd(b: &mut Bits, cpb_cnt: u32, sub_pic: bool) -> Result<()> {
    for _ in 0..cpb_cnt {
        b.ue()?;
        b.ue()?;
        if sub_pic {
            b.ue()?;
            b.ue()?;
        }
        b.flag()?;
    }
    Ok(())
}

/// hrd_parameters( ) (E.2.2), read past.
fn hrd_parameters(b: &mut Bits, common: bool, max_sub_layers_minus1: u32) -> Result<()> {
    let (mut nal, mut vcl, mut sub_pic) = (false, false, false);
    if common {
        nal = b.flag()?;
        vcl = b.flag()?;
        if nal || vcl {
            sub_pic = b.flag()?;
            if sub_pic {
                b.u(8 + 5 + 1 + 5)?;
            }
            b.u(4 + 4)?;
            if sub_pic {
                b.u(4)?;
            }
            b.u(5 + 5 + 5)?;
        }
    }
    for _ in 0..=max_sub_layers_minus1 {
        let fixed_general = b.flag()?;
        let fixed_cvs = if !fixed_general { b.flag()? } else { true };
        let mut low_delay = false;
        if fixed_cvs {
            b.ue()?;
        } else {
            low_delay = b.flag()?;
        }
        let cpb_cnt = if !low_delay { b.ue_max(31, "cpb_cnt_minus1")? + 1 } else { 1 };
        if nal {
            sub_layer_hrd(b, cpb_cnt, sub_pic)?;
        }
        if vcl {
            sub_layer_hrd(b, cpb_cnt, sub_pic)?;
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Pps {
    pub id: u32,
    pub sps_id: u32,
    pub dependent_slice_segments: bool,
    pub output_flag_present: bool,
    pub num_extra_slice_header_bits: u32,
    pub sign_data_hiding: bool,
    pub cabac_init_present: bool,
    pub num_ref_idx_l0_default_minus1: u32,
    pub num_ref_idx_l1_default_minus1: u32,
    pub init_qp_minus26: i32,
    pub constrained_intra_pred: bool,
    pub transform_skip: bool,
    pub cu_qp_delta: bool,
    pub diff_cu_qp_delta_depth: u32,
    pub cb_qp_offset: i32,
    pub cr_qp_offset: i32,
    pub slice_chroma_qp_offsets_present: bool,
    pub weighted_pred: bool,
    pub weighted_bipred: bool,
    pub transquant_bypass: bool,
    pub tiles: bool,
    pub entropy_coding_sync: bool,
    pub num_tile_columns_minus1: u32,
    pub num_tile_rows_minus1: u32,
    pub uniform_spacing: bool,
    pub column_width_minus1: Vec<u32>,
    pub row_height_minus1: Vec<u32>,
    pub loop_filter_across_tiles: bool,
    pub loop_filter_across_slices: bool,
    pub deblocking_override_enabled: bool,
    pub deblocking_disabled: bool,
    pub beta_offset_div2: i32,
    pub tc_offset_div2: i32,
    pub scaling: Option<Scaling>,
    pub lists_modification_present: bool,
    pub log2_parallel_merge_level_minus2: u32,
    pub slice_header_extension_present: bool,
    /// Read for reelport's own decoder: range extension or screen content tools in use, and why the extension flags
    /// could not be read (None: they could).
    pub range_tools: bool,
    pub scc: bool,
    pub tail_error: Option<String>,
}

pub fn parse_pps(nal: &[u8], sps_of: impl Fn(u32) -> Option<Sps>) -> Result<Pps> {
    let rbsp = unescape(nal.get(2..).ok_or("damaged stream: an empty PPS")?);
    let mut b = Bits::new(&rbsp);
    let mut p = Pps { id: b.ue_max(63, "pps_pic_parameter_set_id")?, sps_id: b.ue_max(15, "pps_seq_parameter_set_id")?, ..Default::default() };
    let sps = sps_of(p.sps_id).ok_or("damaged stream: a PPS refers to a missing SPS")?;
    p.dependent_slice_segments = b.flag()?;
    p.output_flag_present = b.flag()?;
    p.num_extra_slice_header_bits = b.u(3)?;
    p.sign_data_hiding = b.flag()?;
    p.cabac_init_present = b.flag()?;
    p.num_ref_idx_l0_default_minus1 = b.ue_max(14, "num_ref_idx_l0_default_active_minus1")?;
    p.num_ref_idx_l1_default_minus1 = b.ue_max(14, "num_ref_idx_l1_default_active_minus1")?;
    let qp_bd = 6 * (sps.bit_depth_luma as i32 - 8);
    p.init_qp_minus26 = b.se_range(-(26 + qp_bd), 25, "init_qp_minus26")?;
    p.constrained_intra_pred = b.flag()?;
    p.transform_skip = b.flag()?;
    p.cu_qp_delta = b.flag()?;
    if p.cu_qp_delta {
        p.diff_cu_qp_delta_depth = b.ue_max(sps.log2_diff_max_min_cb, "diff_cu_qp_delta_depth")?;
    }
    p.cb_qp_offset = b.se_range(-12, 12, "pps_cb_qp_offset")?;
    p.cr_qp_offset = b.se_range(-12, 12, "pps_cr_qp_offset")?;
    p.slice_chroma_qp_offsets_present = b.flag()?;
    p.weighted_pred = b.flag()?;
    p.weighted_bipred = b.flag()?;
    p.transquant_bypass = b.flag()?;
    p.tiles = b.flag()?;
    p.entropy_coding_sync = b.flag()?;
    if p.tiles {
        p.num_tile_columns_minus1 = b.ue_max(sps.width_in_ctbs().saturating_sub(1).min(19), "num_tile_columns_minus1")?;
        p.num_tile_rows_minus1 = b.ue_max(sps.height_in_ctbs().saturating_sub(1).min(21), "num_tile_rows_minus1")?;
        p.uniform_spacing = b.flag()?;
        if !p.uniform_spacing {
            for _ in 0..p.num_tile_columns_minus1 {
                p.column_width_minus1.push(b.ue_max(sps.width_in_ctbs(), "column_width_minus1")?);
            }
            for _ in 0..p.num_tile_rows_minus1 {
                p.row_height_minus1.push(b.ue_max(sps.height_in_ctbs(), "row_height_minus1")?);
            }
        } else {
            // the widths uniform spacing gives (6-3, 6-4), handed to the accelerator as well
            let (cols, rows) = (p.num_tile_columns_minus1 + 1, p.num_tile_rows_minus1 + 1);
            let (w, h) = (sps.width_in_ctbs(), sps.height_in_ctbs());
            for i in 0..cols - 1 {
                p.column_width_minus1.push(((i + 1) * w / cols - i * w / cols).saturating_sub(1));
            }
            for j in 0..rows - 1 {
                p.row_height_minus1.push(((j + 1) * h / rows - j * h / rows).saturating_sub(1));
            }
        }
        p.loop_filter_across_tiles = b.flag()?;
    }
    p.loop_filter_across_slices = b.flag()?;
    if b.flag()? {
        p.deblocking_override_enabled = b.flag()?;
        p.deblocking_disabled = b.flag()?;
        if !p.deblocking_disabled {
            p.beta_offset_div2 = b.se_range(-6, 6, "pps_beta_offset_div2")?;
            p.tc_offset_div2 = b.se_range(-6, 6, "pps_tc_offset_div2")?;
        }
    }
    if b.flag()? {
        p.scaling = Some(scaling_list_data(&mut b)?);
    }
    p.lists_modification_present = b.flag()?;
    p.log2_parallel_merge_level_minus2 = b.ue_max(sps.ctb_log2().saturating_sub(2), "log2_parallel_merge_level_minus2")?;
    p.slice_header_extension_present = b.flag()?;
    // the extension flags, for reelport's own decoder only (a damaged tail never stops the card)
    let mut tail = || -> Result<()> {
        if b.flag()? {
            let range = b.flag()?;
            b.flag()?; // pps_multilayer_extension_flag and pps_3d_extension_flag: only other layers
            b.flag()?;
            p.scc = b.flag()?;
            b.u(4)?;
            if range {
                // pps_range_extension( ): in use unless every tool is at its default
                let ts = if p.transform_skip { b.ue()? } else { 0 };
                let ccp = b.flag()?;
                let list = b.flag()?;
                p.range_tools = ts != 0 || ccp || list || b.ue()? != 0 || b.ue()? != 0;
            }
        }
        Ok(())
    };
    if let Err(e) = tail() {
        p.tail_error = Some(e);
    }
    Ok(p)
}

// ---- slice segment headers -------------------------------------------------------------------------------------
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SliceHeader {
    pub first_in_pic: bool,
    pub no_output_of_prior_pics: bool,
    pub pps_id: u32,
    pub dependent: bool,
    pub address: u32,
    /// 0 B, 1 P, 2 I (Table 7-7); a dependent slice segment has its slice's type.
    pub slice_type: u32,
    pub pic_output: bool,
    pub poc_lsb: i32,
    /// The short-term RPS in use (CurrRpsIdx's set).
    pub st_rps: StRps,
    /// The RPS was coded in this header (not taken from the SPS): the bits it took and, when it is predicted
    /// from an SPS set, NumDeltaPocs of that set (DXVA's wNumBitsForShortTermRPSInSlice and
    /// ucNumDeltaPocsOfRefRpsIdx).
    pub st_rps_bits: u32,
    pub st_rps_ref_delta_pocs: u32,
    /// The long-term entries: PocLsbLt, UsedByCurrPicLt, delta_poc_msb_present_flag, DeltaPocMsbCycleLt.
    pub lt: Vec<(i32, bool, bool, u32)>,
    pub temporal_mvp: bool,
}

impl SliceHeader {
    pub fn is_intra(&self) -> bool {
        self.slice_type == 2
    }
}

fn ceil_log2(n: u32) -> u32 {
    if n <= 1 {
        0
    } else {
        32 - (n - 1).leading_zeros()
    }
}

/// Parses a slice segment header up to slice_temporal_mvp_enabled_flag (what the host needs).
pub fn parse_slice_header(nal: &[u8], h: NalHeader, params: &Params) -> Result<SliceHeader> {
    // the header is short: unescape a prefix first, all of it only if the header runs past that
    let body = nal.get(2..).ok_or("damaged stream: an empty slice")?;
    let prefix = unescape(&body[..body.len().min(1024)]);
    match slice_header_rbsp(&prefix, h, params) {
        Err(e) if body.len() > 1024 && e.contains("cut off") => slice_header_rbsp(&unescape(body), h, params),
        other => other,
    }
}

fn slice_header_rbsp(rbsp: &[u8], h: NalHeader, params: &Params) -> Result<SliceHeader> {
    slice_header_bits(&mut Bits::new(rbsp), h, params)
}

/// Reads a slice segment header from the start of its RBSP (`b` past the NAL unit header) up to
/// slice_temporal_mvp_enabled_flag, or for a dependent slice segment up to slice_segment_address; `b` is left there
/// (reelport's own decoder reads on from it).
pub fn slice_header_bits(b: &mut Bits, h: NalHeader, params: &Params) -> Result<SliceHeader> {
    let mut s = SliceHeader { first_in_pic: b.flag()?, pic_output: true, ..Default::default() };
    if h.is_irap() {
        s.no_output_of_prior_pics = b.flag()?;
    }
    s.pps_id = b.ue_max(63, "slice_pic_parameter_set_id")?;
    let pps = params.pps(s.pps_id).ok_or("damaged stream: a slice refers to a missing PPS")?;
    let sps = params.sps(pps.sps_id).ok_or("damaged stream: a slice refers to a missing SPS")?;
    if !s.first_in_pic {
        if pps.dependent_slice_segments {
            s.dependent = b.flag()?;
        }
        s.address = b.u(ceil_log2(sps.width_in_ctbs() * sps.height_in_ctbs()))?;
    }
    if s.dependent {
        return Ok(s);
    }
    for _ in 0..pps.num_extra_slice_header_bits {
        b.flag()?;
    }
    s.slice_type = b.ue_max(2, "slice_type")?;
    if pps.output_flag_present {
        s.pic_output = b.flag()?;
    }
    if sps.separate_colour_plane {
        b.u(2)?;
    }
    if !h.is_idr() {
        s.poc_lsb = b.u(sps.log2_max_poc_lsb as u32)? as i32;
        let from_sps = b.flag()?;
        let n = sps.st_rps.len();
        if !from_sps {
            let at = b.pos();
            let (set, ref_pocs) = st_ref_pic_set(b, n, &sps.st_rps, n, sps.max_dec_pic_buffering_minus1 as usize)?;
            s.st_rps_bits = (b.pos() - at) as u32;
            s.st_rps_ref_delta_pocs = ref_pocs as u32;
            s.st_rps = set;
        } else {
            if n == 0 {
                return Err("damaged stream: a slice takes its RPS from an SPS that has none".into());
            }
            let idx = if n > 1 { b.u(ceil_log2(n as u32))? as usize } else { 0 };
            s.st_rps = sps.st_rps.get(idx).cloned().ok_or("damaged stream: short_term_ref_pic_set_idx out of range")?;
        }
        if sps.long_term_present {
            let from_sps_count = if !sps.lt_sps.is_empty() { b.ue_max(sps.lt_sps.len() as u32, "num_long_term_sps")? } else { 0 };
            let pics = b.ue_max(16, "num_long_term_pics")?;
            let mut cycle = 0u32;
            for i in 0..from_sps_count + pics {
                let (lsb, used) = if i < from_sps_count {
                    let idx = if sps.lt_sps.len() > 1 { b.u(ceil_log2(sps.lt_sps.len() as u32))? as usize } else { 0 };
                    *sps.lt_sps.get(idx).ok_or("damaged stream: lt_idx_sps out of range")?
                } else {
                    (b.u(sps.log2_max_poc_lsb as u32)?, b.flag()?)
                };
                let msb = b.flag()?;
                let delta = if msb { b.ue()? } else { 0 };
                // (7-52): the cycles add up within each of the two groups
                cycle = if i == 0 || i == from_sps_count { delta } else { cycle.saturating_add(delta) };
                s.lt.push((lsb as i32, used, msb, cycle));
            }
        }
        if sps.temporal_mvp {
            s.temporal_mvp = b.flag()?;
        }
    }
    Ok(s)
}

// ---- the decoder configuration record ---------------------------------------------------------------------------
/// HEVCDecoderConfigurationRecord (hvcC, Matroska CodecPrivate): the NAL length size and the parameter set NAL
/// units it carries. Read as these files carry it: 22 octets (lengthSizeMinusOne in the low 2 bits of the last),
/// numOfArrays, then each array's NAL type, count and length-prefixed NAL units.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HvcConfig {
    pub length_size: u8,
    pub nals: Vec<Vec<u8>>,
}

pub fn parse_hvcc(d: &[u8]) -> Result<HvcConfig> {
    if d.len() < 23 {
        return Err("damaged file: the HEVC configuration record is too short".into());
    }
    if d[0] != 1 {
        return Err(format!("unsupported HEVC configuration record version {}", d[0]));
    }
    let mut c = HvcConfig { length_size: (d[21] & 3) + 1, nals: Vec::new() };
    if c.length_size == 3 {
        return Err("damaged file: HEVC NAL length size 3".into());
    }
    let arrays = d[22] as usize;
    let mut p = 23;
    for _ in 0..arrays {
        let head = d.get(p..p + 3).ok_or("damaged file: the HEVC configuration record is cut off")?;
        let count = u16::from_be_bytes([head[1], head[2]]) as usize;
        p += 3;
        for _ in 0..count {
            let len = d.get(p..p + 2).map(|l| u16::from_be_bytes([l[0], l[1]]) as usize).ok_or("damaged file: the HEVC configuration record is cut off")?;
            p += 2;
            let nal = d.get(p..p + len).ok_or("damaged file: the HEVC configuration record is cut off")?;
            c.nals.push(nal.to_vec());
            p += len;
        }
    }
    Ok(c)
}

// ---- access units ----------------------------------------------------------------------------------------------
#[derive(Clone, Debug)]
pub struct Params {
    pub sps: Vec<Option<Sps>>,
    pub pps: Vec<Option<Pps>>,
}

impl Default for Params {
    fn default() -> Self {
        Params { sps: vec![None; 16], pps: vec![None; 64] }
    }
}

impl Params {
    pub fn sps(&self, id: u32) -> Option<Sps> {
        self.sps.get(id as usize).cloned().flatten()
    }
    pub fn pps(&self, id: u32) -> Option<Pps> {
        self.pps.get(id as usize).cloned().flatten()
    }
    /// Takes an SPS or PPS NAL unit; other kinds are ignored.
    pub fn add(&mut self, nal: &[u8]) -> Result<()> {
        match nal_header(nal)?.kind {
            SPS_NUT => {
                let s = parse_sps(nal)?;
                let id = s.id as usize;
                self.sps[id] = Some(s);
            }
            PPS_NUT => {
                let p = parse_pps(nal, |id| self.sps(id))?;
                let id = p.id as usize;
                self.pps[id] = Some(p);
            }
            _ => {}
        }
        Ok(())
    }
}

/// One coded picture: its first slice segment's NAL header and slice header, the parameter sets in use, and
/// the slice segment NAL units (from their header on, still escaped).
#[derive(Clone, Debug)]
pub struct Picture<'a> {
    pub nal: NalHeader,
    pub header: SliceHeader,
    pub sps: Sps,
    pub pps: Pps,
    pub slices: Vec<&'a [u8]>,
    /// Every slice is an I slice.
    pub intra: bool,
    /// An end of sequence NAL unit came before this picture in the sample.
    pub after_eos: bool,
}

/// Refuses what the accelerator is not asked for: only 4:2:0 at 8 or 10 bits (Main, Main 10).
pub fn check_supported(sps: &Sps) -> Result<()> {
    if sps.chroma_format_idc != 1 || sps.bit_depth_luma != sps.bit_depth_chroma || !(sps.bit_depth_luma == 8 || sps.bit_depth_luma == 10) {
        return Err(format!(
            "HEVC with chroma format {} at {}/{} bits is not supported (Main and Main 10: 4:2:0 at 8 or 10 bits)",
            sps.chroma_format_idc, sps.bit_depth_luma, sps.bit_depth_chroma
        ));
    }
    Ok(())
}

/// Reads the NAL units of one access unit (a sample): updates the parameter sets and returns the picture.
pub fn access_unit<'a>(params: &mut Params, nals: &[&'a [u8]]) -> Result<Option<Picture<'a>>> {
    access_unit_with(params, nals, false)
}

/// `access_unit` for a stream that loses data (`lossy`): a picture whose first slice segment was lost starts at its
/// first independent slice segment that came (every independent one carries the picture's header), dependent
/// segments before it and slice segments whose header can't be read are left out, and so is everything from a slice
/// segment of another picture on (a lost stretch of a transport stream can run two pictures together).
pub fn access_unit_with<'a>(params: &mut Params, nals: &[&'a [u8]], lossy: bool) -> Result<Option<Picture<'a>>> {
    let mut pic: Option<Picture> = None;
    let mut eos = false;
    for &nal in nals {
        let h = match nal_header(nal) {
            Ok(h) => h,
            Err(_) if lossy => continue,
            Err(e) => return Err(e),
        };
        if h.layer != 0 {
            continue; // layered extensions: the base layer only
        }
        match h.kind {
            SPS_NUT | PPS_NUT => params.add(nal)?,
            EOS_NUT => eos = true,
            _ if h.is_slice() => {
                let header = match parse_slice_header(nal, h, params) {
                    Ok(x) => x,
                    Err(_) if lossy => continue,
                    Err(e) => return Err(e),
                };
                match &mut pic {
                    None => {
                        if lossy && header.dependent {
                            continue;
                        }
                        if !header.first_in_pic && !lossy {
                            return Err("damaged stream: a picture starts without its first slice segment".into());
                        }
                        let pps = params.pps(header.pps_id).ok_or("damaged stream: missing PPS")?;
                        let sps = params.sps(pps.sps_id).ok_or("damaged stream: missing SPS")?;
                        check_supported(&sps)?;
                        let intra = header.is_intra();
                        pic = Some(Picture { nal: h, header, sps, pps, slices: vec![nal], intra, after_eos: eos });
                    }
                    Some(p) => {
                        if lossy && (header.first_in_pic || h.kind != p.nal.kind || (!header.dependent && header.poc_lsb != p.header.poc_lsb)) {
                            break;
                        }
                        if header.first_in_pic {
                            return Err("a sample holds more than one picture (not supported)".into());
                        }
                        if !header.dependent {
                            p.intra &= header.is_intra();
                        }
                        p.slices.push(nal);
                    }
                }
            }
            _ => {}
        }
    }
    Ok(pic)
}

// ---- the decoded picture buffer --------------------------------------------------------------------------------
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ref {
    No,
    Short,
    Long,
}

/// A picture in the decoded picture buffer; `id` is the caller's (a decode surface).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    pub id: u32,
    pub poc: i32,
    pub reference: Ref,
    pub needs_output: bool,
    pub latency: u32,
    /// The caller's tag (the sample's presentation time).
    pub tag: i64,
}

/// The current picture as set up by `Dpb::begin`: what the accelerator needs to decode it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Current {
    pub poc: i32,
    pub irap: bool,
    pub idr: bool,
    /// The reference pictures the RPS keeps (the accelerator's RefPicList), and indexes into it for
    /// RefPicSetStCurrBefore, RefPicSetStCurrAfter and RefPicSetLtCurr.
    pub refs: Vec<Frame>,
    pub before: Vec<u8>,
    pub after: Vec<u8>,
    pub lt_curr: Vec<u8>,
    /// Entries of the three "Curr" lists that were missing from the DPB (substituted, so the picture is
    /// decoded against the nearest picture there is).
    pub missing: u32,
    pub output: bool,
}

/// Pictures to show (in output order) and surfaces the DPB no longer holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Done {
    pub output: Vec<Frame>,
    pub released: Vec<u32>,
}

#[derive(Clone, Debug, Default)]
pub struct Dpb {
    frames: Vec<Frame>,
    prev_tid0: (i32, i32),
    started: bool,
    /// The last IRAP picture had NoRaslOutputFlag 1: its RASL pictures are skipped.
    skip_rasl: bool,
    max_buffering: usize,
    reorder: usize,
    latency_increase: u32,
    pub pictures: u64,
}

impl Dpb {
    pub fn new() -> Self {
        Dpb::default()
    }

    pub fn frames(&self) -> &[Frame] {
        &self.frames
    }

    /// Forgets everything (a seek): returns the surfaces it held; nothing is output.
    pub fn clear(&mut self) -> Vec<u32> {
        let ids = self.frames.iter().map(|f| f.id).collect();
        self.frames.clear();
        self.prev_tid0 = (0, 0);
        self.started = false;
        self.skip_rasl = false;
        ids
    }

    /// Outputs every picture still waiting, in order (end of stream), and empties the buffer.
    pub fn flush(&mut self) -> Done {
        let mut done = Done::default();
        while self.bump(&mut done) {}
        for f in self.frames.drain(..) {
            done.released.push(f.id);
        }
        done
    }

    /// C.5.2.4: outputs the picture with the smallest POC that waits for output; empties its buffer when it is
    /// no longer a reference. False when nothing waits.
    fn bump(&mut self, done: &mut Done) -> bool {
        let Some(i) = (0..self.frames.len()).filter(|&i| self.frames[i].needs_output).min_by_key(|&i| self.frames[i].poc) else { return false };
        self.frames[i].needs_output = false;
        done.output.push(self.frames[i]);
        if self.frames[i].reference == Ref::No {
            done.released.push(self.frames.remove(i).id);
        }
        true
    }

    fn waiting(&self) -> usize {
        self.frames.iter().filter(|f| f.needs_output).count()
    }

    fn latency_full(&self) -> bool {
        // SpsMaxLatencyPictures = sps_max_num_reorder_pics + sps_max_latency_increase_plus1 - 1
        self.latency_increase != 0 && self.frames.iter().any(|f| f.needs_output && f.latency >= self.reorder as u32 + self.latency_increase - 1)
    }

    /// Removes the pictures that are neither references nor waiting for output.
    fn prune(&mut self, done: &mut Done) {
        self.frames.retain(|f| {
            let keep = f.reference != Ref::No || f.needs_output;
            if !keep {
                done.released.push(f.id);
            }
            keep
        });
    }

    /// Sets up a picture before it is decoded (POC, RPS marking, output and removal). None: the picture is
    /// not decoded (a RASL picture whose IRAP started decoding, or a picture before the first IRAP).
    pub fn begin(&mut self, pic: &Picture, done: &mut Done) -> Result<Option<Current>> {
        let (sps, nal, h) = (&pic.sps, pic.nal, &pic.header);
        let irap = nal.is_irap();
        if !self.started && !irap {
            return Ok(None);
        }
        // NoRaslOutputFlag: IDR and BLA always; a CRA when it starts decoding or follows an end of sequence
        let no_rasl = irap && (nal.is_idr() || nal.kind <= BLA_N_LP || !self.started || pic.after_eos);
        if nal.is_rasl() && self.skip_rasl {
            return Ok(None);
        }
        if irap {
            self.skip_rasl = no_rasl;
        }
        let first = !self.started;
        self.started = true;
        self.pictures += 1;
        self.max_buffering = sps.dpb_frames() as usize;
        self.reorder = sps.max_num_reorder as usize;
        self.latency_increase = sps.max_latency_increase_plus1;
        // 8.3.1 picture order count
        let max_lsb = sps.max_poc_lsb();
        let msb = if irap && no_rasl {
            0
        } else {
            let (prev_lsb, prev_msb) = self.prev_tid0;
            if h.poc_lsb < prev_lsb && prev_lsb - h.poc_lsb >= max_lsb / 2 {
                prev_msb + max_lsb
            } else if h.poc_lsb > prev_lsb && h.poc_lsb - prev_lsb > max_lsb / 2 {
                prev_msb - max_lsb
            } else {
                prev_msb
            }
        };
        let poc = msb + h.poc_lsb;
        if nal.tid == 0 && !nal.is_rasl() && !nal.is_radl() && !nal.is_slnr() {
            self.prev_tid0 = (h.poc_lsb, msb);
        }
        // 8.3.2 reference picture set
        if irap && no_rasl {
            for f in &mut self.frames {
                f.reference = Ref::No;
            }
        }
        let (mut st_before, mut st_after, mut st_foll, mut lt_curr, mut lt_foll) = (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
        if !nal.is_idr() {
            for &(d, used) in &h.st_rps.neg {
                if used { st_before.push(poc + d) } else { st_foll.push(poc + d) }
            }
            for &(d, used) in &h.st_rps.pos {
                if used { st_after.push(poc + d) } else { st_foll.push(poc + d) }
            }
            for &(lsb, used, msb_present, cycle) in &h.lt {
                let mut p = lsb;
                if msb_present {
                    p = p.wrapping_add(poc.wrapping_sub((cycle as i32).wrapping_mul(max_lsb)).wrapping_sub(poc & (max_lsb - 1)));
                }
                if used { lt_curr.push((p, msb_present)) } else { lt_foll.push((p, msb_present)) }
            }
        }
        let find_lt = |frames: &[Frame], p: i32, full: bool| frames.iter().position(|f| f.reference != Ref::No && if full { f.poc == p } else { f.poc & (max_lsb - 1) == p });
        let lt_curr_at: Vec<Option<usize>> = lt_curr.iter().map(|&(p, full)| find_lt(&self.frames, p, full)).collect();
        let lt_foll_at: Vec<Option<usize>> = lt_foll.iter().map(|&(p, full)| find_lt(&self.frames, p, full)).collect();
        for i in lt_curr_at.iter().chain(&lt_foll_at).flatten() {
            self.frames[*i].reference = Ref::Long;
        }
        let find_st = |frames: &[Frame], p: i32| frames.iter().position(|f| f.reference == Ref::Short && f.poc == p);
        let before_at: Vec<Option<usize>> = st_before.iter().map(|&p| find_st(&self.frames, p)).collect();
        let after_at: Vec<Option<usize>> = st_after.iter().map(|&p| find_st(&self.frames, p)).collect();
        let foll_at: Vec<Option<usize>> = st_foll.iter().map(|&p| find_st(&self.frames, p)).collect();
        let keep: Vec<usize> = lt_curr_at.iter().chain(&lt_foll_at).chain(&before_at).chain(&after_at).chain(&foll_at).flatten().copied().collect();
        for (i, f) in self.frames.iter_mut().enumerate() {
            if !keep.contains(&i) {
                f.reference = Ref::No;
            }
        }
        // the accelerator's lists: every picture the RPS keeps, and the "Curr" lists as indexes into them
        let mut refs: Vec<Frame> = Vec::new();
        let index_of = |i: usize, refs: &mut Vec<Frame>, frames: &[Frame]| -> u8 {
            match refs.iter().position(|r| r.id == frames[i].id) {
                Some(k) => k as u8,
                None => {
                    refs.push(frames[i]);
                    (refs.len() - 1) as u8
                }
            }
        };
        let mut missing = 0;
        let mut lists = [Vec::new(), Vec::new(), Vec::new()];
        for (list, found) in lists.iter_mut().zip([&before_at, &after_at, &lt_curr_at]) {
            for at in found {
                match at {
                    Some(i) => list.push(index_of(*i, &mut refs, &self.frames)),
                    None => {
                        missing += 1;
                        list.push(u8::MAX);
                    }
                }
            }
        }
        for at in lt_foll_at.iter().chain(&foll_at).flatten() {
            index_of(*at, &mut refs, &self.frames);
        }
        if refs.len() > 15 {
            return Err("damaged stream: more than 15 reference pictures".into());
        }
        if missing > 0 {
            // a reference is not there (damage, or a stream cut short): decode against the closest picture there is
            let nearest = (0..refs.len()).min_by_key(|&k| (refs[k].poc - poc).abs()).map(|k| k as u8);
            for list in &mut lists {
                for e in list.iter_mut().filter(|e| **e == u8::MAX) {
                    *e = nearest.unwrap_or(u8::MAX);
                }
            }
            if nearest.is_none() && !pic.intra {
                return Err("damaged stream: a predicted picture has none of its reference pictures".into());
            }
        }
        let [before, after, lt] = lists;
        // C.5.2.2 output and removal before the current picture is decoded
        if irap && no_rasl && !first {
            let no_output = nal.kind == CRA_NUT || h.no_output_of_prior_pics;
            if no_output {
                for f in self.frames.drain(..) {
                    done.released.push(f.id);
                }
            } else {
                self.prune(done);
                while self.bump(done) {}
                for f in self.frames.drain(..) {
                    done.released.push(f.id);
                }
            }
        } else {
            self.prune(done);
            while self.waiting() > 0 && (self.waiting() > self.reorder || self.latency_full() || self.frames.len() >= self.max_buffering) {
                self.bump(done);
            }
            self.prune(done);
        }
        let output = h.pic_output && !(nal.is_rasl() && self.skip_rasl);
        Ok(Some(Current { poc, irap, idr: nal.is_idr(), refs, before, after, lt_curr: lt, missing, output }))
    }

    /// Stores the decoded current picture (C.5.2.3) in surface `id`; `tag` comes back with it when it is output.
    pub fn finish(&mut self, cur: &Current, id: u32, tag: i64) -> Done {
        let mut done = Done::default();
        if cur.output {
            for f in self.frames.iter_mut().filter(|f| f.needs_output && f.poc > cur.poc) {
                f.latency += 1;
            }
        }
        self.frames.push(Frame { id, poc: cur.poc, reference: Ref::Short, needs_output: cur.output, latency: 0, tag });
        while self.waiting() > self.reorder || self.latency_full() {
            if !self.bump(&mut done) {
                break;
            }
        }
        done
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes bits for test headers.
    #[derive(Default)]
    struct W {
        bytes: Vec<u8>,
        n: usize,
    }

    impl W {
        fn u(&mut self, v: u32, bits: u32) -> &mut Self {
            for i in (0..bits).rev() {
                if self.n.is_multiple_of(8) {
                    self.bytes.push(0);
                }
                let last = self.bytes.len() - 1;
                self.bytes[last] |= (((v >> i) & 1) as u8) << (7 - self.n % 8);
                self.n += 1;
            }
            self
        }
        fn ue(&mut self, v: u32) -> &mut Self {
            let x = v + 1;
            let len = 32 - x.leading_zeros();
            self.u(0, len - 1).u(x, len)
        }
        fn se(&mut self, v: i32) -> &mut Self {
            self.ue(if v > 0 { 2 * v as u32 - 1 } else { (-2 * v) as u32 })
        }
        fn done(&mut self) -> Vec<u8> {
            self.u(1, 1);
            while !self.n.is_multiple_of(8) {
                self.u(0, 1);
            }
            self.bytes.clone()
        }
    }

    #[test]
    fn nal_headers_and_types() {
        let h = nal_header(&[0x40, 0x01]).unwrap();
        assert_eq!((h.kind, h.layer, h.tid), (VPS_NUT, 0, 0));
        let h = nal_header(&[0x26, 0x01]).unwrap();
        assert!(h.is_irap() && h.is_idr() && h.is_slice());
        let h = nal_header(&[0x02, 0x01]).unwrap();
        assert!(h.is_slice() && !h.is_irap() && !h.is_slnr());
        assert!(nal_header(&[0x00, 0x01]).unwrap().is_slnr());
        assert!(nal_header(&[0x80, 0x01]).is_err());
        assert!(nal_header(&[0x02, 0x00]).is_err());
        assert!(nal_header(&[0x02]).is_err());
    }

    #[test]
    fn short_term_rps_inter_prediction_follows_7_61_and_7_62() {
        // set 0: S0 = -1 (used), -3 (used); S1 = +2 (not used)
        let mut w = W::default();
        w.ue(2).ue(1).ue(0).u(1, 1).ue(1).u(1, 1).ue(1).u(0, 1);
        // set 1, predicted from set 0 with deltaRps = -1: flags for j = 0..3 (all used)
        w.u(1, 1).u(1, 1).ue(0).u(1, 1).u(1, 1).u(1, 1).u(1, 1);
        let d = w.done();
        let mut b = Bits::new(&d);
        let (s0, _) = st_ref_pic_set(&mut b, 0, &[], 2, 16).unwrap();
        assert_eq!(s0, StRps { neg: vec![(-1, true), (-3, true)], pos: vec![(2, false)] });
        let (s1, n) = st_ref_pic_set(&mut b, 1, &[s0], 2, 16).unwrap();
        assert_eq!(n, 3);
        // dPoc: S1 entry 2-1 = +1 -> S1; deltaRps -1 itself -> S0; S0 entries -2, -4 -> S0
        assert_eq!(s1, StRps { neg: vec![(-1, true), (-2, true), (-4, true)], pos: vec![(1, true)] });
    }

    #[test]
    fn scaling_lists_default_copy_and_explicit() {
        let mut w = W::default();
        for size in 0..4 {
            let step = if size == 3 { 3 } else { 1 };
            let mut m = 0;
            while m < 6 {
                if size == 1 && m == 1 {
                    // explicit: all 20 (first delta +12 from 8, then 0)
                    w.u(1, 1).se(12);
                    for _ in 1..64 {
                        w.se(0);
                    }
                } else if size == 1 && m == 2 {
                    w.u(0, 1).ue(1); // copy of matrix 1
                } else if size == 2 && m == 0 {
                    w.u(1, 1).se(4).se(1); // DC 12, then 13 and onwards
                    for _ in 1..64 {
                        w.se(0);
                    }
                } else {
                    w.u(0, 1).ue(0); // default
                }
                m += step;
            }
        }
        let d = w.done();
        let s = scaling_list_data(&mut Bits::new(&d)).unwrap();
        assert_eq!(s.l4[0], [16; 16]);
        assert_eq!(s.l8[0][0], DEFAULT_8X8_INTRA);
        assert_eq!(s.l8[0][3], DEFAULT_8X8_INTER);
        assert_eq!(s.l8[0][1], [20; 64]);
        assert_eq!(s.l8[0][2], [20; 64]);
        assert_eq!((s.dc16[0], s.l8[1][0][0], s.l8[1][0][63]), (12, 13, 13));
        assert_eq!(s.dc32, [16; 6]);
    }

    fn sps_nal(w: u32, h: u32, bits: u32) -> Vec<u8> {
        let mut b = W::default();
        b.u(0, 4).u(0, 3).u(1, 1);
        // profile_tier_level: Main (1), compatibility flag 1, level 93
        b.u(0, 2).u(0, 1).u(1, 5).u(0x4000_0000, 32).u(0, 4).u(0, 32).u(0, 11).u(0, 1).u(93, 8);
        b.ue(0).ue(1).ue(w).ue(h).u(1, 1).ue(0).ue(0).ue(0).ue(4); // conformance window: 8 rows off the bottom
        b.ue(bits - 8).ue(bits - 8).ue(4).u(1, 1).ue(4).ue(2).ue(0);
        b.ue(0).ue(3).ue(0).ue(3).ue(1).ue(1); // 8x8 to 64x64 CTBs, 4x4 to 32x32 transforms
        b.u(0, 1).u(1, 1).u(1, 1).u(0, 1); // no scaling lists, amp, sao, no pcm
        b.ue(1).ue(1).ue(0).ue(0).u(1, 1); // one RPS: S0 = -1 used
        b.u(0, 1).u(1, 1).u(1, 1).u(0, 1); // no long-term, temporal mvp, strong intra smoothing, no vui
        b.u(0, 1);
        [vec![0x42, 0x01], b.done()].concat()
    }

    #[test]
    fn sps_and_pps_are_read() {
        let s = parse_sps(&sps_nal(1920, 1088, 10)).unwrap();
        assert_eq!((s.width, s.height, s.visible()), (1920, 1088, (0, 0, 1920, 1080)));
        assert_eq!((s.bit_depth_luma, s.log2_max_poc_lsb, s.dpb_frames(), s.max_num_reorder), (10, 8, 5, 2));
        assert_eq!((s.min_cb(), s.ctb_log2(), s.width_in_ctbs(), s.height_in_ctbs()), (8, 6, 30, 17));
        assert_eq!(s.st_rps, vec![StRps { neg: vec![(-1, true)], pos: vec![] }]);
        assert!(s.sao && s.amp && s.temporal_mvp && s.profile_idc == 1 && s.level_idc == 93);
        let mut params = Params::default();
        params.add(&sps_nal(1920, 1088, 8)).unwrap();
        let mut b = W::default();
        b.ue(0).ue(0).u(0, 1).u(0, 1).u(0, 3).u(1, 1).u(0, 1).ue(0).ue(0).se(-4);
        b.u(0, 1).u(0, 1).u(1, 1).ue(1).se(0).se(0).u(0, 1).u(0, 1).u(0, 1).u(0, 1).u(0, 1).u(1, 1);
        b.u(1, 1).u(1, 1).u(0, 1).u(0, 1).se(-1).se(2).u(0, 1).u(0, 1).ue(2).u(0, 1).u(0, 1);
        let pps = [vec![0x44, 0x01], b.done()].concat();
        params.add(&pps).unwrap();
        let p = params.pps(0).unwrap();
        assert!(p.sign_data_hiding && p.cu_qp_delta && p.entropy_coding_sync && p.loop_filter_across_slices);
        assert_eq!((p.init_qp_minus26, p.diff_cu_qp_delta_depth, p.beta_offset_div2, p.tc_offset_div2, p.log2_parallel_merge_level_minus2), (-4, 1, -1, 2, 2));
        // damage: every truncation is an error, not a panic
        let full = sps_nal(1920, 1088, 8);
        for cut in 2..full.len() - 1 {
            let _ = parse_sps(&full[..cut]);
        }
        assert!(parse_sps(&sps_nal(0, 1088, 8)).is_err());
    }

    fn pic_with(kind: u8, poc_lsb: i32, rps: StRps, sps: &Sps) -> Picture<'static> {
        Picture {
            nal: NalHeader { kind, layer: 0, tid: 0 },
            header: SliceHeader { first_in_pic: true, pic_output: true, poc_lsb, st_rps: rps, slice_type: if kind >= 16 { 2 } else { 0 }, ..Default::default() },
            sps: sps.clone(),
            pps: Pps::default(),
            slices: Vec::new(),
            intra: kind >= 16,
            after_eos: false,
        }
    }

    #[test]
    fn rps_marking_and_output_order_with_b_frames() {
        let sps = Sps { log2_max_poc_lsb: 8, max_dec_pic_buffering_minus1: 4, max_num_reorder: 2, ..Default::default() };
        let mut dpb = Dpb::new();
        let rps = |neg: &[i32], pos: &[i32]| StRps { neg: neg.iter().map(|&d| (d, true)).collect(), pos: pos.iter().map(|&d| (d, true)).collect() };
        // decode order I0 P4 B2 b1 b3 P8 (POC), output order 0 1 2 3 4 8
        let order: [(u8, i32, StRps); 6] = [
            (IDR_W_RADL, 0, rps(&[], &[])),
            (1, 4, rps(&[-4], &[])),
            (1, 2, rps(&[-2], &[2])),
            (0, 1, rps(&[-1], &[1, 3])),
            (0, 3, rps(&[-1, -3], &[1])),
            (1, 8, rps(&[-4, -6], &[])),
        ];
        let mut out = Vec::new();
        let mut held = 0i32;
        for (id, (kind, poc, set)) in order.into_iter().enumerate() {
            let mut done = Done::default();
            let p = pic_with(kind, poc, set, &sps);
            let cur = dpb.begin(&p, &mut done).unwrap().unwrap();
            assert_eq!(cur.poc, poc);
            assert_eq!(cur.missing, 0, "picture {poc}");
            if poc == 3 {
                // refs: 2 (before), 4 (after), 0 (before, -3) -> St lists hold indexes into refs
                assert_eq!(cur.before.len(), 2);
                assert_eq!(cur.refs[cur.after[0] as usize].poc, 4);
            }
            out.extend(done.output.iter().map(|f| f.poc));
            held -= done.released.len() as i32;
            let d = dpb.finish(&cur, id as u32, poc as i64);
            out.extend(d.output.iter().map(|f| f.poc));
            held += 1 - d.released.len() as i32;
        }
        let d = dpb.flush();
        out.extend(d.output.iter().map(|f| f.poc));
        held -= d.released.len() as i32;
        assert_eq!(out, vec![0, 1, 2, 3, 4, 8]);
        assert_eq!(held, 0, "every surface given back");
    }

    #[test]
    fn rasl_pictures_after_a_starting_cra_are_skipped() {
        let sps = Sps { log2_max_poc_lsb: 8, max_dec_pic_buffering_minus1: 4, max_num_reorder: 1, ..Default::default() };
        let mut dpb = Dpb::new();
        let mut done = Done::default();
        assert!(dpb.begin(&pic_with(1, 5, StRps::default(), &sps), &mut done).unwrap().is_none(), "before the first IRAP");
        let cra = dpb.begin(&pic_with(CRA_NUT, 8, StRps::default(), &sps), &mut done).unwrap().unwrap();
        assert_eq!(cra.poc, 8);
        dpb.finish(&cra, 0, 0);
        let rasl = pic_with(RASL_N, 6, StRps { neg: vec![(-2, true)], pos: vec![(2, true)] }, &sps);
        assert!(dpb.begin(&rasl, &mut done).unwrap().is_none());
        let trail = dpb.begin(&pic_with(1, 9, StRps { neg: vec![(-1, true)], pos: vec![] }, &sps), &mut done).unwrap().unwrap();
        assert_eq!((trail.poc, trail.missing, trail.refs.len()), (9, 0, 1));
    }

    #[test]
    fn hvcc_records_give_their_nal_units() {
        let mut d = vec![1, 1, 0x60, 0, 0, 0, 0x90, 0, 0, 0, 0, 0, 0x78, 0xF0, 0, 0xFC, 0xFD, 0xF8, 0xF8, 0, 0, 0x0F, 2];
        d.extend([0x20, 0, 1, 0, 3, 0x40, 0x01, 0xAA]);
        d.extend([0x21, 0, 2, 0, 2, 0x42, 0x01, 0, 2, 0x42, 0x01]);
        let c = parse_hvcc(&d).unwrap();
        assert_eq!(c.length_size, 4);
        assert_eq!(c.nals, vec![vec![0x40, 0x01, 0xAA], vec![0x42, 0x01], vec![0x42, 0x01]]);
        for cut in 0..d.len() {
            if cut != 23 {
                let _ = parse_hvcc(&d[..cut]);
            }
        }
        assert!(parse_hvcc(&d[..30]).is_err());
    }
}
