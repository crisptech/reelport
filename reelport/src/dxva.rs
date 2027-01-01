//! H.264 decoding on the graphics card through Direct3D 11 video (DXVA): an ID3D11VideoDecoder with the
//! H.264 VLD profile writes each picture into one slice of an NV12 texture array, which the renderer then
//! samples directly (no copy to system memory, no colour conversion on the CPU).
//!
//! The decoder uses DXVA's short slice format: the accelerator parses the slice headers itself, so the host
//! sends the picture parameters (with the decoded picture buffer as the reference frame list), the scaling
//! matrices, one short slice control entry per slice and the slices with start codes. Written from the DXVA
//! specification for H.264 and the Direct3D 11 video documentation. HEVC (Main, Main 10) works the same way
//! with its own structures; AV1 (profile 0) sends DXVA_PicParams_AV1 with the eight reference slots' surfaces,
//! one DXVA_Tile_AV1 per tile and the tiles' data (layouts from the dxva.h pages of Microsoft's documentation).
//! VP9 (profiles 0 and 2) sends DXVA_PicParams_VP9 with the eight slots' surfaces and sizes, one
//! DXVA_Slice_VPx_Short and the whole frame (Microsoft's "DirectX Video Acceleration Specification for VP8 and VP9").
//! MPEG-2 (main profile, 4:2:0) sends DXVA 1's DXVA_PictureParameters, DXVA_QmatrixData and one DXVA_SliceInfo per
//! slice with the slices as they are (the VLD mode: the accelerator parses the macroblocks; layouts from the dxva.h
//! pages of the Windows driver documentation, the MPEG-2 bits of wBitstreamPCEelements from Microsoft's DXVA
//! document for MPEG-1 and MPEG-2 VLD). Interlaced MPEG-2 is shown through `out` (deint.rs).

use crate::h264::{Current, Picture, Ref, Sps};
use crate::{av1, hevc, mpeg2, vp9};
use crate::sys::*;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

pub fn check(hr: i32, what: &str) -> Result<(), String> {
    if hr < 0 {
        Err(format!("{what} failed ({:#010x}){}", hr as u32, if hr == 0x887A0005u32 as i32 { ", the graphics device was removed" } else { "" }))
    } else {
        Ok(())
    }
}

/// sizeof(DXVA_PicParams_H264), sizeof(DXVA_Qmatrix_H264), sizeof(DXVA_Slice_H264_Short) (packed structures).
pub const PIC_PARAMS_SIZE: usize = 1040;
pub const QMATRIX_SIZE: usize = 224;
pub const SLICE_SHORT_SIZE: usize = 10;

/// D3D11_BOX: a region of a subresource (texels; front and back 0 and 1 for a 2D texture).
#[repr(C)]
#[allow(non_camel_case_types)]
struct D3D11_BOX {
    left: u32,
    top: u32,
    front: u32,
    right: u32,
    bottom: u32,
    back: u32,
}

pub struct Decoder {
    vctx: Com,
    /// The device's immediate context (copies between surfaces: `conceal`).
    ctx: Com,
    decoder: Com,
    /// The NV12 texture array the pictures are decoded into (also sampled by the renderer).
    pub texture: Com,
    views: Vec<Com>,
    /// Holders of each surface: the decoded picture buffer, the display queue, the screen.
    refs: Vec<u32>,
    /// Coded size (whole macroblocks) and the visible part (x, y, w, h).
    pub coded: (u32, u32),
    pub visible: (u32, u32, u32, u32),
    /// What the decoder was made for (a new SPS that changes it needs a new decoder).
    pub made_for: (u32, u32, u32),
    feedback: u32,
    bits: Vec<u8>,
    /// DXGI_FORMAT_NV12 (8 bits) or DXGI_FORMAT_P010 (10 bits in the high bits of 16).
    pub format: u32,
    pub label: String,
    /// The pictures are shown from a texture of their own instead of the array (interlaced MPEG-2: deinterlaced
    /// there by the video processor, or copied).
    pub out: Option<Box<crate::deint::Out>>,
}

/// Picture size and DPB need of an SPS, compared to decide whether a decoder still fits.
pub fn shape(sps: &Sps) -> (u32, u32, u32) {
    (sps.width_mbs, sps.height_mbs(), sps.dpb_frames())
}

/// What a decoder is made for: the DXVA profile, the surface format and the bitstream formats it may take
/// (DXVA's ConfigBitstreamRaw values, in order of preference).
#[derive(Clone, Copy, Debug)]
pub struct Profile {
    pub guid: GUID,
    pub format: u32,
    pub name: &'static str,
    pub raw: &'static [u32],
}

pub const H264: Profile = Profile { guid: H264_VLD_NOFGT, format: DXGI_FORMAT_NV12, name: "H.264 VLD", raw: &[2] };
pub const HEVC_MAIN: Profile = Profile { guid: HEVC_VLD_MAIN, format: DXGI_FORMAT_NV12, name: "HEVC Main VLD", raw: &[1, 2] };
pub const HEVC_MAIN10: Profile = Profile { guid: HEVC_VLD_MAIN10, format: DXGI_FORMAT_P010, name: "HEVC Main 10 VLD", raw: &[1, 2] };
/// AV1 main profile: one decoder profile for 8 bits (NV12 surfaces) and 10 bits (P010).
pub const AV1_MAIN: Profile = Profile { guid: AV1_VLD_PROFILE0, format: DXGI_FORMAT_NV12, name: "AV1 profile 0 VLD", raw: &[1, 2] };
pub const AV1_MAIN10: Profile = Profile { guid: AV1_VLD_PROFILE0, format: DXGI_FORMAT_P010, name: "AV1 profile 0 VLD", raw: &[1, 2] };
/// VP9 profile 0 (8 bits, NV12) and profile 2 restricted to 10 bits (P010). ConfigBitstreamRaw is 1 always (the
/// DXVA VPx document, 1.9.2).
pub const VP9_PROFILE0: Profile = Profile { guid: VP9_VLD_PROFILE0, format: DXGI_FORMAT_NV12, name: "VP9 profile 0 VLD", raw: &[1] };
pub const VP9_PROFILE2: Profile = Profile { guid: VP9_VLD_10BIT_PROFILE2, format: DXGI_FORMAT_P010, name: "VP9 profile 2 VLD", raw: &[1] };
/// MPEG-2 main profile: the raw bitstream (ConfigBitstreamRaw 1, as Microsoft's DXVA document for MPEG-1 and
/// MPEG-2 VLD sets it).
pub const MPEG2: Profile = Profile { guid: MPEG2_VLD, format: DXGI_FORMAT_NV12, name: "MPEG-2 VLD", raw: &[1] };

/// The decoder profiles the graphics card offers (for messages and tests).
pub fn profiles(device: &Com) -> Result<Vec<GUID>, String> {
    let vdev = device.query(&IID_ID3D11VIDEODEVICE).map_err(|hr| format!("no Direct3D 11 video device ({hr:#x})"))?;
    // SAFETY: ID3D11VideoDevice methods with valid out-parameters
    unsafe {
        let count: unsafe extern "system" fn(*mut c_void) -> u32 = vdev.method(slot::VDEV_GET_VIDEO_DECODER_PROFILE_COUNT);
        let profile: unsafe extern "system" fn(*mut c_void, u32, *mut GUID) -> i32 = vdev.method(slot::VDEV_GET_VIDEO_DECODER_PROFILE);
        let mut out = Vec::new();
        for i in 0..count(vdev.0) {
            let mut g = GUID::default();
            if profile(vdev.0, i, &mut g) >= 0 {
                out.push(g);
            }
        }
        Ok(out)
    }
}

impl Decoder {
    /// Makes the H.264 decoder and its decode targets for the stream an SPS describes.
    pub fn new(device: &Com, context: &Com, sps: &Sps, extra: u32, adapter: &str) -> Result<Decoder, String> {
        Self::new_for(device, context, &H264, sps.coded_size(), sps.visible(), sps.dpb_frames() + extra, shape(sps), adapter)
    }

    /// Makes a decoder for `p` and `surfaces` decode targets of the coded size (at least what the driver asks).
    #[allow(clippy::too_many_arguments)]
    pub fn new_for(device: &Com, context: &Com, p: &Profile, coded: (u32, u32), visible: (u32, u32, u32, u32), surfaces: u32, made_for: (u32, u32, u32), adapter: &str) -> Result<Decoder, String> {
        let vdev = device.query(&IID_ID3D11VIDEODEVICE).map_err(|hr| format!("no Direct3D 11 video device ({hr:#x})"))?;
        let vctx = context.query(&IID_ID3D11VIDEOCONTEXT).map_err(|hr| format!("no Direct3D 11 video context ({hr:#x})"))?;
        let (cw, ch) = coded;
        let what = p.name.trim_end_matches(" VLD");
        // SAFETY: ID3D11VideoDevice methods with valid descriptions and out-parameters
        unsafe {
            if !profiles(device)?.contains(&p.guid) {
                return Err(format!("the graphics card ({adapter}) offers no {what} decoding"));
            }
            let format: unsafe extern "system" fn(*mut c_void, *const GUID, u32, *mut i32) -> i32 = vdev.method(slot::VDEV_CHECK_VIDEO_DECODER_FORMAT);
            let mut ok = 0;
            check(format(vdev.0, &p.guid, p.format, &mut ok), "CheckVideoDecoderFormat")?;
            if ok == 0 {
                return Err(format!("the graphics card's {what} decoder cannot write {}", if p.format == DXGI_FORMAT_P010 { "P010" } else { "NV12" }));
            }
            let desc = D3D11_VIDEO_DECODER_DESC { Guid: p.guid, SampleWidth: cw, SampleHeight: ch, OutputFormat: p.format };
            let config_count: unsafe extern "system" fn(*mut c_void, *const D3D11_VIDEO_DECODER_DESC, *mut u32) -> i32 =
                vdev.method(slot::VDEV_GET_VIDEO_DECODER_CONFIG_COUNT);
            let get_config: unsafe extern "system" fn(*mut c_void, *const D3D11_VIDEO_DECODER_DESC, u32, *mut D3D11_VIDEO_DECODER_CONFIG) -> i32 =
                vdev.method(slot::VDEV_GET_VIDEO_DECODER_CONFIG);
            let mut n = 0;
            check(config_count(vdev.0, &desc, &mut n), "GetVideoDecoderConfigCount")
                .map_err(|e| format!("{e}: the graphics card cannot decode {what} at {cw}x{ch}"))?;
            let mut configs = Vec::new();
            for i in 0..n {
                let mut c = D3D11_VIDEO_DECODER_CONFIG::default();
                if get_config(vdev.0, &desc, i, &mut c) >= 0 {
                    configs.push(c);
                }
            }
            let config = p
                .raw
                .iter()
                .find_map(|&raw| configs.iter().find(|c| c.ConfigBitstreamRaw == raw).copied())
                .ok_or_else(|| format!("the graphics card's {what} decoder offers no short slice format (raw formats {:?}; long format is not supported)", configs.iter().map(|c| c.ConfigBitstreamRaw).collect::<Vec<_>>()))?;
            let surfaces = surfaces.max(config.ConfigMinRenderTargetBuffCount as u32).min(64);
            let tex_desc = D3D11_TEXTURE2D_DESC {
                Width: cw,
                Height: ch,
                MipLevels: 1,
                ArraySize: surfaces,
                Format: p.format,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_DECODER | D3D11_BIND_SHADER_RESOURCE,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut texture = Com::null();
            let make_tex: unsafe extern "system" fn(*mut c_void, *const D3D11_TEXTURE2D_DESC, *const c_void, *mut *mut c_void) -> i32 =
                device.method(slot::DEV_CREATE_TEXTURE2D);
            check(make_tex(device.0, &tex_desc, null(), &mut texture.0), "CreateTexture2D (decode targets that shaders can read)")?;
            let mut decoder = Com::null();
            let make_dec: unsafe extern "system" fn(*mut c_void, *const D3D11_VIDEO_DECODER_DESC, *const D3D11_VIDEO_DECODER_CONFIG, *mut *mut c_void) -> i32 =
                vdev.method(slot::VDEV_CREATE_VIDEO_DECODER);
            check(make_dec(vdev.0, &desc, &config, &mut decoder.0), "CreateVideoDecoder")
                .map_err(|e| format!("{e}: the graphics card cannot decode {what} at {cw}x{ch}"))?;
            let make_view: unsafe extern "system" fn(*mut c_void, *mut c_void, *const D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC, *mut *mut c_void) -> i32 =
                vdev.method(slot::VDEV_CREATE_VIDEO_DECODER_OUTPUT_VIEW);
            let mut views = Vec::new();
            for i in 0..surfaces {
                let d = D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC { DecodeProfile: p.guid, ViewDimension: D3D11_VDOV_DIMENSION_TEXTURE2D, ArraySlice: i };
                let mut v = Com::null();
                check(make_view(vdev.0, texture.0, &d, &mut v.0), "CreateVideoDecoderOutputView")?;
                views.push(v);
            }
            let fmt = if p.format == DXGI_FORMAT_P010 { "P010" } else { "NV12" };
            Ok(Decoder {
                vctx,
                ctx: context.share(),
                decoder,
                texture,
                views,
                refs: vec![0; surfaces as usize],
                coded: (cw, ch),
                visible,
                made_for,
                feedback: 0,
                bits: Vec::new(),
                format: p.format,
                label: format!("D3D11VA {} on {adapter} ({}, {surfaces} {fmt} surfaces sampled in place)", p.name, if p.guid == MPEG2_VLD { "raw bitstream" } else { "short slices" }),
                out: None,
            })
        }
    }

    pub fn surfaces(&self) -> u32 {
        self.refs.len() as u32
    }

    pub fn free_surfaces(&self) -> usize {
        self.refs.iter().filter(|&&r| r == 0).count()
    }

    /// A surface nobody holds, now held once (by the caller, for the decoded picture buffer).
    pub fn acquire(&mut self) -> Option<u32> {
        let i = self.refs.iter().position(|&r| r == 0)?;
        self.refs[i] = 1;
        Some(i as u32)
    }

    pub fn retain(&mut self, id: u32) {
        if let Some(r) = self.refs.get_mut(id as usize) {
            *r += 1;
        }
    }

    pub fn release(&mut self, id: u32) {
        if let Some(r) = self.refs.get_mut(id as usize) {
            *r = r.saturating_sub(1);
        }
    }

    /// Copies the picture in surface `from` into surface `to` before a picture is decoded there: macroblocks no slice
    /// covers (lost on the network) then show the picture nearest in time instead of whatever the surface last held
    /// (FFmpeg's simplest concealment). A whole picture overwrites every macroblock, so nothing changes when nothing is
    /// lost.
    pub fn conceal(&self, from: u32, to: u32) {
        let n = self.surfaces();
        if from == to || from >= n || to >= n {
            return;
        }
        // SAFETY: CopySubresourceRegion between two different array slices of the decoder's own texture (same format
        // and size, so no box), on the context this render thread made
        unsafe {
            let copy: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32, u32, u32, *mut c_void, u32, *const c_void) =
                self.ctx.method(slot::CTX_COPY_SUBRESOURCE_REGION);
            copy(self.ctx.0, self.texture.0, to, 0, 0, 0, self.texture.0, from, null());
        }
    }

    /// Copies macroblock runs `runs` ([first, end) in raster order, `width_mbs` a row) of the picture in surface `from`
    /// into surface `to` after a picture was decoded there: the H.264 decoder of some cards fills what no slice covered
    /// with grey itself (an IDR picture that lost its first slice stays grey to the next keyframe), so what was lost is
    /// put back from the nearest picture after decoding.
    pub fn conceal_mbs(&self, from: u32, to: u32, runs: &[(u32, u32)], width_mbs: u32) {
        let n = self.surfaces();
        if from == to || from >= n || to >= n || width_mbs == 0 {
            return;
        }
        let (cw, ch) = self.coded;
        let mut boxes = Vec::new();
        for &(a, b) in runs {
            let mut m = a;
            while m < b {
                let row = m / width_mbs;
                let row_end = (row + 1) * width_mbs;
                let (x0, mut y1, mut next) = ((m % width_mbs) * 16, row * 16 + 16, b.min(row_end));
                let x1 = if next == row_end { width_mbs * 16 } else { (next % width_mbs) * 16 };
                if x0 == 0 && next == row_end {
                    // whole rows at once
                    let rows = (b - m) / width_mbs;
                    y1 = (row + rows) * 16;
                    next = m + rows * width_mbs;
                }
                let bx = D3D11_BOX { left: x0, top: row * 16, front: 0, right: x1.min(cw), bottom: y1.min(ch), back: 1 };
                if bx.right > bx.left && bx.bottom > bx.top {
                    boxes.push(bx);
                }
                m = next;
            }
        }
        // SAFETY: CopySubresourceRegion between two different array slices of the decoder's own texture, boxes inside
        // the coded size on 16-pixel boundaries (even, as NV12 and P010 need), on the context this thread made
        unsafe {
            let copy: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32, u32, u32, *mut c_void, u32, *const D3D11_BOX) =
                self.ctx.method(slot::CTX_COPY_SUBRESOURCE_REGION);
            for bx in &boxes {
                copy(self.ctx.0, self.texture.0, to, bx.left, bx.top, 0, self.texture.0, from, bx);
            }
        }
    }

    /// The texture the renderer samples and how many slices of it hold pictures.
    pub fn shown_texture(&self) -> (&Com, u32) {
        match &self.out {
            Some(o) => (&o.texture, 1),
            None => (&self.texture, self.surfaces()),
        }
    }

    /// Gets field `field` of the frame in surface `id` ready for drawing (with `out`: deinterlaced or copied into its
    /// texture; `future`: the next frame, decoded and held by the caller); returns the texture slice it is in.
    pub fn present(&mut self, context: &Com, id: u32, field: u8, future: Option<u32>) -> Result<u32, String> {
        let Some(out) = self.out.as_mut() else { return Ok(id) };
        let new_frame = out.current != Some(id);
        self.move_on(id);
        let out = self.out.as_mut().ok_or("no output texture")?;
        out.show(context, &self.texture, id, field, new_frame, future)?;
        Ok(0)
    }

    /// A frame decoded on the way to a seek's target, not shown: a past frame for the deinterlacer all the same.
    pub fn passed(&mut self, id: u32) {
        let new_frame = self.out.as_ref().is_some_and(|o| o.current != Some(id));
        self.move_on(id);
        if let Some(out) = self.out.as_mut() {
            out.passed(new_frame);
        }
    }

    /// Makes the frame in surface `id` the current one.
    fn move_on(&mut self, id: u32) {
        let Some(out) = self.out.as_mut() else { return };
        if out.current != Some(id) {
            // the frame shown before becomes a past frame of the deinterlacer; all stay held until they move on
            if let Some(c) = out.current.replace(id) {
                out.past.push_back(c);
            }
            let gone = if out.past.len() > out.past_frames as usize { out.past.pop_front() } else { None };
            if let Some(r) = self.refs.get_mut(id as usize) {
                *r += 1;
            }
            if let Some(g) = gone {
                if let Some(r) = self.refs.get_mut(g as usize) {
                    *r = r.saturating_sub(1);
                }
            }
        }
    }

    /// Forgets the frames the deinterlacer holds (a seek: the next frame has no past).
    pub fn forget_shown(&mut self) {
        let Some(out) = self.out.as_mut() else { return };
        out.named = None;
        let held: Vec<u32> = out.past.drain(..).chain(out.current.take()).collect();
        for id in held {
            self.release(id);
        }
    }

    /// Decodes one MPEG-2 picture (a frame, or one field of it) of access unit `au` into surface `target`, from the
    /// reference frames `forward` and `backward`.
    pub fn decode_mpeg2(&mut self, seq: &mpeg2::Sequence, pic: &mpeg2::Picture, au: &[u8], target: u32, forward: Option<u32>, backward: Option<u32>) -> Result<(), String> {
        let view = self.views.get(target as usize).ok_or("bad decode surface")?.0;
        let params = mpeg2_pic_params(seq, pic, target, forward, backward);
        let qmatrix = mpeg2_qmatrix(&pic.matrices);
        self.bits.clear();
        let (control, mbs) = mpeg2_slices(seq, pic, au, &mut self.bits)?;
        let used = self.bits.len();
        self.bits.resize(used.div_ceil(128) * 128, 0);
        let buffers = [(buffer::PICTURE_PARAMETERS, &params[..]), (buffer::INVERSE_QUANTIZATION_MATRIX, &qmatrix[..]), (buffer::SLICE_CONTROL, &control[..]), (buffer::BITSTREAM, &self.bits[..])];
        submit(&self.vctx, self.decoder.0, view, &buffers, mbs)
    }

    /// Decodes one picture into surface `target`.
    pub fn decode(&mut self, pic: &Picture, cur: &Current, target: u32) -> Result<(), String> {
        let view = self.views.get(target as usize).ok_or("bad decode surface")?.0;
        self.feedback = self.feedback.wrapping_add(1).max(1);
        let params = pic_params(pic, cur, target, self.feedback);
        let qmatrix = qmatrix(pic);
        // the slices with start codes, and one short slice control entry each
        self.bits.clear();
        let mut control = Vec::with_capacity(pic.slices.len() * SLICE_SHORT_SIZE);
        for s in &pic.slices {
            let at = self.bits.len() as u32;
            self.bits.extend_from_slice(&[0, 0, 1]);
            self.bits.extend_from_slice(s);
            control.extend_from_slice(&at.to_le_bytes());
            control.extend_from_slice(&((s.len() + 3) as u32).to_le_bytes());
            control.extend_from_slice(&0u16.to_le_bytes());
        }
        let used = self.bits.len();
        self.bits.resize(used.div_ceil(128) * 128, 0);
        let mbs = pic.sps.width_mbs * pic.sps.height_mbs();
        let buffers = [(buffer::PICTURE_PARAMETERS, &params[..]), (buffer::INVERSE_QUANTIZATION_MATRIX, &qmatrix[..]), (buffer::SLICE_CONTROL, &control[..]), (buffer::BITSTREAM, &self.bits[..])];
        submit(&self.vctx, self.decoder.0, view, &buffers, mbs)
    }

    /// Decodes one HEVC picture into surface `target`.
    pub fn decode_hevc(&mut self, pic: &hevc::Picture, cur: &hevc::Current, target: u32) -> Result<(), String> {
        let view = self.views.get(target as usize).ok_or("bad decode surface")?.0;
        self.feedback = self.feedback.wrapping_add(1).max(1);
        let params = hevc_pic_params(pic, cur, target, self.feedback);
        self.bits.clear();
        let mut control = Vec::with_capacity(pic.slices.len() * SLICE_SHORT_SIZE);
        for s in &pic.slices {
            let at = self.bits.len() as u32;
            self.bits.extend_from_slice(&[0, 0, 1]);
            self.bits.extend_from_slice(s);
            control.extend_from_slice(&at.to_le_bytes());
            control.extend_from_slice(&((s.len() + 3) as u32).to_le_bytes());
            control.extend_from_slice(&0u16.to_le_bytes());
        }
        let used = self.bits.len();
        self.bits.resize(used.div_ceil(128) * 128, 0);
        let ctbs = pic.sps.width_in_ctbs() * pic.sps.height_in_ctbs();
        let qmatrix = hevc_qmatrix(pic);
        let mut buffers = vec![(buffer::PICTURE_PARAMETERS, &params[..])];
        if let Some(q) = &qmatrix {
            buffers.push((buffer::INVERSE_QUANTIZATION_MATRIX, &q[..]));
        }
        buffers.push((buffer::SLICE_CONTROL, &control[..]));
        buffers.push((buffer::BITSTREAM, &self.bits[..]));
        submit(&self.vctx, self.decoder.0, view, &buffers, ctbs)
    }

    /// Decodes one AV1 frame into surface `target`: `sample` is the temporal unit its tiles are in, `slots` the
    /// surface of each reference slot before this frame's refresh (None: empty).
    pub fn decode_av1(&mut self, seq: &av1::SequenceHeader, frame: &av1::Frame, sample: &[u8], target: u32, slots: &[Option<u32>; 8]) -> Result<(), String> {
        let view = self.views.get(target as usize).ok_or("bad decode surface")?.0;
        // StatusReportFeedbackNumber 0: no status report. Direct3D 11 defines no way to read them back, and the
        // RTX 4060's driver (32.0.16.1714) keeps 24 unread reports per decoder and then ends the process
        // (0xc0000409 in nvwgf2umx.dll at the 25th frame; work\m6\progress-stage2.md)
        let params = av1_pic_params(seq, frame, target, slots, 0);
        // the tiles' data one after another, and a DXVA_Tile_AV1 for each
        self.bits.clear();
        let mut control = Vec::with_capacity(frame.tiles.len() * AV1_TILE_SIZE);
        for t in &frame.tiles {
            let data = sample.get(t.offset..t.offset + t.size).ok_or("damaged stream: a tile is outside its sample")?;
            control.extend_from_slice(&(self.bits.len() as u32).to_le_bytes());
            control.extend_from_slice(&(t.size as u32).to_le_bytes());
            control.extend_from_slice(&t.row.to_le_bytes());
            control.extend_from_slice(&t.col.to_le_bytes());
            control.extend_from_slice(&[0, 0, 0xff, 0]); // Reserved16Bits, anchor_frame (none), Reserved8Bits
            self.bits.extend_from_slice(data);
        }
        let used = self.bits.len();
        self.bits.resize(used.div_ceil(128) * 128, 0);
        let buffers = [(buffer::PICTURE_PARAMETERS, &params[..]), (buffer::SLICE_CONTROL, &control[..]), (buffer::BITSTREAM, &self.bits[..])];
        submit(&self.vctx, self.decoder.0, view, &buffers, frame.tiles.len() as u32)
    }

    /// Decodes one VP9 frame (`data`: the frame's octets, headers included) into surface `target`; `slots`: the
    /// surface of each reference slot before this frame's refresh (None: empty).
    pub fn decode_vp9(&mut self, frame: &vp9::Frame, data: &[u8], target: u32, slots: &[Option<u32>; 8]) -> Result<(), String> {
        let view = self.views.get(target as usize).ok_or("bad decode surface")?.0;
        let (cw, ch) = self.coded;
        if frame.header.width > cw || frame.header.height > ch {
            return Err(format!("a VP9 frame of {}x{} does not fit the decoder's {cw}x{ch} surfaces", frame.header.width, frame.header.height));
        }
        // StatusReportFeedbackNumber 0, as for AV1: the RTX 4060's driver ends the process after 24 unread
        // status reports (work\m6\progress-stage2.md)
        let params = vp9_pic_params(frame, target, slots, 0);
        self.bits.clear();
        self.bits.extend_from_slice(data);
        let used = self.bits.len();
        self.bits.resize(used.div_ceil(128) * 128, 0);
        // DXVA_Slice_VPx_Short: the whole frame, all in this buffer
        let mut control = Vec::with_capacity(SLICE_SHORT_SIZE);
        control.extend_from_slice(&0u32.to_le_bytes());
        control.extend_from_slice(&(used as u32).to_le_bytes());
        control.extend_from_slice(&0u16.to_le_bytes());
        let sbs = frame.header.mi_cols().div_ceil(8) * frame.header.mi_rows().div_ceil(8);
        let buffers = [(buffer::PICTURE_PARAMETERS, &params[..]), (buffer::SLICE_CONTROL, &control[..]), (buffer::BITSTREAM, &self.bits[..])];
        submit(&self.vctx, self.decoder.0, view, &buffers, sbs)
    }
}

/// sizeof(DXVA_PictureParameters), sizeof(DXVA_QmatrixData) (four matrices of 64 WORDs) and sizeof(DXVA_SliceInfo):
/// the members one after another with no padding (the slice entries too: 22 bytes, no padding to a DWORD at the
/// end; both cards decode byte for byte as FFmpeg's d3d11va does with them, and garbage with 24-byte entries).
pub const MPEG2_PIC_PARAMS_SIZE: usize = 44;
pub const MPEG2_QMATRIX_SIZE: usize = 4 + 4 * 64 * 2;
pub const MPEG2_SLICE_SIZE: usize = 22;

/// Macroblock rows of an MPEG-2 picture: the frame's, or half of them for a field picture (6.3.3).
pub fn mpeg2_mb_rows(seq: &mpeg2::Sequence, pic: &mpeg2::Picture) -> u32 {
    if pic.is_field() {
        seq.mb_height() / 2
    } else {
        seq.mb_height()
    }
}

/// DXVA_PictureParameters for an MPEG-2 picture (VLD: the accelerator does the inverse scan, inverse quantisation,
/// IDCT and motion compensation), little-endian. `forward` and `backward`: the reference frames' surfaces.
pub fn mpeg2_pic_params(seq: &mpeg2::Sequence, pic: &mpeg2::Picture, target: u32, forward: Option<u32>, backward: Option<u32>) -> Vec<u8> {
    let c = &pic.coding;
    let kind = pic.header.coding_type;
    let mut v = Vec::with_capacity(MPEG2_PIC_PARAMS_SIZE);
    let u16le = |v: &mut Vec<u8>, x: u16| v.extend_from_slice(&x.to_le_bytes());
    let index = |s: Option<u32>| s.map_or(0xFFFF, |i| i as u16);
    u16le(&mut v, target as u16); // wDecodedPictureIndex
    u16le(&mut v, 0); // wDeblockedPictureIndex (no deblocking)
    u16le(&mut v, if kind == mpeg2::I { 0xFFFF } else { index(forward) });
    u16le(&mut v, if kind == mpeg2::B { index(backward) } else { 0xFFFF });
    u16le(&mut v, (seq.mb_width() - 1) as u16);
    u16le(&mut v, (mpeg2_mb_rows(seq, pic) - 1) as u16);
    v.extend_from_slice(&[15, 15, 7, 7, 7]); // macroblock 16x16, blocks 8x8, 8 bits a sample
    v.push(c.picture_structure);
    v.push(pic.second_field as u8);
    v.push((kind == mpeg2::I) as u8); // bPicIntra
    v.push((kind == mpeg2::B) as u8); // bPicBackwardPrediction
    v.push(0); // bBidirectionalAveragingMode: MPEG rounding
    v.push(0); // bMVprecisionAndChromaRelation: half samples, chroma as H.262
    v.push(1); // bChromaFormat: 4:2:0
    v.push(1); // bPicScanFixed
    v.push(c.alternate_scan as u8); // bPicScanMethod: zigzag or alternate vertical
    // bPicReadbackRequests, bRcontrol, bPicSpatialResid8, bPicOverflowBlocks, bPicExtrapolation, bPicDeblocked,
    // bPicDeblockConfined, bPic4MVallowed, bPicOBMC, bPicBinPB, bMV_RPS, bReservedBits (MPEG-2)
    v.extend_from_slice(&[0; 12]);
    let f = c.f_code;
    u16le(&mut v, (f[0][0] as u16 & 15) << 12 | (f[0][1] as u16 & 15) << 8 | (f[1][0] as u16 & 15) << 4 | (f[1][1] as u16 & 15));
    let pce: u16 = (c.intra_dc_precision as u16 & 3) << 14
        | (c.picture_structure as u16 & 3) << 12
        | (c.top_field_first as u16) << 11
        | (c.frame_pred_frame_dct as u16) << 10
        | (c.concealment_motion_vectors as u16) << 9
        | (c.q_scale_type as u16) << 8
        | (c.intra_vlc_format as u16) << 7
        | (c.alternate_scan as u16) << 6
        | (c.repeat_first_field as u16) << 5
        | (c.chroma_420_type as u16) << 4
        | (c.progressive_frame as u16) << 3;
    u16le(&mut v, pce);
    v.push(0); // bBitstreamConcealmentNeed
    v.push(0); // bBitstreamConcealmentMethod
    debug_assert_eq!(v.len(), MPEG2_PIC_PARAMS_SIZE);
    v
}

/// DXVA_QmatrixData: all four matrices sent (intra and non-intra luminance, then chrominance), each in the zigzag
/// order the bitstream codes them (the documentation's note on MPEG-2: "zigzag inverse scan order ... figure 7-2").
pub fn mpeg2_qmatrix(m: &mpeg2::Matrices) -> Vec<u8> {
    let mut q = Vec::with_capacity(MPEG2_QMATRIX_SIZE);
    q.extend_from_slice(&[1, 1, 1, 1]);
    for w in [&m.intra, &m.non_intra, &m.chroma_intra, &m.chroma_non_intra] {
        for &x in w.iter() {
            q.extend_from_slice(&(x as u16).to_le_bytes());
        }
    }
    q
}

/// The picture's slices into `bits` (each from its start code) and one DXVA_SliceInfo each: position, the bits in
/// the buffer, where it starts, the bits of slice header before its first macroblock, its macroblocks (up to the
/// next slice's first, or the picture's end) and its quantiser_scale_code. Also the picture's macroblock count.
/// Slices outside the picture, or not after the one before, are left out (damage).
pub fn mpeg2_slices(seq: &mpeg2::Sequence, pic: &mpeg2::Picture, au: &[u8], bits: &mut Vec<u8>) -> Result<(Vec<u8>, u32), String> {
    let (w, h) = (seq.mb_width(), mpeg2_mb_rows(seq, pic));
    let total = w * h;
    let mut kept: Vec<&mpeg2::Slice> = Vec::with_capacity(pic.slices.len());
    for s in &pic.slices {
        let addr = s.row * w + s.column;
        if s.row >= h || s.column >= w || kept.last().is_some_and(|k| k.row * w + k.column >= addr) {
            continue;
        }
        kept.push(s);
    }
    if kept.is_empty() {
        return Err("damaged stream: an MPEG-2 picture with no slice inside it".into());
    }
    let mut control = Vec::with_capacity(kept.len() * MPEG2_SLICE_SIZE);
    for (i, s) in kept.iter().enumerate() {
        let addr = s.row * w + s.column;
        let next = kept.get(i + 1).map_or(total, |n| n.row * w + n.column);
        let data = au.get(s.offset..s.offset + s.size).ok_or("damaged stream: a slice is outside its access unit")?;
        let at = bits.len() as u32;
        bits.extend_from_slice(data);
        control.extend_from_slice(&(s.column as u16).to_le_bytes());
        control.extend_from_slice(&(s.row as u16).to_le_bytes());
        control.extend_from_slice(&((data.len() * 8) as u32).to_le_bytes());
        control.extend_from_slice(&at.to_le_bytes());
        control.push(0); // bStartCodeBitOffset
        control.push(0);
        control.extend_from_slice(&(s.mb_bit_offset as u16).to_le_bytes());
        control.extend_from_slice(&((next - addr) as u16).to_le_bytes());
        control.extend_from_slice(&(s.quantiser_scale_code as u16).to_le_bytes());
        control.extend_from_slice(&0u16.to_le_bytes()); // wBadSliceChopping
    }
    Ok((control, total))
}

/// sizeof(DXVA_PicParams_VP9) (packed: every field but the segmentation block's start falls on its natural
/// alignment, the Reserved16Bits/Reserved32Bits pair keeping StatusReportFeedbackNumber at 204).
pub const VP9_PIC_PARAMS_SIZE: usize = 208;

/// DXVA_PicParams_VP9, little-endian. `slots`: the surface in each slot before this frame's refresh.
pub fn vp9_pic_params(f: &vp9::Frame, target: u32, slots: &[Option<u32>; 8], feedback: u32) -> Vec<u8> {
    let h = &f.header;
    let c = &h.carried;
    let mut v = Vec::with_capacity(VP9_PIC_PARAMS_SIZE);
    let entry = |s: Option<u32>| s.map_or(0xff, |id| id as u8 & 0x7f);
    v.push(target as u8 & 0x7f); // CurrPic
    v.push(h.profile);
    let flags = (h.frame_type as u16 & 1)
        | (h.show_frame as u16) << 1
        | (h.error_resilient_mode as u16) << 2
        | (h.subsampling_x as u16) << 3
        | (h.subsampling_y as u16) << 4
        // extra_plane (bit 5): 0
        | (h.refresh_frame_context as u16) << 6
        | (h.frame_parallel_decoding_mode as u16) << 7
        | (h.intra_only as u16) << 8
        | (h.frame_context_idx as u16 & 3) << 9
        | (h.reset_frame_context as u16 & 3) << 11
        | (h.allow_high_precision_mv as u16) << 13;
    v.extend_from_slice(&flags.to_le_bytes());
    v.extend_from_slice(&h.width.to_le_bytes());
    v.extend_from_slice(&h.height.to_le_bytes());
    let bd = (h.bit_depth - 8) as u8;
    v.extend_from_slice(&[bd, bd, h.interpolation_filter, 0]);
    for s in slots {
        v.push(entry(*s));
    }
    for (i, s) in slots.iter().enumerate() {
        v.extend_from_slice(&(if s.is_some() { f.slots[i].width } else { 0 }).to_le_bytes());
    }
    for (i, s) in slots.iter().enumerate() {
        v.extend_from_slice(&(if s.is_some() { f.slots[i].height } else { 0 }).to_le_bytes());
    }
    let inter = !h.frame_is_intra();
    for i in 0..vp9::REFS_PER_FRAME {
        v.push(if inter { entry(slots[h.ref_frame_idx[i] as usize]) } else { 0xff });
    }
    for b in h.ref_frame_sign_bias {
        v.push(b as u8);
    }
    v.push(h.loop_filter_level);
    v.push(h.loop_filter_sharpness);
    v.push(h.loop_filter_delta_enabled as u8 | (h.loop_filter_delta_update as u8) << 1 | (h.use_prev_frame_mvs as u8) << 2);
    for d in c.ref_deltas {
        v.push(d as u8);
    }
    for d in c.mode_deltas {
        v.push(d as u8);
    }
    v.extend_from_slice(&(h.base_q_idx as i16).to_le_bytes());
    v.extend_from_slice(&[h.delta_q_y_dc as u8, h.delta_q_uv_dc as u8, h.delta_q_uv_ac as u8]);
    // DXVA_segmentation_VP9 (83 octets)
    let seg = h.segmentation_enabled;
    v.push(seg as u8 | ((seg && h.segmentation_update_map) as u8) << 1 | ((seg && h.segmentation_temporal_update) as u8) << 2 | ((seg && c.abs_or_delta_update) as u8) << 3);
    v.extend_from_slice(&c.tree_probs);
    v.extend_from_slice(&c.pred_probs);
    for i in 0..vp9::MAX_SEGMENTS {
        for j in 0..vp9::SEG_LVL_MAX {
            v.extend_from_slice(&c.feature_data[i][j].to_le_bytes());
        }
    }
    for i in 0..vp9::MAX_SEGMENTS {
        v.push((0..vp9::SEG_LVL_MAX).fold(0u8, |m, j| m | (c.feature_enabled[i][j] as u8) << j));
    }
    v.push(h.tile_cols_log2);
    v.push(h.tile_rows_log2);
    v.extend_from_slice(&(h.uncompressed_header_size as u16).to_le_bytes());
    v.extend_from_slice(&h.header_size_in_bytes.to_le_bytes());
    v.extend_from_slice(&0u16.to_le_bytes()); // Reserved16Bits
    v.extend_from_slice(&0u32.to_le_bytes()); // Reserved32Bits
    v.extend_from_slice(&feedback.to_le_bytes());
    debug_assert_eq!(v.len(), VP9_PIC_PARAMS_SIZE);
    v
}

/// sizeof(DXVA_PicParams_AV1), sizeof(DXVA_PicEntry_AV1) and sizeof(DXVA_Tile_AV1).
pub const AV1_PIC_PARAMS_SIZE: usize = 912;
pub const AV1_PIC_ENTRY_SIZE: usize = 36;
pub const AV1_TILE_SIZE: usize = 16;

/// DXVA_PicParams_AV1, little-endian, the layout of the dxva.h documentation of that structure (every field at its
/// natural alignment, which leaves no padding: 912 octets). Bit fields fill each unit from its lowest bit.
pub fn av1_pic_params(seq: &av1::SequenceHeader, f: &av1::Frame, target: u32, slots: &[Option<u32>; 8], feedback: u32) -> Vec<u8> {
    let h = &f.header;
    let mut v = Vec::with_capacity(AV1_PIC_PARAMS_SIZE);
    let u16le = |v: &mut Vec<u8>, x: u16| v.extend_from_slice(&x.to_le_bytes());
    let u32le = |v: &mut Vec<u8>, x: u32| v.extend_from_slice(&x.to_le_bytes());
    u32le(&mut v, h.upscaled_width);
    u32le(&mut v, h.frame_height);
    u32le(&mut v, seq.max_width);
    u32le(&mut v, seq.max_height);
    v.push(target as u8);
    v.push(h.superres_denom as u8);
    v.push(seq.bit_depth as u8);
    v.push(seq.profile);
    // tiles
    v.push(h.tile_cols as u8);
    v.push(h.tile_rows as u8);
    u16le(&mut v, h.context_update_tile_id as u16);
    for i in 0..64 {
        u16le(&mut v, h.tile_widths_sb.get(i).copied().unwrap_or(0));
    }
    for i in 0..64 {
        u16le(&mut v, h.tile_heights_sb.get(i).copied().unwrap_or(0));
    }
    let coding: u32 = seq.use_128x128_superblock as u32
        | (seq.enable_intra_edge_filter as u32) << 1
        | (seq.enable_interintra_compound as u32) << 2
        | (seq.enable_masked_compound as u32) << 3
        | (h.allow_warped_motion as u32) << 4
        | (seq.enable_dual_filter as u32) << 5
        | (seq.enable_jnt_comp as u32) << 6
        | (h.allow_screen_content_tools as u32) << 7
        | (h.force_integer_mv as u32) << 8
        | (seq.enable_cdef as u32) << 9
        | (seq.enable_restoration as u32) << 10
        | (seq.film_grain_params_present as u32) << 11
        | (h.allow_intrabc as u32) << 12
        | (h.allow_high_precision_mv as u32) << 13
        | (h.is_motion_mode_switchable as u32) << 14
        | (seq.enable_filter_intra as u32) << 15
        | (h.disable_frame_end_update_cdf as u32) << 16
        | (h.disable_cdf_update as u32) << 17
        | (h.reference_select as u32) << 18
        | (h.skip_mode_present as u32) << 19
        | (h.reduced_tx_set as u32) << 20
        | (h.use_superres as u32) << 21
        | (h.tx_mode as u32 & 3) << 22
        | (h.use_ref_frame_mvs as u32) << 24
        | (seq.enable_ref_frame_mvs as u32) << 25
        | 1 << 26; // reference_frame_update: the 7.20 update follows every frame decoded
    u32le(&mut v, coding);
    v.push(
        (h.frame_type & 3) | (h.show_frame as u8) << 2 | (h.showable_frame as u8) << 3 | (seq.subsampling_x as u8) << 4 | (seq.subsampling_y as u8) << 5 | (seq.mono_chrome as u8) << 6,
    );
    v.push(h.primary_ref_frame);
    v.push(h.order_hint as u8);
    v.push(if seq.enable_order_hint { seq.order_hint_bits as u8 } else { 0 });
    // frame_refs[7]: DXVA_PicEntry_AV1 for LAST_FRAME .. ALTREF_FRAME
    for i in 0..av1::REFS_PER_FRAME {
        let (w, ht) = f.ref_sizes[i];
        u32le(&mut v, if h.frame_is_intra { 0 } else { w });
        u32le(&mut v, if h.frame_is_intra { 0 } else { ht });
        let gm = &h.gm_params[i + 1];
        for p in gm {
            v.extend_from_slice(&p.to_le_bytes());
        }
        let invalid = !av1::shear_valid(gm);
        v.push(invalid as u8 | (h.gm_type[i + 1] & 3) << 1);
        v.push(if h.frame_is_intra { 0xff } else { h.ref_frame_idx[i] as u8 });
        u16le(&mut v, 0);
    }
    for s in slots {
        v.push(s.map_or(0xff, |id| id as u8));
    }
    // loop_filter
    v.extend_from_slice(&h.loop_filter_level);
    v.push(h.loop_filter_sharpness);
    v.push(h.loop_filter_delta_enabled as u8 | (h.loop_filter_delta_update as u8) << 1 | (h.delta_lf_multi as u8) << 2 | (h.delta_lf_present as u8) << 3);
    v.extend(h.loop_filter_ref_deltas.iter().map(|&d| d as u8));
    v.extend(h.loop_filter_mode_deltas.iter().map(|&d| d as u8));
    v.push(h.delta_lf_res);
    v.extend_from_slice(&h.lr_type);
    for l in h.lr_unit_log2 {
        u16le(&mut v, l);
    }
    u16le(&mut v, 0);
    // quantization
    v.push(h.delta_q_present as u8 | (h.delta_q_res & 3) << 1);
    v.push(h.base_q_idx);
    for d in [h.delta_q_y_dc, h.delta_q_u_dc, h.delta_q_v_dc, h.delta_q_u_ac, h.delta_q_v_ac] {
        v.push(d as u8);
    }
    if h.using_qmatrix {
        v.extend_from_slice(&[h.qm_y, h.qm_u, h.qm_v]);
    } else {
        v.extend_from_slice(&[0xff; 3]);
    }
    u16le(&mut v, 0);
    // cdef
    v.push(h.cdef_damping_minus_3 & 3 | (h.cdef_bits & 3) << 2);
    for (p, s) in h.cdef_y {
        v.push(p & 63 | (s & 3) << 6);
    }
    for (p, s) in h.cdef_uv {
        v.push(p & 63 | (s & 3) << 6);
    }
    v.push(h.interpolation_filter);
    // segmentation
    v.push(h.segmentation_enabled as u8 | (h.segmentation_update_map as u8) << 1 | (h.segmentation_update_data as u8) << 2 | (h.segmentation_temporal_update as u8) << 3);
    v.extend_from_slice(&[0; 3]);
    for seg in &h.feature_enabled {
        v.push(seg.iter().enumerate().fold(0u8, |m, (j, &on)| m | (on as u8) << j));
    }
    for seg in &h.feature_data {
        for d in seg {
            v.extend_from_slice(&d.to_le_bytes());
        }
    }
    // film_grain
    let g = &h.film_grain;
    let on = seq.film_grain_params_present && g.apply;
    let flags: u16 = if on {
        1 | (g.scaling_minus_8 as u16 & 3) << 1
            | (g.chroma_scaling_from_luma as u16) << 3
            | (g.ar_coeff_lag as u16 & 3) << 4
            | (g.ar_coeff_shift_minus_6 as u16 & 3) << 6
            | (g.grain_scale_shift as u16 & 3) << 8
            | (g.overlap as u16) << 10
            | (g.clip_to_restricted_range as u16) << 11
            | ((seq.matrix_coefficients == 0) as u16) << 12
    } else {
        0
    };
    u16le(&mut v, flags);
    u16le(&mut v, if on { g.seed } else { 0 });
    let points = |v: &mut Vec<u8>, p: &[(u8, u8)], n: usize| {
        for i in 0..n {
            let (x, y) = if on { p.get(i).copied().unwrap_or((0, 0)) } else { (0, 0) };
            v.extend_from_slice(&[x, y]);
        }
        v.push(if on { p.len() as u8 } else { 0 });
    };
    points(&mut v, &g.points_y, 14);
    points(&mut v, &g.points_cb, 10);
    points(&mut v, &g.points_cr, 10);
    let coeffs = |v: &mut Vec<u8>, c: &[u8], n: usize| {
        for i in 0..n {
            v.push(if on { c.get(i).copied().unwrap_or(0) } else { 0 });
        }
    };
    coeffs(&mut v, &g.ar_y, 24);
    coeffs(&mut v, &g.ar_cb, 25);
    coeffs(&mut v, &g.ar_cr, 25);
    let m = |x: u8| if on { x } else { 0 };
    v.extend_from_slice(&[m(g.cb_mult), m(g.cb_luma_mult), m(g.cr_mult), m(g.cr_luma_mult), 0]);
    u16le(&mut v, if on { g.cb_offset } else { 0 });
    u16le(&mut v, if on { g.cr_offset } else { 0 });
    u32le(&mut v, 0); // Reserved32Bits
    u32le(&mut v, feedback);
    debug_assert_eq!(v.len(), AV1_PIC_PARAMS_SIZE);
    v
}

/// One picture through the accelerator: BeginFrame, the buffers, SubmitDecoderBuffers, EndFrame. `units` is the
/// picture's macroblock or coding tree block count (for the slice control and bitstream buffers).
fn submit(vctx: &Com, dec: *mut c_void, view: *mut c_void, buffers: &[(u32, &[u8])], units: u32) -> Result<(), String> {
    // SAFETY: ID3D11VideoContext methods on this decoder; buffers are written within the size they report
    unsafe {
        let begin: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void, u32, *const c_void) -> i32 = vctx.method(slot::VCTX_DECODER_BEGIN_FRAME);
        retry_pending("DecoderBeginFrame", || begin(vctx.0, dec, view, 0, null()))?;
        let result = (|| {
            for (kind, data) in buffers {
                put(vctx, dec, *kind, data)?;
            }
            let descs: Vec<D3D11_VIDEO_DECODER_BUFFER_DESC> = buffers
                .iter()
                .map(|&(kind, data)| D3D11_VIDEO_DECODER_BUFFER_DESC {
                    BufferType: kind,
                    BufferIndex: 0,
                    DataOffset: 0,
                    DataSize: data.len() as u32,
                    FirstMBaddress: 0,
                    NumMBsInBuffer: if kind == buffer::SLICE_CONTROL || kind == buffer::BITSTREAM { units } else { 0 },
                    Width: 0,
                    Height: 0,
                    Stride: 0,
                    ReservedBits: 0,
                    pIV: null_mut(),
                    IVSize: 0,
                    PartialEncryption: 0,
                    EncryptedBlockInfo: [0; 3],
                })
                .collect();
            let submit: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, *const D3D11_VIDEO_DECODER_BUFFER_DESC) -> i32 = vctx.method(slot::VCTX_SUBMIT_DECODER_BUFFERS);
            check(submit(vctx.0, dec, descs.len() as u32, descs.as_ptr()), "SubmitDecoderBuffers")
        })();
        let end: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32 = vctx.method(slot::VCTX_DECODER_END_FRAME);
        let ended = check(end(vctx.0, dec), "DecoderEndFrame");
        result.and(ended)
    }
}

/// sizeof(DXVA_PicParams_HEVC) and sizeof(DXVA_Qmatrix_HEVC).
pub const HEVC_PIC_PARAMS_SIZE: usize = 232;
pub const HEVC_QMATRIX_SIZE: usize = 6 * 16 + 6 * 64 + 6 * 64 + 2 * 64 + 6 + 2;

/// DXVA_PicParams_HEVC, little-endian, the layout of the Win32 documentation of that structure (every field at
/// its natural alignment, 232 octets).
pub fn hevc_pic_params(pic: &hevc::Picture, cur: &hevc::Current, target: u32, feedback: u32) -> Vec<u8> {
    let (s, p, h) = (&pic.sps, &pic.pps, &pic.header);
    let mut v = Vec::with_capacity(HEVC_PIC_PARAMS_SIZE);
    let u16le = |v: &mut Vec<u8>, x: u16| v.extend_from_slice(&x.to_le_bytes());
    u16le(&mut v, (s.width / s.min_cb()) as u16);
    u16le(&mut v, (s.height / s.min_cb()) as u16);
    let format: u16 = (s.chroma_format_idc as u16 & 3)
        | (s.separate_colour_plane as u16) << 2
        | ((s.bit_depth_luma - 8) as u16 & 7) << 3
        | ((s.bit_depth_chroma - 8) as u16 & 7) << 6
        | ((s.log2_max_poc_lsb - 4) as u16 & 15) << 9
        | ((s.max_num_reorder == 0) as u16) << 13; // NoPicReorderingFlag; NoBiPredFlag left 0 (B slices may come)
    u16le(&mut v, format);
    v.push(target as u8 & 0x7f); // CurrPic
    v.push(s.max_dec_pic_buffering_minus1 as u8);
    v.push(s.log2_min_cb_minus3 as u8);
    v.push(s.log2_diff_max_min_cb as u8);
    v.push(s.log2_min_tb_minus2 as u8);
    v.push(s.log2_diff_max_min_tb as u8);
    v.push(s.max_th_depth_inter as u8);
    v.push(s.max_th_depth_intra as u8);
    v.push(s.st_rps.len() as u8);
    v.push(s.lt_sps.len() as u8);
    v.push(p.num_ref_idx_l0_default_minus1 as u8);
    v.push(p.num_ref_idx_l1_default_minus1 as u8);
    v.push(p.init_qp_minus26 as i8 as u8);
    v.push(h.st_rps_ref_delta_pocs as u8); // ucNumDeltaPocsOfRefRpsIdx
    u16le(&mut v, h.st_rps_bits as u16); // wNumBitsForShortTermRPSInSlice
    u16le(&mut v, 0);
    let (pcm, pcm_luma, pcm_chroma, pcm_min, pcm_diff, pcm_loop) = match s.pcm {
        Some((l, c, m, d, lf)) => (1u32, l as u32, c as u32, m, d, lf as u32),
        None => (0, 0, 0, 0, 0, 0),
    };
    let tools: u32 = s.scaling_list_enabled as u32
        | (s.amp as u32) << 1
        | (s.sao as u32) << 2
        | pcm << 3
        | (pcm_luma & 15) << 4
        | (pcm_chroma & 15) << 8
        | (pcm_min & 3) << 12
        | (pcm_diff & 3) << 14
        | pcm_loop << 16
        | (s.long_term_present as u32) << 17
        | (s.temporal_mvp as u32) << 18
        | (s.strong_intra_smoothing as u32) << 19
        | (p.dependent_slice_segments as u32) << 20
        | (p.output_flag_present as u32) << 21
        | (p.num_extra_slice_header_bits & 7) << 22
        | (p.sign_data_hiding as u32) << 25
        | (p.cabac_init_present as u32) << 26;
    v.extend_from_slice(&tools.to_le_bytes());
    let props: u32 = p.constrained_intra_pred as u32
        | (p.transform_skip as u32) << 1
        | (p.cu_qp_delta as u32) << 2
        | (p.slice_chroma_qp_offsets_present as u32) << 3
        | (p.weighted_pred as u32) << 4
        | (p.weighted_bipred as u32) << 5
        | (p.transquant_bypass as u32) << 6
        | (p.tiles as u32) << 7
        | (p.entropy_coding_sync as u32) << 8
        | (p.uniform_spacing as u32) << 9
        | (p.loop_filter_across_tiles as u32) << 10
        | (p.loop_filter_across_slices as u32) << 11
        | (p.deblocking_override_enabled as u32) << 12
        | (p.deblocking_disabled as u32) << 13
        | (p.lists_modification_present as u32) << 14
        | (p.slice_header_extension_present as u32) << 15
        | (cur.irap as u32) << 16
        | (cur.idr as u32) << 17
        | (pic.intra as u32) << 18;
    v.extend_from_slice(&props.to_le_bytes());
    v.push(p.cb_qp_offset as i8 as u8);
    v.push(p.cr_qp_offset as i8 as u8);
    v.push(p.num_tile_columns_minus1 as u8);
    v.push(p.num_tile_rows_minus1 as u8);
    for i in 0..19 {
        u16le(&mut v, p.column_width_minus1.get(i).copied().unwrap_or(0) as u16);
    }
    for i in 0..21 {
        u16le(&mut v, p.row_height_minus1.get(i).copied().unwrap_or(0) as u16);
    }
    v.push(p.diff_cu_qp_delta_depth as u8);
    v.push(p.beta_offset_div2 as i8 as u8);
    v.push(p.tc_offset_div2 as i8 as u8);
    v.push(p.log2_parallel_merge_level_minus2 as u8);
    v.extend_from_slice(&cur.poc.to_le_bytes());
    for i in 0..15 {
        v.push(match cur.refs.get(i) {
            Some(f) => (f.id as u8 & 0x7f) | if f.reference == hevc::Ref::Long { 0x80 } else { 0 },
            None => 0xff,
        });
    }
    v.push(0); // ReservedBits5
    for i in 0..15 {
        v.extend_from_slice(&cur.refs.get(i).map_or(0, |f| f.poc).to_le_bytes());
    }
    for list in [&cur.before, &cur.after, &cur.lt_curr] {
        for i in 0..8 {
            v.push(list.get(i).copied().unwrap_or(0xff));
        }
    }
    u16le(&mut v, 0);
    u16le(&mut v, 0);
    v.extend_from_slice(&feedback.to_le_bytes());
    debug_assert_eq!(v.len(), HEVC_PIC_PARAMS_SIZE);
    v
}

/// DXVA_Qmatrix_HEVC when scaling lists are on: the PPS's lists, else the SPS's (signalled or default).
pub fn hevc_qmatrix(pic: &hevc::Picture) -> Option<Vec<u8>> {
    if !pic.sps.scaling_list_enabled {
        return None;
    }
    let s = pic.pps.scaling.as_ref().or(pic.sps.scaling.as_ref()).cloned().unwrap_or_default();
    let mut q = Vec::with_capacity(HEVC_QMATRIX_SIZE);
    for l in &s.l4 {
        q.extend_from_slice(l);
    }
    for l in &s.l8[0] {
        q.extend_from_slice(l);
    }
    for l in &s.l8[1] {
        q.extend_from_slice(l);
    }
    q.extend_from_slice(&s.l8[2][0]);
    q.extend_from_slice(&s.l8[2][3]);
    q.extend_from_slice(&s.dc16);
    q.push(s.dc32[0]);
    q.push(s.dc32[3]);
    Some(q)
}

/// Calls `f` until it stops answering "still busy" (E_PENDING), for at most 2 s.
fn retry_pending(what: &str, mut f: impl FnMut() -> i32) -> Result<(), String> {
    let start = Instant::now();
    loop {
        let hr = f();
        if hr != E_PENDING && hr != DXGI_ERROR_WAS_STILL_DRAWING {
            return check(hr, what);
        }
        if start.elapsed() > Duration::from_secs(2) {
            return Err(format!("{what}: the decoder stayed busy for 2 s"));
        }
        std::thread::sleep(Duration::from_micros(500));
    }
}

/// Copies `data` into one of the decoder's buffers.
unsafe fn put(vctx: &Com, dec: *mut c_void, kind: u32, data: &[u8]) -> Result<(), String> {
    let get: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, *mut u32, *mut *mut c_void) -> i32 =
        vctx.method(slot::VCTX_GET_DECODER_BUFFER);
    let release: unsafe extern "system" fn(*mut c_void, *mut c_void, u32) -> i32 = vctx.method(slot::VCTX_RELEASE_DECODER_BUFFER);
    let (mut size, mut ptr) = (0u32, null_mut());
    retry_pending("GetDecoderBuffer", || get(vctx.0, dec, kind, &mut size, &mut ptr))?;
    if ptr.is_null() || (size as usize) < data.len() {
        release(vctx.0, dec, kind);
        return Err(format!("decoder buffer {kind} holds {size} bytes, {} needed", data.len()));
    }
    std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as *mut u8, data.len());
    check(release(vctx.0, dec, kind), "ReleaseDecoderBuffer")
}

/// DXVA_PicParams_H264, little-endian, packed.
pub fn pic_params(pic: &Picture, cur: &Current, target: u32, feedback: u32) -> Vec<u8> {
    let (sps, pps) = (&pic.sps, &pic.pps);
    let mut p = Vec::with_capacity(PIC_PARAMS_SIZE);
    let u16le = |p: &mut Vec<u8>, v: u16| p.extend_from_slice(&v.to_le_bytes());
    u16le(&mut p, (sps.width_mbs - 1) as u16);
    u16le(&mut p, (sps.height_mbs() - 1) as u16);
    p.push(target as u8 & 0x7f); // CurrPic: a frame, so AssociatedFlag (bottom field) is 0
    p.push(sps.max_num_ref_frames as u8);
    let intra = pic.slices.len() == 1 && pic.header.is_intra();
    let flags: u16 = (sps.mb_adaptive_frame_field as u16) << 1 // MbaffFrameFlag (frames only, so field_pic_flag 0)
        | (sps.separate_colour_plane as u16) << 2
        | (sps.chroma_format_idc as u16 & 3) << 4
        | ((cur.ref_idc != 0) as u16) << 6
        | (pps.constrained_intra_pred as u16) << 7
        | (pps.weighted_pred as u16) << 8
        | (pps.weighted_bipred_idc as u16 & 3) << 9
        | 1 << 11 // MbsConsecutiveFlag: no slice groups
        | (sps.frame_mbs_only as u16) << 12
        | (pps.transform_8x8_mode as u16) << 13
        | ((sps.level_idc >= 31) as u16) << 14 // MinLumaBipredSize8x8Flag (Table A-1)
        | (intra as u16) << 15;
    u16le(&mut p, flags);
    p.push(sps.bit_depth_luma - 8);
    p.push(sps.bit_depth_chroma - 8);
    u16le(&mut p, 0);
    p.extend_from_slice(&feedback.to_le_bytes());
    let refs: Vec<_> = cur.refs.iter().take(16).collect();
    // a frame a lost picture left (non-existing, gaps not allowed) is decoded from the nearest real one's surface
    for i in 0..16 {
        p.push(match refs.get(i) {
            Some(f) => {
                let index = cur.stand_in(sps, f).unwrap_or(target) as u8 & 0x7f;
                index | if matches!(f.reference, Ref::Long(_)) { 0x80 } else { 0 }
            }
            None => 0xff,
        });
    }
    p.extend_from_slice(&cur.top_poc.to_le_bytes());
    p.extend_from_slice(&cur.bottom_poc.to_le_bytes());
    for i in 0..16 {
        let (t, b) = refs.get(i).map_or((0, 0), |f| (f.top_poc, f.bottom_poc));
        p.extend_from_slice(&t.to_le_bytes());
        p.extend_from_slice(&b.to_le_bytes());
    }
    p.push(pps.pic_init_qs_minus26 as i8 as u8);
    p.push(pps.chroma_qp_index_offset as i8 as u8);
    p.push(pps.second_chroma_qp_index_offset as i8 as u8);
    p.push(1); // ContinuationFlag: the fields below are present
    p.push(pps.pic_init_qp_minus26 as i8 as u8);
    p.push((pps.num_ref_idx_l0_default - 1) as u8);
    p.push((pps.num_ref_idx_l1_default - 1) as u8);
    p.push(0);
    for i in 0..16 {
        let n = refs.get(i).map_or(0, |f| match f.reference {
            Ref::Long(idx) => idx,
            _ => f.frame_num,
        });
        u16le(&mut p, n as u16);
    }
    let mut used = 0u32;
    let mut non_existing = 0u16;
    for (i, f) in refs.iter().enumerate() {
        used |= 3 << (2 * i);
        if f.non_existing && cur.stand_in(sps, f).is_none() {
            non_existing |= 1 << i;
        }
    }
    p.extend_from_slice(&used.to_le_bytes());
    u16le(&mut p, non_existing);
    u16le(&mut p, cur.frame_num as u16);
    p.push(sps.log2_max_frame_num - 4);
    p.push(sps.poc_type);
    p.push(sps.log2_max_poc_lsb.saturating_sub(4));
    p.push(sps.delta_pic_order_always_zero as u8);
    p.push(sps.direct_8x8_inference as u8);
    p.push(pps.entropy_coding_mode as u8);
    p.push(pps.bottom_field_pic_order_in_frame_present as u8);
    p.push((pps.num_slice_groups - 1) as u8);
    p.push(pps.slice_group_map_type as u8);
    p.push(pps.deblocking_filter_control_present as u8);
    p.push(pps.redundant_pic_cnt_present as u8);
    p.push(0);
    u16le(&mut p, pps.slice_group_change_rate.saturating_sub(1) as u16);
    p.resize(PIC_PARAMS_SIZE, 0); // SliceGroupMap: no slice groups
    p
}

/// DXVA_Qmatrix_H264: six 4x4 and two 8x8 lists, in the order they are coded.
pub fn qmatrix(pic: &Picture) -> Vec<u8> {
    let s = &pic.pps.scaling;
    let mut q = Vec::with_capacity(QMATRIX_SIZE);
    for l in &s.l4 {
        q.extend_from_slice(l);
    }
    q.extend_from_slice(&s.l8[0]);
    q.extend_from_slice(&s.l8[1]);
    q
}

/// Reads one decoded surface back to system memory (tests only): the visible picture as tightly packed NV12.
pub fn read_back(device: &Com, context: &Com, dec: &Decoder, surface: u32) -> Result<Vec<u8>, String> {
    read_back_at(device, context, dec, surface, dec.visible)
}

/// The same for a picture that fills `visible` of its surface (VP9 pictures smaller than the decoder's).
pub fn read_back_at(device: &Com, context: &Com, dec: &Decoder, surface: u32, visible: (u32, u32, u32, u32)) -> Result<Vec<u8>, String> {
    read_texture(device, context, &dec.texture, surface, dec.format, dec.coded, visible)
}

/// The picture on show in a decoder with its own output texture (deinterlaced or copied there), as NV12.
pub fn read_back_shown(device: &Com, context: &Com, dec: &Decoder, visible: (u32, u32, u32, u32)) -> Result<Vec<u8>, String> {
    match &dec.out {
        Some(o) => read_texture(device, context, &o.texture, 0, dec.format, dec.coded, visible),
        None => Err("the decoder shows its pictures from its own surfaces".into()),
    }
}

/// Slice `surface` of a texture of `format` and size `coded`, its `visible` part as tightly packed NV12 or P010.
fn read_texture(device: &Com, context: &Com, texture: &Com, surface: u32, format: u32, coded: (u32, u32), visible: (u32, u32, u32, u32)) -> Result<Vec<u8>, String> {
    let (cw, ch) = coded;
    let (x0, y0, w, h) = visible;
    // SAFETY: a staging copy of one array slice, mapped for reading within its pitch and height
    unsafe {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: cw,
            Height: ch,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ,
            MiscFlags: 0,
        };
        let mut staging = Com::null();
        let make: unsafe extern "system" fn(*mut c_void, *const D3D11_TEXTURE2D_DESC, *const c_void, *mut *mut c_void) -> i32 =
            device.method(slot::DEV_CREATE_TEXTURE2D);
        check(make(device.0, &desc, null(), &mut staging.0), "CreateTexture2D (staging)")?;
        let copy: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32, u32, u32, *mut c_void, u32, *const c_void) =
            context.method(slot::CTX_COPY_SUBRESOURCE_REGION);
        copy(context.0, staging.0, 0, 0, 0, 0, texture.0, surface, null());
        let map: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32, u32, *mut D3D11_MAPPED_SUBRESOURCE) -> i32 =
            context.method(slot::CTX_MAP);
        let mut m = D3D11_MAPPED_SUBRESOURCE { pData: null_mut(), RowPitch: 0, DepthPitch: 0 };
        check(map(context.0, staging.0, 0, D3D11_MAP_READ, 0, &mut m), "Map (staging)")?;
        let pitch = m.RowPitch as usize;
        let base = m.pData as *const u8;
        // NV12: one octet a sample; P010: two (little-endian, the 10 bits at the top)
        let bps = if format == DXGI_FORMAT_P010 { 2 } else { 1 };
        let mut out = Vec::with_capacity((w * h * 3 / 2) as usize * bps);
        for y in y0..y0 + h {
            let row = std::slice::from_raw_parts(base.add(y as usize * pitch + x0 as usize * bps), w as usize * bps);
            out.extend_from_slice(row);
        }
        // chroma of an odd size: the last column and row of samples have their own chroma sample
        let uv = base.add(pitch * ch as usize);
        let cw = w.div_ceil(2) * 2;
        for y in y0 / 2..(y0 + h).div_ceil(2) {
            let row = std::slice::from_raw_parts(uv.add(y as usize * pitch + x0 as usize * bps), cw as usize * bps);
            out.extend_from_slice(row);
        }
        let unmap: unsafe extern "system" fn(*mut c_void, *mut c_void, u32) = context.method(slot::CTX_UNMAP);
        unmap(context.0, staging.0, 0);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::h264::{self, Done, Dpb, Params};
    use crate::mp4;
    use std::io::Cursor;

    /// Every decoder profile each adapter offers, as GUIDs (for choosing which codecs need a software path).
    #[test]
    #[ignore = "needs the graphics adapters: cargo test --release -- --ignored --nocapture every_decoder"]
    fn adapters_list_every_decoder_profile() {
        for (name, f) in [("default adapter", 0), ("Intel adapter (flag 1024)", crate::flags::INTEGRATED_GPU)] {
            let Ok(dev) = crate::render::create_device(f, &|_| {}) else { continue };
            for g in profiles(&dev.device).unwrap_or_default() {
                println!("{name} = {}: {:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}", dev.adapter,
                         g.0, g.1, g.2, g.3[0], g.3[1], g.3[2], g.3[3], g.3[4], g.3[5], g.3[6], g.3[7]);
            }
        }
    }

    /// Which AV1 decoders this machine's adapters offer: profile, surface formats, configurations at 1080p and
    /// 2160p (ConfigBitstreamRaw values). Prints only (needs the graphics adapters).
    #[test]
    #[ignore = "needs the graphics adapters: cargo test --release -- --ignored --nocapture adapters"]
    fn adapters_name_their_av1_and_vp9_decoders() {
        for (name, f) in [("default adapter", 0), ("Intel adapter (flag 1024)", crate::flags::INTEGRATED_GPU), ("the processor", crate::flags::ON_PROCESSOR)] {
            let dev = match crate::render::create_device(f, &|_| {}) {
                Ok(d) => d,
                Err(e) => {
                    println!("{name}: no device ({e})");
                    continue;
                }
            };
            let list = profiles(&dev.device).unwrap_or_default();
            println!("{name} = {}: {} decoder profiles", dev.adapter, list.len());
            for (g, what) in [(AV1_VLD_PROFILE0, "AV1 profile 0"), (AV1_VLD_PROFILE1, "AV1 profile 1"), (AV1_VLD_PROFILE2, "AV1 profile 2"), (HEVC_VLD_MAIN10, "HEVC Main 10"), (VP9_VLD_PROFILE0, "VP9 profile 0"), (VP9_VLD_10BIT_PROFILE2, "VP9 profile 2 (10 bits)")] {
                if !list.contains(&g) {
                    println!("  {what}: not offered");
                    continue;
                }
                let vdev = dev.device.query(&IID_ID3D11VIDEODEVICE).unwrap();
                // SAFETY: ID3D11VideoDevice queries with valid in and out parameters
                unsafe {
                    let format: unsafe extern "system" fn(*mut c_void, *const GUID, u32, *mut i32) -> i32 = vdev.method(slot::VDEV_CHECK_VIDEO_DECODER_FORMAT);
                    let count: unsafe extern "system" fn(*mut c_void, *const D3D11_VIDEO_DECODER_DESC, *mut u32) -> i32 = vdev.method(slot::VDEV_GET_VIDEO_DECODER_CONFIG_COUNT);
                    let get: unsafe extern "system" fn(*mut c_void, *const D3D11_VIDEO_DECODER_DESC, u32, *mut D3D11_VIDEO_DECODER_CONFIG) -> i32 = vdev.method(slot::VDEV_GET_VIDEO_DECODER_CONFIG);
                    let mut line = format!("  {what}: offered;");
                    for (fmt, fname) in [(DXGI_FORMAT_NV12, "NV12"), (DXGI_FORMAT_P010, "P010")] {
                        let mut ok = 0;
                        let hr = format(vdev.0, &g, fmt, &mut ok);
                        line += &format!(" {fname} {}", if hr >= 0 && ok != 0 { "yes" } else { "no" });
                        if hr < 0 || ok == 0 {
                            continue;
                        }
                        for (w, h) in [(1920, 1088), (3840, 2160), (8192, 4352)] {
                            let desc = D3D11_VIDEO_DECODER_DESC { Guid: g, SampleWidth: w, SampleHeight: h, OutputFormat: fmt };
                            let mut n = 0;
                            let hr = count(vdev.0, &desc, &mut n);
                            let mut raws = Vec::new();
                            for i in 0..if hr >= 0 { n } else { 0 } {
                                let mut c = D3D11_VIDEO_DECODER_CONFIG::default();
                                if get(vdev.0, &desc, i, &mut c) >= 0 {
                                    raws.push((c.ConfigBitstreamRaw, c.ConfigMinRenderTargetBuffCount, format!("{:#06x}", c.ConfigDecoderSpecific)));
                                }
                            }
                            line += &format!(" [{w}x{h}: {}]", if hr < 0 { format!("{hr:#x}") } else { format!("raw/min surfaces/specific {raws:?}") });
                        }
                    }
                    println!("{line}");
                }
            }
        }
    }

    #[test]
    fn picture_parameters_have_the_dxva_layout() {
        let m = mp4::read(&mut Cursor::new(mp4::tests::B64)).unwrap();
        let t = m.h264_track().unwrap();
        let avc = t.avc.clone().unwrap();
        let mut params = Params::default();
        for n in avc.sps.iter().chain(&avc.pps) {
            params.add(n).unwrap();
        }
        let mut dpb = Dpb::new();
        let mut last = Vec::new();
        for (ids, s) in t.samples[..3].iter().enumerate() {
            let ids = ids as u32;
            let data = &mp4::tests::B64[s.offset as usize..(s.offset + s.size as u64) as usize];
            let nals = mp4::nal_units(data, avc.length_size).unwrap();
            let pic = h264::access_unit(&mut params, &nals).unwrap().unwrap();
            let mut done = Done::default();
            let cur = dpb.begin(&pic.sps, pic.nal, &pic.header, &mut done).unwrap();
            last = pic_params(&pic, &cur, ids, 7);
            assert_eq!(last.len(), PIC_PARAMS_SIZE);
            assert_eq!(qmatrix(&pic), vec![16u8; QMATRIX_SIZE]);
            dpb.finish(&cur, ids, s.pts);
        }
        // third picture (decode order): 4x3 macroblocks, surface 2, references 0 and 1
        assert_eq!(&last[0..4], &[3, 0, 2, 0]);
        assert_eq!(last[4], 2);
        assert_eq!(u32::from_le_bytes(last[12..16].try_into().unwrap()), 7);
        assert_eq!(&last[16..19], &[0, 1, 0xff]);
        // ContinuationFlag at 16+16+8+128+3 = 171, UsedForReferenceFlags at 176+32 = 208
        assert_eq!(last[171], 1);
        assert_eq!(u32::from_le_bytes(last[208..212].try_into().unwrap()), 0b1111);
    }

    /// DXVA_PictureParameters, DXVA_QmatrixData and DXVA_SliceInfo for MPEG-2, field by field as the DXVA 1 document
    /// lays them out (checked byte for byte against FFmpeg's d3d11va decode in exact12c1.py; this pins the layout).
    #[test]
    fn mpeg2_buffers_are_laid_out_as_dxva_has_them() {
        use crate::mpeg2::tests::{picture, sequence, slice, Writer};
        use crate::mpeg2::{Parser, BOTTOM_FIELD, B, P, TOP_FIELD};
        let mut w = Writer::default();
        sequence(&mut w, 1, false);
        picture(&mut w, 1, B, 3, true);
        slice(&mut w, 1, 7, 0, false);
        slice(&mut w, 1, 9, 8, true);
        slice(&mut w, 36, 3, 32, false);
        let mut parser = Parser::default();
        let f = parser.frame(&w.d).unwrap();
        let seq = parser.seq.clone().unwrap();
        let pic = &f.pictures[0];
        let v = mpeg2_pic_params(&seq, pic, 5, Some(2), Some(3));
        assert_eq!(v.len(), MPEG2_PIC_PARAMS_SIZE);
        let u16at = |v: &[u8], i: usize| u16::from_le_bytes([v[i], v[i + 1]]);
        // indices: decoded 5, no deblocking, forward 2, backward 3; 45 x 36 macroblocks
        assert_eq!([u16at(&v, 0), u16at(&v, 2), u16at(&v, 4), u16at(&v, 6), u16at(&v, 8), u16at(&v, 10)], [5, 0, 2, 3, 44, 35]);
        // sizes, structure 3, first field, not intra, backward prediction, averaging, MV precision, 4:2:0,
        // scan fixed, alternate scan
        assert_eq!(v[12..26], [15, 15, 7, 7, 7, 3, 0, 0, 1, 0, 0, 1, 1, 1]);
        assert_eq!(v[26..38], [0; 12]);
        // f_codes 2, 3, 4, 5 (picture() writes them for P and B)
        assert_eq!(u16at(&v, 38), 0x2345);
        // intra_dc_precision 1, structure 3, top_field_first, concealment MVs, q_scale_type, alternate_scan
        assert_eq!(u16at(&v, 40), 1 << 14 | 3 << 12 | 1 << 11 | 1 << 9 | 1 << 8 | 1 << 6);
        assert_eq!(v[42..44], [0, 0]);
        // an I picture names no reference; a P picture no backward one
        let mut wi = Writer::default();
        picture(&mut wi, 0, crate::mpeg2::I, 3, false);
        slice(&mut wi, 1, 7, 0, false);
        let fi = parser.frame(&wi.d).unwrap();
        let vi = mpeg2_pic_params(&seq, &fi.pictures[0], 1, Some(2), Some(3));
        assert_eq!([u16at(&vi, 4), u16at(&vi, 6), vi[19] as u16, vi[20] as u16], [0xFFFF, 0xFFFF, 1, 0]);
        // field pictures: half the macroblock rows, the second field marked
        let mut wf = Writer::default();
        picture(&mut wf, 0, P, TOP_FIELD as u32, false);
        slice(&mut wf, 1, 7, 0, false);
        picture(&mut wf, 0, P, BOTTOM_FIELD as u32, false);
        slice(&mut wf, 1, 7, 0, false);
        let ff = parser.frame(&wf.d).unwrap();
        let vf = mpeg2_pic_params(&seq, &ff.pictures[1], 4, Some(4), None);
        assert_eq!([u16at(&vf, 4), u16at(&vf, 6), u16at(&vf, 10), vf[17] as u16, vf[18] as u16], [4, 0xFFFF, 17, BOTTOM_FIELD as u16, 1]);

        // the matrices: all four loaded, each in zigzag order as coded
        let q = mpeg2_qmatrix(&pic.matrices);
        assert_eq!(q.len(), MPEG2_QMATRIX_SIZE);
        assert_eq!(q[..4], [1, 1, 1, 1]);
        assert_eq!([u16at(&q, 4), u16at(&q, 6), u16at(&q, 4 + 128), u16at(&q, 4 + 256), u16at(&q, 4 + 384 + 126)], [8, 30, 20, 8, 20]);

        // slices: position, bits, offset in the buffer, header bits before the first macroblock, macroblocks up
        // to the next slice, quantiser_scale_code
        let mut bits = Vec::new();
        let (control, total) = mpeg2_slices(&seq, pic, &w.d, &mut bits).unwrap();
        assert_eq!((control.len(), total), (3 * MPEG2_SLICE_SIZE, 45 * 36));
        let slice_at = |i: usize| {
            let c = &control[i * MPEG2_SLICE_SIZE..];
            let u32at = |j: usize| u32::from_le_bytes([c[j], c[j + 1], c[j + 2], c[j + 3]]);
            (u16at(c, 0), u16at(c, 2), u32at(4), u32at(8), c[12], c[13], u16at(c, 14), u16at(c, 16), u16at(c, 18), u16at(c, 20))
        };
        let s0 = &pic.slices[0];
        assert_eq!(slice_at(0), (0, 0, s0.size as u32 * 8, 0, 0, 0, 38, 8, 7, 0));
        assert_eq!(slice_at(1), (8, 0, pic.slices[1].size as u32 * 8, s0.size as u32, 0, 0, 56, 35 * 45 + 32 - 8, 9, 0));
        assert_eq!(slice_at(2).7, 45 * 36 - (35 * 45 + 32));
        assert_eq!(bits.len(), pic.slices.iter().map(|s| s.size).sum::<usize>());
        assert_eq!(&bits[..4], &[0, 0, 1, 1]);
        // a slice not after the one before it (damage) is left out, and the one before it runs on
        let mut wd = Writer::default();
        picture(&mut wd, 0, crate::mpeg2::I, 3, false);
        slice(&mut wd, 2, 7, 0, false);
        slice(&mut wd, 1, 7, 0, false);
        let fd = parser.frame(&wd.d).unwrap();
        let (cd, _) = mpeg2_slices(&seq, &fd.pictures[0], &wd.d, &mut Vec::new()).unwrap();
        assert_eq!(cd.len(), MPEG2_SLICE_SIZE);
        assert_eq!((u16at(&cd, 2), u16at(&cd, 16)), (1, 45 * 35));
    }
}
