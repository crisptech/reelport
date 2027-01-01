//! Slice segment headers (H.265 7.3.6, 7.4.7): crate::hevc reads them up to slice_temporal_mvp_enabled_flag (the
//! part the graphics card path needs too); this reads the rest: SAO flags, the active reference counts and list
//! modification (7.3.6.2), mvd_l1_zero_flag, cabac_init_flag, the collocated picture, the weighted prediction
//! tables (7.3.6.3), the merge candidates, the QP and deblocking fields, entry points and the slice data's start.

use super::{bad, Result};
use crate::h264::Bits;
use crate::hevc::{self, NalHeader, Params, Pps, Sps};

pub const SLICE_B: u32 = 0;
pub const SLICE_P: u32 = 1;
pub const SLICE_I: u32 = 2;

/// Explicit weighted prediction for one list (7.4.7.3): per reference index, luma weight and offset, and per chroma
/// component weight and offset (offsets as coded, before the shift of 8.5.3.3.4.3).
#[derive(Clone, Debug, Default)]
pub struct Weights {
    pub luma: Vec<(i32, i32)>,
    pub chroma: Vec<[(i32, i32); 2]>,
}

#[derive(Clone, Debug, Default)]
pub struct SliceHeader {
    /// The part crate::hevc reads (for a dependent segment: its slice's).
    pub base: hevc::SliceHeader,
    pub first_in_pic: bool,
    pub dependent: bool,
    pub segment_address: u32,
    /// SliceAddrRs: the address of the independent segment this one belongs to.
    pub slice_addr: u32,
    pub slice_type: u32,
    pub sao_luma: bool,
    pub sao_chroma: bool,
    /// num_ref_idx_l0/l1_active_minus1 + 1 (0 for lists the slice has not).
    pub num_ref: [usize; 2],
    /// list_entry_lX when ref_pic_list_modification_flag_lX is set.
    pub list_entry: [Option<Vec<u8>>; 2],
    pub mvd_l1_zero: bool,
    pub cabac_init: bool,
    pub temporal_mvp: bool,
    pub collocated_from_l0: bool,
    pub collocated_ref_idx: usize,
    /// luma_log2_weight_denom and ChromaLog2WeightDenom, and the tables (Some for weighted slices).
    pub log2_wd: (u32, u32),
    pub weights: Option<[Weights; 2]>,
    pub max_merge: usize,
    /// SliceQpY.
    pub qp: i32,
    pub cb_qp_offset: i32,
    pub cr_qp_offset: i32,
    pub deblocking_disabled: bool,
    pub beta_offset_div2: i32,
    pub tc_offset_div2: i32,
    pub loop_filter_across_slices: bool,
    /// entry_point_offset_minus1 + 1 for each entry point, in bytes of the escaped NAL payload.
    pub entry_points: Vec<u32>,
    /// Where slice_segment_data( ) starts, in bytes of the RBSP (after the 2-byte NAL unit header is taken off).
    pub data_offset: usize,
}

impl SliceHeader {
    pub fn inter(&self) -> bool {
        self.slice_type != SLICE_I
    }

    /// initType (9.3.2.2): 0 for I slices; P 1 (2 with cabac_init_flag); B 2 (1 with cabac_init_flag).
    pub fn init_type(&self) -> usize {
        match self.slice_type {
            SLICE_I => 0,
            SLICE_P => 1 + self.cabac_init as usize,
            _ => 2 - self.cabac_init as usize,
        }
    }
}

fn ceil_log2(n: u32) -> u32 {
    if n <= 1 {
        0
    } else {
        32 - (n - 1).leading_zeros()
    }
}

/// NumPicTotalCurr (7-55): the pictures of the current RPS the current picture may refer to.
pub fn num_pic_total_curr(h: &hevc::SliceHeader) -> usize {
    h.st_rps.neg.iter().filter(|e| e.1).count() + h.st_rps.pos.iter().filter(|e| e.1).count() + h.lt.iter().filter(|e| e.1).count()
}

/// Parses a slice segment header from the RBSP of its NAL unit (`rbsp`: the payload after the 2-byte NAL unit header,
/// emulation prevention bytes taken out). `prev` is the header of the preceding independent segment of the same
/// picture (a dependent segment copies its fields).
pub fn parse(rbsp: &[u8], nal: NalHeader, params: &Params, prev: Option<&SliceHeader>) -> Result<(SliceHeader, Sps, Pps)> {
    let mut b = Bits::new(rbsp);
    let base = hevc::slice_header_bits(&mut b, nal, params)?;
    let pps = params.pps(base.pps_id).ok_or_else(|| bad("a slice refers to a missing PPS"))?;
    let sps = params.sps(pps.sps_id).ok_or_else(|| bad("a slice refers to a missing SPS"))?;
    let pic_ctbs = sps.width_in_ctbs() * sps.height_in_ctbs();
    if base.address >= pic_ctbs {
        return Err(bad("a slice starts outside its picture"));
    }
    let mut h = if base.dependent {
        let p = prev.ok_or_else(|| bad("a dependent slice segment has no slice before it"))?;
        if p.base.pps_id != base.pps_id {
            return Err(bad("a dependent slice segment names another PPS than its slice"));
        }
        let mut h = p.clone();
        h.first_in_pic = false;
        h.dependent = true;
        h.segment_address = base.address;
        h.entry_points.clear();
        h
    } else {
        let mut h = SliceHeader {
            first_in_pic: base.first_in_pic,
            segment_address: base.address,
            slice_addr: base.address,
            slice_type: base.slice_type,
            temporal_mvp: base.temporal_mvp,
            collocated_from_l0: true,
            ..Default::default()
        };
        let chroma = sps.chroma_format_idc != 0;
        if sps.sao {
            h.sao_luma = b.flag()?;
            if chroma {
                h.sao_chroma = b.flag()?;
            }
        }
        if h.inter() {
            h.num_ref = [pps.num_ref_idx_l0_default_minus1 as usize + 1, 0];
            if h.slice_type == SLICE_B {
                h.num_ref[1] = pps.num_ref_idx_l1_default_minus1 as usize + 1;
            }
            if b.flag()? {
                h.num_ref[0] = b.ue_max(14, "num_ref_idx_l0_active_minus1")? as usize + 1;
                if h.slice_type == SLICE_B {
                    h.num_ref[1] = b.ue_max(14, "num_ref_idx_l1_active_minus1")? as usize + 1;
                }
            }
            let total = num_pic_total_curr(&base);
            if total == 0 {
                return Err(bad("a P or B slice has no reference picture"));
            }
            if pps.lists_modification_present && total > 1 {
                let bits = ceil_log2(total as u32);
                for l in 0..1 + (h.slice_type == SLICE_B) as usize {
                    if b.flag()? {
                        let mut e = Vec::with_capacity(h.num_ref[l]);
                        for _ in 0..h.num_ref[l] {
                            let v = b.u(bits)?;
                            if v as usize >= total {
                                return Err(bad("list_entry names a picture the RPS has not"));
                            }
                            e.push(v as u8);
                        }
                        h.list_entry[l] = Some(e);
                    }
                }
            }
            if h.slice_type == SLICE_B {
                h.mvd_l1_zero = b.flag()?;
            }
            if pps.cabac_init_present {
                h.cabac_init = b.flag()?;
            }
            if h.temporal_mvp {
                if h.slice_type == SLICE_B {
                    h.collocated_from_l0 = b.flag()?;
                }
                let n = h.num_ref[if h.collocated_from_l0 { 0 } else { 1 }];
                if n > 1 {
                    h.collocated_ref_idx = b.ue_max(n as u32 - 1, "collocated_ref_idx")? as usize;
                }
            }
            if (pps.weighted_pred && h.slice_type == SLICE_P) || (pps.weighted_bipred && h.slice_type == SLICE_B) {
                pred_weight_table(&mut b, &mut h, chroma, sps.bit_depth_chroma as u32)?;
            }
            h.max_merge = 5 - b.ue_max(4, "five_minus_max_num_merge_cand")? as usize;
        }
        let qp_bd = 6 * (sps.bit_depth_luma as i32 - 8);
        h.qp = 26 + pps.init_qp_minus26 + b.se_range(-128, 128, "slice_qp_delta")?;
        if h.qp < -qp_bd || h.qp > 51 {
            return Err(bad("a slice has an impossible QP"));
        }
        if pps.slice_chroma_qp_offsets_present {
            h.cb_qp_offset = b.se_range(-12, 12, "slice_cb_qp_offset")?;
            h.cr_qp_offset = b.se_range(-12, 12, "slice_cr_qp_offset")?;
            if !(-12..=12).contains(&(pps.cb_qp_offset + h.cb_qp_offset)) || !(-12..=12).contains(&(pps.cr_qp_offset + h.cr_qp_offset)) {
                return Err(bad("a slice's chroma QP offsets are out of range"));
            }
        }
        let override_flag = pps.deblocking_override_enabled && b.flag()?;
        h.deblocking_disabled = pps.deblocking_disabled;
        h.beta_offset_div2 = pps.beta_offset_div2;
        h.tc_offset_div2 = pps.tc_offset_div2;
        if override_flag {
            h.deblocking_disabled = b.flag()?;
            if !h.deblocking_disabled {
                h.beta_offset_div2 = b.se_range(-6, 6, "slice_beta_offset_div2")?;
                h.tc_offset_div2 = b.se_range(-6, 6, "slice_tc_offset_div2")?;
            }
        }
        h.loop_filter_across_slices = pps.loop_filter_across_slices;
        if pps.loop_filter_across_slices && (h.sao_luma || h.sao_chroma || !h.deblocking_disabled) {
            h.loop_filter_across_slices = b.flag()?;
        }
        h
    };
    h.base = if base.dependent { h.base.clone() } else { base };
    if pps.tiles || pps.entropy_coding_sync {
        let n = b.ue_max(pic_ctbs, "num_entry_point_offsets")?;
        if n > 0 {
            let len = b.ue_max(31, "offset_len_minus1")? + 1;
            for _ in 0..n {
                h.entry_points.push(b.u(len)? + 1);
            }
        }
    }
    if pps.slice_header_extension_present {
        let len = b.ue_max(256, "slice_segment_header_extension_length")?;
        for _ in 0..len {
            b.u(8)?;
        }
    }
    // byte_alignment( ): a one bit, then zeros
    if b.u(1)? != 1 {
        return Err(bad("a slice header is damaged (no alignment bit)"));
    }
    while !b.pos().is_multiple_of(8) {
        b.u(1)?;
    }
    h.data_offset = b.pos() / 8;
    Ok((h, sps, pps))
}

/// pred_weight_table( ) (7.3.6.3, 7.4.7.3), for 8 to 10 bits without high_precision_offsets_enabled_flag.
fn pred_weight_table(b: &mut Bits, h: &mut SliceHeader, chroma: bool, bit_depth_c: u32) -> Result<()> {
    let luma_denom = b.ue_max(7, "luma_log2_weight_denom")?;
    let mut chroma_denom = luma_denom;
    if chroma {
        let d = luma_denom as i32 + b.se_range(-7, 7, "delta_chroma_log2_weight_denom")?;
        if !(0..=7).contains(&d) {
            return Err(bad("ChromaLog2WeightDenom out of range"));
        }
        chroma_denom = d as u32;
    }
    let _ = bit_depth_c;
    let half_c = 128i32; // WpOffsetHalfRangeC
    let mut out: [Weights; 2] = Default::default();
    for l in 0..1 + (h.slice_type == SLICE_B) as usize {
        let n = h.num_ref[l];
        // PicOrderCnt( RefPicListX[ i ] ) differs from the current picture's in every single-layer stream without
        // the current picture as a reference: every flag is present
        let mut lf = vec![false; n];
        for f in lf.iter_mut() {
            *f = b.flag()?;
        }
        let mut cf = vec![false; n];
        if chroma {
            for f in cf.iter_mut() {
                *f = b.flag()?;
            }
        }
        let w = &mut out[l];
        for i in 0..n {
            let mut luma = (1 << luma_denom, 0);
            if lf[i] {
                luma.0 += b.se_range(-128, 127, "delta_luma_weight")?;
                luma.1 = b.se_range(-128, 127, "luma_offset")?;
            }
            let mut c = [(1 << chroma_denom, 0); 2];
            if cf[i] {
                for cj in c.iter_mut() {
                    let wt = (1 << chroma_denom) + b.se_range(-128, 127, "delta_chroma_weight")?;
                    let d = b.se_range(-4 * half_c, 4 * half_c - 1, "delta_chroma_offset")?;
                    // (7-58)
                    let off = (half_c + d - ((half_c * wt) >> chroma_denom)).clamp(-half_c, half_c - 1);
                    *cj = (wt, off);
                }
            }
            w.luma.push(luma);
            w.chroma.push(c);
        }
    }
    h.log2_wd = (luma_denom, chroma_denom);
    h.weights = Some(out);
    Ok(())
}
