//! Windows Media Foundation's sound decoders, for the tests to compare reelport's own with (not part of the library): the
//! AAC decoder MFT (CLSID_CMSAACDecMFT), the Windows Media MP3 decoder (CLSID_CMP3DecMediaObject, used through
//! IMFTransform), the MPEG audio decoder MFT
//! (CLSID_MSMPEGAudDecMFT: MPEG-1 and MPEG-2 layers I and II, mono and stereo) and the ALAC decoder MFT
//! (CLSID_CMSALACDecMFT), black boxes driven through their documented COM interfaces (learn.microsoft.com: "AAC
//! Decoder", "Windows Media MP3 Decoder", "MPEG Audio Decoder", "ALAC Decoder", IMFTransform, IMFMediaType,
//! IMFSample, IMFMediaBuffer). Declared by hand like `sys.rs`: methods by their vtable slots, which follow the
//! order of the methods in the Windows SDK headers (mftransform.h, mfobjects.h).
//!
//! The AAC and MP3 decoders give 32-bit floats in WAVE channel order with a channel mask; the ALAC decoder gives
//! integer PCM only (its registered output type), which is kept as integers (lossless). One compressed frame goes
//! in at a time; whatever comes out is appended. `drain` gives what the decoder still holds at the end.

#![allow(non_snake_case)]

use crate::sys::{CoCreateInstance, CoInitializeEx, Com, CLSCTX_ALL, COINIT_MULTITHREADED, GUID};
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::OnceLock;

pub type Result<T> = std::result::Result<T, String>;

const fn wave(tag: u32) -> GUID {
    GUID(tag, 0x0000, 0x0010, [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71])
}

// Audio subtypes ("Audio Subtype GUIDs": the WAVE format tag in the first field) and the major type.
const MF_MEDIA_TYPE_AUDIO: GUID = GUID(0x73647561, 0x0000, 0x0010, [0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71]);
const MF_AUDIO_FORMAT_FLOAT: GUID = wave(0x0003);
const MF_AUDIO_FORMAT_MP3: GUID = wave(0x0055);
const MF_AUDIO_FORMAT_AAC: GUID = wave(0x1610);
const MF_AUDIO_FORMAT_PCM: GUID = wave(0x0001);
const MF_AUDIO_FORMAT_ALAC: GUID = wave(0x6C61);
// "MPEG-1 audio payload", WAVE_FORMAT_MPEG
const MF_AUDIO_FORMAT_MPEG: GUID = wave(0x0050);

// Media type attributes (mfapi.h). Their values are checked against the types the decoders themselves offer
// (tests::the_decoders_offer_the_attributes_used_here).
const MF_MT_MAJOR_TYPE: GUID = GUID(0x48eba18e, 0xf8c9, 0x4687, [0xbf, 0x11, 0x0a, 0x74, 0xc9, 0xf9, 0x6a, 0x8f]);
const MF_MT_SUBTYPE: GUID = GUID(0xf7e34c9a, 0x42e8, 0x4714, [0xb7, 0x4b, 0xcb, 0x29, 0xd7, 0x2c, 0x35, 0xe5]);
const MF_MT_AUDIO_NUM_CHANNELS: GUID = GUID(0x37e48bf5, 0x645e, 0x4c5b, [0x89, 0xde, 0xad, 0xa9, 0xe2, 0x9b, 0x69, 0x6a]);
const MF_MT_AUDIO_SAMPLES_PER_SECOND: GUID = GUID(0x5faeeae7, 0x0290, 0x4c31, [0x9e, 0x8a, 0xc5, 0x34, 0xf6, 0x8d, 0x9d, 0xba]);
const MF_MT_AUDIO_BITS_PER_SAMPLE: GUID = GUID(0xf2deb57f, 0x40fa, 0x4764, [0xaa, 0x33, 0xed, 0x4f, 0x2d, 0x1f, 0xf6, 0x69]);
const MF_MT_AUDIO_BLOCK_ALIGNMENT: GUID = GUID(0x322de230, 0x9eeb, 0x43bd, [0xab, 0x7a, 0xff, 0x41, 0x22, 0x51, 0x54, 0x1d]);
const MF_MT_AUDIO_CHANNEL_MASK: GUID = GUID(0x55fb5765, 0x644a, 0x4caf, [0x84, 0x79, 0x93, 0x89, 0x83, 0xbb, 0x15, 0x88]);
const MF_MT_USER_DATA: GUID = GUID(0xb6bc765f, 0x4c3b, 0x40a4, [0xbd, 0x51, 0x25, 0x35, 0xb6, 0x6f, 0xe0, 0x9d]);
const MF_MT_AAC_PAYLOAD_TYPE: GUID = GUID(0xbfbabe79, 0x7434, 0x4d1c, [0x94, 0xf0, 0x72, 0xa3, 0xb9, 0xe1, 0x71, 0x88]);
const MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION: GUID = GUID(0x7632f0e6, 0x9538, 0x4d61, [0xac, 0xda, 0xea, 0x29, 0xc8, 0xc1, 0x44, 0x56]);

// wmcodecdsp.h
const CLSID_CMSAACDECMFT: GUID = GUID(0x32d186a7, 0x218f, 0x4c75, [0x88, 0x76, 0xdd, 0x77, 0x27, 0x3a, 0x89, 0x99]);
const CLSID_CMP3DECMEDIAOBJECT: GUID = GUID(0xbbeea841, 0x0a63, 0x4f52, [0xa7, 0xab, 0xa9, 0xb3, 0xa8, 0x4e, 0xd3, 0x8a]);
// the class registered as "Microsoft ALAC Audio Decoder MFT" (MSAlacDecoder.dll; its registered input type is
// MFAudioFormat_ALAC, its output type MFAudioFormat_PCM: HKLM\SOFTWARE\Classes\MediaFoundation\Transforms)
const CLSID_CMSALACDECMFT: GUID = GUID(0xc0cd7d12, 0x31fc, 0x4bbc, [0xb3, 0x63, 0x73, 0x22, 0xee, 0x3e, 0x18, 0x79]);
// CLSID_MSMPEGAudDecMFT: the class registered as "Microsoft MPEG Audio Decoder MFT" (MSAudDecMFT.dll;
// HKLM\SOFTWARE\Classes\MediaFoundation\Transforms), whose input type is MFAudioFormat_MPEG
const CLSID_MSMPEGAUDDECMFT: GUID = GUID(0x70707b39, 0xb2ca, 0x4015, [0xab, 0xea, 0xf8, 0x44, 0x7d, 0x22, 0xd8, 0x8b]);
// Its transform attribute CODECAPI_AVDecAudioDualMonoReproMode (its page: read/write, default LEFT_MONO), found
// among the three attributes the decoder keeps (tests::mpa_decoder_attributes): the one holding 1 (LEFT_MONO) that
// decoding leaves alone; the other two are the bit rate (0, then the stream's 192000) and the read-only
// AVDecAudioDualMono. eAVDecAudioDualMonoReproMode_STEREO is 0.
const CODECAPI_AVDECAUDIODUALMONOREPROMODE: GUID = GUID(0xa5106186, 0xcc94, 0x4bc9, [0x8c, 0xd9, 0xaa, 0x2f, 0x61, 0xf6, 0x80, 0x7e]);
const DUAL_MONO_STEREO: u32 = 0;
const IID_IMFTRANSFORM: GUID = GUID(0xbf94c121, 0x5b05, 0x4e6f, [0x80, 0x00, 0xba, 0x59, 0x89, 0x61, 0x41, 0x4d]);

const MF_E_TRANSFORM_NEED_MORE_INPUT: i32 = 0xC00D6D72u32 as i32;
const MF_E_TRANSFORM_STREAM_CHANGE: i32 = 0xC00D6D61u32 as i32;
const MF_E_NOTACCEPTING: i32 = 0xC00D36B5u32 as i32;
const MFT_MESSAGE_COMMAND_DRAIN: u32 = 1;
const MFT_MESSAGE_NOTIFY_BEGIN_STREAMING: u32 = 0x1000_0000;
const MFT_MESSAGE_NOTIFY_START_OF_STREAM: u32 = 0x1000_0003;
const MFT_OUTPUT_STREAM_PROVIDES_SAMPLES: u32 = 0x100;
const MF_VERSION: u32 = 0x0002_0070;
const MFSTARTUP_LITE: u32 = 1;
const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x800;

// IMFAttributes / IMFMediaType slots
const GET_UINT32: usize = 7;
const GET_GUID: usize = 10;
const SET_UINT32: usize = 21;
const SET_GUID: usize = 24;
const SET_BLOB: usize = 26;
#[cfg(test)]
const GET_COUNT: usize = 30;
#[cfg(test)]
const GET_ITEM_BY_INDEX: usize = 31;
// IMFSample (after IMFAttributes' 33 slots)
const SET_SAMPLE_TIME: usize = 36;
const SET_SAMPLE_DURATION: usize = 38;
const GET_BUFFER_COUNT: usize = 39;
const GET_BUFFER_BY_INDEX: usize = 40;
const ADD_BUFFER: usize = 42;
const REMOVE_BUFFER_BY_INDEX: usize = 43;
// IMFMediaBuffer
const LOCK: usize = 3;
const UNLOCK: usize = 4;
const SET_CURRENT_LENGTH: usize = 6;
// IMFTransform
const GET_OUTPUT_STREAM_INFO: usize = 7;
const GET_ATTRIBUTES: usize = 8;
const GET_INPUT_AVAILABLE_TYPE: usize = 13;
const GET_OUTPUT_AVAILABLE_TYPE: usize = 14;
const SET_INPUT_TYPE: usize = 15;
const SET_OUTPUT_TYPE: usize = 16;
const PROCESS_MESSAGE: usize = 23;
const PROCESS_INPUT: usize = 24;
const PROCESS_OUTPUT: usize = 25;

#[repr(C)]
#[derive(Default)]
struct OutputStreamInfo {
    flags: u32,
    size: u32,
    alignment: u32,
}

#[repr(C)]
struct OutputDataBuffer {
    stream_id: u32,
    sample: *mut c_void,
    status: u32,
    events: *mut c_void,
}

type MFStartupFn = unsafe extern "system" fn(u32, u32) -> i32;
type MFCreateFn = unsafe extern "system" fn(*mut *mut c_void) -> i32;
type MFCreateMemoryBufferFn = unsafe extern "system" fn(u32, *mut *mut c_void) -> i32;

windows_api! {
    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryExW(name: *const u16, file: isize, flags: u32) -> isize;
    }
}

struct Api {
    create_media_type: MFCreateFn,
    create_sample: MFCreateFn,
    create_memory_buffer: MFCreateMemoryBufferFn,
}

static API: OnceLock<std::result::Result<Api, String>> = OnceLock::new();
/// What a track says when Media Foundation cannot be used.
pub const MISSING: &str = if cfg!(windows) {
    "Windows Media Foundation is not available on this PC (Windows N editions need the Media Feature Pack)"
} else {
    "reelport has no decoder of its own for these on this system yet"
};

/// MPEG-2 layer I at 22.05 kHz, which Windows' MPEG audio decoder does not decode whole.
const LAYER1_22K: &str = "MPEG audio layer I at 22.05 kHz is not played by reelport: Windows' MPEG audio decoder drops its padded frames";

fn api() -> Result<&'static Api> {
    API.get_or_init(|| {
        // SAFETY: loading a system DLL by name from System32 only, and looking up exported functions whose
        // signatures are the documented ones
        unsafe {
            let m = LoadLibraryExW(crate::sys::wide("mfplat.dll").as_ptr(), 0, LOAD_LIBRARY_SEARCH_SYSTEM32);
            if m == 0 {
                return Err(format!("{MISSING}, so AAC sound cannot be played"));
            }
            let get = |name: &[u8]| crate::sys::GetProcAddress(m, name.as_ptr());
            let (s, t, sa, b) = (get(b"MFStartup\0"), get(b"MFCreateMediaType\0"), get(b"MFCreateSample\0"), get(b"MFCreateMemoryBuffer\0"));
            if s.is_null() || t.is_null() || sa.is_null() || b.is_null() {
                return Err(format!("{MISSING} (mfplat.dll lacks its functions)"));
            }
            let startup: MFStartupFn = std::mem::transmute(s);
            let hr = startup(MF_VERSION, MFSTARTUP_LITE);
            if hr < 0 {
                return Err(format!("{MISSING} (MFStartup failed: 0x{:08x})", hr as u32));
            }
            Ok(Api { create_media_type: std::mem::transmute::<*mut c_void, MFCreateFn>(t), create_sample: std::mem::transmute::<*mut c_void, MFCreateFn>(sa), create_memory_buffer: std::mem::transmute::<*mut c_void, MFCreateMemoryBufferFn>(b) })
        }
    })
    .as_ref()
    .map_err(|e| e.clone())
}

fn check(hr: i32, what: &str) -> Result<()> {
    if hr < 0 {
        Err(format!("Media Foundation: {what} failed (0x{:08x})", hr as u32))
    } else {
        Ok(())
    }
}

/// Typed calls on an IMFAttributes-derived object.
struct Attrs<'a>(&'a Com);

impl Attrs<'_> {
    fn u32(&self, key: &GUID) -> Option<u32> {
        let mut v = 0u32;
        // SAFETY: IMFAttributes::GetUINT32(REFGUID, UINT32*)
        let hr = unsafe { self.0.method::<unsafe extern "system" fn(*mut c_void, *const GUID, *mut u32) -> i32>(GET_UINT32)(self.0 .0, key, &mut v) };
        (hr >= 0).then_some(v)
    }
    fn guid(&self, key: &GUID) -> Option<GUID> {
        let mut v = GUID::default();
        // SAFETY: IMFAttributes::GetGUID(REFGUID, GUID*)
        let hr = unsafe { self.0.method::<unsafe extern "system" fn(*mut c_void, *const GUID, *mut GUID) -> i32>(GET_GUID)(self.0 .0, key, &mut v) };
        (hr >= 0).then_some(v)
    }
    fn set_u32(&self, key: &GUID, v: u32) -> Result<()> {
        // SAFETY: IMFAttributes::SetUINT32(REFGUID, UINT32)
        check(unsafe { self.0.method::<unsafe extern "system" fn(*mut c_void, *const GUID, u32) -> i32>(SET_UINT32)(self.0 .0, key, v) }, "SetUINT32")
    }
    fn set_guid(&self, key: &GUID, v: &GUID) -> Result<()> {
        // SAFETY: IMFAttributes::SetGUID(REFGUID, REFGUID)
        check(unsafe { self.0.method::<unsafe extern "system" fn(*mut c_void, *const GUID, *const GUID) -> i32>(SET_GUID)(self.0 .0, key, v) }, "SetGUID")
    }
    fn set_blob(&self, key: &GUID, v: &[u8]) -> Result<()> {
        // SAFETY: IMFAttributes::SetBlob(REFGUID, const UINT8*, UINT32)
        check(unsafe { self.0.method::<unsafe extern "system" fn(*mut c_void, *const GUID, *const u8, u32) -> i32>(SET_BLOB)(self.0 .0, key, v.as_ptr(), v.len() as u32) }, "SetBlob")
    }
}

pub use super::own::Input;

/// One decoder set up for one input format, giving floats.
pub struct Decoder {
    mft: Com,
    pub rate: u32,
    pub channels: u32,
    pub mask: u32,
    /// Bits per sample of integer output (ALAC: 16, 24 or 32 in that many bits); 0: 32-bit floats.
    pub out_bits: u32,
    /// ALAC with 3 channels or more: for each WAVE channel, the decoder's channel that holds it.
    order: Option<&'static [usize]>,
    out_size: u32,
    provides: bool,
    out_sample: Com,
    started: bool,
    time: i64,
    input: Input,
}

// SAFETY: the decoders run in the multithreaded apartment (each thread that uses one joins it first) and one
// Decoder is used by one thread at a time (it is moved, never shared).
unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new(input: Input) -> Result<Decoder> {
        let api = api()?;
        if let Input::Mpa { layer: 1, rate: 22050, .. } = input {
            // measured: the decoder gives nothing for the padded frames (two in three at 22.05 kHz) and plays the
            // rest; layer I at its other rates, and layer II at 22.05 kHz, decode whole
            return Err(LAYER1_22K.into());
        }
        // SAFETY: joining the multithreaded apartment (a thread already in one is left as it is)
        unsafe { CoInitializeEx(null_mut(), COINIT_MULTITHREADED) };
        let (clsid, name) = match &input {
            Input::Aac { .. } => (&CLSID_CMSAACDECMFT, "AAC"),
            Input::Mp3 { .. } => (&CLSID_CMP3DECMEDIAOBJECT, "MP3"),
            Input::Mpa { .. } => (&CLSID_MSMPEGAUDDECMFT, "MPEG audio"),
            Input::Alac { .. } => (&CLSID_CMSALACDECMFT, "ALAC"),
        };
        let mut mft = Com::null();
        // SAFETY: CoCreateInstance with the decoder's class and IMFTransform's interface identifier
        let hr = unsafe { CoCreateInstance(clsid, null_mut(), CLSCTX_ALL, &IID_IMFTRANSFORM, &mut mft.0) };
        if hr < 0 || mft.is_null() {
            return Err(format!("{MISSING}: Windows' {name} decoder could not be created (0x{:08x})", hr as u32));
        }
        let it = new_type(api)?;
        let a = Attrs(&it);
        a.set_guid(&MF_MT_MAJOR_TYPE, &MF_MEDIA_TYPE_AUDIO)?;
        match &input {
            Input::Aac { config, rate, channels } => {
                a.set_guid(&MF_MT_SUBTYPE, &MF_AUDIO_FORMAT_AAC)?;
                a.set_u32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, *rate)?;
                a.set_u32(&MF_MT_AUDIO_NUM_CHANNELS, *channels)?;
                a.set_u32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
                a.set_u32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0xFE)?;
                // the part of HEAACWAVEINFO after its WAVEFORMATEX (payload type, profile level, struct type,
                // reserved), then the AudioSpecificConfig
                let mut user = vec![0u8, 0, 0xFE, 0, 0, 0, 0, 0, 0, 0, 0, 0];
                user.extend(super::aac::parse_config(config)?.for_decoder(config));
                a.set_blob(&MF_MT_USER_DATA, &user)?;
            }
            Input::Mp3 { rate, channels } => {
                a.set_guid(&MF_MT_SUBTYPE, &MF_AUDIO_FORMAT_MP3)?;
                a.set_u32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, *rate)?;
                a.set_u32(&MF_MT_AUDIO_NUM_CHANNELS, *channels)?;
            }
            Input::Mpa { rate, channels, .. } => {
                // rate and channels are optional for this decoder; given, they must be MPEG's (its page)
                a.set_guid(&MF_MT_SUBTYPE, &MF_AUDIO_FORMAT_MPEG)?;
                // (left out, the decoder still drops padded layer I frames at 22.05 kHz: measured)
                a.set_u32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, *rate)?;
                a.set_u32(&MF_MT_AUDIO_NUM_CHANNELS, *channels)?;
                // dual channel streams as two channels, not the left one twice (the decoder's default)
                let mut t = Com::null();
                // SAFETY: IMFTransform::GetAttributes(IMFAttributes**)
                if unsafe { mft.method::<unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32>(GET_ATTRIBUTES)(mft.0, &mut t.0) } >= 0 && !t.is_null() {
                    Attrs(&t).set_u32(&CODECAPI_AVDECAUDIODUALMONOREPROMODE, DUAL_MONO_STEREO)?;
                }
            }
            Input::Alac { cookie, rate, channels, bits, .. } => {
                a.set_guid(&MF_MT_SUBTYPE, &MF_AUDIO_FORMAT_ALAC)?;
                a.set_u32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, *rate)?;
                a.set_u32(&MF_MT_AUDIO_NUM_CHANNELS, *channels)?;
                a.set_u32(&MF_MT_AUDIO_BITS_PER_SAMPLE, *bits)?;
                // the cookie itself (measured: the decoder also takes it after 'frma' and 'alac' boxes, and
                // refuses it after the 'alac' full box's version and flags alone)
                a.set_blob(&MF_MT_USER_DATA, cookie)?;
            }
        }
        // SAFETY: IMFTransform::SetInputType(DWORD stream, IMFMediaType*, DWORD flags)
        let hr = unsafe { mft.method::<unsafe extern "system" fn(*mut c_void, u32, *mut c_void, u32) -> i32>(SET_INPUT_TYPE)(mft.0, 0, it.0, 0) };
        if hr < 0 {
            return Err(format!("Windows' {name} decoder does not take this stream ({}; 0x{:08x})", describe(&input), hr as u32));
        }
        let mut d = Decoder { mft, rate: 0, channels: 0, mask: 0, out_bits: 0, order: None, out_size: 0, provides: false, out_sample: Com::null(), started: false, time: 0, input };
        d.pick_output(api)?;
        Ok(d)
    }

    /// Chooses the float output with the most channels (the decoder's own layout, not a fold-down); for ALAC the
    /// integer output with the most channels, then the most bits.
    fn pick_output(&mut self, api: &Api) -> Result<()> {
        let pcm = matches!(self.input, Input::Alac { .. });
        let mut best: Option<(Com, u32, u32, u32, u32)> = None;
        for i in 0..64 {
            let mut t = Com::null();
            // SAFETY: IMFTransform::GetOutputAvailableType(DWORD stream, DWORD index, IMFMediaType**)
            let hr = unsafe { self.mft.method::<unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> i32>(GET_OUTPUT_AVAILABLE_TYPE)(self.mft.0, 0, i, &mut t.0) };
            if hr < 0 || t.is_null() {
                break;
            }
            let a = Attrs(&t);
            let bits = a.u32(&MF_MT_AUDIO_BITS_PER_SAMPLE);
            let ch = a.u32(&MF_MT_AUDIO_NUM_CHANNELS).unwrap_or(0);
            let rate = a.u32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).unwrap_or(0);
            let mask = a.u32(&MF_MT_AUDIO_CHANNEL_MASK).unwrap_or(0);
            let bits = if pcm {
                // whole octets, packed (block alignment = channels x octets)
                let (bits, align) = (bits.unwrap_or(0), a.u32(&MF_MT_AUDIO_BLOCK_ALIGNMENT).unwrap_or(0));
                if a.guid(&MF_MT_SUBTYPE) != Some(MF_AUDIO_FORMAT_PCM) || !matches!(bits, 16 | 24 | 32) || (align != 0 && align != ch * bits / 8) {
                    continue;
                }
                bits
            } else {
                if a.guid(&MF_MT_SUBTYPE) != Some(MF_AUDIO_FORMAT_FLOAT) || bits.is_some_and(|b| b != 32) {
                    continue;
                }
                0
            };
            // the MPEG audio decoder offers stereo for every stream, and mono too for a mono one (its page): a mono
            // stream stays mono
            let rank = |c: u32| match self.input {
                Input::Mpa { channels, .. } => (c == channels, c),
                _ => (true, c),
            };
            if ch > 0 && rate > 0 && best.as_ref().is_none_or(|b| (rank(ch), bits) > (rank(b.1), b.4)) {
                best = Some((t, ch, rate, mask, bits));
            }
        }
        let Some((t, ch, rate, mask, bits)) = best else {
            return Err(format!("Windows' decoder offers no {} output for this stream ({})", if pcm { "PCM" } else { "float" }, describe(&self.input)));
        };
        // SAFETY: IMFTransform::SetOutputType(DWORD stream, IMFMediaType*, DWORD flags)
        check(unsafe { self.mft.method::<unsafe extern "system" fn(*mut c_void, u32, *mut c_void, u32) -> i32>(SET_OUTPUT_TYPE)(self.mft.0, 0, t.0, 0) }, "SetOutputType")?;
        self.channels = ch;
        self.rate = rate;
        self.out_bits = bits;
        self.mask = if mask != 0 && mask.count_ones() == ch { mask } else { super::flac::default_mask(ch) };
        self.order = None;
        if pcm {
            // ALAC's channel order put into WAVE order (the decoder's mask is not used: see alac::wave_order)
            let (order, mask) = super::alac::wave_order(ch);
            self.order = (ch >= 3).then_some(order);
            self.mask = mask;
        }
        let mut info = OutputStreamInfo::default();
        // SAFETY: IMFTransform::GetOutputStreamInfo(DWORD stream, MFT_OUTPUT_STREAM_INFO*)
        check(unsafe { self.mft.method::<unsafe extern "system" fn(*mut c_void, u32, *mut OutputStreamInfo) -> i32>(GET_OUTPUT_STREAM_INFO)(self.mft.0, 0, &mut info) }, "GetOutputStreamInfo")?;
        self.provides = info.flags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES != 0;
        // room for the largest frame: 2048 samples (HE-AAC) x 8 channels of floats, an ALAC packet, or what the
        // decoder asks
        let packet = match self.input {
            Input::Alac { frame, .. } => frame * ch * bits.div_ceil(8),
            _ => 0,
        };
        self.out_size = info.size.max(2048 * 8 * 4).max(packet);
        self.out_sample = if self.provides { Com::null() } else { new_sample(api, self.out_size)? };
        Ok(())
    }

    fn message(&self, msg: u32) -> i32 {
        // SAFETY: IMFTransform::ProcessMessage(MFT_MESSAGE_TYPE, ULONG_PTR)
        unsafe { self.mft.method::<unsafe extern "system" fn(*mut c_void, u32, usize) -> i32>(PROCESS_MESSAGE)(self.mft.0, msg, 0) }
    }

    /// Decodes one compressed frame, appending interleaved samples (floats, or for integer output 32-bit
    /// left-justified integers); returns the frames per channel added.
    pub fn decode(&mut self, data: &[u8], out: &mut super::Out) -> Result<usize> {
        let api = api()?;
        if data.is_empty() {
            return Ok(0);
        }
        if !self.started {
            self.message(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING);
            self.message(MFT_MESSAGE_NOTIFY_START_OF_STREAM);
            self.started = true;
        }
        let s = new_sample(api, data.len() as u32)?;
        fill_sample(&s, data)?;
        // a time and a duration on every input sample (some MFTs need both); nominal, the output is counted
        let dur: i64 = match &self.input {
            Input::Aac { rate, .. } => 1024 * 10_000_000 / (*rate).max(1) as i64,
            Input::Mp3 { rate, .. } => 1152 * 10_000_000 / (*rate).max(1) as i64,
            Input::Mpa { layer, rate, .. } => (if *layer == 1 { 384 } else { 1152 }) * 10_000_000 / (*rate).max(1) as i64,
            Input::Alac { frame, rate, .. } => *frame as i64 * 10_000_000 / (*rate).max(1) as i64,
        };
        // SAFETY: IMFSample::SetSampleTime(LONGLONG) and SetSampleDuration(LONGLONG)
        unsafe {
            s.method::<unsafe extern "system" fn(*mut c_void, i64) -> i32>(SET_SAMPLE_TIME)(s.0, self.time);
            s.method::<unsafe extern "system" fn(*mut c_void, i64) -> i32>(SET_SAMPLE_DURATION)(s.0, dur);
        }
        self.time += dur;
        let before = self.len(out);
        for _ in 0..4 {
            // SAFETY: IMFTransform::ProcessInput(DWORD stream, IMFSample*, DWORD flags)
            let hr = unsafe { self.mft.method::<unsafe extern "system" fn(*mut c_void, u32, *mut c_void, u32) -> i32>(PROCESS_INPUT)(self.mft.0, 0, s.0, 0) };
            if hr == MF_E_NOTACCEPTING {
                // output to take first
                self.pull(api, out)?;
                continue;
            }
            if hr < 0 {
                // a frame the decoder refuses (damage): dropped, the stream goes on
                break;
            }
            break;
        }
        self.pull(api, out)?;
        Ok((self.len(out) - before) / self.channels.max(1) as usize)
    }

    /// The samples in `out` of the kind this decoder gives.
    fn len(&self, out: &super::Out) -> usize {
        if self.out_bits == 0 {
            out.float.len()
        } else {
            out.int.len()
        }
    }

    /// Takes every output the decoder has ready.
    fn pull(&mut self, api: &Api, out: &mut super::Out) -> Result<()> {
        for _ in 0..64 {
            let mut db = OutputDataBuffer { stream_id: 0, sample: if self.provides { null_mut() } else { self.out_sample.0 }, status: 0, events: null_mut() };
            let mut status = 0u32;
            if !self.provides {
                // SAFETY: IMFSample::GetBufferByIndex then IMFMediaBuffer::SetCurrentLength(0): the buffer is reused
                unsafe {
                    let mut b = Com::null();
                    if self.out_sample.method::<unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32>(GET_BUFFER_BY_INDEX)(self.out_sample.0, 0, &mut b.0) >= 0 && !b.is_null() {
                        b.method::<unsafe extern "system" fn(*mut c_void, u32) -> i32>(SET_CURRENT_LENGTH)(b.0, 0);
                    }
                }
            }
            // SAFETY: IMFTransform::ProcessOutput(DWORD flags, DWORD count, MFT_OUTPUT_DATA_BUFFER*, DWORD* status)
            let hr = unsafe { self.mft.method::<unsafe extern "system" fn(*mut c_void, u32, u32, *mut OutputDataBuffer, *mut u32) -> i32>(PROCESS_OUTPUT)(self.mft.0, 0, 1, &mut db, &mut status) };
            if !db.events.is_null() {
                drop(Com(db.events));
            }
            if hr == MF_E_TRANSFORM_NEED_MORE_INPUT {
                return Ok(());
            }
            if hr == MF_E_TRANSFORM_STREAM_CHANGE {
                self.pick_output(api)?;
                continue;
            }
            check(hr, "ProcessOutput")?;
            let sample = if self.provides { Com(db.sample) } else { self.out_sample.share() };
            if sample.is_null() {
                continue;
            }
            let at = self.len(out);
            read_sample(&sample, self.out_bits, out, !self.provides)?;
            if let Some(order) = self.order.filter(|o| o.len() == self.channels as usize) {
                let mut f = [0i32; 8];
                for s in out.int[at..].chunks_exact_mut(order.len()) {
                    f[..s.len()].copy_from_slice(s);
                    for (d, &k) in s.iter_mut().zip(order) {
                        *d = f[k];
                    }
                }
            }
        }
        Ok(())
    }

    /// What the decoder still holds at the end of the stream.
    pub fn drain(&mut self, out: &mut super::Out) -> Result<usize> {
        let api = api()?;
        if !self.started {
            return Ok(0);
        }
        let before = self.len(out);
        self.message(MFT_MESSAGE_COMMAND_DRAIN);
        self.pull(api, out)?;
        Ok((self.len(out) - before) / self.channels.max(1) as usize)
    }
}

// The encoder side, for making test streams only (layer I has no encoder in FFmpeg): Windows' MPEG-2 audio encoder
// MFT (learn.microsoft.com "MPEG-2 Audio Encoder": MPEG-1 and MPEG-2 LSF, layers 1 and 2, mono and stereo), the
// class registered as "Microsoft MPEG-2 Audio Encoder MFT" (msmpeg2enc.dll).
const CLSID_CMPEG2AUDIOENCODERMFT: GUID = GUID(0x46a4dd5c, 0x73f8, 0x4304, [0x94, 0xdf, 0x30, 0x8f, 0x76, 0x09, 0x74, 0xf4]);
const IID_ICODECAPI: GUID = GUID(0x901db4c7, 0x31ce, 0x41a2, [0x85, 0xdc, 0x8f, 0xa0, 0xbf, 0x41, 0xb8, 0xda]);
// codecapi.h's property keys; checked by encode_mpa itself: the encoder must say it supports each, its layer must
// read back as the documented default (2) before it is changed, and every frame written must carry the layer,
// bit rate and mode asked (mpa_header), else encode_mpa fails
const CODECAPI_AVENCMPALAYER: GUID = GUID(0x9d377230, 0xf91b, 0x453d, [0x9c, 0xe0, 0x78, 0x44, 0x54, 0x14, 0xc2, 0x2d]);
const CODECAPI_AVENCCOMMONMEANBITRATE: GUID = GUID(0xf7222374, 0x2144, 0x4815, [0xb5, 0x50, 0xa3, 0x7f, 0x8e, 0x12, 0xee, 0x52]);
const CODECAPI_AVENCMPACODINGMODE: GUID = GUID(0xb16ade03, 0x4b93, 0x43d7, [0xa5, 0x50, 0x90, 0xb4, 0xfe, 0x22, 0x45, 0x37]);
const MF_MT_AUDIO_AVG_BYTES_PER_SECOND: GUID = GUID(0x1aab75c8, 0xcfef, 0x451c, [0xab, 0x95, 0xac, 0x03, 0x4b, 0x8e, 0x17, 0x31]);
// ICodecAPI slots (after IUnknown's 3): IsSupported, IsModifiable, GetParameterRange, GetParameterValues,
// GetDefaultValue, GetValue, SetValue
const CODECAPI_IS_SUPPORTED: usize = 3;
const CODECAPI_GET_VALUE: usize = 8;
const CODECAPI_SET_VALUE: usize = 9;
const VT_UI4: u16 = 19;

#[repr(C)]
#[derive(Default)]
struct Variant {
    vt: u16,
    reserved: [u16; 3],
    value: u64,
    rest: u64,
}

/// MPEG audio frames made by Windows' MPEG-2 audio encoder from interleaved floats (test streams: layer I has no
/// encoder in FFmpeg). `layer` 1 or 2, `kbps` one of the layer's bit rates, `mode` the eAVEncMPACodingMode value
/// for 2 channels (None: the encoder's default, stereo). The frames are checked: each must parse with the layer,
/// rate, channels and bit rate asked.
pub fn encode_mpa(pcm: &[f32], rate: u32, channels: u32, layer: u8, kbps: u32, mode: Option<u32>) -> Result<Vec<u8>> {
    let api = api()?;
    // SAFETY: COM calls on the encoder MFT and its ICodecAPI through their documented vtable slots, with
    // arguments of the documented types; every object made here is released by Com's Drop
    unsafe {
        CoInitializeEx(null_mut(), COINIT_MULTITHREADED);
        let mut mft = Com::null();
        check(CoCreateInstance(&CLSID_CMPEG2AUDIOENCODERMFT, null_mut(), CLSCTX_ALL, &IID_IMFTRANSFORM, &mut mft.0), "creating the MPEG-2 audio encoder")?;
        // output first (its page): the offered type with this rate and channel count
        let mut chosen = None;
        for i in 0..256 {
            let mut t = Com::null();
            if mft.method::<unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> i32>(GET_OUTPUT_AVAILABLE_TYPE)(mft.0, 0, i, &mut t.0) < 0 || t.is_null() {
                break;
            }
            let a = Attrs(&t);
            if a.u32(&MF_MT_AUDIO_SAMPLES_PER_SECOND) == Some(rate) && a.u32(&MF_MT_AUDIO_NUM_CHANNELS) == Some(channels) {
                chosen = Some(t);
                break;
            }
        }
        let out_type = chosen.ok_or_else(|| format!("the MPEG-2 audio encoder offers no output at {rate} Hz, {channels} channels"))?;
        if layer == 2 {
            Attrs(&out_type).set_u32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, kbps * 1000 / 8)?;
        }
        check(mft.method::<unsafe extern "system" fn(*mut c_void, u32, *mut c_void, u32) -> i32>(SET_OUTPUT_TYPE)(mft.0, 0, out_type.0, 0), "the encoder's SetOutputType")?;
        let mut input = None;
        for i in 0..16 {
            let mut t = Com::null();
            if mft.method::<unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> i32>(GET_INPUT_AVAILABLE_TYPE)(mft.0, 0, i, &mut t.0) < 0 || t.is_null() {
                break;
            }
            if Attrs(&t).guid(&MF_MT_SUBTYPE) == Some(MF_AUDIO_FORMAT_FLOAT) {
                input = Some(t);
                break;
            }
        }
        let in_type = input.ok_or("the MPEG-2 audio encoder offers no float input")?;
        check(mft.method::<unsafe extern "system" fn(*mut c_void, u32, *mut c_void, u32) -> i32>(SET_INPUT_TYPE)(mft.0, 0, in_type.0, 0), "the encoder's SetInputType")?;
        let api_c = mft.query(&IID_ICODECAPI).map_err(|hr| format!("the encoder has no ICodecAPI (0x{:08x})", hr as u32))?;
        for (key, name) in [(&CODECAPI_AVENCMPALAYER, "AVEncMPALayer"), (&CODECAPI_AVENCCOMMONMEANBITRATE, "AVEncCommonMeanBitRate"), (&CODECAPI_AVENCMPACODINGMODE, "AVEncMPACodingMode")] {
            if api_c.method::<unsafe extern "system" fn(*mut c_void, *const GUID) -> i32>(CODECAPI_IS_SUPPORTED)(api_c.0, key) != 0 {
                return Err(format!("the encoder does not support {name}: the property key is wrong"));
            }
        }
        let mut v = Variant::default();
        check(api_c.method::<unsafe extern "system" fn(*mut c_void, *const GUID, *mut Variant) -> i32>(CODECAPI_GET_VALUE)(api_c.0, &CODECAPI_AVENCMPALAYER, &mut v), "GetValue(AVEncMPALayer)")?;
        if v.vt != VT_UI4 || v.value as u32 != 2 {
            return Err(format!("AVEncMPALayer reads {} (type {}), not the documented default 2", v.value as u32, v.vt));
        }
        let set = |key: &GUID, value: u32, name: &str| -> Result<()> {
            let mut v = Variant { vt: VT_UI4, value: value as u64, ..Default::default() };
            check(api_c.method::<unsafe extern "system" fn(*mut c_void, *const GUID, *mut Variant) -> i32>(CODECAPI_SET_VALUE)(api_c.0, key, &mut v), name)
        };
        if layer == 1 {
            set(&CODECAPI_AVENCMPALAYER, 1, "SetValue(AVEncMPALayer)")?;
            set(&CODECAPI_AVENCCOMMONMEANBITRATE, kbps * 1000, "SetValue(AVEncCommonMeanBitRate)")?;
        }
        if let Some(m) = mode {
            set(&CODECAPI_AVENCMPACODINGMODE, m, "SetValue(AVEncMPACodingMode)")?;
        }
        let mut info = OutputStreamInfo::default();
        check(mft.method::<unsafe extern "system" fn(*mut c_void, u32, *mut OutputStreamInfo) -> i32>(GET_OUTPUT_STREAM_INFO)(mft.0, 0, &mut info), "GetOutputStreamInfo")?;
        let provides = info.flags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES != 0;
        let out_size = info.size.max(8192);
        let mft_ref = &mft;
        let mut frames = Vec::new();
        let pull = |frames: &mut Vec<u8>| -> Result<()> {
            for _ in 0..1024 {
                let s = if provides { Com::null() } else { new_sample(api, out_size)? };
                let mut db = OutputDataBuffer { stream_id: 0, sample: s.0, status: 0, events: null_mut() };
                let mut status = 0u32;
                let hr = mft_ref.method::<unsafe extern "system" fn(*mut c_void, u32, u32, *mut OutputDataBuffer, *mut u32) -> i32>(PROCESS_OUTPUT)(mft_ref.0, 0, 1, &mut db, &mut status);
                if !db.events.is_null() {
                    drop(Com(db.events));
                }
                if hr == MF_E_TRANSFORM_NEED_MORE_INPUT {
                    return Ok(());
                }
                check(hr, "the encoder's ProcessOutput")?;
                let got = if provides { Com(db.sample) } else { s };
                let mut count = 0u32;
                check(got.method::<unsafe extern "system" fn(*mut c_void, *mut u32) -> i32>(GET_BUFFER_COUNT)(got.0, &mut count), "GetBufferCount")?;
                for i in 0..count {
                    let mut b = Com::null();
                    check(got.method::<unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32>(GET_BUFFER_BY_INDEX)(got.0, i, &mut b.0), "GetBufferByIndex")?;
                    let (mut p, mut max, mut cur) = (null_mut::<u8>(), 0u32, 0u32);
                    check(b.method::<unsafe extern "system" fn(*mut c_void, *mut *mut u8, *mut u32, *mut u32) -> i32>(LOCK)(b.0, &mut p, &mut max, &mut cur), "Lock")?;
                    if !p.is_null() {
                        frames.extend_from_slice(std::slice::from_raw_parts(p, cur.min(max) as usize));
                    }
                    b.method::<unsafe extern "system" fn(*mut c_void) -> i32>(UNLOCK)(b.0);
                }
            }
            Ok(())
        };
        mft.method::<unsafe extern "system" fn(*mut c_void, u32, usize) -> i32>(PROCESS_MESSAGE)(mft.0, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
        mft.method::<unsafe extern "system" fn(*mut c_void, u32, usize) -> i32>(PROCESS_MESSAGE)(mft.0, MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        let chunk = 1152 * channels as usize;
        let mut time = 0i64;
        for c in pcm.chunks(chunk) {
            let n = c.len() - c.len() % channels as usize;
            let bytes = std::slice::from_raw_parts(c.as_ptr() as *const u8, n * 4);
            let s = new_sample(api, bytes.len() as u32)?;
            fill_sample(&s, bytes)?;
            let dur = (n / channels as usize) as i64 * 10_000_000 / rate as i64;
            s.method::<unsafe extern "system" fn(*mut c_void, i64) -> i32>(SET_SAMPLE_TIME)(s.0, time);
            s.method::<unsafe extern "system" fn(*mut c_void, i64) -> i32>(SET_SAMPLE_DURATION)(s.0, dur);
            time += dur;
            loop {
                let hr = mft.method::<unsafe extern "system" fn(*mut c_void, u32, *mut c_void, u32) -> i32>(PROCESS_INPUT)(mft.0, 0, s.0, 0);
                if hr == MF_E_NOTACCEPTING {
                    pull(&mut frames)?;
                    continue;
                }
                check(hr, "the encoder's ProcessInput")?;
                break;
            }
            pull(&mut frames)?;
        }
        mft.method::<unsafe extern "system" fn(*mut c_void, u32, usize) -> i32>(PROCESS_MESSAGE)(mft.0, MFT_MESSAGE_COMMAND_DRAIN, 0);
        pull(&mut frames)?;
        // every frame as asked
        let mut at = 0;
        let mut count = 0;
        while at + 4 <= frames.len() {
            let h = super::mpa::mpa_header(&frames[at..]).ok_or_else(|| format!("the encoder wrote no frame header at octet {at}"))?;
            let m = frames[at + 3] >> 6;
            if h.layer != layer || h.rate != rate || h.channels != channels || h.bitrate != kbps || mode.is_some_and(|w| mode_bits(w) != Some(m)) {
                return Err(format!("the encoder wrote layer {} at {} Hz, {} channels, {} kbit/s, mode {m} for layer {layer} at {rate} Hz, {channels} channels, {kbps} kbit/s, mode {mode:?}", h.layer, h.rate, h.channels, h.bitrate));
            }
            at += h.size;
            count += 1;
        }
        if count == 0 || at != frames.len() {
            return Err(format!("the encoder's output is not whole frames ({count} frames, {at} of {} octets)", frames.len()));
        }
        Ok(frames)
    }
}

/// The header's mode bits for an eAVEncMPACodingMode value (its page: mono, stereo, dual channel, joint stereo).
fn mode_bits(mode: u32) -> Option<u8> {
    match mode {
        0 => Some(3),
        1 => Some(0),
        2 => Some(2),
        3 => Some(1),
        _ => None,
    }
}

fn describe(i: &Input) -> String {
    match i {
        Input::Aac { config, rate, channels } => format!("AAC, {rate} Hz, {channels} channels, config {}", config.iter().map(|b| format!("{b:02x}")).collect::<String>()),
        Input::Mp3 { rate, channels } => format!("MP3, {rate} Hz, {channels} channels"),
        Input::Mpa { layer, rate, channels } => format!("MPEG audio layer {}, {rate} Hz, {channels} channels", if *layer == 1 { "I" } else { "II" }),
        Input::Alac { frame, rate, channels, bits, .. } => format!("ALAC, {rate} Hz, {channels} channels, {bits} bits, {frame} samples a packet"),
    }
}

fn new_type(api: &Api) -> Result<Com> {
    let mut t = Com::null();
    // SAFETY: MFCreateMediaType(IMFMediaType**)
    check(unsafe { (api.create_media_type)(&mut t.0) }, "MFCreateMediaType")?;
    Ok(t)
}

fn new_sample(api: &Api, size: u32) -> Result<Com> {
    let mut s = Com::null();
    let mut b = Com::null();
    // SAFETY: MFCreateSample(IMFSample**), MFCreateMemoryBuffer(DWORD, IMFMediaBuffer**), IMFSample::AddBuffer
    unsafe {
        check((api.create_sample)(&mut s.0), "MFCreateSample")?;
        check((api.create_memory_buffer)(size.max(1), &mut b.0), "MFCreateMemoryBuffer")?;
        check(s.method::<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>(ADD_BUFFER)(s.0, b.0), "AddBuffer")?;
    }
    Ok(s)
}

fn fill_sample(s: &Com, data: &[u8]) -> Result<()> {
    // SAFETY: the sample's one buffer, locked for writing at most its maximum length
    unsafe {
        let mut b = Com::null();
        check(s.method::<unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32>(GET_BUFFER_BY_INDEX)(s.0, 0, &mut b.0), "GetBufferByIndex")?;
        let (mut p, mut max, mut cur) = (null_mut::<u8>(), 0u32, 0u32);
        check(b.method::<unsafe extern "system" fn(*mut c_void, *mut *mut u8, *mut u32, *mut u32) -> i32>(LOCK)(b.0, &mut p, &mut max, &mut cur), "Lock")?;
        let n = data.len().min(max as usize);
        std::ptr::copy_nonoverlapping(data.as_ptr(), p, n);
        b.method::<unsafe extern "system" fn(*mut c_void) -> i32>(UNLOCK)(b.0);
        check(b.method::<unsafe extern "system" fn(*mut c_void, u32) -> i32>(SET_CURRENT_LENGTH)(b.0, n as u32), "SetCurrentLength")?;
    }
    Ok(())
}

/// Appends a sample's data, every buffer of it in order: floats (`bits` 0), or little-endian integers of `bits`
/// bits made 32-bit left-justified. The ALAC decoder adds a buffer of its own to the sample it is handed instead
/// of filling the one there (measured: 2 buffers, the first empty); `trim` (a reused sample) takes the added
/// buffers off again, keeping the first.
fn read_sample(s: &Com, bits: u32, out: &mut super::Out, trim: bool) -> Result<()> {
    let mut count = 0u32;
    // SAFETY: IMFSample::GetBufferCount(DWORD*)
    check(unsafe { s.method::<unsafe extern "system" fn(*mut c_void, *mut u32) -> i32>(GET_BUFFER_COUNT)(s.0, &mut count) }, "GetBufferCount")?;
    let mut bytes = Vec::new();
    for i in 0..count.min(64) {
        // SAFETY: buffer i of the sample, locked for reading its current length (as the output type says)
        unsafe {
            let mut b = Com::null();
            check(s.method::<unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32>(GET_BUFFER_BY_INDEX)(s.0, i, &mut b.0), "GetBufferByIndex")?;
            let (mut p, mut max, mut cur) = (null_mut::<u8>(), 0u32, 0u32);
            check(b.method::<unsafe extern "system" fn(*mut c_void, *mut *mut u8, *mut u32, *mut u32) -> i32>(LOCK)(b.0, &mut p, &mut max, &mut cur), "Lock")?;
            let len = cur.min(max) as usize;
            if !p.is_null() && len > 0 {
                if bits == 0 && count == 1 {
                    let n = len / 4;
                    let at = out.float.len();
                    out.float.resize(at + n, 0.0);
                    std::ptr::copy_nonoverlapping(p, out.float[at..].as_mut_ptr() as *mut u8, n * 4);
                } else {
                    bytes.extend_from_slice(std::slice::from_raw_parts(p, len));
                }
            }
            b.method::<unsafe extern "system" fn(*mut c_void) -> i32>(UNLOCK)(b.0);
        }
    }
    match bits {
        0 => out.float.extend(bytes.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c))),
        16 => out.int.extend(bytes.as_chunks::<2>().0.iter().map(|c| (i16::from_le_bytes(*c) as i32) << 16)),
        24 => out.int.extend(bytes.as_chunks::<3>().0.iter().map(|c| i32::from_le_bytes([0, c[0], c[1], c[2]]))),
        _ => out.int.extend(bytes.as_chunks::<4>().0.iter().map(|c| i32::from_le_bytes(*c))),
    }
    if trim {
        for i in (1..count).rev() {
            // SAFETY: IMFSample::RemoveBufferByIndex(DWORD): the sample lets go of the buffer the decoder added
            unsafe { s.method::<unsafe extern "system" fn(*mut c_void, u32) -> i32>(REMOVE_BUFFER_BY_INDEX)(s.0, i) };
        }
    }
    Ok(())
}

/// The attribute keys and subtypes of the decoder's input and output types, for checking the constants above.
#[cfg(test)]
fn offered(clsid: &GUID, set: Option<&Input>) -> Result<(Vec<GUID>, Vec<GUID>, Vec<GUID>)> {
    api()?;
    unsafe { CoInitializeEx(null_mut(), COINIT_MULTITHREADED) };
    let mut mft = Com::null();
    check(unsafe { CoCreateInstance(clsid, null_mut(), CLSCTX_ALL, &IID_IMFTRANSFORM, &mut mft.0) }, "CoCreateInstance")?;
    let keys = |t: &Com| -> Vec<GUID> {
        let mut n = 0u32;
        let mut out = Vec::new();
        unsafe {
            t.method::<unsafe extern "system" fn(*mut c_void, *mut u32) -> i32>(GET_COUNT)(t.0, &mut n);
            for i in 0..n {
                let mut k = GUID::default();
                let mut pv = [0u64; 3];
                if t.method::<unsafe extern "system" fn(*mut c_void, u32, *mut GUID, *mut c_void) -> i32>(GET_ITEM_BY_INDEX)(t.0, i, &mut k, pv.as_mut_ptr() as *mut c_void) >= 0 {
                    out.push(k);
                }
            }
        }
        out
    };
    let (mut in_keys, mut subtypes, mut out_keys) = (Vec::new(), Vec::new(), Vec::new());
    for i in 0..16 {
        let mut t = Com::null();
        let hr = unsafe { mft.method::<unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> i32>(GET_INPUT_AVAILABLE_TYPE)(mft.0, 0, i, &mut t.0) };
        if hr < 0 || t.is_null() {
            break;
        }
        in_keys.extend(keys(&t));
        subtypes.extend(Attrs(&t).guid(&MF_MT_SUBTYPE));
    }
    if let Some(input) = set {
        let d = Decoder::new(input.clone())?;
        for i in 0..16 {
            let mut t = Com::null();
            let hr = unsafe { d.mft.method::<unsafe extern "system" fn(*mut c_void, u32, u32, *mut *mut c_void) -> i32>(GET_OUTPUT_AVAILABLE_TYPE)(d.mft.0, 0, i, &mut t.0) };
            if hr < 0 || t.is_null() {
                break;
            }
            out_keys.extend(keys(&t));
            subtypes.extend(Attrs(&t).guid(&MF_MT_SUBTYPE));
        }
    }
    Ok((in_keys, subtypes, out_keys))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The GUID values written above come from the SDK headers' names; the decoders' own offered types carry
    /// the same keys and subtypes, which is the check that they are right.
    #[test]
    #[cfg_attr(not(windows), ignore = "needs Windows' own AAC decoder")]
    fn the_decoders_offer_the_attributes_used_here() {
        let lc = Input::Aac { config: vec![0x12, 0x10], rate: 44100, channels: 2 };
        let (in_keys, subtypes, out_keys) = offered(&CLSID_CMSAACDECMFT, Some(&lc)).unwrap();
        for k in [MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE] {
            assert!(in_keys.contains(&k), "{k:?} not among the AAC input keys");
        }
        for k in [MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE] {
            assert!(out_keys.contains(&k), "{k:?} not among the AAC output keys");
        }
        assert!(subtypes.contains(&MF_AUDIO_FORMAT_AAC) && subtypes.contains(&MF_AUDIO_FORMAT_FLOAT), "{subtypes:?}");
        let mp3 = Input::Mp3 { rate: 44100, channels: 2 };
        let (_, subtypes, out_keys) = offered(&CLSID_CMP3DECMEDIAOBJECT, Some(&mp3)).unwrap();
        assert!(subtypes.contains(&MF_AUDIO_FORMAT_MP3) && subtypes.contains(&MF_AUDIO_FORMAT_FLOAT), "{subtypes:?}");
        assert!(out_keys.contains(&MF_MT_AUDIO_NUM_CHANNELS));
    }

    /// reelport's ALAC decoder gives what Windows' does, packet by packet, on every ALAC fixture. Two controls: one packet
    /// with an octet changed differs; and a packet Windows' gives nothing for (2460 samples of -32768, then 0) is
    /// decoded by reelport's.
    #[test]
    #[cfg_attr(not(windows), ignore = "needs Windows' own AAC decoder")]
    fn alac_is_what_windows_decoder_gives() {
        let (mut same, mut dropped, mut changed) = (0, 0, 0);
        for (name, len) in [("s64-alac.m4a", 0), ("s64-alac24.m4a", 0), ("s64-alac6.m4a", 0), ("s64-alac-seek.m4a", 0), ("s64-alac-gap.m4a", 1)] {
            let path = format!("{}/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
            let Ok(data) = std::fs::read(&path) else { continue };
            let m = crate::mp4::read(&mut std::io::Cursor::new(&data[..])).unwrap();
            let (t, config) = m.tracks.iter().find_map(|t| t.config.as_ref().filter(|c| &c.0 == b"alac").map(|c| (t, &c.1))).unwrap();
            let c = super::super::alac::parse(&config[4..]).unwrap();
            let input = || Input::Alac { cookie: c.data.clone(), frame: c.frame, rate: c.rate, channels: c.channels, bits: c.bits };
            let (mut own, mut windows) = (super::super::own::Decoder::new(input()).unwrap(), Decoder::new(input()).unwrap());
            for s in &t.samples {
                let packet = &data[s.offset as usize..][..s.size as usize];
                let (mut a, mut b, mut x) = (crate::sound::Out::default(), crate::sound::Out::default(), crate::sound::Out::default());
                let (na, nb) = (own.decode(packet, &mut a).unwrap(), windows.decode(packet, &mut b).unwrap());
                assert!(na > 0, "{name}");
                if nb == 0 {
                    dropped += 1;
                    continue;
                }
                assert!(na == nb && a.int == b.int, "{name}: {na} and {nb} samples");
                same += 1;
                let mut wrong = packet.to_vec();
                let k = wrong.len() / 2;
                wrong[k] ^= 0x10;
                own.decode(&wrong, &mut x).unwrap();
                changed += (x.int != a.int) as u32;
            }
            assert_eq!(dropped, len, "{name}");
        }
        println!("ALAC: {same} packets the same as Windows' decoder's, {dropped} it drops; {changed} of {same} changed packets differ");
        assert!(same >= 9 && changed == same);
    }

    /// What Windows' ALAC decoder takes, by depth, channels and rate (cookies made here in FFmpeg's layout): every
    /// depth ALAC has (16, 20, 24, 32), 1 to 8 channels, 8 to 384 kHz; its PCM output has the channels and at
    /// least the depth, and its type carries the attribute keys used here (block alignment included).
    #[test]
    #[cfg_attr(not(windows), ignore = "needs Windows' own AAC decoder")]
    fn alac_configurations_windows_takes() {
        let (mut taken, mut refused) = (0, Vec::new());
        for bits in [16u32, 20, 24, 32] {
            for channels in 1..=8u32 {
                for rate in [8000u32, 44100, 96000, 192000, 384000] {
                    let mut cookie = vec![0, 0, 0x10, 0, 0, bits as u8, 40, 10, 14, channels as u8, 0, 255];
                    cookie.extend(0x4000u32.to_be_bytes());
                    cookie.extend(0u32.to_be_bytes());
                    cookie.extend(rate.to_be_bytes());
                    match Decoder::new(Input::Alac { cookie, frame: 4096, rate, channels, bits }) {
                        Ok(d) => {
                            taken += 1;
                            assert_eq!((d.channels, d.rate), (channels, rate));
                            assert!(d.out_bits >= bits, "{bits} bits out as {}", d.out_bits);
                            if channels == 2 && rate == 44100 {
                                println!("ALAC {bits} bits: PCM output of {} bits", d.out_bits);
                            }
                        }
                        Err(e) => refused.push(format!("{bits}/{channels}/{rate}: {e}")),
                    }
                }
            }
        }
        println!("ALAC configurations: {taken} taken, refused {refused:?}");
        assert_eq!(taken, 4 * 8 * 5, "{refused:?}");
        let alac = Input::Alac { cookie: vec![0, 0, 0x10, 0, 0, 16, 40, 10, 14, 2, 0, 255, 0, 0, 0x40, 0, 0, 0, 0, 0, 0, 0, 0xac, 0x44], frame: 4096, rate: 44100, channels: 2, bits: 16 };
        let (_, subtypes, out_keys) = offered(&CLSID_CMSALACDECMFT, Some(&alac)).unwrap();
        assert!(subtypes.contains(&MF_AUDIO_FORMAT_ALAC) && subtypes.contains(&MF_AUDIO_FORMAT_PCM), "{subtypes:?}");
        for k in [MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE, MF_MT_AUDIO_BLOCK_ALIGNMENT] {
            assert!(out_keys.contains(&k), "{k:?} not among the ALAC output keys");
        }
    }

    /// Exploration (ignored): the MPEG audio decoder's transform attributes before and after decoding a file
    /// (MPA_FILE: a raw layer I/II stream), printed as key, type and value.
    #[test]
    #[ignore]
    fn mpa_decoder_attributes() {
        let path = std::env::var("MPA_FILE").unwrap();
        let data = std::fs::read(&path).unwrap();
        let h = super::super::mpa::mpa_header(&data).unwrap();
        let mut d = Decoder::new(Input::Mpa { layer: h.layer, rate: h.rate, channels: h.channels }).unwrap();
        let dump = |d: &Decoder, when: &str| unsafe {
            let mut a = Com::null();
            let hr = d.mft.method::<unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32>(GET_ATTRIBUTES)(d.mft.0, &mut a.0);
            println!("{when}: GetAttributes 0x{:08x}", hr as u32);
            if a.is_null() {
                return;
            }
            let mut n = 0u32;
            a.method::<unsafe extern "system" fn(*mut c_void, *mut u32) -> i32>(GET_COUNT)(a.0, &mut n);
            for i in 0..n {
                let mut k = GUID::default();
                let mut pv = [0u64; 3];
                a.method::<unsafe extern "system" fn(*mut c_void, u32, *mut GUID, *mut c_void) -> i32>(GET_ITEM_BY_INDEX)(a.0, i, &mut k, pv.as_mut_ptr() as *mut c_void);
                println!("  {k:?} vt {} value {}", pv[0] & 0xFFFF, pv[1]);
            }
        };
        dump(&d, "before");
        let mut out = super::super::Out::default();
        let mut at = 0;
        while let Some(h) = super::super::mpa::mpa_header(&data[at.min(data.len())..]) {
            if at + h.size > data.len() {
                break;
            }
            d.decode(&data[at..at + h.size], &mut out).unwrap();
            at += h.size;
        }
        dump(&d, "after");
        let ch = d.channels as usize;
        let f = &out.float;
        let same = f.chunks_exact(ch).filter(|s| ch == 2 && s[0] == s[1]).count();
        println!("channels {ch}, frames {}, frames with both channels equal {same}", f.len() / ch.max(1));
    }
}
