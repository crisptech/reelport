//! Interlaced pictures shown through the Direct3D 11 video processor: an interlaced frame decoded on the graphics
//! card is deinterlaced there into one picture per field (the rate VLC 3.0.24 shows by default: 50 a second for
//! a 25 Hz interlaced DVD), and a progressive frame of the same stream is copied as it is. The pictures go to an
//! NV12 texture the renderer samples instead of the decoder's array; the colour conversion stays the renderer's
//! (the video processor works in YCbCr, the stream's matrix in and out). Written from the Direct3D 11 video
//! documentation and d3d11.h.

use crate::dxva::check;
use crate::sys::*;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::{null, null_mut};

/// How one decoded frame is shown: woven (progressive) or deinterlaced with its top field first or not.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Scan {
    pub interlaced: bool,
    pub top_field_first: bool,
}

pub struct Out {
    /// The NV12 texture the shown picture is in (the decoder's coded size, the picture at its top left).
    pub texture: Com,
    vctx: Com,
    vdev: Com,
    enumerator: Com,
    processor: Com,
    view: Com,
    /// A video processor input view of each decode surface, made when first needed.
    inputs: Vec<Option<Com>>,
    /// How each decode surface's frame is shown (set when it is decoded).
    pub scan: Vec<Scan>,
    /// The frame being shown and the ones before it, oldest first (the deinterlacer's past frames); the decoder
    /// holds them all.
    pub current: Option<u32>,
    pub past: VecDeque<u32>,
    /// Past frames the deinterlacing mode reads (at most 2 kept) and future frames (at most 1).
    pub past_frames: u32,
    past_taken: u32,
    future_frames: u32,
    /// The field the last call named (surface, field), None after a restart or a progressive frame.
    pub named: Option<(u32, u8)>,
    /// The field in the texture (surface, field): asked for again, there is nothing to do.
    pub shown: Option<(u32, u8)>,
    frames: u32,
    outputs: u32,
    pub label: String,
}

/// The rate conversion modes' deinterlacing, best first.
fn rank(caps: u32) -> u32 {
    if caps & D3D11_VIDEO_PROCESSOR_PROCESSOR_CAPS_DEINTERLACE_MOTION_COMPENSATION != 0 {
        4
    } else if caps & D3D11_VIDEO_PROCESSOR_PROCESSOR_CAPS_DEINTERLACE_ADAPTIVE != 0 {
        3
    } else if caps & D3D11_VIDEO_PROCESSOR_PROCESSOR_CAPS_DEINTERLACE_BOB != 0 {
        2
    } else if caps & D3D11_VIDEO_PROCESSOR_PROCESSOR_CAPS_DEINTERLACE_BLEND != 0 {
        1
    } else {
        0
    }
}

fn mode_name(caps: u32) -> &'static str {
    ["no deinterlacing", "blend", "bob", "adaptive", "motion compensated"][rank(caps) as usize]
}

impl Out {
    /// A video processor for `visible` of `coded` NV12 frames at `rate` (frames a second as n / d), writing to a
    /// texture of its own. `bt709`: the stream's matrix (else BT.601).
    pub fn new(device: &Com, context: &Com, surfaces: u32, coded: (u32, u32), visible: (u32, u32, u32, u32), rate: (u32, u32), bt709: bool) -> Result<Out, String> {
        let vdev = device.query(&IID_ID3D11VIDEODEVICE).map_err(|hr| format!("no Direct3D 11 video device ({hr:#x})"))?;
        let vctx = context.query(&IID_ID3D11VIDEOCONTEXT).map_err(|hr| format!("no Direct3D 11 video context ({hr:#x})"))?;
        let (_, _, w, h) = visible;
        // SAFETY: ID3D11VideoDevice, ID3D11VideoProcessorEnumerator and ID3D11VideoContext methods with valid
        // descriptions and out-parameters, on objects of this device
        unsafe {
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_INTERLACED_TOP_FIELD_FIRST,
                InputFrameRate: [rate.0.max(1), rate.1.max(1)],
                InputWidth: w,
                InputHeight: h,
                OutputFrameRate: [rate.0.max(1) * 2, rate.1.max(1)],
                OutputWidth: w,
                OutputHeight: h,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
            };
            let mut enumerator = Com::null();
            let make_enum: unsafe extern "system" fn(*mut c_void, *const D3D11_VIDEO_PROCESSOR_CONTENT_DESC, *mut *mut c_void) -> i32 =
                vdev.method(slot::VDEV_CREATE_VIDEO_PROCESSOR_ENUMERATOR);
            check(make_enum(vdev.0, &desc, &mut enumerator.0), "CreateVideoProcessorEnumerator")?;
            let format: unsafe extern "system" fn(*mut c_void, u32, *mut u32) -> i32 = enumerator.method(slot::VPE_CHECK_VIDEO_PROCESSOR_FORMAT);
            let mut support = 0;
            check(format(enumerator.0, DXGI_FORMAT_NV12, &mut support), "CheckVideoProcessorFormat")?;
            let both = D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT | D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT;
            if support & both != both {
                return Err(format!("the graphics card's video processor does not take NV12 in and out ({support:#x})"));
            }
            let caps_of: unsafe extern "system" fn(*mut c_void, *mut D3D11_VIDEO_PROCESSOR_CAPS) -> i32 = enumerator.method(slot::VPE_GET_VIDEO_PROCESSOR_CAPS);
            let mut caps = D3D11_VIDEO_PROCESSOR_CAPS::default();
            check(caps_of(enumerator.0, &mut caps), "GetVideoProcessorCaps")?;
            let rc_of: unsafe extern "system" fn(*mut c_void, u32, *mut D3D11_VIDEO_PROCESSOR_RATE_CONVERSION_CAPS) -> i32 =
                enumerator.method(slot::VPE_GET_VIDEO_PROCESSOR_RATE_CONVERSION_CAPS);
            // the best deinterlacing offered (both cards measured offer one mode: adaptive with 2 past frames and 1
            // future frame on an RTX 4060, motion compensated with 1 and 1 on a UHD 770); it is given the frames on
            // hand, the device falling back to simpler deinterlacing with fewer
            let mut best: Option<(u32, D3D11_VIDEO_PROCESSOR_RATE_CONVERSION_CAPS)> = None;
            for i in 0..caps.RateConversionCapsCount {
                let mut rc = D3D11_VIDEO_PROCESSOR_RATE_CONVERSION_CAPS::default();
                if rc_of(enumerator.0, i, &mut rc) < 0 || rank(rc.ProcessorCaps) < 2 {
                    continue;
                }
                if best.is_none_or(|(_, b)| rank(rc.ProcessorCaps) > rank(b.ProcessorCaps)) {
                    best = Some((i, rc));
                }
            }
            let (index, rc) = best.ok_or("the graphics card's video processor offers no deinterlacing")?;
            let mut processor = Com::null();
            let make: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, *mut *mut c_void) -> i32 = vdev.method(slot::VDEV_CREATE_VIDEO_PROCESSOR);
            check(make(vdev.0, enumerator.0, index, &mut processor.0), "CreateVideoProcessor")?;
            let tex_desc = D3D11_TEXTURE2D_DESC {
                Width: coded.0,
                Height: coded.1,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_NV12,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut texture = Com::null();
            let make_tex: unsafe extern "system" fn(*mut c_void, *const D3D11_TEXTURE2D_DESC, *const c_void, *mut *mut c_void) -> i32 =
                device.method(slot::DEV_CREATE_TEXTURE2D);
            check(make_tex(device.0, &tex_desc, null(), &mut texture.0), "CreateTexture2D (deinterlaced pictures)")?;
            let mut view = Com::null();
            let ov = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC { ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D, MipSlice: 0, _rest: [0; 2] };
            let make_ov: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void, *const D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, *mut *mut c_void) -> i32 =
                vdev.method(slot::VDEV_CREATE_VIDEO_PROCESSOR_OUTPUT_VIEW);
            check(make_ov(vdev.0, texture.0, enumerator.0, &ov, &mut view.0), "CreateVideoProcessorOutputView")?;
            // YCbCr in and out with the stream's matrix and studio range: the renderer converts to RGB as for any
            // other picture; no automatic enhancements
            let cs: u32 = (bt709 as u32) << 2 | 1 << 4;
            let p = processor.0;
            let set_out_cs: unsafe extern "system" fn(*mut c_void, *mut c_void, *const u32) = vctx.method(slot::VCTX_VP_SET_OUTPUT_COLOR_SPACE);
            set_out_cs(vctx.0, p, &cs);
            let set_cs: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, *const u32) = vctx.method(slot::VCTX_VP_SET_STREAM_COLOR_SPACE);
            set_cs(vctx.0, p, 0, &cs);
            let set_rate: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32, i32, *const c_void) = vctx.method(slot::VCTX_VP_SET_STREAM_OUTPUT_RATE);
            set_rate(vctx.0, p, 0, D3D11_VIDEO_PROCESSOR_OUTPUT_RATE_NORMAL, 0, null());
            let rect = RECT { left: 0, top: 0, right: w as i32, bottom: h as i32 };
            let set_src: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, i32, *const RECT) = vctx.method(slot::VCTX_VP_SET_STREAM_SOURCE_RECT);
            set_src(vctx.0, p, 0, 1, &rect);
            let set_dst: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, i32, *const RECT) = vctx.method(slot::VCTX_VP_SET_STREAM_DEST_RECT);
            set_dst(vctx.0, p, 0, 1, &rect);
            let set_target: unsafe extern "system" fn(*mut c_void, *mut c_void, i32, *const RECT) = vctx.method(slot::VCTX_VP_SET_OUTPUT_TARGET_RECT);
            set_target(vctx.0, p, 1, &rect);
            let set_auto: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, i32) = vctx.method(slot::VCTX_VP_SET_STREAM_AUTO_PROCESSING_MODE);
            set_auto(vctx.0, p, 0, 0);
            Ok(Out {
                texture,
                vctx,
                vdev,
                enumerator,
                processor,
                view,
                inputs: (0..surfaces).map(|_| None).collect(),
                scan: vec![Scan::default(); surfaces as usize],
                current: None,
                past: VecDeque::new(),
                past_frames: 2,
                past_taken: rc.PastFrames.min(2),
                future_frames: rc.FutureFrames.min(1),
                named: None,
            shown: None,
                frames: 0,
                outputs: 0,
                label: format!(
                    "deinterlaced to one picture a field by the video processor ({}, {} past and {} future frame{})",
                    mode_name(rc.ProcessorCaps),
                    rc.PastFrames,
                    rc.FutureFrames,
                    if rc.PastFrames + rc.FutureFrames == 1 { "" } else { "s" }
                ),
            })
        }
    }

    /// The input view of decode surface `id` of `array`.
    fn input(&mut self, array: &Com, id: u32) -> Result<*mut c_void, String> {
        let slot = self.inputs.get_mut(id as usize).ok_or("bad decode surface")?;
        if slot.is_none() {
            let d = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC { FourCC: 0, ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D, MipSlice: 0, ArraySlice: id };
            let mut v = Com::null();
            // SAFETY: an input view of one slice of the decoder's texture array, for this enumerator
            unsafe {
                let make: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void, *const D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, *mut *mut c_void) -> i32 =
                    self.vdev.method(slot::VDEV_CREATE_VIDEO_PROCESSOR_INPUT_VIEW);
                check(make(self.vdev.0, array.0, self.enumerator.0, &d, &mut v.0), "CreateVideoProcessorInputView")?;
            }
            *slot = Some(v);
        }
        Ok(slot.as_ref().map_or(null_mut(), |v| v.0))
    }

    /// The current frame was made so without being shown: the card's own history doesn't have it.
    pub fn passed(&mut self, new_frame: bool) {
        self.frames = self.frames.wrapping_add(new_frame as u32);
        self.named = None;
    }

    /// Puts field `field` (0 or 1, in display order) of the frame in surface `id` of `array` into the texture:
    /// deinterlaced when the frame is interlaced, else copied as it is. The caller has made `id` current (and the
    /// frames before it the past ones); `future`: the next frame, when it is decoded already.
    ///
    /// Both cards measured put out the field before the one a call names once they have a field before it (the
    /// RTX 4060 keeps its own, the UHD 770 takes it from the past frames; deint12c1.py: one field late against the
    /// progressive source, 35.6 dB to the field before and 24 dB to the one named). So a field is shown by naming the
    /// field after it (the second field of this frame, or the first of the next), with the field itself named first
    /// when the call before did not name it; the first field after a restart, with nothing before it, is named
    /// itself.
    pub fn show(&mut self, context: &Com, array: &Com, id: u32, field: u8, new_frame: bool, future: Option<u32>) -> Result<(), String> {
        let scan = self.scan.get(id as usize).copied().unwrap_or_default();
        if new_frame {
            self.frames = self.frames.wrapping_add(1);
        }
        if !scan.interlaced {
            self.named = None;
            // SAFETY: a copy of one NV12 slice of the decoder's array into the texture of the same size and format
            unsafe {
                let copy: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32, u32, u32, *mut c_void, u32, *const c_void) =
                    context.method(slot::CTX_COPY_SUBRESOURCE_REGION);
                copy(context.0, self.texture.0, 0, 0, 0, 0, array.0, id, null());
            }
            return Ok(());
        }
        let f = field.min(1);
        if !new_frame && self.named.is_some() && self.shown == Some((id, f)) {
            return Ok(());
        }
        self.shown = Some((id, f));
        let interlaced = |n: u32| self.scan.get(n as usize).is_some_and(|s| s.interlaced);
        let future = future.filter(|&n| n != id && interlaced(n));
        // after a seek: the fields before this one first (the frames passed on the way to it, and its own first field), so
        // that what stands still has its other lines (a paused picture had half of them), and a second field is not one
        // the card still held from before the seek
        if self.named.is_none() {
            let past: Vec<(i32, u32)> = (-(self.past.len() as i32)..0).zip(self.past.iter().copied()).filter(|p| interlaced(p.1)).collect();
            for (from, p) in past {
                self.blt(array, p, 0, None, from)?;
                self.blt(array, p, 1, None, from)?;
                self.named = Some((p, 1));
            }
            if f == 1 {
                for _ in 0..if self.named.is_none() { 2 } else { 1 } {
                    self.blt(array, id, 0, future, 0)?;
                }
                self.named = Some((id, 0));
            }
        }
        if self.named.is_none() {
            // twice: the card may still hold a field from before the restart, which it puts out first (a step back by
            // one field, RTX 4060)
            self.blt(array, id, f, future, 0)?;
            self.blt(array, id, f, future, 0)?;
            self.named = Some((id, f));
            return Ok(());
        }
        let after = if f == 0 { Some((id, 1, 0)) } else { future.map(|n| (n, 0, 1)) };
        if self.named != Some((id, f)) {
            self.blt(array, id, f, future, 0)?;
        }
        match after {
            Some((n, o, ahead)) => {
                self.blt(array, n, o, if ahead > 0 { None } else { future }, ahead)?;
                self.named = Some((n, o));
            }
            None => {
                // the last field of the stream (or the next frame not decoded yet): named itself once more
                self.blt(array, id, f, None, 0)?;
                self.named = Some((id, f));
            }
        }
        Ok(())
    }

    /// One video processor call naming field `o` of the frame in surface `id`: the current frame (`from` 0), the next
    /// one (1), whose past frames then end with the current frame, or one before (-1: the last of them).
    fn blt(&mut self, array: &Com, id: u32, o: u8, future: Option<u32>, from: i32) -> Result<(), String> {
        let scan = self.scan.get(id as usize).copied().unwrap_or_default();
        let input = self.input(array, id)?;
        // past frames oldest first, only interlaced ones (a progressive frame before is not a field pair)
        let keep = self.past_taken as usize;
        let mut before: Vec<u32> = self.past.iter().copied().collect();
        match from {
            1 => before.extend(self.current),
            _ => before.truncate(before.len().saturating_sub(from.unsigned_abs() as usize)),
        }
        let ids: Vec<u32> = before.iter().rev().take(keep).rev().copied().collect();
        let mut past = Vec::with_capacity(2);
        for p in ids {
            if self.scan.get(p as usize).is_some_and(|s| s.interlaced) {
                past.push(self.input(array, p)?);
            } else {
                past.clear();
            }
        }
        let future = match future {
            Some(n) if self.future_frames > 0 => Some(self.input(array, n)?),
            _ => None,
        };
        let future_list = [future.unwrap_or(null_mut())];
        let frame = self.frames.wrapping_add_signed(from);
        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: 1,
            OutputIndex: o as u32,
            // fields counted: two a frame (DXVAHD_STREAM_DATA's remarks, interlaced video at normal rate)
            InputFrameOrField: frame.wrapping_mul(2).wrapping_add(o as u32),
            PastFrames: past.len() as u32,
            FutureFrames: future.is_some() as u32,
            ppPastSurfaces: if past.is_empty() { null() } else { past.as_ptr() },
            pInputSurface: input,
            ppFutureSurfaces: if future.is_some() { future_list.as_ptr() } else { null() },
            ppPastSurfacesRight: null(),
            pInputSurfaceRight: null_mut(),
            ppFutureSurfacesRight: null(),
        };
        self.outputs = self.outputs.wrapping_add(1);
        // SAFETY: ID3D11VideoContext methods on this processor; the stream's views live across the call
        unsafe {
            let format: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32) = self.vctx.method(slot::VCTX_VP_SET_STREAM_FRAME_FORMAT);
            let f = if scan.top_field_first { D3D11_VIDEO_FRAME_FORMAT_INTERLACED_TOP_FIELD_FIRST } else { D3D11_VIDEO_FRAME_FORMAT_INTERLACED_BOTTOM_FIELD_FIRST };
            format(self.vctx.0, self.processor.0, 0, f);
            let blt: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void, u32, u32, *const D3D11_VIDEO_PROCESSOR_STREAM) -> i32 =
                self.vctx.method(slot::VCTX_VP_BLT);
            check(blt(self.vctx.0, self.processor.0, self.view.0, self.outputs, 1, &stream), "VideoProcessorBlt (deinterlacing)")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The video processor's rate conversion modes on each adapter for 576i and 1080i (prints only).
    #[test]
    #[ignore = "needs the graphics adapters: cargo test --release -- --ignored --nocapture video_processor_modes"]
    fn video_processor_modes() {
        for (name, f) in [("default adapter", 0), ("Intel adapter", crate::flags::INTEGRATED_GPU)] {
            let Ok(dev) = crate::render::create_device(f, &|_| {}) else { continue };
            let vdev = dev.device.query(&IID_ID3D11VIDEODEVICE).unwrap();
            for (w, h, n) in [(720u32, 576u32, 25u32), (1920, 1080, 30)] {
                // SAFETY: video device and enumerator methods with valid in and out parameters
                unsafe {
                    let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC { InputFrameFormat: 1, InputFrameRate: [n, 1], InputWidth: w, InputHeight: h, OutputFrameRate: [2 * n, 1], OutputWidth: w, OutputHeight: h, Usage: 0 };
                    let mut e = Com::null();
                    let make: unsafe extern "system" fn(*mut c_void, *const D3D11_VIDEO_PROCESSOR_CONTENT_DESC, *mut *mut c_void) -> i32 = vdev.method(slot::VDEV_CREATE_VIDEO_PROCESSOR_ENUMERATOR);
                    assert!(make(vdev.0, &desc, &mut e.0) >= 0);
                    let caps_of: unsafe extern "system" fn(*mut c_void, *mut D3D11_VIDEO_PROCESSOR_CAPS) -> i32 = e.method(slot::VPE_GET_VIDEO_PROCESSOR_CAPS);
                    let mut caps = D3D11_VIDEO_PROCESSOR_CAPS::default();
                    caps_of(e.0, &mut caps);
                    println!("{name} = {} {w}x{h}: {caps:?}", dev.adapter);
                    let rc_of: unsafe extern "system" fn(*mut c_void, u32, *mut D3D11_VIDEO_PROCESSOR_RATE_CONVERSION_CAPS) -> i32 = e.method(slot::VPE_GET_VIDEO_PROCESSOR_RATE_CONVERSION_CAPS);
                    for i in 0..caps.RateConversionCapsCount {
                        let mut rc = D3D11_VIDEO_PROCESSOR_RATE_CONVERSION_CAPS::default();
                        rc_of(e.0, i, &mut rc);
                        println!("  mode {i}: {rc:?} ({})", mode_name(rc.ProcessorCaps));
                    }
                }
            }
        }
    }
}
