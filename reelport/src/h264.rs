//! H.264 (ITU-T H.264 / ISO/IEC 14496-10) syntax and the decoding process around the pixels: NAL units,
//! sequence and picture parameter sets, slice headers, picture order count (all three types), frame_num
//! gaps, decoded reference picture marking (sliding window and memory management control operations) and
//! output order (bumping). A hardware accelerator decodes the pixels; this module tracks what it needs: which
//! decoded pictures are references, their frame numbers and order counts, and when each can be shown.
//!
//! Frames only: field pictures (PAFF) are refused with an error; MBAFF frames go through (the accelerator
//! handles their macroblocks). Portable: no Windows types. Every read is bounds-checked; bad input gives an
//! error, never a panic.

pub type Result<T> = std::result::Result<T, String>;

pub const NAL_SLICE: u8 = 1;
pub const NAL_IDR: u8 = 5;
pub const NAL_SEI: u8 = 6;
pub const NAL_SPS: u8 = 7;
pub const NAL_PPS: u8 = 8;

// ---- bits --------------------------------------------------------------------------------------------------------
/// Removes emulation prevention bytes (0x000003 -> 0x0000) from a NAL unit's payload.
pub fn unescape(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

pub struct Bits<'a> {
    d: &'a [u8],
    pos: usize,
    /// Bit position of the rbsp_stop_one_bit (the last 1 bit), or 0 when there is none.
    end: usize,
}

impl<'a> Bits<'a> {
    pub fn new(d: &'a [u8]) -> Self {
        let end = d.iter().rposition(|&b| b != 0).map_or(0, |i| i * 8 + 7 - d[i].trailing_zeros() as usize);
        Bits { d, pos: 0, end }
    }

    pub fn u(&mut self, n: u32) -> Result<u32> {
        debug_assert!(n <= 32);
        if n == 0 {
            return Ok(0);
        }
        if self.pos + n as usize > self.d.len() * 8 {
            return Err("damaged stream: a header is cut off".into());
        }
        let mut v = 0u64;
        for _ in 0..n {
            let bit = (self.d[self.pos / 8] >> (7 - self.pos % 8)) & 1;
            v = (v << 1) | bit as u64;
            self.pos += 1;
        }
        Ok(v as u32)
    }

    pub fn flag(&mut self) -> Result<bool> {
        Ok(self.u(1)? == 1)
    }

    pub fn ue(&mut self) -> Result<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            if zeros > 31 {
                return Err("damaged stream: an Exp-Golomb code is too long".into());
            }
        }
        Ok(((1u64 << zeros) - 1 + self.u(zeros)? as u64) as u32)
    }

    pub fn se(&mut self) -> Result<i32> {
        let k = self.ue()? as i64;
        Ok(if k % 2 == 1 { (k + 1) / 2 } else { -(k / 2) } as i32)
    }

    /// ue(v) with a range check.
    pub fn ue_max(&mut self, max: u32, what: &str) -> Result<u32> {
        let v = self.ue()?;
        if v > max {
            return Err(format!("damaged stream: {what} = {v} (at most {max})"));
        }
        Ok(v)
    }

    pub fn se_range(&mut self, lo: i32, hi: i32, what: &str) -> Result<i32> {
        let v = self.se()?;
        if v < lo || v > hi {
            return Err(format!("damaged stream: {what} = {v} (range {lo}..{hi})"));
        }
        Ok(v)
    }

    /// more_rbsp_data(): bits left before the stop bit.
    pub fn more_data(&self) -> bool {
        self.pos < self.end
    }

    /// Bits read so far.
    pub fn pos(&self) -> usize {
        self.pos
    }
}

// ---- NAL units -------------------------------------------------------------------------------------------------
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NalHeader {
    pub ref_idc: u8,
    pub kind: u8,
}

pub fn nal_header(nal: &[u8]) -> Result<NalHeader> {
    let b = *nal.first().ok_or("damaged stream: an empty NAL unit")?;
    if b & 0x80 != 0 {
        return Err("damaged stream: forbidden_zero_bit set".into());
    }
    Ok(NalHeader { ref_idc: (b >> 5) & 3, kind: b & 0x1f })
}

// ---- scaling lists -----------------------------------------------------------------------------------------------
pub const FLAT_4X4: [u8; 16] = [16; 16];
pub const FLAT_8X8: [u8; 64] = [16; 64];
// Table 7-3 and 7-4, in the order the lists are coded (zig-zag scan)
pub const DEFAULT_4X4_INTRA: [u8; 16] = [6, 13, 13, 20, 20, 20, 28, 28, 28, 28, 32, 32, 32, 37, 37, 42];
pub const DEFAULT_4X4_INTER: [u8; 16] = [10, 14, 14, 20, 20, 20, 24, 24, 24, 24, 27, 27, 27, 30, 30, 34];
pub const DEFAULT_8X8_INTRA: [u8; 64] = [
    6, 10, 10, 13, 11, 13, 16, 16, 16, 16, 18, 18, 18, 18, 18, 23, 23, 23, 23, 23, 23, 25, 25, 25, 25, 25, 25, 25, 27,
    27, 27, 27, 27, 27, 27, 27, 29, 29, 29, 29, 29, 29, 29, 31, 31, 31, 31, 31, 31, 33, 33, 33, 33, 33, 36, 36, 36, 36,
    38, 38, 38, 40, 40, 42,
];
pub const DEFAULT_8X8_INTER: [u8; 64] = [
    9, 13, 13, 15, 13, 15, 17, 17, 17, 17, 19, 19, 19, 19, 19, 21, 21, 21, 21, 21, 21, 22, 22, 22, 22, 22, 22, 22, 24,
    24, 24, 24, 24, 24, 24, 24, 25, 25, 25, 25, 25, 25, 25, 27, 27, 27, 27, 27, 27, 28, 28, 28, 28, 28, 30, 30, 30, 30,
    32, 32, 32, 33, 33, 35,
];

/// Scaling matrices in coded (zig-zag) order: six 4x4 lists (Y, Cb, Cr intra; Y, Cb, Cr inter) and six 8x8
/// lists (Y intra, Y inter, then Cb and Cr for 4:4:4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scaling {
    pub l4: [[u8; 16]; 6],
    pub l8: [[u8; 64]; 6],
}

impl Default for Scaling {
    fn default() -> Self {
        Scaling { l4: [FLAT_4X4; 6], l8: [FLAT_8X8; 6] }
    }
}

/// One scaling_list(): Some(list) as coded, or None when it says "use the default".
fn scaling_list<const N: usize>(b: &mut Bits) -> Result<Option<[u8; N]>> {
    let mut list = [0u8; N];
    let (mut last, mut next) = (8i32, 8i32);
    for (j, v) in list.iter_mut().enumerate() {
        if next != 0 {
            let delta = b.se_range(-128, 127, "delta_scale")?;
            next = (last + delta + 256) % 256;
            if j == 0 && next == 0 {
                return Ok(None);
            }
        }
        *v = if next == 0 { last } else { next } as u8;
        last = *v as i32;
    }
    Ok(Some(list))
}

/// Reads the scaling lists of an SPS (fall-back rule A, `base` None) or a PPS (rule B, `base` the SPS's).
fn read_scaling(b: &mut Bits, count8: usize, base: Option<&Scaling>) -> Result<Scaling> {
    let mut s = Scaling::default();
    for i in 0..6 {
        let present = b.flag()?;
        let coded = if present { Some(scaling_list::<16>(b)?) } else { None };
        s.l4[i] = match coded {
            Some(Some(l)) => l,
            Some(None) => if i < 3 { DEFAULT_4X4_INTRA } else { DEFAULT_4X4_INTER },
            None => match (i, base) {
                (0, Some(sps)) => sps.l4[0],
                (3, Some(sps)) => sps.l4[3],
                (0, None) => DEFAULT_4X4_INTRA,
                (3, None) => DEFAULT_4X4_INTER,
                _ => s.l4[i - 1],
            },
        };
    }
    for i in 0..count8 {
        let present = b.flag()?;
        let coded = if present { Some(scaling_list::<64>(b)?) } else { None };
        s.l8[i] = match coded {
            Some(Some(l)) => l,
            Some(None) => if i % 2 == 0 { DEFAULT_8X8_INTRA } else { DEFAULT_8X8_INTER },
            None => match (i, base) {
                (0 | 1, Some(sps)) => sps.l8[i],
                (0, None) => DEFAULT_8X8_INTRA,
                (1, None) => DEFAULT_8X8_INTER,
                _ => s.l8[i - 2],
            },
        };
    }
    if count8 < 6 {
        // lists not coded at all (4:2:0 has two) keep their fall-back too
        for i in count8.max(2)..6 {
            s.l8[i] = s.l8[i - 2];
        }
    }
    Ok(s)
}

// ---- sequence parameter set --------------------------------------------------------------------------------------
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Vui {
    pub full_range: bool,
    /// video_signal_type_present_flag: the VUI gives the range (and the format) at all.
    pub range_given: bool,
    pub colour_primaries: u8,
    pub transfer: u8,
    /// matrix_coefficients (2 = unspecified when absent)
    pub matrix: u8,
    pub colour_described: bool,
    /// chroma_sample_loc_type_top_field: where a colour sample lies (0, in line with the left pixel, when absent).
    pub siting: u8,
    pub timing: Option<(u32, u32)>,
    pub max_num_reorder_frames: Option<u32>,
    pub max_dec_frame_buffering: Option<u32>,
    /// The sample aspect ratio (aspect_ratio_idc, Table E-1; None when unspecified).
    pub sar: Option<crate::shape::Sar>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sps {
    pub profile_idc: u8,
    pub constraint_flags: u8,
    pub level_idc: u8,
    pub id: u8,
    pub chroma_format_idc: u8,
    pub separate_colour_plane: bool,
    pub bit_depth_luma: u8,
    pub bit_depth_chroma: u8,
    pub transform_bypass: bool,
    pub scaling: Option<Scaling>,
    pub log2_max_frame_num: u8,
    pub poc_type: u8,
    pub log2_max_poc_lsb: u8,
    pub delta_pic_order_always_zero: bool,
    pub offset_for_non_ref_pic: i32,
    pub offset_for_top_to_bottom_field: i32,
    pub offset_for_ref_frame: Vec<i32>,
    pub max_num_ref_frames: u32,
    pub gaps_allowed: bool,
    pub width_mbs: u32,
    pub height_map_units: u32,
    pub frame_mbs_only: bool,
    pub mb_adaptive_frame_field: bool,
    pub direct_8x8_inference: bool,
    /// left, right, top, bottom in luma samples
    pub crop: (u32, u32, u32, u32),
    pub vui: Vui,
}

impl Sps {
    pub fn height_mbs(&self) -> u32 {
        (2 - self.frame_mbs_only as u32) * self.height_map_units
    }
    pub fn max_frame_num(&self) -> u32 {
        1 << self.log2_max_frame_num
    }
    pub fn coded_size(&self) -> (u32, u32) {
        (self.width_mbs * 16, self.height_mbs() * 16)
    }
    /// The visible picture (x, y, w, h) inside the coded one.
    pub fn visible(&self) -> (u32, u32, u32, u32) {
        let (w, h) = self.coded_size();
        let (cx, cy) = match (self.chroma_format_idc, self.separate_colour_plane) {
            (1, false) => (2, 2),
            (2, false) => (2, 1),
            _ => (1, 1),
        };
        let cy = cy * (2 - self.frame_mbs_only as u32);
        let (l, r, t, b) = self.crop;
        let (x, y) = (l * cx, t * cy);
        (x, y, w.saturating_sub(x + r * cx).max(1), h.saturating_sub(y + b * cy).max(1))
    }
    /// The level's MaxDpbMbs (Table A-1).
    fn max_dpb_mbs(&self) -> u32 {
        let level_1b = self.level_idc == 11 && self.constraint_flags & 0x10 != 0 && matches!(self.profile_idc, 66 | 77 | 88);
        match self.level_idc {
            _ if level_1b => 396,
            0..=10 => 396,
            11 => 900,
            12 | 13 | 20 => 2376,
            21 => 4752,
            22 | 30 => 8100,
            31 => 18000,
            32 => 20480,
            40 | 41 => 32768,
            42 => 34816,
            50 => 110400,
            51 | 52 => 184320,
            _ => 696320,
        }
    }
    /// Frames the decoded picture buffer holds.
    pub fn dpb_frames(&self) -> u32 {
        let by_level = self.max_dpb_mbs() / (self.width_mbs * self.height_mbs()).max(1);
        let size = self.vui.max_dec_frame_buffering.unwrap_or(by_level.min(16));
        size.max(self.max_num_ref_frames).clamp(1, 16)
    }
    /// Frames that may wait for output after decoding (how far display order can trail decoding order).
    pub fn reorder_frames(&self) -> u32 {
        match self.vui.max_num_reorder_frames {
            Some(n) => n.min(self.dpb_frames()),
            // Baseline and the intra profiles have no B slices; the rest may reorder up to the DPB size
            None if matches!(self.profile_idc, 66 | 44) || self.constraint_flags & 0x10 != 0 && matches!(self.profile_idc, 110 | 122 | 244) => 0,
            None => self.dpb_frames(),
        }
    }
}

const HIGH_PROFILES: [u8; 13] = [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135];

pub fn parse_sps(nal: &[u8]) -> Result<Sps> {
    let rbsp = unescape(nal.get(1..).ok_or("damaged stream: empty SPS")?);
    let mut b = Bits::new(&rbsp);
    let mut s = Sps { profile_idc: b.u(8)? as u8, constraint_flags: b.u(8)? as u8, level_idc: b.u(8)? as u8, ..Default::default() };
    s.id = b.ue_max(31, "seq_parameter_set_id")? as u8;
    s.chroma_format_idc = 1;
    s.bit_depth_luma = 8;
    s.bit_depth_chroma = 8;
    if HIGH_PROFILES.contains(&s.profile_idc) {
        s.chroma_format_idc = b.ue_max(3, "chroma_format_idc")? as u8;
        if s.chroma_format_idc == 3 {
            s.separate_colour_plane = b.flag()?;
        }
        s.bit_depth_luma = 8 + b.ue_max(6, "bit_depth_luma_minus8")? as u8;
        s.bit_depth_chroma = 8 + b.ue_max(6, "bit_depth_chroma_minus8")? as u8;
        s.transform_bypass = b.flag()?;
        if b.flag()? {
            let count8 = if s.chroma_format_idc == 3 { 6 } else { 2 };
            s.scaling = Some(read_scaling(&mut b, count8, None)?);
        }
    }
    s.log2_max_frame_num = 4 + b.ue_max(12, "log2_max_frame_num_minus4")? as u8;
    s.poc_type = b.ue_max(2, "pic_order_cnt_type")? as u8;
    match s.poc_type {
        0 => s.log2_max_poc_lsb = 4 + b.ue_max(12, "log2_max_pic_order_cnt_lsb_minus4")? as u8,
        1 => {
            s.delta_pic_order_always_zero = b.flag()?;
            s.offset_for_non_ref_pic = b.se()?;
            s.offset_for_top_to_bottom_field = b.se()?;
            let n = b.ue_max(255, "num_ref_frames_in_pic_order_cnt_cycle")?;
            for _ in 0..n {
                s.offset_for_ref_frame.push(b.se()?);
            }
        }
        _ => {}
    }
    s.max_num_ref_frames = b.ue_max(16, "max_num_ref_frames")?;
    s.gaps_allowed = b.flag()?;
    s.width_mbs = b.ue_max(1023, "pic_width_in_mbs_minus1")? + 1;
    s.height_map_units = b.ue_max(1023, "pic_height_in_map_units_minus1")? + 1;
    s.frame_mbs_only = b.flag()?;
    if !s.frame_mbs_only {
        s.mb_adaptive_frame_field = b.flag()?;
    }
    s.direct_8x8_inference = b.flag()?;
    if b.flag()? {
        s.crop = (b.ue_max(8192, "crop")?, b.ue_max(8192, "crop")?, b.ue_max(8192, "crop")?, b.ue_max(8192, "crop")?);
    }
    s.vui.matrix = 2;
    s.vui.colour_primaries = 2;
    s.vui.transfer = 2;
    if b.flag()? {
        parse_vui(&mut b, &mut s.vui)?;
    }
    Ok(s)
}

fn parse_hrd(b: &mut Bits) -> Result<()> {
    let cpb = b.ue_max(31, "cpb_cnt_minus1")? + 1;
    b.u(8)?;
    for _ in 0..cpb {
        b.ue()?;
        b.ue()?;
        b.flag()?;
    }
    b.u(20)?;
    Ok(())
}

fn parse_vui(b: &mut Bits, v: &mut Vui) -> Result<()> {
    if b.flag()? {
        let idc = b.u(8)? as u8;
        let ext = if idc == 255 { (b.u(16)?, b.u(16)?) } else { (0, 0) };
        v.sar = crate::shape::sar_of_idc(idc, ext);
    }
    if b.flag()? {
        b.flag()?;
    }
    if b.flag()? {
        b.u(3)?;
        v.range_given = true;
        v.full_range = b.flag()?;
        if b.flag()? {
            v.colour_described = true;
            v.colour_primaries = b.u(8)? as u8;
            v.transfer = b.u(8)? as u8;
            v.matrix = b.u(8)? as u8;
        }
    }
    if b.flag()? {
        v.siting = b.ue()?.min(5) as u8;
        b.ue()?;
    }
    if b.flag()? {
        let units = b.u(32)?;
        let scale = b.u(32)?;
        b.flag()?;
        v.timing = Some((units, scale));
    }
    let nal_hrd = b.flag()?;
    if nal_hrd {
        parse_hrd(b)?;
    }
    let vcl_hrd = b.flag()?;
    if vcl_hrd {
        parse_hrd(b)?;
    }
    if nal_hrd || vcl_hrd {
        b.flag()?;
    }
    b.flag()?;
    if b.flag()? {
        b.flag()?;
        b.ue()?;
        b.ue()?;
        b.ue()?;
        b.ue()?;
        v.max_num_reorder_frames = Some(b.ue_max(16, "max_num_reorder_frames")?);
        v.max_dec_frame_buffering = Some(b.ue_max(16, "max_dec_frame_buffering")?);
    }
    Ok(())
}

// ---- picture parameter set ---------------------------------------------------------------------------------------
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pps {
    pub id: u8,
    pub sps_id: u8,
    pub entropy_coding_mode: bool,
    pub bottom_field_pic_order_in_frame_present: bool,
    pub num_slice_groups: u32,
    pub slice_group_map_type: u32,
    pub slice_group_change_rate: u32,
    pub num_ref_idx_l0_default: u32,
    pub num_ref_idx_l1_default: u32,
    pub weighted_pred: bool,
    pub weighted_bipred_idc: u8,
    pub pic_init_qp_minus26: i32,
    pub pic_init_qs_minus26: i32,
    pub chroma_qp_index_offset: i32,
    pub second_chroma_qp_index_offset: i32,
    pub deblocking_filter_control_present: bool,
    pub constrained_intra_pred: bool,
    pub redundant_pic_cnt_present: bool,
    pub transform_8x8_mode: bool,
    /// The lists this picture uses (the PPS's own, or else the SPS's, or flat).
    pub scaling: Scaling,
}

/// Parses a PPS; needs its SPS for the scaling list fall-back and the chroma format.
pub fn parse_pps(nal: &[u8], sps_of: impl Fn(u8) -> Option<Sps>) -> Result<Pps> {
    let rbsp = unescape(nal.get(1..).ok_or("damaged stream: empty PPS")?);
    let mut b = Bits::new(&rbsp);
    let mut p = Pps { id: b.ue_max(255, "pic_parameter_set_id")? as u8, ..Default::default() };
    p.sps_id = b.ue_max(31, "seq_parameter_set_id")? as u8;
    let sps = sps_of(p.sps_id).ok_or_else(|| format!("damaged stream: PPS {} names SPS {}, which is missing", p.id, p.sps_id))?;
    p.entropy_coding_mode = b.flag()?;
    p.bottom_field_pic_order_in_frame_present = b.flag()?;
    p.num_slice_groups = b.ue_max(7, "num_slice_groups_minus1")? + 1;
    if p.num_slice_groups > 1 {
        p.slice_group_map_type = b.ue_max(6, "slice_group_map_type")?;
        let groups = p.num_slice_groups;
        match p.slice_group_map_type {
            0 => {
                for _ in 0..groups {
                    b.ue()?;
                }
            }
            2 => {
                for _ in 0..groups - 1 {
                    b.ue()?;
                    b.ue()?;
                }
            }
            3..=5 => {
                b.flag()?;
                p.slice_group_change_rate = b.ue()? + 1;
            }
            6 => {
                let units = b.ue_max(sps.width_mbs * sps.height_map_units, "pic_size_in_map_units_minus1")? + 1;
                let bits = 32 - (groups - 1).leading_zeros();
                for _ in 0..units {
                    b.u(bits)?;
                }
            }
            _ => {}
        }
    }
    p.num_ref_idx_l0_default = b.ue_max(31, "num_ref_idx_l0_default_active_minus1")? + 1;
    p.num_ref_idx_l1_default = b.ue_max(31, "num_ref_idx_l1_default_active_minus1")? + 1;
    p.weighted_pred = b.flag()?;
    p.weighted_bipred_idc = b.u(2)? as u8;
    if p.weighted_bipred_idc == 3 {
        return Err("damaged stream: weighted_bipred_idc 3".into());
    }
    p.pic_init_qp_minus26 = b.se_range(-26 - 6 * (sps.bit_depth_luma as i32 - 8), 25, "pic_init_qp_minus26")?;
    p.pic_init_qs_minus26 = b.se_range(-26, 25, "pic_init_qs_minus26")?;
    p.chroma_qp_index_offset = b.se_range(-12, 12, "chroma_qp_index_offset")?;
    p.deblocking_filter_control_present = b.flag()?;
    p.constrained_intra_pred = b.flag()?;
    p.redundant_pic_cnt_present = b.flag()?;
    p.second_chroma_qp_index_offset = p.chroma_qp_index_offset;
    let base = sps.scaling.clone().unwrap_or_default();
    p.scaling = base.clone();
    if b.more_data() {
        p.transform_8x8_mode = b.flag()?;
        if b.flag()? {
            let count8 = if p.transform_8x8_mode { if sps.chroma_format_idc == 3 { 6 } else { 2 } } else { 0 };
            // rule B falls back to the SPS's lists; with no SPS lists those are the rule A defaults
            let fallback = sps.scaling.clone().unwrap_or(Scaling {
                l4: [DEFAULT_4X4_INTRA, DEFAULT_4X4_INTRA, DEFAULT_4X4_INTRA, DEFAULT_4X4_INTER, DEFAULT_4X4_INTER, DEFAULT_4X4_INTER],
                l8: [DEFAULT_8X8_INTRA, DEFAULT_8X8_INTER, DEFAULT_8X8_INTRA, DEFAULT_8X8_INTER, DEFAULT_8X8_INTRA, DEFAULT_8X8_INTER],
            });
            p.scaling = read_scaling(&mut b, count8, Some(&fallback))?;
        }
        p.second_chroma_qp_index_offset = b.se_range(-12, 12, "second_chroma_qp_index_offset")?;
    }
    Ok(p)
}

// ---- slice header ------------------------------------------------------------------------------------------------
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mmco {
    /// 1: a short-term picture (difference_of_pic_nums_minus1) is no longer a reference
    ShortUnused(u32),
    /// 2: a long-term picture (long_term_pic_num) is no longer a reference
    LongUnused(u32),
    /// 3: a short-term picture becomes long-term (difference_of_pic_nums_minus1, long_term_frame_idx)
    ShortToLong(u32, u32),
    /// 4: max_long_term_frame_idx_plus1
    MaxLong(u32),
    /// 5: everything is unused
    Reset,
    /// 6: the current picture becomes long-term (long_term_frame_idx)
    CurrentLong(u32),
}

/// pred_weight_table() (7.3.3.2): per list and reference index, Some((weight, offset)) when coded (the
/// default 2^denom, 0 otherwise); chroma has one pair per component.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PredWeights {
    pub luma_log2_denom: u32,
    pub chroma_log2_denom: u32,
    pub luma: [Vec<Option<(i32, i32)>>; 2],
    #[allow(clippy::type_complexity)]
    pub chroma: [Vec<Option<[(i32, i32); 2]>>; 2],
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SliceHeader {
    pub first_mb: u32,
    /// 0 P, 1 B, 2 I, 3 SP, 4 SI
    pub slice_type: u8,
    pub pps_id: u8,
    pub frame_num: u32,
    pub field_pic: bool,
    pub bottom_field: bool,
    pub idr_pic_id: u32,
    pub poc_lsb: u32,
    pub delta_poc_bottom: i32,
    pub delta_poc: [i32; 2],
    pub redundant_pic_cnt: u32,
    pub num_ref_idx_l0: u32,
    pub num_ref_idx_l1: u32,
    pub no_output_of_prior_pics: bool,
    pub long_term_reference: bool,
    pub adaptive_marking: bool,
    pub mmco: Vec<Mmco>,
    /// direct_spatial_mv_pred_flag (B slices).
    pub direct_spatial: bool,
    /// ref_pic_list_modification(): (modification_of_pic_nums_idc, value) per list.
    pub modifications: [Vec<(u32, u32)>; 2],
    pub weights: Option<Box<PredWeights>>,
    pub cabac_init_idc: u8,
    pub qp_delta: i32,
    /// disable_deblocking_filter_idc and the filter offsets (FilterOffsetA/B, already doubled).
    pub disable_deblocking: u8,
    pub alpha_offset: i32,
    pub beta_offset: i32,
    /// Bit position of slice_data() in the RBSP the header was parsed from.
    pub data_bit: usize,
}

impl SliceHeader {
    pub fn is_intra(&self) -> bool {
        matches!(self.slice_type, 2 | 4)
    }
    /// num_ref_idx_lX_active_minus1 + 1 for list 0 or 1.
    pub fn num_ref(&self, list: usize) -> u32 {
        if list == 0 {
            self.num_ref_idx_l0
        } else {
            self.num_ref_idx_l1
        }
    }
    pub fn has_mmco5(&self) -> bool {
        self.mmco.contains(&Mmco::Reset)
    }
}

pub fn parse_slice_header(nal: &[u8], sps_of: impl Fn(u8) -> Option<Sps>, pps_of: impl Fn(u8) -> Option<Pps>) -> Result<SliceHeader> {
    let h = nal_header(nal)?;
    // the header is near the start: unescaping the first 2 KB is enough
    let rbsp = unescape(&nal[1..nal.len().min(2048)]);
    header_inner(h, &rbsp, sps_of, pps_of, false)
}

/// The whole slice header from the slice's RBSP (the NAL unit after its header byte, unescaped);
/// `data_bit` tells where slice_data() starts.
pub fn parse_slice_header_rbsp(h: NalHeader, rbsp: &[u8], sps_of: impl Fn(u8) -> Option<Sps>, pps_of: impl Fn(u8) -> Option<Pps>) -> Result<SliceHeader> {
    header_inner(h, rbsp, sps_of, pps_of, true)
}

fn header_inner(h: NalHeader, rbsp: &[u8], sps_of: impl Fn(u8) -> Option<Sps>, pps_of: impl Fn(u8) -> Option<Pps>, strict: bool) -> Result<SliceHeader> {
    let mut b = Bits::new(rbsp);
    let mut s = SliceHeader { first_mb: b.ue()?, ..Default::default() };
    let st = b.ue_max(9, "slice_type")?;
    s.slice_type = (st % 5) as u8;
    s.pps_id = b.ue_max(255, "pic_parameter_set_id")? as u8;
    let pps = pps_of(s.pps_id).ok_or_else(|| format!("damaged stream: a slice names PPS {}, which is missing", s.pps_id))?;
    let sps = sps_of(pps.sps_id).ok_or_else(|| format!("damaged stream: PPS {} names SPS {}, which is missing", pps.id, pps.sps_id))?;
    if s.first_mb >= sps.width_mbs * sps.height_mbs() {
        return Err(format!("damaged stream: first_mb_in_slice {} outside the picture", s.first_mb));
    }
    if sps.separate_colour_plane {
        b.u(2)?;
    }
    s.frame_num = b.u(sps.log2_max_frame_num as u32)?;
    if !sps.frame_mbs_only {
        s.field_pic = b.flag()?;
        if s.field_pic {
            s.bottom_field = b.flag()?;
        }
    }
    let idr = h.kind == NAL_IDR;
    if idr {
        s.idr_pic_id = b.ue_max(65535, "idr_pic_id")?;
    }
    if sps.poc_type == 0 {
        s.poc_lsb = b.u(sps.log2_max_poc_lsb as u32)?;
        if pps.bottom_field_pic_order_in_frame_present && !s.field_pic {
            s.delta_poc_bottom = b.se()?;
        }
    }
    if sps.poc_type == 1 && !sps.delta_pic_order_always_zero {
        s.delta_poc[0] = b.se()?;
        if pps.bottom_field_pic_order_in_frame_present && !s.field_pic {
            s.delta_poc[1] = b.se()?;
        }
    }
    if pps.redundant_pic_cnt_present {
        s.redundant_pic_cnt = b.ue_max(127, "redundant_pic_cnt")?;
    }
    let (p, bslice) = (matches!(s.slice_type, 0 | 3), s.slice_type == 1);
    if bslice {
        s.direct_spatial = b.flag()?;
    }
    s.num_ref_idx_l0 = pps.num_ref_idx_l0_default;
    s.num_ref_idx_l1 = pps.num_ref_idx_l1_default;
    if p || bslice {
        if b.flag()? {
            s.num_ref_idx_l0 = b.ue_max(31, "num_ref_idx_l0_active_minus1")? + 1;
            if bslice {
                s.num_ref_idx_l1 = b.ue_max(31, "num_ref_idx_l1_active_minus1")? + 1;
            }
        }
        // ref_pic_list_modification()
        for list in 0..(1 + bslice as usize) {
            if b.flag()? {
                for n in 0.. {
                    let idc = b.ue_max(5, "modification_of_pic_nums_idc")?;
                    if idc == 3 {
                        break;
                    }
                    if n > 32 {
                        return Err("damaged stream: too many reference list modifications".into());
                    }
                    let v = b.ue()?;
                    s.modifications[list].push((idc, v));
                }
            }
        }
    }
    if (pps.weighted_pred && p) || (pps.weighted_bipred_idc == 1 && bslice) {
        // pred_weight_table()
        let mut w = PredWeights { luma_log2_denom: b.ue_max(7, "luma_log2_weight_denom")?, ..Default::default() };
        let chroma = sps.chroma_format_idc != 0 && !sps.separate_colour_plane;
        if chroma {
            w.chroma_log2_denom = b.ue_max(7, "chroma_log2_weight_denom")?;
        }
        for list in 0..(1 + bslice as usize) {
            let n = if list == 0 { s.num_ref_idx_l0 } else { s.num_ref_idx_l1 };
            for _ in 0..n {
                let l = if b.flag()? { Some((b.se_range(-128, 127, "luma_weight")?, b.se_range(-128, 127, "luma_offset")?)) } else { None };
                w.luma[list].push(l);
                let c = if chroma && b.flag()? {
                    let mut c = [(0, 0); 2];
                    for v in &mut c {
                        *v = (b.se_range(-128, 127, "chroma_weight")?, b.se_range(-128, 127, "chroma_offset")?);
                    }
                    Some(c)
                } else {
                    None
                };
                w.chroma[list].push(c);
            }
        }
        s.weights = Some(Box::new(w));
    }
    if h.ref_idc != 0 {
        // dec_ref_pic_marking()
        if idr {
            s.no_output_of_prior_pics = b.flag()?;
            s.long_term_reference = b.flag()?;
        } else {
            s.adaptive_marking = b.flag()?;
            if s.adaptive_marking {
                loop {
                    let op = b.ue_max(6, "memory_management_control_operation")?;
                    if op == 0 {
                        break;
                    }
                    if s.mmco.len() >= 66 {
                        return Err("damaged stream: too many memory management operations".into());
                    }
                    s.mmco.push(match op {
                        1 => Mmco::ShortUnused(b.ue()?),
                        2 => Mmco::LongUnused(b.ue()?),
                        3 => {
                            let d = b.ue()?;
                            Mmco::ShortToLong(d, b.ue_max(15, "long_term_frame_idx")?)
                        }
                        4 => Mmco::MaxLong(b.ue_max(16, "max_long_term_frame_idx_plus1")?),
                        5 => Mmco::Reset,
                        _ => Mmco::CurrentLong(b.ue_max(15, "long_term_frame_idx")?),
                    });
                }
            }
        }
    }
    // the rest only matters to a decoder that parses slice data itself (the 2 KB prefix may cut it off)
    let tail = |b: &mut Bits, s: &mut SliceHeader| -> Result<()> {
        if pps.entropy_coding_mode && !s.is_intra() {
            s.cabac_init_idc = b.ue_max(2, "cabac_init_idc")? as u8;
        }
        s.qp_delta = b.se_range(-87, 77, "slice_qp_delta")?;
        if matches!(s.slice_type, 3 | 4) {
            if s.slice_type == 3 {
                b.flag()?;
            }
            b.se()?;
        }
        if pps.deblocking_filter_control_present {
            s.disable_deblocking = b.ue_max(2, "disable_deblocking_filter_idc")? as u8;
            if s.disable_deblocking != 1 {
                s.alpha_offset = 2 * b.se_range(-6, 6, "slice_alpha_c0_offset_div2")?;
                s.beta_offset = 2 * b.se_range(-6, 6, "slice_beta_offset_div2")?;
            }
        }
        if pps.num_slice_groups > 1 && (3..=5).contains(&pps.slice_group_map_type) {
            let units = sps.width_mbs * sps.height_map_units;
            let n = units.div_ceil(pps.slice_group_change_rate.max(1)) + 1;
            b.u(32 - (n - 1).max(1).leading_zeros())?;
        }
        s.data_bit = b.pos;
        Ok(())
    };
    let r = tail(&mut b, &mut s);
    if strict {
        r?;
    }
    Ok(s)
}

// ---- picture order count -----------------------------------------------------------------------------------------
/// What POC decoding remembers between pictures (8.2.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PocState {
    prev_msb: i32,
    prev_lsb: i32,
    prev_frame_num_offset: i32,
    prev_frame_num: u32,
    /// The previous picture had memory_management_control_operation 5.
    prev_had_mmco5: bool,
}

/// Top and bottom field order counts of a frame, and its FrameNumOffset (types 1 and 2). The arguments are
/// the slice header fields 8.2.1 names, kept apart so the tests can state them directly.
#[allow(clippy::too_many_arguments)]
pub fn picture_order_count(
    sps: &Sps,
    st: &mut PocState,
    idr: bool,
    ref_idc: u8,
    frame_num: u32,
    lsb: u32,
    delta_bottom: i32,
    delta: [i32; 2],
) -> (i32, i32, i32) {
    let max_frame_num = sps.max_frame_num() as i32;
    let frame_num_offset = if idr {
        0
    } else {
        let prev = if st.prev_had_mmco5 { 0 } else { st.prev_frame_num_offset };
        if st.prev_frame_num > frame_num { prev.wrapping_add(max_frame_num) } else { prev }
    };
    let (top, bottom) = match sps.poc_type {
        0 => {
            let (pmsb, plsb) = if idr { (0, 0) } else { (st.prev_msb, st.prev_lsb) };
            let max_lsb = 1i32 << sps.log2_max_poc_lsb;
            let lsb = lsb as i32;
            let msb = if lsb < plsb && plsb - lsb >= max_lsb / 2 {
                pmsb.wrapping_add(max_lsb)
            } else if lsb > plsb && lsb - plsb > max_lsb / 2 {
                pmsb.wrapping_sub(max_lsb)
            } else {
                pmsb
            };
            let top = msb.wrapping_add(lsb);
            if ref_idc != 0 {
                st.prev_msb = msb;
                st.prev_lsb = lsb;
            }
            (top, top.wrapping_add(delta_bottom))
        }
        1 => {
            let n = sps.offset_for_ref_frame.len() as i32;
            let mut abs = if n != 0 { frame_num_offset.wrapping_add(frame_num as i32) } else { 0 };
            if ref_idc == 0 && abs > 0 {
                abs -= 1;
            }
            let delta_cycle: i32 = sps.offset_for_ref_frame.iter().fold(0i32, |a, &b| a.wrapping_add(b));
            let mut expected = 0i32;
            if abs > 0 {
                let cycle = (abs - 1) / n;
                let in_cycle = (abs - 1) % n;
                expected = cycle.wrapping_mul(delta_cycle);
                for &o in &sps.offset_for_ref_frame[..=in_cycle as usize] {
                    expected = expected.wrapping_add(o);
                }
            }
            if ref_idc == 0 {
                expected = expected.wrapping_add(sps.offset_for_non_ref_pic);
            }
            let top = expected.wrapping_add(delta[0]);
            (top, top.wrapping_add(sps.offset_for_top_to_bottom_field).wrapping_add(delta[1]))
        }
        _ => {
            let t = if idr {
                0
            } else if ref_idc == 0 {
                frame_num_offset.wrapping_add(frame_num as i32).wrapping_mul(2).wrapping_sub(1)
            } else {
                frame_num_offset.wrapping_add(frame_num as i32).wrapping_mul(2)
            };
            (t, t)
        }
    };
    st.prev_frame_num_offset = frame_num_offset;
    st.prev_frame_num = frame_num;
    st.prev_had_mmco5 = false;
    (top, bottom, frame_num_offset)
}

/// After a picture with memory_management_control_operation 5 (8.2.1): its POCs are rebased so the smaller
/// is 0, and the next picture starts its counting from there.
fn after_mmco5(st: &mut PocState, top: &mut i32, bottom: &mut i32, ref_pic: bool) {
    let temp = (*top).min(*bottom);
    *top -= temp;
    *bottom -= temp;
    st.prev_had_mmco5 = true;
    st.prev_frame_num = 0;
    if ref_pic {
        st.prev_msb = 0;
        st.prev_lsb = *top;
    }
}

// ---- decoded picture buffer --------------------------------------------------------------------------------------
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ref {
    No,
    Short,
    Long(u32),
}

/// A frame in the decoded picture buffer. `id` is the caller's (a decode surface); non-existing frames
/// (from a frame_num gap) have no surface and use `NO_SURFACE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Frame {
    pub id: u32,
    pub frame_num: u32,
    pub top_poc: i32,
    pub bottom_poc: i32,
    pub reference: Ref,
    pub non_existing: bool,
    pub needs_output: bool,
    /// The caller's tag (the sample's presentation time).
    pub tag: i64,
}

impl Frame {
    pub fn poc(&self) -> i32 {
        self.top_poc.min(self.bottom_poc)
    }
    pub fn is_ref(&self) -> bool {
        self.reference != Ref::No
    }
}

pub const NO_SURFACE: u32 = u32::MAX;

/// The current picture as set up by `Dpb::begin`: what the accelerator needs to decode it.
#[derive(Clone, Debug)]
pub struct Current {
    pub idr: bool,
    pub ref_idc: u8,
    pub frame_num: u32,
    pub top_poc: i32,
    pub bottom_poc: i32,
    pub header: SliceHeader,
    /// The reference frames in the DPB before this picture (for the accelerator's reference list).
    pub refs: Vec<Frame>,
    /// Frames a lost picture left take the nearest real one's surface (`stand_in`; `Dpb::stand_ins`).
    pub stand_ins: bool,
}

impl Current {
    /// The surface reference `f` is decoded from: its own; for a frame a frame_num gap left (non-existing) in a stream
    /// whose SPS does not allow gaps (8.2.5.2: the pictures were lost on the way), the surface of the nearest real
    /// short-term reference by frame_num, so the pictures that refer to it are decoded against the nearest picture
    /// there is (concealed, as FFmpeg does) instead of against nothing until the next IDR. A stream that allows gaps
    /// never refers to its non-existing frames: None (they stay without a surface).
    pub fn stand_in(&self, sps: &Sps, f: &Frame) -> Option<u32> {
        if f.id != NO_SURFACE {
            return Some(f.id);
        }
        if sps.gaps_allowed || !self.stand_ins {
            return None;
        }
        let max = sps.max_frame_num() as i64;
        let wrap = |n: u32| if n > self.frame_num { n as i64 - max } else { n as i64 };
        self.refs
            .iter()
            .filter(|g| g.id != NO_SURFACE && g.reference == Ref::Short)
            .min_by_key(|g| ((wrap(g.frame_num) - wrap(f.frame_num)).abs(), -wrap(g.frame_num)))
            .or_else(|| self.refs.iter().find(|g| g.id != NO_SURFACE))
            .map(|g| g.id)
    }

    /// The real reference picture nearest the current one in output order (ties: the later decoded), whose content
    /// stands in for what of the current picture was lost; None when there is none (an IDR).
    pub fn nearest(&self) -> Option<u32> {
        let poc = self.top_poc.min(self.bottom_poc) as i64;
        self.refs
            .iter()
            .enumerate()
            .filter(|(_, g)| g.id != NO_SURFACE && !g.non_existing)
            .min_by_key(|(i, g)| ((g.poc() as i64 - poc).abs(), std::cmp::Reverse(*i)))
            .map(|(_, g)| g.id)
    }
}

/// Frames to show (in output order), surfaces the DPB no longer holds, and surfaces it holds once more (a stand-in
/// for a frame a lost picture left: `Dpb::stand_ins`; the caller holds them before letting the released go).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Done {
    pub output: Vec<Frame>,
    pub released: Vec<u32>,
    pub retained: Vec<u32>,
}

impl Done {
    fn add(&mut self, other: Done) {
        self.output.extend(other.output);
        self.released.extend(other.released);
        self.retained.extend(other.retained);
    }
}

#[derive(Clone, Debug, Default)]
pub struct Dpb {
    frames: Vec<Frame>,
    poc: PocState,
    prev_ref_frame_num: u32,
    max_long_term_idx: Option<u32>,
    size: usize,
    reorder: usize,
    max_refs: usize,
    max_frame_num: u32,
    started: bool,
    /// Output a frame only when the buffer is full (the order of C.4.5.3, whatever the stream says about
    /// reordering): for comparing against a reference decoder's output.
    pub bump_when_full: bool,
    /// A player's choice (off unless set): in a stream whose SPS does not allow frame_num gaps, a gap means pictures
    /// were lost, and each frame it leaves (non-existing) takes the surface of the last real reference as a stand-in,
    /// held once more for it (`Done::retained`), so the pictures that refer to it are decoded against that picture
    /// (FFmpeg copies the previous frame into such frames) instead of against nothing until the next IDR.
    pub stand_ins: bool,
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
        let ids = self.frames.iter().filter(|f| f.id != NO_SURFACE).map(|f| f.id).collect();
        self.frames.clear();
        self.poc = PocState::default();
        self.prev_ref_frame_num = 0;
        self.max_long_term_idx = None;
        self.started = false;
        ids
    }

    /// Outputs every frame still waiting, in order (end of stream).
    pub fn flush(&mut self) -> Done {
        let mut done = Done::default();
        while self.bump(&mut done) {}
        self.prune(&mut done);
        done
    }

    /// Sets up a picture before it is decoded: handles an IDR's flush, a frame_num gap and the picture
    /// order count. `done` gets frames output and surfaces released on the way.
    pub fn begin(&mut self, sps: &Sps, nal: NalHeader, h: &SliceHeader, done: &mut Done) -> Result<Current> {
        if h.field_pic {
            return Err("interlaced (field) pictures are not supported yet".into());
        }
        let idr = nal.kind == NAL_IDR;
        if !self.started && !idr && !h.is_intra() {
            // decoding starts at a non-IDR keyframe: fine if it is intra (a recovery point)
            return Err("decoding must start at a keyframe".into());
        }
        self.size = sps.dpb_frames() as usize;
        self.reorder = if self.bump_when_full { self.size } else { sps.reorder_frames() as usize };
        self.max_refs = sps.max_num_ref_frames.max(1) as usize;
        self.max_frame_num = sps.max_frame_num();
        if h.frame_num >= self.max_frame_num {
            return Err("damaged stream: frame_num out of range".into());
        }
        if idr {
            // no_output_of_prior_pics is ignored: earlier frames are still shown (a player's choice)
            done.add(self.flush());
            for f in &mut self.frames {
                f.reference = Ref::No;
            }
            self.prune(done);
            self.prev_ref_frame_num = 0;
        } else if self.started
            && h.frame_num != self.prev_ref_frame_num
            && h.frame_num != (self.prev_ref_frame_num + 1) % self.max_frame_num
        {
            self.fill_gap(sps, h.frame_num, done);
        }
        self.started = true;
        let (top, bottom, _) = picture_order_count(
            sps,
            &mut self.poc,
            idr,
            nal.ref_idc,
            h.frame_num,
            h.poc_lsb,
            h.delta_poc_bottom,
            h.delta_poc,
        );
        let refs = self.frames.iter().filter(|f| f.is_ref()).copied().collect();
        Ok(Current { idr, ref_idc: nal.ref_idc, frame_num: h.frame_num, top_poc: top, bottom_poc: bottom, header: h.clone(), refs, stand_ins: self.stand_ins })
    }

    /// 8.2.5.2: frames that were skipped (frame_num gap) become non-existing short-term references.
    fn fill_gap(&mut self, sps: &Sps, frame_num: u32, done: &mut Done) {
        let max = self.max_frame_num;
        let gap = (frame_num + max - self.prev_ref_frame_num - 1) % max;
        // only the last max_refs of them can survive the sliding window
        let skip = gap.saturating_sub(self.max_refs as u32);
        let mut unused = (self.prev_ref_frame_num + 1 + skip) % max;
        // the last real reference stands in for the lost pictures (only where gaps are not allowed: there they are lost)
        let stand = (self.stand_ins && !sps.gaps_allowed)
            .then(|| self.frames.iter().filter(|f| f.is_ref() && f.id != NO_SURFACE).max_by_key(|f| self.frame_num_wrap(f, frame_num)).map(|f| f.id))
            .flatten();
        while unused != frame_num {
            self.sliding_window(unused, done);
            if sps.poc_type != 0 {
                // types 1 and 2 count frame numbers through the gap (type 0 only follows real pictures)
                picture_order_count(sps, &mut self.poc, false, 1, unused, 0, 0, [0, 0]);
            }
            if let Some(id) = stand {
                done.retained.push(id);
            }
            self.frames.push(Frame {
                id: stand.unwrap_or(NO_SURFACE),
                frame_num: unused,
                top_poc: 0,
                bottom_poc: 0,
                reference: Ref::Short,
                non_existing: true,
                needs_output: false,
                tag: 0,
            });
            self.prev_ref_frame_num = unused;
            unused = (unused + 1) % max;
            self.make_room(done);
        }
    }

    fn frame_num_wrap(&self, f: &Frame, current: u32) -> i64 {
        if f.frame_num > current {
            f.frame_num as i64 - self.max_frame_num as i64
        } else {
            f.frame_num as i64
        }
    }

    /// 8.2.5.3: when the references fill max_num_ref_frames, the oldest short-term one goes.
    fn sliding_window(&mut self, current: u32, _done: &mut Done) {
        let refs = self.frames.iter().filter(|f| f.is_ref()).count();
        if refs >= self.max_refs {
            let oldest = self
                .frames
                .iter()
                .enumerate()
                .filter(|(_, f)| f.reference == Ref::Short)
                .min_by_key(|(_, f)| self.frame_num_wrap(f, current))
                .map(|(i, _)| i);
            if let Some(i) = oldest {
                self.frames[i].reference = Ref::No;
            }
        }
    }

    /// After decoding: marks references (8.2.5), stores the picture and outputs what is due (C.4.5.3).
    pub fn finish(&mut self, cur: &Current, id: u32, tag: i64) -> Done {
        let mut done = Done::default();
        let h = &cur.header;
        let (mut top, mut bottom) = (cur.top_poc, cur.bottom_poc);
        let mmco5 = h.has_mmco5();
        let mut reference = if cur.ref_idc != 0 { Ref::Short } else { Ref::No };
        if cur.idr {
            for f in &mut self.frames {
                f.reference = Ref::No;
            }
            if h.long_term_reference {
                reference = Ref::Long(0);
                self.max_long_term_idx = Some(0);
            } else {
                self.max_long_term_idx = None;
            }
        } else if cur.ref_idc != 0 {
            if h.adaptive_marking {
                for &op in &h.mmco {
                    self.mmco(op, cur.frame_num, &mut reference);
                }
            } else {
                self.sliding_window(cur.frame_num, &mut done);
            }
        }
        if mmco5 {
            // everything before is shown first; the picture itself counts from 0 again
            while self.bump(&mut done) {}
            after_mmco5(&mut self.poc, &mut top, &mut bottom, cur.ref_idc != 0);
        }
        if cur.ref_idc != 0 {
            self.prev_ref_frame_num = if mmco5 { 0 } else { cur.frame_num };
        }
        // a stream that keeps too many references (damaged): drop the oldest short-term ones
        while reference != Ref::No && self.frames.iter().filter(|f| f.is_ref()).count() >= self.max_refs.max(1) {
            let before = self.frames.iter().filter(|f| f.is_ref()).count();
            self.sliding_window(cur.frame_num, &mut done);
            if self.frames.iter().filter(|f| f.is_ref()).count() == before {
                break;
            }
        }
        self.prune(&mut done);
        self.frames.push(Frame {
            id,
            frame_num: if mmco5 { 0 } else { cur.frame_num },
            top_poc: top,
            bottom_poc: bottom,
            reference,
            non_existing: false,
            needs_output: true,
            tag,
        });
        while self.frames.iter().filter(|f| f.needs_output).count() > self.reorder {
            self.bump(&mut done);
        }
        self.make_room(&mut done);
        done
    }

    /// Keeps the buffer within its size: outputs (and so frees) frames while it is over.
    fn make_room(&mut self, done: &mut Done) {
        self.prune(done);
        while self.frames.len() > self.size && self.bump(done) {}
        // only references are left and still too many (a damaged stream): drop the oldest
        while self.frames.len() > self.size {
            let f = self.frames.remove(0);
            if f.id != NO_SURFACE {
                done.released.push(f.id);
            }
        }
    }

    fn mmco(&mut self, op: Mmco, current: u32, reference: &mut Ref) {
        let pic_num = |s: &Self, f: &Frame| s.frame_num_wrap(f, current);
        match op {
            Mmco::ShortUnused(d) => {
                let x = current as i64 - (d as i64 + 1);
                let hit = self.frames.iter().position(|f| f.reference == Ref::Short && pic_num(self, f) == x);
                if let Some(i) = hit {
                    self.frames[i].reference = Ref::No;
                }
            }
            Mmco::LongUnused(n) => {
                for f in &mut self.frames {
                    if f.reference == Ref::Long(n) {
                        f.reference = Ref::No;
                    }
                }
            }
            Mmco::ShortToLong(d, idx) => {
                let x = current as i64 - (d as i64 + 1);
                for f in &mut self.frames {
                    if f.reference == Ref::Long(idx) {
                        f.reference = Ref::No;
                    }
                }
                let hit = self.frames.iter().position(|f| f.reference == Ref::Short && pic_num(self, f) == x);
                if let Some(i) = hit {
                    self.frames[i].reference = Ref::Long(idx);
                }
            }
            Mmco::MaxLong(plus1) => {
                self.max_long_term_idx = plus1.checked_sub(1);
                for f in &mut self.frames {
                    if let Ref::Long(i) = f.reference {
                        if plus1 == 0 || i > plus1 - 1 {
                            f.reference = Ref::No;
                        }
                    }
                }
            }
            Mmco::Reset => {
                for f in &mut self.frames {
                    f.reference = Ref::No;
                }
                self.max_long_term_idx = None;
            }
            Mmco::CurrentLong(idx) => {
                for f in &mut self.frames {
                    if f.reference == Ref::Long(idx) {
                        f.reference = Ref::No;
                    }
                }
                *reference = Ref::Long(idx);
            }
        }
    }

    /// Outputs the waiting frame with the smallest order count; false when none waits.
    fn bump(&mut self, done: &mut Done) -> bool {
        let next = self.frames.iter().enumerate().filter(|(_, f)| f.needs_output).min_by_key(|(_, f)| f.poc()).map(|(i, _)| i);
        match next {
            Some(i) => {
                self.frames[i].needs_output = false;
                done.output.push(self.frames[i]);
                self.prune(done);
                true
            }
            None => false,
        }
    }

    /// Drops frames that are neither references nor waiting for output.
    fn prune(&mut self, done: &mut Done) {
        self.frames.retain(|f| {
            let keep = f.is_ref() || f.needs_output;
            if !keep && f.id != NO_SURFACE {
                done.released.push(f.id);
            }
            keep
        });
    }
}

// ---- access units --------------------------------------------------------------------------------------------------
/// Parameter sets seen so far.
#[derive(Clone, Debug)]
pub struct Params {
    pub sps: Vec<Option<Sps>>,
    pub pps: Vec<Option<Pps>>,
}

impl Default for Params {
    fn default() -> Self {
        Params { sps: vec![None; 32], pps: vec![None; 256] }
    }
}

impl Params {
    pub fn sps(&self, id: u8) -> Option<Sps> {
        self.sps.get(id as usize).cloned().flatten()
    }
    pub fn pps(&self, id: u8) -> Option<Pps> {
        self.pps.get(id as usize).cloned().flatten()
    }
    /// Takes an SPS or PPS NAL unit; other kinds are ignored.
    pub fn add(&mut self, nal: &[u8]) -> Result<()> {
        match nal_header(nal)?.kind {
            NAL_SPS => {
                let s = parse_sps(nal)?;
                let id = s.id as usize;
                self.sps[id] = Some(s);
            }
            NAL_PPS => {
                let p = parse_pps(nal, |id| self.sps(id))?;
                let id = p.id as usize;
                self.pps[id] = Some(p);
            }
            _ => {}
        }
        Ok(())
    }
}

/// One coded picture: its first slice's header and NAL info, and the slice NAL units (each from its header
/// byte on, still escaped, as the accelerator wants them).
#[derive(Clone, Debug)]
pub struct Picture<'a> {
    pub nal: NalHeader,
    pub header: SliceHeader,
    pub sps: Sps,
    pub pps: Pps,
    pub slices: Vec<&'a [u8]>,
}

/// Why reelport can't decode a stream with this SPS (None: it can): only 8-bit 4:2:0 is decoded, on the graphics
/// card or by the software decoder.
pub fn refusal(sps: &Sps) -> Option<String> {
    (sps.chroma_format_idc != 1 || sps.bit_depth_luma != 8 || sps.bit_depth_chroma != 8)
        .then(|| format!("{}-bit H.264 with chroma format {} is not supported (only 8-bit 4:2:0 is)", sps.bit_depth_luma, sps.chroma_format_idc))
}

/// Reads the NAL units of one access unit (an MP4 sample): updates the parameter sets and returns the picture.
pub fn access_unit<'a>(params: &mut Params, nals: &[&'a [u8]]) -> Result<Option<Picture<'a>>> {
    access_unit_with(params, nals, false)
}

/// first_mb_in_slice of a slice NAL unit (the first field of its header), None when it can't be read.
pub fn first_mb(nal: &[u8]) -> Option<u32> {
    let rbsp = unescape(nal.get(1..nal.len().min(16))?);
    Bits::new(&rbsp).ue().ok()
}

/// The macroblock runs ([first, end)) a picture of `total` macroblocks whose slices start at `starts` lacks: those
/// before its first slice, and, when its slices are among the stream's own slice layout `layout` (the starts of the
/// last picture that came whole), each slice of the layout that did not come. Nothing else can be told without
/// decoding (where a slice ends is not in its header).
pub fn missing_mbs(starts: &[u32], layout: &[u32], total: u32) -> Vec<(u32, u32)> {
    let mut s: Vec<u32> = starts.iter().copied().filter(|&m| m < total).collect();
    s.sort_unstable();
    s.dedup();
    let Some(&first) = s.first() else { return Vec::new() };
    let mut runs = Vec::new();
    if layout.first() == Some(&0) && s.iter().all(|m| layout.contains(m)) {
        for (k, &m) in layout.iter().enumerate() {
            if !s.contains(&m) {
                let end = layout.get(k + 1).copied().unwrap_or(total).min(total);
                match runs.last_mut() {
                    Some((_, e)) if *e == m => *e = end,
                    _ => runs.push((m, end)),
                }
            }
        }
    } else if first > 0 {
        runs.push((0, first));
    }
    runs
}

/// `access_unit` for a stream that loses data (`lossy`): a slice whose header can't be read is left out, and so is
/// every slice from the first one of another picture on (7.4.1.2.4: the access unit's first picture is kept; a lost
/// stretch of a transport stream can run two pictures together), instead of an error.
pub fn access_unit_with<'a>(params: &mut Params, nals: &[&'a [u8]], lossy: bool) -> Result<Option<Picture<'a>>> {
    let mut pic: Option<Picture> = None;
    for &nal in nals {
        let h = match nal_header(nal) {
            Ok(h) => h,
            Err(_) if lossy => continue,
            Err(e) => return Err(e),
        };
        match h.kind {
            NAL_SPS | NAL_PPS => params.add(nal)?,
            NAL_SLICE | NAL_IDR => {
                let header = match parse_slice_header(nal, |i| params.sps(i), |i| params.pps(i)) {
                    Ok(x) => x,
                    Err(_) if lossy => continue,
                    Err(e) => return Err(e),
                };
                match &mut pic {
                    None => {
                        let pps = params.pps(header.pps_id).ok_or("damaged stream: missing PPS")?;
                        let sps = params.sps(pps.sps_id).ok_or("damaged stream: missing SPS")?;
                        if let Some(why) = refusal(&sps) {
                            return Err(why);
                        }
                        if pps.num_slice_groups > 1 {
                            return Err("slice groups (FMO) are not supported".into());
                        }
                        pic = Some(Picture { nal: h, header, sps, pps, slices: vec![nal] });
                    }
                    Some(p) => {
                        if header.redundant_pic_cnt > 0 {
                            continue;
                        }
                        let other = header.frame_num != p.header.frame_num || header.pps_id != p.header.pps_id || header.first_mb == 0;
                        if lossy && (other || (h.kind == NAL_IDR) != (p.nal.kind == NAL_IDR) || (h.ref_idc == 0) != (p.nal.ref_idc == 0) || header.poc_lsb != p.header.poc_lsb || header.idr_pic_id != p.header.idr_pic_id) {
                            break;
                        }
                        if other {
                            return Err("an MP4 sample holds more than one picture (not supported)".into());
                        }
                        p.slices.push(nal);
                    }
                }
            }
            2..=4 => return Err("data partitioning (Extended profile) is not supported".into()),
            _ => {}
        }
    }
    Ok(pic)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mp4;
    use std::io::Cursor;

    fn bits(v: &[u8]) -> Bits<'_> {
        Bits::new(v)
    }

    #[test]
    fn exp_golomb() {
        // 1 | 010 | 011 | 00100 | 00101 -> ue 0, 1, 2, 3, 4
        let v = [0b1010_0110, 0b0100_0010, 0b1000_0000];
        let mut b = bits(&v);
        assert_eq!((b.ue(), b.ue(), b.ue(), b.ue(), b.ue()), (Ok(0), Ok(1), Ok(2), Ok(3), Ok(4)));
        // se: 010 -> 1, 011 -> -1, 00100 -> 2, 00101 -> -2
        let v = [0b0100_1100, 0b1000_0101, 0];
        let mut b = bits(&v);
        assert_eq!((b.se(), b.se(), b.se(), b.se()), (Ok(1), Ok(-1), Ok(2), Ok(-2)));
        // 32 zeros: refused, not a panic
        assert!(bits(&[0, 0, 0, 0, 0, 1]).ue().is_err());
        assert!(bits(&[]).ue().is_err());
        assert!(bits(&[0x00, 0x01]).ue().is_err());
    }

    #[test]
    fn unescape_and_stop_bit() {
        assert_eq!(unescape(&[0, 0, 3, 1, 0, 0, 3, 0, 3]), vec![0, 0, 1, 0, 0, 0, 3]);
        let b = bits(&[0b1000_0000]);
        assert!(!b.more_data());
        let b = bits(&[0b1100_0000]);
        assert!(b.more_data());
    }

    fn b64() -> (mp4::Track, Vec<u8>) {
        let m = mp4::read(&mut Cursor::new(mp4::tests::B64)).unwrap();
        (m.h264_track().unwrap().clone(), mp4::tests::B64.to_vec())
    }

    #[test]
    fn b64_parameter_sets() {
        let (t, _) = b64();
        let avc = t.avc.unwrap();
        let sps = parse_sps(&avc.sps[0]).unwrap();
        assert_eq!((sps.profile_idc, sps.level_idc, sps.width_mbs, sps.height_mbs()), (100, 10, 4, 3));
        assert_eq!(sps.visible(), (0, 0, 64, 48));
        assert_eq!(sps.poc_type, 0);
        assert!(sps.frame_mbs_only);
        assert_eq!(sps.vui.max_num_reorder_frames, Some(2));
        let mut p = Params::default();
        p.add(&avc.sps[0]).unwrap();
        p.add(&avc.pps[0]).unwrap();
        let pps = p.pps(0).unwrap();
        assert!(pps.entropy_coding_mode && pps.transform_8x8_mode && pps.weighted_pred);
        assert_eq!(pps.scaling, Scaling::default());
    }

    /// Runs a file's samples through the DPB as a decoder would; returns the tags (pts) in output order.
    fn output_order(t: &mp4::Track, file: &[u8], start: usize) -> Vec<i64> {
        let avc = t.avc.clone().unwrap();
        let mut params = Params::default();
        for n in avc.sps.iter().chain(&avc.pps) {
            params.add(n).unwrap();
        }
        let mut dpb = Dpb::new();
        let mut out = Vec::new();
        let mut free: Vec<u32> = (0..20).rev().collect();
        for s in &t.samples[start..] {
            let data = &file[s.offset as usize..(s.offset + s.size as u64) as usize];
            let nals = mp4::nal_units(data, avc.length_size).unwrap();
            let pic = access_unit(&mut params, &nals).unwrap().unwrap();
            let mut done = Done::default();
            let cur = dpb.begin(&pic.sps, pic.nal, &pic.header, &mut done).unwrap();
            // the reference list never holds more than max_num_ref_frames
            assert!(cur.refs.len() <= pic.sps.max_num_ref_frames.max(1) as usize);
            let id = free.pop().unwrap();
            done.add(dpb.finish(&cur, id, s.pts));
            out.extend(done.output.iter().map(|f| f.tag));
            free.extend(done.released);
            assert!(dpb.frames().len() <= pic.sps.dpb_frames() as usize);
        }
        let done = dpb.flush();
        out.extend(done.output.iter().map(|f| f.tag));
        free.extend(done.released);
        // references stay until the buffer is cleared
        free.extend(dpb.clear());
        assert_eq!(free.len(), 20, "every surface comes back");
        out
    }

    #[test]
    fn b64_output_order_is_presentation_order() {
        let (t, f) = b64();
        let out = output_order(&t, &f, 0);
        assert_eq!(out, (0..30).map(|k| k * 512).collect::<Vec<_>>());
        // from the second keyframe on (a seek)
        let out = output_order(&t, &f, 12);
        assert_eq!(out, (12..30).map(|k| k * 512).collect::<Vec<_>>());
    }

    #[test]
    fn p64_poc_type_2_without_reordering() {
        let m = mp4::read(&mut Cursor::new(mp4::tests::P64)).unwrap();
        let t = m.h264_track().unwrap();
        let sps = parse_sps(&t.avc.as_ref().unwrap().sps[0]).unwrap();
        assert_eq!((sps.poc_type, sps.reorder_frames()), (2, 0));
        assert_eq!(output_order(t, mp4::tests::P64, 0), (0..10).map(|k| k * 512).collect::<Vec<_>>());
    }

    fn sps_poc(poc_type: u8) -> Sps {
        Sps {
            poc_type,
            log2_max_frame_num: 4,
            log2_max_poc_lsb: 4,
            max_num_ref_frames: 2,
            width_mbs: 4,
            height_map_units: 3,
            frame_mbs_only: true,
            level_idc: 30,
            offset_for_ref_frame: vec![4, 2],
            offset_for_non_ref_pic: -3,
            offset_for_top_to_bottom_field: 1,
            ..Default::default()
        }
    }

    #[test]
    fn poc_type_0_wraps_the_lsb() {
        let sps = sps_poc(0);
        let mut st = PocState::default();
        // max lsb 16: 0, 8, 14, then 2 (wrapped: 18), 10 (26)
        let mut got = vec![];
        for (i, lsb) in [0u32, 8, 14, 2, 10].iter().enumerate() {
            got.push(picture_order_count(&sps, &mut st, i == 0, 1, i as u32, *lsb, 0, [0, 0]).0);
        }
        assert_eq!(got, vec![0, 8, 14, 18, 26]);
        // a non-reference picture does not move the reference point
        let p = picture_order_count(&sps, &mut st, false, 0, 5, 12, 1, [0, 0]);
        assert_eq!((p.0, p.1), (28, 29));
        assert_eq!(picture_order_count(&sps, &mut st, false, 1, 5, 4, 0, [0, 0]).0, 20);
    }

    #[test]
    fn poc_type_1_follows_the_cycle() {
        let sps = sps_poc(1);
        let mut st = PocState::default();
        // cycle [4, 2], delta per cycle 6; frame_num 0 idr -> 0; ref frames 1, 2, 3 -> 4, 6, 10; non-ref at 4 -> 6+4-3...
        let a = picture_order_count(&sps, &mut st, true, 1, 0, 0, 0, [0, 0]);
        assert_eq!((a.0, a.1), (0, 1));
        let b: Vec<i32> = (1..4).map(|n| picture_order_count(&sps, &mut st, false, 1, n, 0, 0, [0, 0]).0).collect();
        assert_eq!(b, vec![4, 6, 10]);
        // non-ref with frame_num 4: absFrameNum 4-1 = 3 -> cycle 1, in 0 -> 6 + 4 = 10, plus -3 = 7
        assert_eq!(picture_order_count(&sps, &mut st, false, 0, 4, 0, 0, [0, 0]).0, 7);
        // frame_num wraps (16): offset grows by 16
        let w = picture_order_count(&sps, &mut st, false, 1, 1, 0, 0, [2, 0]);
        assert_eq!(w.2, 16);
        assert_eq!(w.0, 6 * 8 + 4 + 2);
    }

    #[test]
    fn poc_type_2_counts_frames() {
        let sps = sps_poc(2);
        let mut st = PocState::default();
        let v: Vec<i32> = [(true, 1, 0), (false, 1, 1), (false, 0, 2), (false, 1, 2)]
            .iter()
            .map(|&(idr, r, n)| picture_order_count(&sps, &mut st, idr, r, n, 0, 0, [0, 0]).0)
            .collect();
        assert_eq!(v, vec![0, 2, 3, 4]);
    }

    fn header(frame_num: u32, lsb: u32) -> SliceHeader {
        SliceHeader { frame_num, poc_lsb: lsb, slice_type: 0, ..Default::default() }
    }

    fn decode(dpb: &mut Dpb, sps: &Sps, kind: u8, ref_idc: u8, h: SliceHeader, id: u32) -> Done {
        let mut done = Done::default();
        let cur = dpb.begin(sps, NalHeader { ref_idc, kind }, &h, &mut done).unwrap();
        done.add(dpb.finish(&cur, id, h.poc_lsb as i64));
        done
    }

    #[test]
    fn sliding_window_drops_the_oldest() {
        let sps = Sps { vui: Vui { max_num_reorder_frames: Some(0), ..Default::default() }, ..sps_poc(0) };
        let mut dpb = Dpb::new();
        decode(&mut dpb, &sps, NAL_IDR, 1, SliceHeader { slice_type: 2, ..header(0, 0) }, 0);
        decode(&mut dpb, &sps, NAL_SLICE, 1, header(1, 2), 1);
        let d = decode(&mut dpb, &sps, NAL_SLICE, 1, header(2, 4), 2);
        // max_num_ref_frames 2: frame 0 leaves
        assert_eq!(d.released, vec![0]);
        let nums: Vec<u32> = dpb.frames().iter().filter(|f| f.is_ref()).map(|f| f.frame_num).collect();
        assert_eq!(nums, vec![1, 2]);
    }

    #[test]
    fn mmco_marks_and_resets() {
        let sps = Sps { max_num_ref_frames: 4, vui: Vui { max_num_reorder_frames: Some(0), ..Default::default() }, ..sps_poc(0) };
        let mut dpb = Dpb::new();
        decode(&mut dpb, &sps, NAL_IDR, 1, SliceHeader { slice_type: 2, ..header(0, 0) }, 0);
        decode(&mut dpb, &sps, NAL_SLICE, 1, header(1, 2), 1);
        decode(&mut dpb, &sps, NAL_SLICE, 1, header(2, 4), 2);
        // frame 3: mmco1 drops picNum 3-(0+1)=2 ; mmco3 makes picNum 3-(1+1)=1 long-term idx 0
        let h = SliceHeader { adaptive_marking: true, mmco: vec![Mmco::ShortUnused(0), Mmco::ShortToLong(1, 0)], ..header(3, 6) };
        let d = decode(&mut dpb, &sps, NAL_SLICE, 1, h, 3);
        assert_eq!(d.released, vec![2]);
        let r: Vec<(u32, Ref)> = dpb.frames().iter().map(|f| (f.frame_num, f.reference)).collect();
        assert_eq!(r, vec![(0, Ref::Short), (1, Ref::Long(0)), (3, Ref::Short)]);
        // mmco2 drops long-term pic num 0; mmco6 makes the current long-term 1
        let h = SliceHeader { adaptive_marking: true, mmco: vec![Mmco::LongUnused(0), Mmco::CurrentLong(1)], ..header(4, 8) };
        decode(&mut dpb, &sps, NAL_SLICE, 1, h, 4);
        let r: Vec<(u32, Ref)> = dpb.frames().iter().map(|f| (f.frame_num, f.reference)).collect();
        assert_eq!(r, vec![(0, Ref::Short), (3, Ref::Short), (4, Ref::Long(1))]);
        // mmco4 with 0: no long-term frames left
        let h = SliceHeader { adaptive_marking: true, mmco: vec![Mmco::MaxLong(0)], ..header(5, 10) };
        decode(&mut dpb, &sps, NAL_SLICE, 1, h, 5);
        assert!(dpb.frames().iter().all(|f| !matches!(f.reference, Ref::Long(_))));
        // mmco5: all unused, the picture's POC becomes 0 and its frame_num 0
        let h = SliceHeader { adaptive_marking: true, mmco: vec![Mmco::Reset], ..header(6, 12) };
        let d = decode(&mut dpb, &sps, NAL_SLICE, 1, h, 6);
        assert_eq!(dpb.frames().len(), 1);
        assert_eq!((dpb.frames()[0].frame_num, dpb.frames()[0].poc()), (0, 0));
        assert!(d.released.contains(&0) && d.released.contains(&3));
        // the next picture follows on from frame_num 0 without a gap, lsb counting from 0
        let d = decode(&mut dpb, &sps, NAL_SLICE, 1, header(1, 2), 7);
        assert_eq!(d.output.last().map(|f| f.poc()), Some(2));
    }

    #[test]
    fn frame_num_gap_makes_non_existing_frames() {
        let sps = Sps { gaps_allowed: true, vui: Vui { max_num_reorder_frames: Some(0), ..Default::default() }, ..sps_poc(0) };
        let mut dpb = Dpb::new();
        decode(&mut dpb, &sps, NAL_IDR, 1, SliceHeader { slice_type: 2, ..header(0, 0) }, 0);
        let mut done = Done::default();
        let cur = dpb.begin(&sps, NalHeader { ref_idc: 1, kind: NAL_SLICE }, &header(5, 10), &mut done).unwrap();
        // frames 1..4 were skipped; with 2 references kept, 3 and 4 are left as non-existing
        let refs: Vec<(u32, bool)> = cur.refs.iter().map(|f| (f.frame_num, f.non_existing)).collect();
        assert_eq!(refs, vec![(3, true), (4, true)]);
        assert_eq!(done.released, vec![0]);
        // a huge gap (frame_num wraps around) stays bounded
        let sps = Sps { log2_max_frame_num: 16, ..sps };
        let mut dpb = Dpb::new();
        decode(&mut dpb, &sps, NAL_IDR, 1, SliceHeader { slice_type: 2, ..header(0, 0) }, 0);
        let cur = dpb.begin(&sps, NalHeader { ref_idc: 1, kind: NAL_SLICE }, &header(65535, 10), &mut Done::default()).unwrap();
        assert_eq!(cur.refs.len(), 2);
    }

    #[test]
    fn fields_and_bad_starts_are_errors() {
        let sps = sps_poc(0);
        let mut dpb = Dpb::new();
        let e = dpb.begin(&sps, NalHeader { ref_idc: 1, kind: NAL_SLICE }, &header(0, 0), &mut Done::default());
        assert!(e.unwrap_err().contains("keyframe"));
        let h = SliceHeader { field_pic: true, ..header(0, 0) };
        assert!(dpb.begin(&sps, NalHeader { ref_idc: 1, kind: NAL_IDR }, &h, &mut Done::default()).is_err());
    }

    #[test]
    fn truncated_and_corrupted_headers_are_errors() {
        let (t, f) = b64();
        let avc = t.avc.clone().unwrap();
        let sps = &avc.sps[0];
        for cut in 1..sps.len() - 1 {
            let _ = parse_sps(&sps[..cut]); // must not panic
        }
        assert!(parse_sps(&sps[..4]).is_err());
        assert!(parse_sps(&[0x67]).is_err());
        let mut params = Params::default();
        params.add(sps).unwrap();
        params.add(&avc.pps[0]).unwrap();
        let s = t.samples[1];
        let nals = mp4::nal_units(&f[s.offset as usize..(s.offset + s.size as u64) as usize], 4).unwrap();
        let slice = nals.iter().find(|n| nal_header(n).unwrap().kind == NAL_SLICE).unwrap();
        assert!(parse_slice_header(slice, |i| params.sps(i), |i| params.pps(i)).is_ok());
        assert!(parse_slice_header(&slice[..2], |i| params.sps(i), |i| params.pps(i)).is_err());
        // a slice naming a PPS that does not exist
        let mut bad = slice.to_vec();
        bad[1] = 0b1000_1001; // first_mb 0, slice_type 3 (SP)... then pps id 0b1 + ... -> parsed or refused, never a panic
        let _ = parse_slice_header(&bad, |i| params.sps(i), |i| params.pps(i));
        assert!(parse_slice_header(slice, |_| None, |_| None).unwrap_err().contains("missing"));
        assert!(nal_header(&[0x80]).is_err());
    }
}
