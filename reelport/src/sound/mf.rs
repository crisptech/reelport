//! AAC, MP3 and ALAC through Windows Media Foundation: the AAC decoder MFT (CLSID_CMSAACDecMFT), the Windows Media
//! MP3 decoder (CLSID_CMP3DecMediaObject, used through IMFTransform) and the ALAC decoder MFT (CLSID_CMSALACDecMFT),
//! black boxes driven through their documented COM interfaces (learn.microsoft.com: "AAC Decoder", "Windows Media
//! MP3 Decoder", "ALAC Decoder", IMFTransform, IMFMediaType,
//! IMFSample, IMFMediaBuffer). Declared by hand like `sys.rs`: methods by their vtable slots, which follow the
//! order of the methods in the Windows SDK headers (mftransform.h, mfobjects.h).
//!
//! Optional at run time: mfplat.dll is loaded when the first such track is opened. Without it (Windows N
//! editions without the Media Feature Pack) or without the decoder, the track is refused with a message that
//! says so; nothing else depends on it. `pretend_missing` (and REELPORT_TEST_NO_MEDIA_FOUNDATION=1) makes it
//! look missing, for the tests.
//!
//! The AAC and MP3 decoders give 32-bit floats in WAVE channel order with a channel mask; the ALAC decoder gives
//! integer PCM only (its registered output type), which is kept as integers (lossless). One compressed frame goes
//! in at a time; whatever comes out is appended. `drain` gives what the decoder still holds at the end, `flush` drops
//! it (a seek).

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
const IID_IMFTRANSFORM: GUID = GUID(0xbf94c121, 0x5b05, 0x4e6f, [0x80, 0x00, 0xba, 0x59, 0x89, 0x61, 0x41, 0x4d]);

const MF_E_TRANSFORM_NEED_MORE_INPUT: i32 = 0xC00D6D72u32 as i32;
const MF_E_TRANSFORM_STREAM_CHANGE: i32 = 0xC00D6D61u32 as i32;
const MF_E_NOTACCEPTING: i32 = 0xC00D36B5u32 as i32;
const MFT_MESSAGE_COMMAND_FLUSH: u32 = 0;
const MFT_MESSAGE_COMMAND_DRAIN: u32 = 1;
const MFT_MESSAGE_NOTIFY_BEGIN_STREAMING: u32 = 0x1000_0000;
const MFT_MESSAGE_NOTIFY_START_OF_STREAM: u32 = 0x1000_0003;
const MFT_OUTPUT_STREAM_PROVIDES_SAMPLES: u32 = 0x100;
const MP3_ADVANCE: i64 = 528;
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
#[cfg(test)]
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

#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryExW(name: *const u16, file: isize, flags: u32) -> isize;
}

struct Api {
    create_media_type: MFCreateFn,
    create_sample: MFCreateFn,
    create_memory_buffer: MFCreateMemoryBufferFn,
}

static API: OnceLock<std::result::Result<Api, String>> = OnceLock::new();
thread_local! {
    static PRETEND_MISSING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// What a track says when Media Foundation cannot be used.
pub const MISSING: &str = "Windows Media Foundation is not available on this PC (Windows N editions need the Media Feature Pack)";

/// Test-only: makes Media Foundation look missing (as on a Windows N edition) to this thread, or present again.
pub fn pretend_missing(on: bool) {
    PRETEND_MISSING.with(|p| p.set(on));
}

fn missing() -> bool {
    PRETEND_MISSING.with(|p| p.get()) || std::env::var_os("REELPORT_TEST_NO_MEDIA_FOUNDATION").is_some_and(|v| v == "1")
}

fn api() -> Result<&'static Api> {
    if missing() {
        return Err(format!("{MISSING}, so AAC, MP3 and ALAC sound cannot be played"));
    }
    API.get_or_init(|| {
        // SAFETY: loading a system DLL by name from System32 only, and looking up exported functions whose
        // signatures are the documented ones
        unsafe {
            let m = LoadLibraryExW(crate::sys::wide("mfplat.dll").as_ptr(), 0, LOAD_LIBRARY_SEARCH_SYSTEM32);
            if m == 0 {
                return Err(format!("{MISSING}, so AAC, MP3 and ALAC sound cannot be played"));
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

/// What to decode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    /// Raw AAC frames (raw_data_block) with their AudioSpecificConfig: the core (before SBR) rate and channels.
    Aac { config: Vec<u8>, rate: u32, channels: u32 },
    /// MPEG audio layer 3 frames, header included.
    Mp3 { rate: u32, channels: u32 },
    /// ALAC packets with their magic cookie (`alac.rs`) and its fields: samples per packet, rate, channels, bits.
    Alac { cookie: Vec<u8>, frame: u32, rate: u32, channels: u32, bits: u32 },
}

/// One decoder MFT, set up for one input format, giving floats.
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
    /// Test-only: a release of the output sample left out (a lost reference the leak check must catch).
    pub lose_release: bool,
    /// The output format changed (the decoder found SBR or PS): set until the owner clears it.
    pub changed: bool,
    /// Test-only: the first two output channels swapped (a control that must fail a comparison).
    pub swap_channels: bool,
    /// ALAC: packets decoded, and those the decoder gave no samples for (damage, or what Windows' decoder does
    /// not take: measured, a packet where a long run of the most negative value turns to 0).
    pub packets: u64,
    pub empty: u64,
}

// SAFETY: the decoders run in the multithreaded apartment (each thread that uses one joins it first) and one
// Decoder is used by one thread at a time (it is moved, never shared).
unsafe impl Send for Decoder {}

impl Decoder {
    pub fn new(input: Input) -> Result<Decoder> {
        let api = api()?;
        // SAFETY: joining the multithreaded apartment (a thread already in one is left as it is)
        unsafe { CoInitializeEx(null_mut(), COINIT_MULTITHREADED) };
        let (clsid, name) = match &input {
            Input::Aac { .. } => (&CLSID_CMSAACDECMFT, "AAC"),
            Input::Mp3 { .. } => (&CLSID_CMP3DECMEDIAOBJECT, "MP3"),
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
                user.extend_from_slice(config);
                a.set_blob(&MF_MT_USER_DATA, &user)?;
            }
            Input::Mp3 { rate, channels } => {
                a.set_guid(&MF_MT_SUBTYPE, &MF_AUDIO_FORMAT_MP3)?;
                a.set_u32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, *rate)?;
                a.set_u32(&MF_MT_AUDIO_NUM_CHANNELS, *channels)?;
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
        let mut d = Decoder { mft, rate: 0, channels: 0, mask: 0, out_bits: 0, order: None, out_size: 0, provides: false, out_sample: Com::null(), started: false, time: 0, input, lose_release: false, changed: false, swap_channels: false, packets: 0, empty: 0 };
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
            if ch > 0 && rate > 0 && best.as_ref().is_none_or(|b| (ch, bits) > (b.1, b.4)) {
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
        let n = (self.len(out) - before) / self.channels.max(1) as usize;
        if matches!(self.input, Input::Alac { .. }) {
            self.packets += 1;
            self.empty += (n == 0) as u64;
        }
        Ok(n)
    }

    /// The codec's name.
    pub fn input_kind(&self) -> &'static str {
        match self.input {
            Input::Aac { .. } => "AAC",
            Input::Mp3 { .. } => "MP3",
            Input::Alac { .. } => "ALAC",
        }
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
            // the control: a new output sample each time, its release lost
            let fresh = if self.lose_release && !self.provides { Some(new_sample(api, self.out_size)?) } else { None };
            let target = fresh.as_ref().map_or(self.out_sample.0, |f| f.0);
            let mut db = OutputDataBuffer { stream_id: 0, sample: if self.provides { null_mut() } else { target }, status: 0, events: null_mut() };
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
                let was = (self.channels, self.rate);
                self.pick_output(api)?;
                if (self.channels, self.rate) != was {
                    self.changed = true;
                }
                continue;
            }
            check(hr, "ProcessOutput")?;
            let sample = if self.provides { Com(db.sample) } else { fresh.as_ref().unwrap_or(&self.out_sample).share() };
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
            if self.swap_channels && self.channels >= 2 {
                let ch = self.channels as usize;
                if self.out_bits == 0 {
                    out.float[at..].chunks_exact_mut(ch).for_each(|f| f.swap(0, 1));
                } else {
                    out.int[at..].chunks_exact_mut(ch).for_each(|f| f.swap(0, 1));
                }
            }
            if self.lose_release {
                std::mem::forget(sample);
                std::mem::forget(fresh);
            }
        }
        Ok(())
    }

    /// How many samples of the standard decoded stream the decoder's output leaves out at its start, so that
    /// its sample k is the stream's sample k + advance. Windows' MP3 decoder: 528 (measured: its output leads
    /// FFmpeg's by 528 samples on every file of the accuracy set, and it gives the first frame's samples only
    /// with the second's); its AAC and ALAC decoders: 0.
    pub fn advance(&self) -> i64 {
        match self.input {
            Input::Mp3 { .. } => MP3_ADVANCE,
            Input::Aac { .. } | Input::Alac { .. } => 0,
        }
    }

    /// The input's sampling rate (the AAC core's, before SBR).
    pub fn input_rate(&self) -> u32 {
        match &self.input {
            Input::Aac { rate, .. } | Input::Mp3 { rate, .. } | Input::Alac { rate, .. } => *rate,
        }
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

    /// Drops everything in the decoder (a seek).
    pub fn flush(&mut self) {
        self.message(MFT_MESSAGE_COMMAND_FLUSH);
        self.time = 0;
    }
}

fn describe(i: &Input) -> String {
    match i {
        Input::Aac { config, rate, channels } => format!("AAC, {rate} Hz, {channels} channels, config {}", config.iter().map(|b| format!("{b:02x}")).collect::<String>()),
        Input::Mp3 { rate, channels } => format!("MP3, {rate} Hz, {channels} channels"),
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

    /// What Windows' ALAC decoder takes, by depth, channels and rate (cookies made here in FFmpeg's layout): every
    /// depth ALAC has (16, 20, 24, 32), 1 to 8 channels, 8 to 384 kHz; its PCM output has the channels and at
    /// least the depth, and its type carries the attribute keys used here (block alignment included).
    #[test]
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

    #[test]
    fn a_missing_media_foundation_is_an_error_not_a_crash() {
        pretend_missing(true);
        let r = Decoder::new(Input::Mp3 { rate: 44100, channels: 2 });
        pretend_missing(false);
        assert!(r.err().unwrap().contains("Media Feature Pack"));
        assert!(Decoder::new(Input::Mp3 { rate: 44100, channels: 2 }).is_ok());
    }
}
