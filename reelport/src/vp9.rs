//! VP9 ("VP9 Bitstream & Decoding Process Specification", v0.6) syntax for an accelerator that decodes the
//! pixels: superframes (Annex B), the uncompressed header (6.2, 7.2) with the state it reads across frames
//! (the reference slots' sizes and formats of 8.10, loop filter deltas, segmentation features, the size and
//! show_frame of the previous frame for UsePrevFrameMvs, 7.2.6), and where the compressed header and the tiles
//! start. The accelerator reads the compressed header and the tiles itself.
//!
//! Profiles 0 (8 bits) and 2 (10 bits), 4:2:0, are what the accelerator is asked for; profiles 1 and 3, 12 bits
//! and other chroma formats are refused by name. Portable: no Windows types; bad input gives an error, never a
//! panic.

use crate::h264::Bits;

pub type Result<T> = std::result::Result<T, String>;

pub const NUM_REF_FRAMES: usize = 8;
pub const REFS_PER_FRAME: usize = 3;
pub const KEY_FRAME: u8 = 0;
pub const NON_KEY_FRAME: u8 = 1;
pub const MAX_SEGMENTS: usize = 8;
pub const SEG_LVL_MAX: usize = 4;
const MIN_TILE_WIDTH_B64: u32 = 4;
const MAX_TILE_WIDTH_B64: u32 = 64;
/// interpolation_filter values (7.2.7): EIGHTTAP 0, EIGHTTAP_SMOOTH 1, EIGHTTAP_SHARP 2, BILINEAR 3, SWITCHABLE 4.
pub const SWITCHABLE: u8 = 4;
const LITERAL_TO_TYPE: [u8; 4] = [1, 0, 2, 3];
/// color_space CS_RGB (7.2.2).
pub const CS_RGB: u8 = 7;
const SEG_FEATURE_BITS: [u32; SEG_LVL_MAX] = [8, 6, 2, 0];
const SEG_FEATURE_SIGNED: [bool; SEG_LVL_MAX] = [true, true, false, false];

/// What 8.10 keeps for a reference slot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Slot {
    pub valid: bool,
    pub width: u32,
    pub height: u32,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    pub bit_depth: u32,
}

/// Loop filter (6.2.8) and segmentation (6.2.11) values that persist from frame to frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Carried {
    pub ref_deltas: [i8; 4],
    pub mode_deltas: [i8; 2],
    pub feature_enabled: [[bool; SEG_LVL_MAX]; MAX_SEGMENTS],
    pub feature_data: [[i16; SEG_LVL_MAX]; MAX_SEGMENTS],
    pub abs_or_delta_update: bool,
    pub tree_probs: [u8; 7],
    pub pred_probs: [u8; 3],
}

impl Default for Carried {
    /// The values setup_past_independence sets (7.2).
    fn default() -> Self {
        Carried {
            ref_deltas: [1, 0, -1, -1],
            mode_deltas: [0, 0],
            feature_enabled: [[false; SEG_LVL_MAX]; MAX_SEGMENTS],
            feature_data: [[0; SEG_LVL_MAX]; MAX_SEGMENTS],
            abs_or_delta_update: false,
            tree_probs: [255; 7],
            pred_probs: [255; 3],
        }
    }
}

/// An uncompressed header (6.2) with the values it derives and the carried state it was decoded with.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FrameHeader {
    pub profile: u8,
    pub show_existing_frame: bool,
    pub frame_to_show_map_idx: u8,
    pub frame_type: u8,
    pub show_frame: bool,
    pub error_resilient_mode: bool,
    pub intra_only: bool,
    pub reset_frame_context: u8,
    pub bit_depth: u32,
    pub color_space: u8,
    pub color_range: bool,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
    pub refresh_frame_flags: u8,
    pub ref_frame_idx: [u8; REFS_PER_FRAME],
    /// Indexed by INTRA_FRAME 0, LAST_FRAME 1, GOLDEN_FRAME 2, ALTREF_FRAME 3.
    pub ref_frame_sign_bias: [bool; 4],
    /// found_ref: the reference whose size the frame takes (None: the size is coded).
    pub found_ref: Option<u8>,
    pub width: u32,
    pub height: u32,
    pub render_width: u32,
    pub render_height: u32,
    pub allow_high_precision_mv: bool,
    pub interpolation_filter: u8,
    pub refresh_frame_context: bool,
    pub frame_parallel_decoding_mode: bool,
    /// As coded (setup_past_independence then uses context 0; the accelerator is given the coded value).
    pub frame_context_idx: u8,
    pub loop_filter_level: u8,
    pub loop_filter_sharpness: u8,
    pub loop_filter_delta_enabled: bool,
    pub loop_filter_delta_update: bool,
    /// Which deltas this header codes (for comparing with other readers).
    pub update_ref_delta: [bool; 4],
    pub update_mode_delta: [bool; 2],
    pub base_q_idx: u8,
    pub delta_q_y_dc: i8,
    pub delta_q_uv_dc: i8,
    pub delta_q_uv_ac: i8,
    pub segmentation_enabled: bool,
    pub segmentation_update_map: bool,
    pub segmentation_temporal_update: bool,
    pub segmentation_update_data: bool,
    pub tile_cols_log2: u8,
    pub tile_rows_log2: u8,
    pub header_size_in_bytes: u16,
    /// Octets of the uncompressed header with its trailing bits (where the compressed header starts).
    pub uncompressed_header_size: usize,
    /// UsePrevFrameMvs (7.2.6).
    pub use_prev_frame_mvs: bool,
    /// Loop filter deltas and segmentation features after this header.
    pub carried: Carried,
}

impl FrameHeader {
    pub fn frame_is_intra(&self) -> bool {
        self.frame_type == KEY_FRAME || self.intra_only
    }
    pub fn mi_cols(&self) -> u32 {
        (self.width + 7) >> 3
    }
    pub fn mi_rows(&self) -> u32 {
        (self.height + 7) >> 3
    }
}

/// A frame to decode: its header, where it is in the sample, and the slots as they were before it (the
/// accelerator's ref_frame_map: a later frame of the same superframe may refresh them).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub header: FrameHeader,
    pub offset: usize,
    pub size: usize,
    pub slots: [Slot; NUM_REF_FRAMES],
}

/// What a sample asks for, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Job {
    /// Decode a frame, then refresh the slots in its refresh_frame_flags; shown when its show_frame is set.
    Decode(Box<Frame>),
    /// Show the frame in a slot again (show_existing_frame).
    Show { slot: usize },
}

/// The decoder's view of the stream between frames.
#[derive(Clone, Debug, Default)]
pub struct Vp9 {
    pub slots: [Slot; NUM_REF_FRAMES],
    pub carried: Carried,
    /// FrameWidth, FrameHeight and show_frame the last time compute_image_size ran.
    pub last: Option<(u32, u32, bool)>,
    /// The colour configuration of the last key frame (or intra-only frame that coded one).
    pub bit_depth: u32,
    pub color_space: u8,
    pub color_range: bool,
    pub subsampling: (bool, bool),
    /// A key frame has been seen since the last reset (decoding starts there; frames before it are skipped).
    pub started: bool,
}

/// The frames of a sample (Annex B.4): a superframe's frames, else the whole sample. (offset, size) pairs.
pub fn frames_in(data: &[u8]) -> Result<Vec<(usize, usize)>> {
    let Some(&last) = data.last() else { return Ok(Vec::new()) };
    if last & 0xe0 == 0xc0 {
        let bytes = ((last >> 3) & 3) as usize + 1;
        let frames = (last & 7) as usize + 1;
        let index = 2 + frames * bytes;
        if data.len() >= index && data[data.len() - index] == last {
            let mut out = Vec::with_capacity(frames);
            let mut at = 0usize;
            let sizes = &data[data.len() - index + 1..];
            for i in 0..frames {
                // frame sizes: little-endian, SzBytes octets each
                let size = sizes[i * bytes..(i + 1) * bytes].iter().rev().fold(0usize, |v, &b| (v << 8) | b as usize);
                if at + size > data.len() - index {
                    return Err("damaged stream: a superframe's frames run past its index".into());
                }
                if size > 0 {
                    out.push((at, size));
                }
                at += size;
            }
            return Ok(out);
        }
    }
    Ok(vec![(0, data.len())])
}

struct R<'a> {
    b: Bits<'a>,
}

impl<'a> R<'a> {
    fn f(&mut self, n: u32) -> Result<u32> {
        self.b.u(n)
    }
    fn flag(&mut self) -> Result<bool> {
        Ok(self.f(1)? == 1)
    }
    /// s(n) (4.9.2): magnitude, then sign.
    fn s(&mut self, n: u32) -> Result<i32> {
        let v = self.f(n)? as i32;
        Ok(if self.flag()? { -v } else { v })
    }
    fn prob(&mut self) -> Result<u8> {
        Ok(if self.flag()? { self.f(8)? as u8 } else { 255 })
    }
    fn delta_q(&mut self) -> Result<i8> {
        Ok(if self.flag()? { self.s(4)? as i8 } else { 0 })
    }
}

impl Vp9 {
    /// Forgets the stream's state (a seek: decoding starts again at a key frame).
    pub fn reset(&mut self) {
        *self = Vp9::default();
    }

    /// The jobs of one sample. Frames before the first key frame are skipped (nothing to refer to).
    pub fn sample(&mut self, data: &[u8]) -> Result<Vec<Job>> {
        let mut jobs = Vec::new();
        for (offset, size) in frames_in(data)? {
            let d = &data[offset..offset + size];
            let before = self.slots;
            let h = self.uncompressed_header(d)?;
            if h.show_existing_frame {
                if self.started {
                    let slot = h.frame_to_show_map_idx as usize;
                    if !self.slots[slot].valid {
                        return Err("damaged stream: shows a frame that is not there".into());
                    }
                    jobs.push(Job::Show { slot });
                }
                continue;
            }
            if !self.started {
                continue;
            }
            if h.header_size_in_bytes == 0 {
                return Err("damaged stream: a frame has no compressed header".into());
            }
            if h.uncompressed_header_size + h.header_size_in_bytes as usize > size {
                return Err("damaged stream: a frame is shorter than its headers".into());
            }
            // 8.10: the slots it refreshes
            for (i, s) in self.slots.iter_mut().enumerate() {
                if (h.refresh_frame_flags >> i) & 1 == 1 {
                    *s = Slot { valid: true, width: h.width, height: h.height, subsampling_x: h.subsampling_x, subsampling_y: h.subsampling_y, bit_depth: h.bit_depth };
                }
            }
            jobs.push(Job::Decode(Box::new(Frame { header: h, offset, size, slots: before })));
        }
        Ok(jobs)
    }

    /// uncompressed_header( ) and trailing_bits( ) (6.2, 6.1.1) of one frame; updates the carried state.
    pub fn uncompressed_header(&mut self, d: &[u8]) -> Result<FrameHeader> {
        let mut r = R { b: Bits::new(d) };
        let mut h = FrameHeader::default();
        if r.f(2)? != 2 {
            return Err("damaged stream: a VP9 frame does not start with its frame marker".into());
        }
        let low = r.f(1)?;
        let high = r.f(1)?;
        h.profile = ((high << 1) + low) as u8;
        if h.profile == 3 && r.flag()? {
            return Err("damaged stream: reserved bit set in a VP9 frame header".into());
        }
        if h.profile == 1 || h.profile == 3 {
            return Err(format!("VP9 profile {} (4:2:2, 4:4:0 or 4:4:4) is not supported (profiles 0 and 2 are)", h.profile));
        }
        h.show_existing_frame = r.flag()?;
        if h.show_existing_frame {
            h.frame_to_show_map_idx = r.f(3)? as u8;
            h.show_frame = true;
            return Ok(h);
        }
        h.frame_type = r.f(1)? as u8;
        h.show_frame = r.flag()?;
        h.error_resilient_mode = r.flag()?;
        if h.frame_type == KEY_FRAME {
            sync_code(&mut r)?;
            self.color_config(&mut r, h.profile)?;
            frame_size(&mut r, &mut h)?;
            render_size(&mut r, &mut h)?;
            h.refresh_frame_flags = 0xff;
            self.started = true;
            // a key frame forgets the slots: every one is refreshed with it
        } else {
            h.intra_only = if h.show_frame { false } else { r.flag()? };
            h.reset_frame_context = if h.error_resilient_mode { 0 } else { r.f(2)? as u8 };
            if h.intra_only {
                sync_code(&mut r)?;
                if h.profile > 0 {
                    self.color_config(&mut r, h.profile)?;
                } else {
                    self.color_space = 1; // CS_BT_601
                    self.subsampling = (true, true);
                    self.bit_depth = 8;
                }
                h.refresh_frame_flags = r.f(8)? as u8;
                frame_size(&mut r, &mut h)?;
                render_size(&mut r, &mut h)?;
            } else {
                h.refresh_frame_flags = r.f(8)? as u8;
                for i in 0..REFS_PER_FRAME {
                    h.ref_frame_idx[i] = r.f(3)? as u8;
                    h.ref_frame_sign_bias[1 + i] = r.flag()?;
                }
                // frame_size_with_refs( ) (6.2.5)
                for i in 0..REFS_PER_FRAME {
                    if r.flag()? {
                        h.found_ref = Some(i as u8);
                        break;
                    }
                }
                match h.found_ref {
                    Some(i) => {
                        let s = self.slots[h.ref_frame_idx[i as usize] as usize];
                        h.width = s.width;
                        h.height = s.height;
                    }
                    None => frame_size(&mut r, &mut h)?,
                }
                render_size(&mut r, &mut h)?;
                h.allow_high_precision_mv = r.flag()?;
                h.interpolation_filter = if r.flag()? { SWITCHABLE } else { LITERAL_TO_TYPE[r.f(2)? as usize] };
            }
        }
        h.bit_depth = self.bit_depth;
        h.color_space = self.color_space;
        h.color_range = self.color_range;
        (h.subsampling_x, h.subsampling_y) = self.subsampling;
        if !self.started {
            // before the first key frame: nothing to check the frame against
            return Ok(h);
        }
        if h.frame_type != KEY_FRAME && !h.intra_only {
            for i in 0..REFS_PER_FRAME {
                let s = self.slots[h.ref_frame_idx[i] as usize];
                if !s.valid {
                    return Err("damaged stream: a frame refers to an empty reference slot".into());
                }
                if s.bit_depth != h.bit_depth || (s.subsampling_x, s.subsampling_y) != self.subsampling {
                    return Err("damaged stream: a frame refers to a reference of another format".into());
                }
            }
            // 7.2.5: at least one reference must be within the scaling limits
            let ok = h.ref_frame_idx.iter().any(|&i| {
                let s = self.slots[i as usize];
                2 * h.width >= s.width && 2 * h.height >= s.height && h.width <= 16 * s.width && h.height <= 16 * s.height
            });
            if !ok || h.width == 0 || h.height == 0 {
                return Err("damaged stream: no reference is within VP9's scaling limits".into());
            }
        }
        // compute_image_size( ) (7.2.6)
        h.use_prev_frame_mvs = match self.last {
            Some((w, hh, shown)) => w == h.width && hh == h.height && shown && !h.error_resilient_mode && !h.frame_is_intra(),
            None => false,
        };
        self.last = Some((h.width, h.height, h.show_frame));
        if h.error_resilient_mode {
            h.refresh_frame_context = false;
            h.frame_parallel_decoding_mode = true;
        } else {
            h.refresh_frame_context = r.flag()?;
            h.frame_parallel_decoding_mode = r.flag()?;
        }
        h.frame_context_idx = r.f(2)? as u8;
        if h.frame_is_intra() || h.error_resilient_mode {
            // setup_past_independence: the carried values go back to their defaults (sign biases are all 0
            // already on intra frames; an inter frame codes its own)
            self.carried = Carried::default();
        }
        // loop_filter_params( ) (6.2.8)
        h.loop_filter_level = r.f(6)? as u8;
        h.loop_filter_sharpness = r.f(3)? as u8;
        h.loop_filter_delta_enabled = r.flag()?;
        if h.loop_filter_delta_enabled {
            h.loop_filter_delta_update = r.flag()?;
            if h.loop_filter_delta_update {
                for i in 0..4 {
                    h.update_ref_delta[i] = r.flag()?;
                    if h.update_ref_delta[i] {
                        self.carried.ref_deltas[i] = r.s(6)? as i8;
                    }
                }
                for i in 0..2 {
                    h.update_mode_delta[i] = r.flag()?;
                    if h.update_mode_delta[i] {
                        self.carried.mode_deltas[i] = r.s(6)? as i8;
                    }
                }
            }
        }
        // quantization_params( ) (6.2.9)
        h.base_q_idx = r.f(8)? as u8;
        h.delta_q_y_dc = r.delta_q()?;
        h.delta_q_uv_dc = r.delta_q()?;
        h.delta_q_uv_ac = r.delta_q()?;
        // segmentation_params( ) (6.2.11)
        h.segmentation_enabled = r.flag()?;
        if h.segmentation_enabled {
            h.segmentation_update_map = r.flag()?;
            if h.segmentation_update_map {
                for i in 0..7 {
                    self.carried.tree_probs[i] = r.prob()?;
                }
                h.segmentation_temporal_update = r.flag()?;
                for i in 0..3 {
                    self.carried.pred_probs[i] = if h.segmentation_temporal_update { r.prob()? } else { 255 };
                }
            }
            h.segmentation_update_data = r.flag()?;
            if h.segmentation_update_data {
                self.carried.abs_or_delta_update = r.flag()?;
                for i in 0..MAX_SEGMENTS {
                    for j in 0..SEG_LVL_MAX {
                        let mut value = 0i32;
                        let enabled = r.flag()?;
                        self.carried.feature_enabled[i][j] = enabled;
                        if enabled {
                            value = r.f(SEG_FEATURE_BITS[j])? as i32;
                            if SEG_FEATURE_SIGNED[j] && r.flag()? {
                                value = -value;
                            }
                        }
                        self.carried.feature_data[i][j] = value as i16;
                    }
                }
            }
        }
        // tile_info( ) (6.2.13, 6.2.14)
        let sb64_cols = (h.mi_cols() + 7) >> 3;
        let mut min_log2 = 0;
        while (MAX_TILE_WIDTH_B64 << min_log2) < sb64_cols {
            min_log2 += 1;
        }
        let mut max_log2 = 1;
        while (sb64_cols >> max_log2) >= MIN_TILE_WIDTH_B64 {
            max_log2 += 1;
        }
        max_log2 -= 1;
        let mut cols = min_log2;
        while cols < max_log2 {
            if r.flag()? {
                cols += 1;
            } else {
                break;
            }
        }
        h.tile_cols_log2 = cols as u8;
        h.tile_rows_log2 = r.f(1)? as u8;
        if h.tile_rows_log2 == 1 {
            h.tile_rows_log2 += r.f(1)? as u8;
        }
        h.header_size_in_bytes = r.f(16)? as u16;
        // trailing_bits( )
        let pos = r.b.pos();
        h.uncompressed_header_size = pos.div_ceil(8);
        if !pos.is_multiple_of(8) && r.f((8 - pos % 8) as u32)? != 0 {
            return Err("damaged stream: a VP9 frame header's trailing bits are not zero".into());
        }
        h.carried = self.carried;
        Ok(h)
    }

    /// color_config( ) (6.2.2).
    fn color_config(&mut self, r: &mut R, profile: u8) -> Result<()> {
        self.bit_depth = if profile >= 2 { if r.flag()? { 12 } else { 10 } } else { 8 };
        if self.bit_depth == 12 {
            return Err("12-bit VP9 is not supported (8 and 10 bits are)".into());
        }
        self.color_space = r.f(3)? as u8;
        if self.color_space == CS_RGB {
            // profiles 0 and 2 cannot be RGB (7.2.2: RGB is 4:4:4, profiles 1 and 3)
            return Err("damaged stream: RGB in VP9 profile 0 or 2".into());
        }
        self.color_range = r.flag()?;
        self.subsampling = (true, true);
        Ok(())
    }
}

fn sync_code(r: &mut R) -> Result<()> {
    if r.f(24)? != 0x49_83_42 {
        return Err("damaged stream: a VP9 frame's sync code is wrong".into());
    }
    Ok(())
}

fn frame_size(r: &mut R, h: &mut FrameHeader) -> Result<()> {
    h.width = r.f(16)? + 1;
    h.height = r.f(16)? + 1;
    Ok(())
}

fn render_size(r: &mut R, h: &mut FrameHeader) -> Result<()> {
    if r.flag()? {
        h.render_width = r.f(16)? + 1;
        h.render_height = r.f(16)? + 1;
    } else {
        (h.render_width, h.render_height) = (h.width, h.height);
    }
    Ok(())
}

/// The first key frame's header in a sample (to size the decoder before decoding), if it starts with one.
pub fn key_frame_in(data: &[u8]) -> Result<Option<FrameHeader>> {
    for (offset, size) in frames_in(data)? {
        let mut st = Vp9::default();
        let h = st.uncompressed_header(&data[offset..offset + size])?;
        if !h.show_existing_frame && h.frame_type == KEY_FRAME {
            return Ok(Some(h));
        }
    }
    Ok(None)
}

/// How a key frame's pictures are stored (color_config( ), 6.2.2 and 7.2.2): any profile, any bit depth, as the
/// media probe reports it (the decoder refuses what it does not play).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stored {
    pub profile: u8,
    pub bit_depth: u32,
    pub color_space: u8,
    pub color_range: bool,
    pub subsampling_x: bool,
    pub subsampling_y: bool,
}

/// The stored format of the first key frame in a sample (frame by frame through a superframe), if it has one.
pub fn stored_format(data: &[u8]) -> Result<Option<Stored>> {
    for (offset, size) in frames_in(data)? {
        let mut r = R { b: Bits::new(&data[offset..offset + size]) };
        if r.f(2)? != 2 {
            return Err("damaged stream: a VP9 frame does not start with its frame marker".into());
        }
        let low = r.f(1)?;
        let high = r.f(1)?;
        let mut st = Stored { profile: ((high << 1) + low) as u8, ..Default::default() };
        if st.profile == 3 {
            r.f(1)?; // reserved_zero
        }
        if r.flag()? {
            continue; // show_existing_frame
        }
        if r.f(1)? as u8 != KEY_FRAME {
            continue;
        }
        r.f(2)?; // show_frame, error_resilient_mode
        sync_code(&mut r)?;
        st.bit_depth = if st.profile >= 2 { if r.flag()? { 12 } else { 10 } } else { 8 };
        st.color_space = r.f(3)? as u8;
        if st.color_space != CS_RGB {
            st.color_range = r.flag()?;
            if st.profile == 1 || st.profile == 3 {
                st.subsampling_x = r.flag()?;
                st.subsampling_y = r.flag()?;
            } else {
                (st.subsampling_x, st.subsampling_y) = (true, true);
            }
        } else {
            st.color_range = true;
        }
        return Ok(Some(st));
    }
    Ok(None)
}

/// The surfaces as the reference bookkeeping (play) uses them.
pub trait Target {
    fn acquire(&mut self) -> Option<u32>;
    fn retain(&mut self, id: u32);
    fn release(&mut self, id: u32);
    fn decode(&mut self, frame: &Frame, id: u32, slots: &[Option<u32>; NUM_REF_FRAMES]) -> Result<()>;
}

/// What one sample gave: the surface to show, the surfaces held for it (the caller releases them once the
/// shown one is queued), and the frames decoded and skipped.
#[derive(Debug, Default)]
pub struct Played {
    pub shown: Option<u32>,
    pub held: Vec<u32>,
    pub decoded: u64,
    pub skipped: u64,
}

/// Carries out a sample's jobs: each frame decoded into a new surface that the slots in its refresh_frame_flags
/// then hold (one reference each). `skip`: frames not to decode (nothing will refer to them and they are not
/// shown). On an error the surfaces taken so far are still accounted for (in `held` or the slots).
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
                p.held.push(id);
                if h.show_frame {
                    p.shown = Some(id);
                }
            }
            Job::Show { slot } => {
                let Some(id) = slots[slot] else { return (p, Err("damaged stream: shows a frame that is not there".into())) };
                t.retain(id);
                p.held.push(id);
                p.shown = Some(id);
            }
        }
    }
    (p, Ok(()))
}

#[cfg(test)]
pub mod tests {
    use super::*;

    // fixtures made with FFmpeg's libvpx-vp9 (work\fixturegen\make-vp9.ps1)
    pub(crate) const V64_WEBM: &[u8] = include_bytes!("../fixtures/v64.webm");
    pub(crate) const V64_10_MKV: &[u8] = include_bytes!("../fixtures/v64-10.mkv");
    pub(crate) const V64_MP4: &[u8] = include_bytes!("../fixtures/v64.mp4");
    pub(crate) const V64_LIVE: &[u8] = include_bytes!("../fixtures/v64-live.mkv");

    /// Writes bits most significant first (test streams).
    #[derive(Default)]
    pub struct W {
        pub d: Vec<u8>,
        n: usize,
    }

    impl W {
        pub fn f(&mut self, v: u32, bits: u32) -> &mut Self {
            for i in (0..bits).rev() {
                if self.n.is_multiple_of(8) {
                    self.d.push(0);
                }
                let bit = ((v >> i) & 1) as u8;
                let last = self.d.len() - 1;
                self.d[last] |= bit << (7 - self.n % 8);
                self.n += 1;
            }
            self
        }
    }

    /// A key frame header of `w` x `h` (profile 0 or 2), compressed header size `hs`, then `pad` octets.
    pub fn key_frame(profile: u32, w: u32, h: u32, hs: u32, pad: usize) -> Vec<u8> {
        let mut b = W::default();
        b.f(2, 2).f(profile & 1, 1).f(profile >> 1, 1).f(0, 1).f(KEY_FRAME as u32, 1).f(1, 1).f(0, 1).f(0x49_83_42, 24);
        if profile >= 2 {
            b.f(0, 1);
        }
        b.f(2, 3).f(0, 1); // BT.709, studio range
        b.f(w - 1, 16).f(h - 1, 16).f(0, 1);
        b.f(1, 1).f(0, 1).f(0, 2); // refresh_frame_context, frame_parallel 0, context 0
        b.f(10, 6).f(0, 3).f(1, 1).f(1, 1); // loop filter level 10, sharpness 0, deltas enabled and updated
        b.f(1, 1).f(2, 6).f(0, 1); // ref delta 0 = +2
        b.f(0, 1).f(0, 1).f(0, 1).f(0, 1).f(0, 1); // the rest not updated
        b.f(60, 8).f(0, 1).f(1, 1).f(3, 4).f(1, 1).f(0, 1); // base_q_idx 60, uv dc delta -3
        b.f(0, 1); // no segmentation
        b.f(0, 1); // tile rows 0 (tile columns: none to read below 256 pixels)
        b.f(hs, 16);
        let mut d = b.d;
        d.extend(std::iter::repeat_n(0x55, pad));
        d
    }

    /// An inter frame that takes LAST's size, refreshes slot 1 and changes the mode delta 1 to -5.
    pub fn inter_frame(show: bool, hs: u32, pad: usize) -> Vec<u8> {
        let mut b = W::default();
        b.f(2, 2).f(0, 2).f(0, 1).f(NON_KEY_FRAME as u32, 1).f(show as u32, 1).f(0, 1);
        if !show {
            b.f(0, 1); // not intra only
        }
        b.f(0, 2).f(0b10, 8); // reset_frame_context 0, refresh slot 1
        b.f(0, 3).f(0, 1).f(1, 3).f(0, 1).f(2, 3).f(1, 1); // refs 0, 1, 2; ALTREF sign bias 1
        b.f(1, 1).f(0, 1).f(1, 1).f(0, 1); // found_ref[0], render same, high precision, filter not switchable
        b.f(2, 2); // raw 2: EIGHTTAP_SHARP
        b.f(1, 1).f(0, 1).f(0, 2);
        b.f(20, 6).f(3, 3).f(1, 1).f(1, 1).f(0, 4).f(0, 1).f(1, 1).f(5, 6).f(1, 1);
        b.f(90, 8).f(0, 3);
        b.f(1, 1).f(1, 1); // segmentation enabled, update map
        for _ in 0..7 {
            b.f(1, 1).f(128, 8);
        }
        b.f(0, 1).f(1, 1).f(0, 1); // no temporal update; update data, deltas
        for i in 0..8 {
            b.f(1, 1).f(i, 8).f(1, 1); // alt q: -i
            b.f(0, 1).f(0, 1).f(0, 1);
        }
        b.f(0, 1);
        b.f(hs, 16);
        let mut d = b.d;
        d.extend(std::iter::repeat_n(0x33, pad));
        d
    }

    #[test]
    fn key_and_inter_headers_read_as_written() {
        let mut st = Vp9::default();
        let k = key_frame(0, 352, 288, 5, 20);
        let jobs = st.sample(&k).unwrap();
        let Job::Decode(f) = &jobs[0] else { panic!() };
        let h = f.header.clone();
        assert_eq!((h.frame_type, h.width, h.height, h.bit_depth, h.color_space, h.refresh_frame_flags), (KEY_FRAME, 352, 288, 8, 2, 0xff));
        assert_eq!((h.loop_filter_level, h.base_q_idx, h.delta_q_uv_dc, h.header_size_in_bytes), (10, 60, -3, 5));
        assert_eq!(h.carried.ref_deltas, [2, 0, -1, -1]);
        // 8 + 24 + 4 + 33 + 4 + 11 + 8 + 5 + 8 + 1 + 6 + 1 + 1 + 1 + 16 = 131 bits: 17 octets
        assert_eq!(h.uncompressed_header_size, 17);
        assert!(!h.use_prev_frame_mvs);
        let jobs = st.sample(&inter_frame(true, 3, 10)).unwrap();
        let Job::Decode(f) = &jobs[0] else { panic!() };
        let h = &f.header;
        assert_eq!((h.width, h.height, h.found_ref, h.interpolation_filter, h.refresh_frame_flags), (352, 288, Some(0), 2, 0b10));
        assert_eq!(h.ref_frame_sign_bias, [false, false, false, true]);
        // the ref delta from the key frame stays, the mode delta is new
        assert_eq!((h.carried.ref_deltas, h.carried.mode_deltas), ([2, 0, -1, -1], [0, -5]));
        assert!(h.segmentation_enabled && h.carried.feature_enabled[3][0] && !h.carried.feature_enabled[3][1]);
        assert_eq!(h.carried.feature_data[3][0], -3);
        assert_eq!(h.carried.tree_probs, [128; 7]);
        assert!(h.use_prev_frame_mvs);
        assert_eq!(f.slots[1].width, 352);
        // a hidden frame: the next one may not use its motion vectors
        st.sample(&inter_frame(false, 3, 10)).unwrap();
        let jobs = st.sample(&inter_frame(true, 3, 10)).unwrap();
        let Job::Decode(f) = &jobs[0] else { panic!() };
        assert!(!f.header.use_prev_frame_mvs);
        // a key frame resets the carried values
        let h = st.uncompressed_header(&key_frame(0, 352, 288, 5, 20)).unwrap();
        assert_eq!((h.carried.mode_deltas, h.carried.feature_enabled[3][0]), ([0, 0], false));
    }

    #[test]
    fn superframes_split_and_hidden_frames_are_shown_later() {
        let k = key_frame(0, 64, 48, 4, 8);
        let hidden = inter_frame(false, 2, 6);
        let shown = inter_frame(true, 2, 6);
        let mut sf = hidden.clone();
        sf.extend_from_slice(&shown);
        // index: marker 0b110, 2 octets per size, 2 frames
        let marker = 0xc0 | (1 << 3) | 1;
        sf.push(marker);
        for len in [hidden.len(), shown.len()] {
            sf.extend_from_slice(&(len as u16).to_le_bytes());
        }
        sf.push(marker);
        assert_eq!(frames_in(&sf).unwrap(), vec![(0, hidden.len()), (hidden.len(), shown.len())]);
        // a size past the index is refused
        let mut bad = sf.clone();
        let n = bad.len();
        bad[n - 2] = 0x7f;
        assert!(frames_in(&bad).is_err());
        let mut st = Vp9::default();
        assert_eq!(st.sample(&k).unwrap().len(), 1);
        let jobs = st.sample(&sf).unwrap();
        assert_eq!(jobs.len(), 2);
        // show_existing_frame of slot 1
        let jobs = st.sample(&[0b1000_1001, 0]).unwrap();
        assert_eq!(jobs, vec![Job::Show { slot: 1 }]);
        // before any key frame, frames are skipped
        let mut fresh = Vp9::default();
        assert!(fresh.sample(&shown).unwrap().is_empty());
    }

    #[test]
    fn refusals_name_what_is_missing() {
        let mut st = Vp9::default();
        let mut p1 = key_frame(0, 64, 48, 4, 8);
        p1[0] = (p1[0] & 0b1100_1111) | 0b0010_0000; // profile 1
        assert!(st.uncompressed_header(&p1).unwrap_err().contains("profile 1"));
        let p2 = key_frame(2, 64, 48, 4, 8);
        assert_eq!(st.uncompressed_header(&p2).unwrap().bit_depth, 10);
        // every truncation is an error, never a panic
        let k = key_frame(0, 64, 48, 4, 8);
        for n in 0..k.len() {
            let _ = Vp9::default().sample(&k[..n]);
        }
        assert!(Vp9::default().sample(&k[..10]).is_err());
    }

    /// (packets, frames, hidden frames, key frames, frames with segmentation, error resilient frames), as FFmpeg's
    /// trace_headers reads each fixture (workixturegen\*.trace.txt).
    #[test]
    fn fixtures_read_as_ffmpeg_reads_them() {
        use crate::demux::Demuxer;
        for (name, file, want) in [
            ("v64.webm", V64_WEBM, (30, 31, 1, 3, 0, 0)),
            ("v64-10.mkv", V64_10_MKV, (20, 20, 0, 2, 20, 0)),
            ("v64.mp4", V64_MP4, (24, 24, 0, 2, 0, 24)),
            ("v64-live.mkv", V64_LIVE, (30, 31, 1, 3, 0, 0)),
        ] {
            let mut cur = std::io::Cursor::new(file);
            let (mut dm, video) = Demuxer::open(&mut cur).unwrap();
            let mut st = Vp9::default();
            let mut buf = Vec::new();
            let mut got = (0, 0, 0, 0, 0, 0);
            while dm.next(&mut cur, &mut buf).unwrap().is_some() {
                got.0 += 1;
                for job in st.sample(&buf).unwrap() {
                    let Job::Decode(f) = job else { continue };
                    let h = &f.header;
                    got.1 += 1;
                    got.2 += !h.show_frame as u32;
                    got.3 += (h.frame_type == KEY_FRAME) as u32;
                    got.4 += h.segmentation_enabled as u32;
                    got.5 += h.error_resilient_mode as u32;
                }
                buf.clear();
            }
            assert_eq!(got, want, "{name}");
            let key = key_frame_in(&{
                let mut c = std::io::Cursor::new(file);
                let (mut d, _) = Demuxer::open(&mut c).unwrap();
                let mut b = Vec::new();
                d.next(&mut c, &mut b).unwrap();
                b
            })
            .unwrap()
            .unwrap();
            assert_eq!((key.width, key.height), (video.width, video.height), "{name}");
        }
    }

    #[test]
    fn picture_parameters_follow_the_dxva_layout() {
        let mut st = Vp9::default();
        st.sample(&key_frame(0, 352, 288, 5, 20)).unwrap();
        let jobs = st.sample(&inter_frame(true, 3, 10)).unwrap();
        let Job::Decode(f) = &jobs[0] else { panic!() };
        let slots = [Some(3), Some(4), Some(5), Some(6), Some(7), Some(8), Some(9), Some(10)];
        let p = crate::dxva::vp9_pic_params(f, 11, &slots, 0x0102_0304);
        assert_eq!(p.len(), crate::dxva::VP9_PIC_PARAMS_SIZE);
        let u16at = |i: usize| u16::from_le_bytes([p[i], p[i + 1]]);
        let u32at = |i: usize| u32::from_le_bytes(p[i..i + 4].try_into().unwrap());
        assert_eq!((p[0], p[1]), (11, 0));
        // frame_type 1, show_frame, subsampling x and y, refresh_frame_context, allow_high_precision_mv
        assert_eq!(u16at(2), 1 | 1 << 1 | 1 << 3 | 1 << 4 | 1 << 6 | 1 << 13);
        assert_eq!((u32at(4), u32at(8)), (352, 288));
        assert_eq!(&p[12..16], &[0, 0, 2, 0]); // 8 bits, EIGHTTAP_SHARP
        assert_eq!(&p[16..24], &[3, 4, 5, 6, 7, 8, 9, 10]);
        assert_eq!((u32at(24), u32at(56 - 4), u32at(56), u32at(88 - 4)), (352, 352, 288, 288));
        assert_eq!(&p[88..91], &[3, 4, 5]); // LAST, GOLDEN, ALTREF from ref_frame_idx 0, 1, 2
        assert_eq!(&p[91..95], &[0, 0, 0, 1]);
        assert_eq!((p[95], p[96], p[97]), (20, 3, 0b111)); // level, sharpness, deltas enabled + updated + prev MVs
        assert_eq!(&p[98..104], &[2, 0, 0xff, 0xff, 0, (-5i8) as u8]);
        assert_eq!((u16at(104), p[106], p[107], p[108]), (90, 0, 0, 0));
        assert_eq!(p[109], 0b011); // segmentation enabled, map updated, no temporal update, deltas
        assert_eq!(&p[110..117], &[128; 7]);
        assert_eq!(&p[117..120], &[255; 3]);
        assert_eq!(i16::from_le_bytes([p[120 + 3 * 8], p[121 + 3 * 8]]), -3); // feature_data[3][0]
        assert_eq!(&p[184..192], &[1; 8]); // feature_mask: alt q in every segment
        assert_eq!((p[192], p[193]), (0, 0));
        assert_eq!(u16at(196), 3); // first_partition_size
        assert_eq!(u32at(204), 0x0102_0304);
        // a key frame refers to nothing
        let k = st.sample(&key_frame(0, 352, 288, 5, 20)).unwrap();
        let Job::Decode(f) = &k[0] else { panic!() };
        let p = crate::dxva::vp9_pic_params(f, 0, &[None; 8], 0);
        assert_eq!(&p[16..24], &[0xff; 8]);
        assert_eq!(&p[88..91], &[0xff; 3]);
        assert_eq!(u32at(24), 352, "the old parameters");
        assert_eq!(u32::from_le_bytes(p[24..28].try_into().unwrap()), 0, "an empty slot has no size");
    }
}
