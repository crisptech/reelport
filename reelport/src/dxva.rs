//! H.264 decoding on the graphics card through Direct3D 11 video (DXVA): an ID3D11VideoDecoder with the
//! H.264 VLD profile writes each picture into one slice of an NV12 texture array, which the renderer then
//! samples directly (no copy to system memory, no colour conversion on the CPU).
//!
//! The decoder uses DXVA's short slice format: the accelerator parses the slice headers itself, so the host
//! sends the picture parameters (with the decoded picture buffer as the reference frame list), the scaling
//! matrices, one short slice control entry per slice and the slices with start codes. Written from the DXVA
//! specification for H.264 and the Direct3D 11 video documentation.

use crate::h264::{Current, Picture, Ref, Sps, NO_SURFACE};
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

pub struct Decoder {
    vctx: Com,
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
    pub label: String,
}

/// Picture size and DPB need of an SPS, compared to decide whether a decoder still fits.
pub fn shape(sps: &Sps) -> (u32, u32, u32) {
    (sps.width_mbs, sps.height_mbs(), sps.dpb_frames())
}

impl Decoder {
    /// Makes the decoder and `surfaces` decode targets for the stream an SPS describes.
    pub fn new(device: &Com, context: &Com, sps: &Sps, extra: u32, adapter: &str) -> Result<Decoder, String> {
        let vdev = device.query(&IID_ID3D11VIDEODEVICE).map_err(|hr| format!("no Direct3D 11 video device ({hr:#x})"))?;
        let vctx = context.query(&IID_ID3D11VIDEOCONTEXT).map_err(|hr| format!("no Direct3D 11 video context ({hr:#x})"))?;
        let (cw, ch) = sps.coded_size();
        // SAFETY: ID3D11VideoDevice methods with valid descriptions and out-parameters
        unsafe {
            let count: unsafe extern "system" fn(*mut c_void) -> u32 = vdev.method(slot::VDEV_GET_VIDEO_DECODER_PROFILE_COUNT);
            let profile: unsafe extern "system" fn(*mut c_void, u32, *mut GUID) -> i32 = vdev.method(slot::VDEV_GET_VIDEO_DECODER_PROFILE);
            let mut found = false;
            for i in 0..count(vdev.0) {
                let mut g = GUID::default();
                if profile(vdev.0, i, &mut g) >= 0 && g == H264_VLD_NOFGT {
                    found = true;
                }
            }
            if !found {
                return Err(format!("the graphics card ({adapter}) offers no H.264 decoding"));
            }
            let format: unsafe extern "system" fn(*mut c_void, *const GUID, u32, *mut i32) -> i32 = vdev.method(slot::VDEV_CHECK_VIDEO_DECODER_FORMAT);
            let mut ok = 0;
            check(format(vdev.0, &H264_VLD_NOFGT, DXGI_FORMAT_NV12, &mut ok), "CheckVideoDecoderFormat")?;
            if ok == 0 {
                return Err("the H.264 decoder cannot write NV12".into());
            }
            let desc = D3D11_VIDEO_DECODER_DESC { Guid: H264_VLD_NOFGT, SampleWidth: cw, SampleHeight: ch, OutputFormat: DXGI_FORMAT_NV12 };
            let config_count: unsafe extern "system" fn(*mut c_void, *const D3D11_VIDEO_DECODER_DESC, *mut u32) -> i32 =
                vdev.method(slot::VDEV_GET_VIDEO_DECODER_CONFIG_COUNT);
            let get_config: unsafe extern "system" fn(*mut c_void, *const D3D11_VIDEO_DECODER_DESC, u32, *mut D3D11_VIDEO_DECODER_CONFIG) -> i32 =
                vdev.method(slot::VDEV_GET_VIDEO_DECODER_CONFIG);
            let mut n = 0;
            check(config_count(vdev.0, &desc, &mut n), "GetVideoDecoderConfigCount")?;
            let mut chosen = None;
            for i in 0..n {
                let mut c = D3D11_VIDEO_DECODER_CONFIG::default();
                if get_config(vdev.0, &desc, i, &mut c) >= 0 && c.ConfigBitstreamRaw == 2 && chosen.is_none() {
                    chosen = Some(c);
                }
            }
            let config = chosen.ok_or("the graphics card's H.264 decoder offers no short slice format (long format is not supported yet)")?;
            let surfaces = (sps.dpb_frames() + extra).max(config.ConfigMinRenderTargetBuffCount as u32).min(64);
            let tex_desc = D3D11_TEXTURE2D_DESC {
                Width: cw,
                Height: ch,
                MipLevels: 1,
                ArraySize: surfaces,
                Format: DXGI_FORMAT_NV12,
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
            check(make_dec(vdev.0, &desc, &config, &mut decoder.0), "CreateVideoDecoder")?;
            let make_view: unsafe extern "system" fn(*mut c_void, *mut c_void, *const D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC, *mut *mut c_void) -> i32 =
                vdev.method(slot::VDEV_CREATE_VIDEO_DECODER_OUTPUT_VIEW);
            let mut views = Vec::new();
            for i in 0..surfaces {
                let d = D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC { DecodeProfile: H264_VLD_NOFGT, ViewDimension: D3D11_VDOV_DIMENSION_TEXTURE2D, ArraySlice: i };
                let mut v = Com::null();
                check(make_view(vdev.0, texture.0, &d, &mut v.0), "CreateVideoDecoderOutputView")?;
                views.push(v);
            }
            Ok(Decoder {
                vctx,
                decoder,
                texture,
                views,
                refs: vec![0; surfaces as usize],
                coded: (cw, ch),
                visible: sps.visible(),
                made_for: shape(sps),
                feedback: 0,
                bits: Vec::new(),
                label: format!("D3D11VA H.264 VLD on {adapter} (short slices, {surfaces} NV12 surfaces sampled in place)"),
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
        let (vctx, dec) = (&self.vctx, self.decoder.0);
        // SAFETY: ID3D11VideoContext methods on this decoder; buffers are written within the size they report
        unsafe {
            let begin: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void, u32, *const c_void) -> i32 =
                vctx.method(slot::VCTX_DECODER_BEGIN_FRAME);
            retry_pending("DecoderBeginFrame", || begin(vctx.0, dec, view, 0, null()))?;
            let result = (|| {
                put(vctx, dec, buffer::PICTURE_PARAMETERS, &params)?;
                put(vctx, dec, buffer::INVERSE_QUANTIZATION_MATRIX, &qmatrix)?;
                put(vctx, dec, buffer::SLICE_CONTROL, &control)?;
                put(vctx, dec, buffer::BITSTREAM, &self.bits)?;
                let desc = |kind: u32, size: usize| D3D11_VIDEO_DECODER_BUFFER_DESC {
                    BufferType: kind,
                    BufferIndex: 0,
                    DataOffset: 0,
                    DataSize: size as u32,
                    FirstMBaddress: 0,
                    NumMBsInBuffer: if kind == buffer::SLICE_CONTROL || kind == buffer::BITSTREAM { mbs } else { 0 },
                    Width: 0,
                    Height: 0,
                    Stride: 0,
                    ReservedBits: 0,
                    pIV: null_mut(),
                    IVSize: 0,
                    PartialEncryption: 0,
                    EncryptedBlockInfo: [0; 3],
                };
                let descs = [
                    desc(buffer::PICTURE_PARAMETERS, params.len()),
                    desc(buffer::INVERSE_QUANTIZATION_MATRIX, qmatrix.len()),
                    desc(buffer::SLICE_CONTROL, control.len()),
                    desc(buffer::BITSTREAM, self.bits.len()),
                ];
                let submit: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, *const D3D11_VIDEO_DECODER_BUFFER_DESC) -> i32 =
                    vctx.method(slot::VCTX_SUBMIT_DECODER_BUFFERS);
                check(submit(vctx.0, dec, descs.len() as u32, descs.as_ptr()), "SubmitDecoderBuffers")
            })();
            let end: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32 = vctx.method(slot::VCTX_DECODER_END_FRAME);
            let ended = check(end(vctx.0, dec), "DecoderEndFrame");
            result.and(ended)
        }
    }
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
    for i in 0..16 {
        p.push(match refs.get(i) {
            Some(f) => {
                let index = if f.id == NO_SURFACE { target } else { f.id } as u8 & 0x7f;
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
        if f.non_existing {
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
    let (cw, ch) = dec.coded;
    let (x0, y0, w, h) = dec.visible;
    // SAFETY: a staging copy of one array slice, mapped for reading within its pitch and height
    unsafe {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: cw,
            Height: ch,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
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
        copy(context.0, staging.0, 0, 0, 0, 0, dec.texture.0, surface, null());
        let map: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32, u32, *mut D3D11_MAPPED_SUBRESOURCE) -> i32 =
            context.method(slot::CTX_MAP);
        let mut m = D3D11_MAPPED_SUBRESOURCE { pData: null_mut(), RowPitch: 0, DepthPitch: 0 };
        check(map(context.0, staging.0, 0, D3D11_MAP_READ, 0, &mut m), "Map (staging)")?;
        let pitch = m.RowPitch as usize;
        let base = m.pData as *const u8;
        let mut out = Vec::with_capacity((w * h * 3 / 2) as usize);
        for y in y0..y0 + h {
            let row = std::slice::from_raw_parts(base.add(y as usize * pitch + x0 as usize), w as usize);
            out.extend_from_slice(row);
        }
        let uv = base.add(pitch * ch as usize);
        for y in y0 / 2..(y0 + h) / 2 {
            let row = std::slice::from_raw_parts(uv.add(y as usize * pitch + x0 as usize), w as usize);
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
}
