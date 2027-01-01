//! reelport's test camera: a Media Foundation media source for a Windows 11 virtual camera (MFCreateVirtualCamera),
//! built as a DLL (`cargo build --release --example testcam` gives target\release\examples\testcam.dll) and loaded by
//! Windows' camera service. It sends known frames: each picture carries its frame number and the time it was sent
//! (reelport::capture::pattern), so a player's latency and its dropped and repeated frames can be read off the
//! screen. Formats: NV12 1280x720 at 30 fps, 1920x1080 at 30 and 60 fps, and YUY2 1280x720 at 30 fps. Frames come on
//! the performance-counter clock: frame n is due at the stream's start plus n frame periods; a frame due while no
//! request waits is skipped (its number is not sent), so a gap in the numbers a player shows is the player's or the
//! pipeline's, never a renumbering. `examples/camtool.rs` registers it for the current user, makes the camera and
//! removes both again.
//!
//! COM by hand, as the rest of reelport: each object is a #[repr(C)] struct whose first field points at its vtable.

#![allow(non_snake_case, clippy::missing_safety_doc)]

#[allow(dead_code)]
#[path = "../src/capture/pattern.rs"]
mod pattern;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Condvar, Mutex};

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Guid(u32, u16, u16, [u8; 8]);

/// The test camera's class: {F10E25F1-EDE0-48CE-8A12-CB9CAE966B07} (camtool.rs registers the same).
const CLSID_TESTCAM: Guid = Guid(0xf10e25f1, 0xede0, 0x48ce, [0x8a, 0x12, 0xcb, 0x9c, 0xae, 0x96, 0x6b, 0x07]);
const IID_IUNKNOWN: Guid = Guid(0, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
const IID_ICLASSFACTORY: Guid = Guid(1, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
const IID_IMFATTRIBUTES: Guid = Guid(0x2cd2d921, 0xc447, 0x44a7, [0xa1, 0x3c, 0x4a, 0xda, 0xbf, 0xc2, 0x47, 0xe3]);
const IID_IMFACTIVATE: Guid = Guid(0x7fee9e9a, 0x4a89, 0x47a6, [0x89, 0x9c, 0xb6, 0xa5, 0x3a, 0x70, 0xfb, 0x67]);
const IID_IMFMEDIAEVENTGENERATOR: Guid = Guid(0x2cd0bd52, 0xbcd5, 0x4b89, [0xb6, 0x2c, 0xea, 0xdc, 0x0c, 0x03, 0x1e, 0x7d]);
const IID_IMFMEDIASOURCE: Guid = Guid(0x279a808d, 0xaec7, 0x40c8, [0x9c, 0x6b, 0xa6, 0xb4, 0x92, 0xc7, 0x8a, 0x66]);
const IID_IMFMEDIASOURCEEX: Guid = Guid(0x3c9b2eb9, 0x86d5, 0x4514, [0xa3, 0x94, 0xf5, 0x66, 0x64, 0xf9, 0xf0, 0xd8]);
const IID_IMFMEDIASTREAM: Guid = Guid(0xd182108f, 0x4ec6, 0x443f, [0xaa, 0x42, 0xa7, 0x11, 0x06, 0xec, 0x82, 0x5f]);
const IID_IMFMEDIASTREAM2: Guid = Guid(0xc5bc37d6, 0x75c7, 0x46a1, [0xa1, 0x32, 0x81, 0xb5, 0xf7, 0x23, 0xc2, 0x0f]);
const IID_IKSCONTROL: Guid = Guid(0x28f54685, 0x06fd, 0x11d2, [0xb2, 0x7a, 0x00, 0xa0, 0xc9, 0x22, 0x31, 0x96]);
const GUID_NULL: Guid = Guid(0, 0, 0, [0; 8]);

const MF_MT_MAJOR_TYPE: Guid = Guid(0x48eba18e, 0xf8c9, 0x4687, [0xbf, 0x11, 0x0a, 0x74, 0xc9, 0xf9, 0x6a, 0x8f]);
const MF_MT_SUBTYPE: Guid = Guid(0xf7e34c9a, 0x42e8, 0x4714, [0xb7, 0x4b, 0xcb, 0x29, 0xd7, 0x2c, 0x35, 0xe5]);
const MF_MT_FRAME_SIZE: Guid = Guid(0x1652c33d, 0xd6b2, 0x4012, [0xb8, 0x34, 0x72, 0x03, 0x08, 0x49, 0xa3, 0x7d]);
const MF_MT_FRAME_RATE: Guid = Guid(0xc459a2e8, 0x3d2c, 0x4e44, [0xb1, 0x32, 0xfe, 0xe5, 0x15, 0x6c, 0x7b, 0xb0]);
const MF_MT_PIXEL_ASPECT_RATIO: Guid = Guid(0xc6376a1e, 0x8d0a, 0x4027, [0xbe, 0x45, 0x6d, 0x9a, 0x0a, 0xd3, 0x9b, 0xb6]);
const MF_MT_INTERLACE_MODE: Guid = Guid(0xe2724bb8, 0xe676, 0x4806, [0xb4, 0xb2, 0xa8, 0xd6, 0xef, 0xb4, 0x4c, 0xcd]);
const MF_MT_ALL_SAMPLES_INDEPENDENT: Guid = Guid(0xc9173739, 0x5e56, 0x461c, [0xb7, 0x13, 0x46, 0xfb, 0x99, 0x5c, 0xb9, 0x5f]);
const MF_MT_DEFAULT_STRIDE: Guid = Guid(0x644b4e48, 0x1e02, 0x4516, [0xb0, 0xeb, 0xc0, 0x1c, 0xa9, 0xd4, 0x9a, 0xc6]);
const MF_MT_SAMPLE_SIZE: Guid = Guid(0xdad3ab78, 0x1990, 0x408b, [0xbc, 0xe2, 0xeb, 0xa6, 0x73, 0xda, 0xcc, 0x10]);
const MF_MEDIATYPE_VIDEO: Guid = Guid(0x73646976, 0, 0x10, [0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71]);
const MF_SAMPLE_TOKEN: Guid = Guid(0x8294da66, 0xf328, 0x4805, [0xb5, 0x51, 0x00, 0xde, 0xb4, 0xc5, 0x7a, 0x61]);
const MF_DEVICESTREAM_STREAM_CATEGORY: Guid = Guid(0x2939e7b8, 0xa62e, 0x4579, [0xb6, 0x74, 0xd4, 0x07, 0x3d, 0xfa, 0xbb, 0xba]);
const MF_DEVICESTREAM_STREAM_ID: Guid = Guid(0x11bd5120, 0xd124, 0x446b, [0x88, 0xe6, 0x17, 0x06, 0x02, 0x57, 0xff, 0xf9]);
const MF_DEVICESTREAM_FRAMESERVER_SHARED: Guid = Guid(0x1cb378e9, 0xb279, 0x41d4, [0xaf, 0x97, 0x34, 0xa2, 0x43, 0xe6, 0x83, 0x20]);
const MF_DEVICESTREAM_FRAMESOURCE_TYPES: Guid = Guid(0x17145fd1, 0x1b2b, 0x423c, [0x80, 0x01, 0x2b, 0x68, 0x33, 0xed, 0x35, 0x88]);
const PINNAME_VIDEO_CAPTURE: Guid = Guid(0xfb6c4281, 0x0353, 0x11d1, [0x90, 0x5f, 0x00, 0x00, 0xc0, 0xcc, 0x16, 0xba]);

const S_OK: i32 = 0;
const E_NOINTERFACE: i32 = 0x8000_4002u32 as i32;
const E_POINTER: i32 = 0x8000_4003u32 as i32;
const E_INVALIDARG: i32 = 0x8007_0057u32 as i32;
const CLASS_E_NOAGGREGATION: i32 = 0x8004_0110u32 as i32;
const CLASS_E_CLASSNOTAVAILABLE: i32 = 0x8004_0111u32 as i32;
const MF_E_SHUTDOWN: i32 = 0xC00D_3E85u32 as i32;
const MF_E_INVALIDREQUEST: i32 = 0xC00D_36B2u32 as i32;
const MF_E_NOT_FOUND: i32 = 0x8007_0492u32 as i32; // HRESULT_FROM_WIN32(ERROR_SET_NOT_FOUND)

const ME_NEW_STREAM: u32 = 205;
const ME_UPDATED_STREAM: u32 = 206;
const ME_SOURCE_STARTED: u32 = 201;
const ME_STREAM_STARTED: u32 = 202;
const ME_SOURCE_STOPPED: u32 = 207;
const ME_STREAM_STOPPED: u32 = 208;
const ME_MEDIA_SAMPLE: u32 = 213;

#[link(name = "mfplat")]
extern "system" {
    fn MFCreateAttributes(attrs: *mut *mut c_void, size: u32) -> i32;
    fn MFCreateEventQueue(queue: *mut *mut c_void) -> i32;
    fn MFCreateMediaType(t: *mut *mut c_void) -> i32;
    fn MFCreateStreamDescriptor(id: u32, count: u32, types: *const *mut c_void, sd: *mut *mut c_void) -> i32;
    fn MFCreatePresentationDescriptor(count: u32, sds: *const *mut c_void, pd: *mut *mut c_void) -> i32;
    fn MFCreateMemoryBuffer(size: u32, buffer: *mut *mut c_void) -> i32;
    fn MFCreateSample(sample: *mut *mut c_void) -> i32;
}

#[link(name = "kernel32")]
extern "system" {
    fn QueryPerformanceCounter(c: *mut i64) -> i32;
    fn QueryPerformanceFrequency(f: *mut i64) -> i32;
}

/// Performance-counter time in 100 ns units (Media Foundation's sample times on capture).
fn now_100ns() -> i64 {
    let (mut c, mut f) = (0i64, 0i64);
    // SAFETY: two out-parameters
    unsafe {
        QueryPerformanceCounter(&mut c);
        QueryPerformanceFrequency(&mut f);
    }
    ((c as i128 * 10_000_000) / f.max(1) as i128) as i64
}

/// The function in vtable slot `i` of COM object `p`.
unsafe fn m<F: Copy>(p: *mut c_void, i: usize) -> F {
    let vtbl = *(p as *const *const *const c_void);
    std::mem::transmute_copy(&*vtbl.add(i))
}

unsafe fn add_ref(p: *mut c_void) {
    if !p.is_null() {
        m::<unsafe extern "system" fn(*mut c_void) -> u32>(p, 1)(p);
    }
}

unsafe fn release(p: *mut c_void) {
    if !p.is_null() {
        m::<unsafe extern "system" fn(*mut c_void) -> u32>(p, 2)(p);
    }
}

unsafe fn qi(p: *mut c_void, iid: *const Guid, out: *mut *mut c_void) -> i32 {
    m::<unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32>(p, 0)(p, iid, out)
}

unsafe fn set_u32(a: *mut c_void, key: &Guid, v: u32) {
    m::<unsafe extern "system" fn(*mut c_void, *const Guid, u32) -> i32>(a, 21)(a, key, v);
}

unsafe fn set_u64(a: *mut c_void, key: &Guid, v: u64) {
    m::<unsafe extern "system" fn(*mut c_void, *const Guid, u64) -> i32>(a, 22)(a, key, v);
}

unsafe fn set_guid(a: *mut c_void, key: &Guid, v: &Guid) {
    m::<unsafe extern "system" fn(*mut c_void, *const Guid, *const Guid) -> i32>(a, 24)(a, key, v);
}

/// PROPVARIANT: the type, then the value at octet 8.
#[repr(C)]
struct PropVariant {
    vt: u16,
    r: [u16; 3],
    v: u64,
    w: u64,
}

/// One format the camera offers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Format {
    w: u32,
    h: u32,
    fps: u32,
    yuy2: bool,
}

const FORMATS: [Format; 4] = [
    Format { w: 1280, h: 720, fps: 30, yuy2: false },
    Format { w: 1920, h: 1080, fps: 30, yuy2: false },
    Format { w: 1920, h: 1080, fps: 60, yuy2: false },
    Format { w: 1280, h: 720, fps: 30, yuy2: true },
];

impl Format {
    fn size(&self) -> u32 {
        if self.yuy2 { self.w * self.h * 2 } else { self.w * self.h * 3 / 2 }
    }

    fn subtype(&self) -> Guid {
        let fourcc = if self.yuy2 { u32::from_le_bytes(*b"YUY2") } else { u32::from_le_bytes(*b"NV12") };
        Guid(fourcc, 0, 0x10, [0x80, 0, 0, 0xaa, 0, 0x38, 0x9b, 0x71])
    }

    unsafe fn media_type(&self) -> *mut c_void {
        let mut t = null_mut();
        MFCreateMediaType(&mut t);
        set_guid(t, &MF_MT_MAJOR_TYPE, &MF_MEDIATYPE_VIDEO);
        set_guid(t, &MF_MT_SUBTYPE, &self.subtype());
        set_u64(t, &MF_MT_FRAME_SIZE, ((self.w as u64) << 32) | self.h as u64);
        set_u64(t, &MF_MT_FRAME_RATE, ((self.fps as u64) << 32) | 1);
        set_u64(t, &MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1);
        set_u32(t, &MF_MT_INTERLACE_MODE, 2); // progressive
        set_u32(t, &MF_MT_ALL_SAMPLES_INDEPENDENT, 1);
        set_u32(t, &MF_MT_DEFAULT_STRIDE, if self.yuy2 { self.w * 2 } else { self.w });
        set_u32(t, &MF_MT_SAMPLE_SIZE, self.size());
        t
    }

    unsafe fn of(t: *mut c_void) -> Option<Format> {
        let (mut size, mut rate, mut sub) = (0u64, 0u64, GUID_NULL);
        m::<unsafe extern "system" fn(*mut c_void, *const Guid, *mut u64) -> i32>(t, 8)(t, &MF_MT_FRAME_SIZE, &mut size);
        m::<unsafe extern "system" fn(*mut c_void, *const Guid, *mut u64) -> i32>(t, 8)(t, &MF_MT_FRAME_RATE, &mut rate);
        m::<unsafe extern "system" fn(*mut c_void, *const Guid, *mut Guid) -> i32>(t, 10)(t, &MF_MT_SUBTYPE, &mut sub);
        let (w, h) = ((size >> 32) as u32, size as u32);
        let fps = ((rate >> 32) as u32).checked_div((rate as u32).max(1)).unwrap_or(0);
        FORMATS.iter().copied().find(|f| f.w == w && f.h == h && f.fps == fps && f.subtype() == sub)
    }
}

// ---- the class factory ------------------------------------------------------------------------------------------
/// A vtable: the methods' addresses in slot order.
#[repr(transparent)]
struct V<const N: usize>([*const (); N]);
// SAFETY: function addresses only, never written
unsafe impl<const N: usize> Sync for V<N> {}

#[repr(C)]
struct Factory {
    vtbl: *const V<5>,
}

unsafe impl Sync for Factory {}

static FACTORY_VTBL: V<5> = V([
    factory_qi as *const (),
    static_ref as *const (),
    static_ref as *const (),
    factory_create as *const (),
    factory_lock as *const (),
]);
static FACTORY: Factory = Factory { vtbl: &FACTORY_VTBL };

unsafe extern "system" fn static_ref(_: *mut c_void) -> u32 {
    1
}

unsafe extern "system" fn factory_qi(this: *mut c_void, iid: *const Guid, out: *mut *mut c_void) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    if *iid == IID_IUNKNOWN || *iid == IID_ICLASSFACTORY {
        *out = this;
        return S_OK;
    }
    *out = null_mut();
    E_NOINTERFACE
}

unsafe extern "system" fn factory_create(_: *mut c_void, outer: *mut c_void, iid: *const Guid, out: *mut *mut c_void) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    *out = null_mut();
    if !outer.is_null() {
        return CLASS_E_NOAGGREGATION;
    }
    if *iid == IID_IMFMEDIASOURCE || *iid == IID_IMFMEDIASOURCEEX || *iid == IID_IMFMEDIAEVENTGENERATOR {
        let s = Source::make();
        let hr = qi(s, iid, out);
        release(s);
        return hr;
    }
    let a = Activate::make();
    let hr = qi(a, iid, out);
    release(a);
    hr
}

unsafe extern "system" fn factory_lock(_: *mut c_void, _: i32) -> i32 {
    S_OK
}

/// The linker exports this as DllGetClassObject, PRIVATE as a COM server's entry points must be (a Rust export of that
/// name draws LNK4104): the directive below goes to the linker in the object file's .drectve section.
#[used]
#[link_section = ".drectve"]
static EXPORT: [u8; 59] = *b" /EXPORT:DllGetClassObject=testcam_get_class_object,PRIVATE";

/// # Safety
/// COM's entry point (DllGetClassObject): valid GUID pointers and an out-pointer.
#[no_mangle]
pub unsafe extern "system" fn testcam_get_class_object(clsid: *const Guid, iid: *const Guid, out: *mut *mut c_void) -> i32 {
    if out.is_null() || clsid.is_null() {
        return E_POINTER;
    }
    *out = null_mut();
    if *clsid != CLSID_TESTCAM {
        return CLASS_E_CLASSNOTAVAILABLE;
    }
    factory_qi(&FACTORY as *const Factory as *mut c_void, iid, out)
}

// ---- the activation object: an IMFActivate whose attributes are a Media Foundation attribute store -------------
#[repr(C)]
struct Activate {
    vtbl: *const V<36>,
    refs: AtomicU32,
    attrs: *mut c_void,
    source: Mutex<usize>,
}

/// IMFAttributes slots 3 to 32 handed on to the store: every one takes pointers or integers, so four
/// integer-sized arguments carry them all (the fifth argument's stack slot is the caller's either way), except
/// SetDouble (slot 23), whose double comes in a floating-point register.
unsafe extern "system" fn fwd<const N: usize>(this: *mut Activate, a: usize, b: usize, c: usize, d: usize) -> i32 {
    let s = (*this).attrs;
    m::<unsafe extern "system" fn(*mut c_void, usize, usize, usize, usize) -> i32>(s, N)(s, a, b, c, d)
}

unsafe extern "system" fn fwd_set_double(this: *mut Activate, key: *const Guid, v: f64) -> i32 {
    let s = (*this).attrs;
    m::<unsafe extern "system" fn(*mut c_void, *const Guid, f64) -> i32>(s, 23)(s, key, v)
}

static ACTIVATE_VTBL: V<36> = V([
    activate_qi as *const (),
    activate_add_ref as *const (),
    activate_release as *const (),
    fwd::<3> as *const (),
    fwd::<4> as *const (),
    fwd::<5> as *const (),
    fwd::<6> as *const (),
    fwd::<7> as *const (),
    fwd::<8> as *const (),
    fwd::<9> as *const (),
    fwd::<10> as *const (),
    fwd::<11> as *const (),
    fwd::<12> as *const (),
    fwd::<13> as *const (),
    fwd::<14> as *const (),
    fwd::<15> as *const (),
    fwd::<16> as *const (),
    fwd::<17> as *const (),
    fwd::<18> as *const (),
    fwd::<19> as *const (),
    fwd::<20> as *const (),
    fwd::<21> as *const (),
    fwd::<22> as *const (),
    fwd_set_double as *const (),
    fwd::<24> as *const (),
    fwd::<25> as *const (),
    fwd::<26> as *const (),
    fwd::<27> as *const (),
    fwd::<28> as *const (),
    fwd::<29> as *const (),
    fwd::<30> as *const (),
    fwd::<31> as *const (),
    fwd::<32> as *const (),
    activate_object as *const (),
    activate_shutdown as *const (),
    activate_detach as *const (),
]);

impl Activate {
    unsafe fn make() -> *mut c_void {
        let mut attrs = null_mut();
        MFCreateAttributes(&mut attrs, 4);
        Box::into_raw(Box::new(Activate { vtbl: &ACTIVATE_VTBL, refs: AtomicU32::new(1), attrs, source: Mutex::new(0) })).cast()
    }
}

unsafe extern "system" fn activate_qi(this: *mut c_void, iid: *const Guid, out: *mut *mut c_void) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    if *iid == IID_IUNKNOWN || *iid == IID_IMFATTRIBUTES || *iid == IID_IMFACTIVATE {
        *out = this;
        activate_add_ref(this);
        return S_OK;
    }
    *out = null_mut();
    E_NOINTERFACE
}

unsafe extern "system" fn activate_add_ref(this: *mut c_void) -> u32 {
    (*(this as *mut Activate)).refs.fetch_add(1, Ordering::AcqRel) + 1
}

unsafe extern "system" fn activate_release(this: *mut c_void) -> u32 {
    let a = this as *mut Activate;
    let n = (*a).refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if n == 0 {
        let b = Box::from_raw(a);
        release(*b.source.lock().unwrap_or_else(|e| e.into_inner()) as *mut c_void);
        release(b.attrs);
    }
    n
}

unsafe extern "system" fn activate_object(this: *mut c_void, iid: *const Guid, out: *mut *mut c_void) -> i32 {
    let a = &*(this as *mut Activate);
    let mut s = a.source.lock().unwrap_or_else(|e| e.into_inner());
    if *s == 0 {
        *s = Source::make() as usize;
    }
    qi(*s as *mut c_void, iid, out)
}

unsafe extern "system" fn activate_shutdown(this: *mut c_void) -> i32 {
    let a = &*(this as *mut Activate);
    let mut s = a.source.lock().unwrap_or_else(|e| e.into_inner());
    if *s != 0 {
        source_shutdown(*s as *mut c_void);
        release(*s as *mut c_void);
        *s = 0;
    }
    S_OK
}

unsafe extern "system" fn activate_detach(this: *mut c_void) -> i32 {
    let a = &*(this as *mut Activate);
    let mut s = a.source.lock().unwrap_or_else(|e| e.into_inner());
    release(*s as *mut c_void);
    *s = 0;
    S_OK
}

// ---- the media source ------------------------------------------------------------------------------------------
#[repr(C)]
struct Source {
    vtbl: *const V<16>,
    ks: *const V<6>,
    refs: AtomicU32,
    queue: *mut c_void,
    attrs: *mut c_void,
    pd: *mut c_void,
    stream: *mut Stream,
    started_once: AtomicBool,
    shut: AtomicBool,
}

static SOURCE_VTBL: V<16> = V([
    source_qi as *const (),
    source_add_ref as *const (),
    source_release as *const (),
    source_get_event as *const (),
    source_begin_get_event as *const (),
    source_end_get_event as *const (),
    source_queue_event as *const (),
    source_characteristics as *const (),
    source_create_pd as *const (),
    source_start as *const (),
    source_stop as *const (),
    source_pause as *const (),
    source_shutdown as *const (),
    source_attributes as *const (),
    source_stream_attributes as *const (),
    source_set_d3d as *const (),
]);

static KS_VTBL: V<6> = V([ks_qi as *const (), ks_add_ref as *const (), ks_release as *const (), ks_none as *const (), ks_none as *const (), ks_none as *const ()]);

impl Source {
    unsafe fn make() -> *mut c_void {
        let mut queue = null_mut();
        MFCreateEventQueue(&mut queue);
        let mut attrs = null_mut();
        MFCreateAttributes(&mut attrs, 4);
        let types: Vec<*mut c_void> = FORMATS.iter().map(|f| f.media_type()).collect();
        let mut sd = null_mut();
        MFCreateStreamDescriptor(0, types.len() as u32, types.as_ptr(), &mut sd);
        let mut handler = null_mut();
        m::<unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32>(sd, 34)(sd, &mut handler);
        if !handler.is_null() {
            m::<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>(handler, 6)(handler, types[0]);
            release(handler);
        }
        for t in types {
            release(t);
        }
        set_guid(sd, &MF_DEVICESTREAM_STREAM_CATEGORY, &PINNAME_VIDEO_CAPTURE);
        set_u32(sd, &MF_DEVICESTREAM_STREAM_ID, 0);
        set_u32(sd, &MF_DEVICESTREAM_FRAMESERVER_SHARED, 1);
        set_u32(sd, &MF_DEVICESTREAM_FRAMESOURCE_TYPES, 1); // MFFrameSourceTypes_Color
        let mut pd = null_mut();
        MFCreatePresentationDescriptor(1, &sd, &mut pd);
        m::<unsafe extern "system" fn(*mut c_void, u32) -> i32>(pd, 35)(pd, 0);
        let s = Box::into_raw(Box::new(Source {
            vtbl: &SOURCE_VTBL,
            ks: &KS_VTBL,
            refs: AtomicU32::new(1),
            queue,
            attrs,
            pd,
            stream: null_mut(),
            started_once: AtomicBool::new(false),
            shut: AtomicBool::new(false),
        }));
        (*s).stream = Stream::new(s, sd);
        release(sd);
        s.cast()
    }
}

unsafe fn source_of_ks(this: *mut c_void) -> *mut c_void {
    (this as *mut u8).sub(std::mem::offset_of!(Source, ks)).cast()
}

unsafe extern "system" fn ks_qi(this: *mut c_void, iid: *const Guid, out: *mut *mut c_void) -> i32 {
    source_qi(source_of_ks(this), iid, out)
}

unsafe extern "system" fn ks_add_ref(this: *mut c_void) -> u32 {
    source_add_ref(source_of_ks(this))
}

unsafe extern "system" fn ks_release(this: *mut c_void) -> u32 {
    source_release(source_of_ks(this))
}

/// No camera controls: every property, method and event set is unknown.
unsafe extern "system" fn ks_none(_: *mut c_void, _: *mut c_void, _: u32, _: *mut c_void, _: u32, returned: *mut u32) -> i32 {
    if !returned.is_null() {
        *returned = 0;
    }
    MF_E_NOT_FOUND
}

unsafe extern "system" fn source_qi(this: *mut c_void, iid: *const Guid, out: *mut *mut c_void) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    let s = this as *mut Source;
    if *iid == IID_IUNKNOWN || *iid == IID_IMFMEDIAEVENTGENERATOR || *iid == IID_IMFMEDIASOURCE || *iid == IID_IMFMEDIASOURCEEX {
        *out = this;
    } else if *iid == IID_IKSCONTROL {
        *out = std::ptr::addr_of_mut!((*s).ks).cast();
    } else {
        *out = null_mut();
        return E_NOINTERFACE;
    }
    source_add_ref(this);
    S_OK
}

unsafe extern "system" fn source_add_ref(this: *mut c_void) -> u32 {
    (*(this as *mut Source)).refs.fetch_add(1, Ordering::AcqRel) + 1
}

unsafe extern "system" fn source_release(this: *mut c_void) -> u32 {
    let s = this as *mut Source;
    let n = (*s).refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if n == 0 {
        source_shutdown(this);
        let b = Box::from_raw(s);
        stream_release(b.stream.cast());
        release(b.queue);
        release(b.attrs);
        release(b.pd);
    }
    n
}

unsafe extern "system" fn source_get_event(this: *mut c_void, flags: u32, out: *mut *mut c_void) -> i32 {
    let q = (*(this as *mut Source)).queue;
    m::<unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32>(q, 3)(q, flags, out)
}

unsafe extern "system" fn source_begin_get_event(this: *mut c_void, cb: *mut c_void, state: *mut c_void) -> i32 {
    let q = (*(this as *mut Source)).queue;
    m::<unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> i32>(q, 4)(q, cb, state)
}

unsafe extern "system" fn source_end_get_event(this: *mut c_void, result: *mut c_void, out: *mut *mut c_void) -> i32 {
    let q = (*(this as *mut Source)).queue;
    m::<unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> i32>(q, 5)(q, result, out)
}

unsafe extern "system" fn source_queue_event(this: *mut c_void, met: u32, ext: *const Guid, hr: i32, v: *const PropVariant) -> i32 {
    let q = (*(this as *mut Source)).queue;
    m::<unsafe extern "system" fn(*mut c_void, u32, *const Guid, i32, *const PropVariant) -> i32>(q, 7)(q, met, ext, hr, v)
}

unsafe extern "system" fn source_characteristics(_: *mut c_void, out: *mut u32) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    *out = 1; // MFMEDIASOURCE_IS_LIVE
    S_OK
}

unsafe extern "system" fn source_create_pd(this: *mut c_void, out: *mut *mut c_void) -> i32 {
    let s = &*(this as *mut Source);
    if s.shut.load(Ordering::Acquire) {
        return MF_E_SHUTDOWN;
    }
    m::<unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32>(s.pd, 37)(s.pd, out)
}

unsafe fn queue_var(q: *mut c_void, met: u32, v: &PropVariant) {
    m::<unsafe extern "system" fn(*mut c_void, u32, *const Guid, i32, *const PropVariant) -> i32>(q, 7)(q, met, &GUID_NULL, S_OK, v);
}

unsafe fn queue_unk(q: *mut c_void, met: u32, unk: *mut c_void) {
    m::<unsafe extern "system" fn(*mut c_void, u32, *const Guid, i32, *mut c_void) -> i32>(q, 8)(q, met, &GUID_NULL, S_OK, unk);
}

unsafe extern "system" fn source_start(this: *mut c_void, pd: *mut c_void, _format: *const Guid, _start: *const PropVariant) -> i32 {
    let s = &*(this as *mut Source);
    if s.shut.load(Ordering::Acquire) {
        return MF_E_SHUTDOWN;
    }
    if pd.is_null() {
        return E_INVALIDARG;
    }
    // the format asked for: the stream descriptor's current type
    let (mut selected, mut sd) = (0i32, null_mut());
    if m::<unsafe extern "system" fn(*mut c_void, u32, *mut i32, *mut *mut c_void) -> i32>(pd, 34)(pd, 0, &mut selected, &mut sd) < 0 {
        return E_INVALIDARG;
    }
    let mut format = FORMATS[0];
    let mut handler = null_mut();
    if m::<unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32>(sd, 34)(sd, &mut handler) >= 0 {
        let mut t = null_mut();
        if m::<unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32>(handler, 7)(handler, &mut t) >= 0 {
            if let Some(f) = Format::of(t) {
                format = f;
            }
            release(t);
        }
        release(handler);
    }
    release(sd);
    let st = s.stream;
    let unk: *mut c_void = st.cast();
    let first = !s.started_once.swap(true, Ordering::AcqRel);
    queue_unk(s.queue, if first { ME_NEW_STREAM } else { ME_UPDATED_STREAM }, unk);
    let t = now_100ns();
    let v = PropVariant { vt: 20, r: [0; 3], v: t as u64, w: 0 }; // VT_I8
    queue_var(s.queue, ME_SOURCE_STARTED, &v);
    (*st).start(format);
    queue_var((*st).queue, ME_STREAM_STARTED, &v);
    S_OK
}

unsafe extern "system" fn source_stop(this: *mut c_void) -> i32 {
    let s = &*(this as *mut Source);
    if s.shut.load(Ordering::Acquire) {
        return MF_E_SHUTDOWN;
    }
    (*s.stream).stop();
    let v = PropVariant { vt: 0, r: [0; 3], v: 0, w: 0 };
    queue_var((*s.stream).queue, ME_STREAM_STOPPED, &v);
    queue_var(s.queue, ME_SOURCE_STOPPED, &v);
    S_OK
}

unsafe extern "system" fn source_pause(_: *mut c_void) -> i32 {
    MF_E_INVALIDREQUEST
}

unsafe extern "system" fn source_shutdown(this: *mut c_void) -> i32 {
    let s = &*(this as *mut Source);
    if s.shut.swap(true, Ordering::AcqRel) {
        return S_OK;
    }
    if !s.stream.is_null() {
        (*s.stream).stop();
        (*s.stream).shut.store(true, Ordering::Release);
        let q = (*s.stream).queue;
        m::<unsafe extern "system" fn(*mut c_void) -> i32>(q, 9)(q);
    }
    m::<unsafe extern "system" fn(*mut c_void) -> i32>(s.queue, 9)(s.queue);
    S_OK
}

unsafe extern "system" fn source_attributes(this: *mut c_void, out: *mut *mut c_void) -> i32 {
    let s = &*(this as *mut Source);
    if out.is_null() {
        return E_POINTER;
    }
    add_ref(s.attrs);
    *out = s.attrs;
    S_OK
}

unsafe extern "system" fn source_stream_attributes(this: *mut c_void, id: u32, out: *mut *mut c_void) -> i32 {
    let s = &*(this as *mut Source);
    if out.is_null() {
        return E_POINTER;
    }
    if id != 0 {
        return E_INVALIDARG;
    }
    let a = (*s.stream).attrs;
    add_ref(a);
    *out = a;
    S_OK
}

unsafe extern "system" fn source_set_d3d(_: *mut c_void, _: *mut c_void) -> i32 {
    S_OK
}

// ---- the stream ---------------------------------------------------------------------------------------------------
struct Run {
    /// Tokens of the requests waiting (each AddRef'd; null tokens are kept as null).
    tokens: VecDeque<usize>,
    running: bool,
    format: Format,
    /// 0 stopped, 1 paused, 2 running (MF_STREAM_STATE).
    state: u32,
    worker: Option<std::thread::JoinHandle<()>>,
    /// Bumped by each start: an older worker sees it and ends.
    epoch: u64,
}

#[repr(C)]
struct Stream {
    vtbl: *const V<12>,
    refs: AtomicU32,
    queue: *mut c_void,
    attrs: *mut c_void,
    sd: *mut c_void,
    source: *mut Source,
    run: Mutex<Run>,
    wake: Condvar,
    shut: AtomicBool,
}

static STREAM_VTBL: V<12> = V([
    stream_qi as *const (),
    stream_add_ref as *const (),
    stream_release as *const (),
    stream_get_event as *const (),
    stream_begin_get_event as *const (),
    stream_end_get_event as *const (),
    stream_queue_event as *const (),
    stream_source as *const (),
    stream_descriptor as *const (),
    stream_request as *const (),
    stream_set_state as *const (),
    stream_get_state as *const (),
]);

struct Ptr(usize);
// SAFETY: a COM object pointer handed to the worker thread with a reference held for it
unsafe impl Send for Ptr {}

impl Stream {
    unsafe fn new(source: *mut Source, sd: *mut c_void) -> *mut Stream {
        let mut queue = null_mut();
        MFCreateEventQueue(&mut queue);
        let mut attrs = null_mut();
        MFCreateAttributes(&mut attrs, 4);
        set_guid(attrs, &MF_DEVICESTREAM_STREAM_CATEGORY, &PINNAME_VIDEO_CAPTURE);
        set_u32(attrs, &MF_DEVICESTREAM_STREAM_ID, 0);
        set_u32(attrs, &MF_DEVICESTREAM_FRAMESERVER_SHARED, 1);
        set_u32(attrs, &MF_DEVICESTREAM_FRAMESOURCE_TYPES, 1);
        add_ref(sd);
        Box::into_raw(Box::new(Stream {
            vtbl: &STREAM_VTBL,
            refs: AtomicU32::new(1),
            queue,
            attrs,
            sd,
            source,
            run: Mutex::new(Run { tokens: VecDeque::new(), running: false, format: FORMATS[0], state: 0, worker: None, epoch: 0 }),
            wake: Condvar::new(),
            shut: AtomicBool::new(false),
        }))
    }

    unsafe fn start(&self, format: Format) {
        self.stop();
        let mut r = self.run.lock().unwrap_or_else(|e| e.into_inner());
        r.running = true;
        r.state = 2;
        r.format = format;
        r.epoch += 1;
        let epoch = r.epoch;
        let me = Ptr(self as *const Stream as usize);
        stream_add_ref(me.0 as *mut c_void);
        r.worker = Some(std::thread::spawn(move || {
            let me = me;
            worker(me.0 as *const Stream, epoch);
            stream_release(me.0 as *mut c_void);
        }));
    }

    unsafe fn stop(&self) {
        let worker = {
            let mut r = self.run.lock().unwrap_or_else(|e| e.into_inner());
            r.running = false;
            r.state = 0;
            r.epoch += 1;
            for t in r.tokens.drain(..) {
                release(t as *mut c_void);
            }
            r.worker.take()
        };
        self.wake.notify_all();
        if let Some(w) = worker {
            if w.thread().id() != std::thread::current().id() {
                let _ = w.join();
            }
        }
    }
}

/// Sends frames until the stream stops: frame n is due at the start plus n periods; a frame due with no request
/// waiting is skipped.
unsafe fn worker(st: *const Stream, epoch: u64) {
    let st = &*st;
    let format = st.run.lock().unwrap_or_else(|e| e.into_inner()).format;
    let (w, h) = (format.w as usize, format.h as usize);
    let period = 10_000_000 / format.fps as i64;
    let t0 = now_100ns();
    let mut n: u32 = 0;
    let mut frame = vec![0u8; format.size() as usize];
    loop {
        let due = t0 + n as i64 * period;
        let wait = due - now_100ns();
        if wait > 0 {
            // most of the wait asleep, the last half millisecond spinning off the processor in short sleeps
            let r = st.run.lock().unwrap_or_else(|e| e.into_inner());
            let (r, _) = st.wake.wait_timeout(r, std::time::Duration::from_micros((wait / 10) as u64)).unwrap_or_else(|e| e.into_inner());
            if r.epoch != epoch {
                return;
            }
            drop(r);
            if due - now_100ns() > 0 {
                continue;
            }
        }
        let token = {
            let mut r = st.run.lock().unwrap_or_else(|e| e.into_inner());
            if r.epoch != epoch || !r.running {
                return;
            }
            r.tokens.pop_front()
        };
        let this_n = n;
        n += 1;
        let Some(token) = token else { continue };
        let sent = now_100ns();
        let us = (sent / 10) as u32;
        if format.yuy2 {
            pattern::draw_yuy2(&mut frame, w, h, 2 * w, this_n, us);
        } else {
            pattern::draw_nv12(&mut frame, w, h, w, this_n, us);
        }
        let (mut buffer, mut sample) = (null_mut(), null_mut());
        if MFCreateMemoryBuffer(format.size(), &mut buffer) >= 0 && MFCreateSample(&mut sample) >= 0 {
            let mut p: *mut u8 = null_mut();
            if m::<unsafe extern "system" fn(*mut c_void, *mut *mut u8, *mut u32, *mut u32) -> i32>(buffer, 3)(buffer, &mut p, null_mut(), null_mut()) >= 0 {
                std::ptr::copy_nonoverlapping(frame.as_ptr(), p, frame.len());
                m::<unsafe extern "system" fn(*mut c_void) -> i32>(buffer, 4)(buffer);
                m::<unsafe extern "system" fn(*mut c_void, u32) -> i32>(buffer, 6)(buffer, frame.len() as u32);
            }
            m::<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>(sample, 42)(sample, buffer);
            m::<unsafe extern "system" fn(*mut c_void, i64) -> i32>(sample, 36)(sample, sent);
            m::<unsafe extern "system" fn(*mut c_void, i64) -> i32>(sample, 38)(sample, period);
            if token != 0 {
                m::<unsafe extern "system" fn(*mut c_void, *const Guid, *mut c_void) -> i32>(sample, 27)(sample, &MF_SAMPLE_TOKEN, token as *mut c_void);
            }
            queue_unk(st.queue, ME_MEDIA_SAMPLE, sample);
        }
        release(sample);
        release(buffer);
        release(token as *mut c_void);
    }
}

unsafe extern "system" fn stream_qi(this: *mut c_void, iid: *const Guid, out: *mut *mut c_void) -> i32 {
    if out.is_null() {
        return E_POINTER;
    }
    if *iid == IID_IUNKNOWN || *iid == IID_IMFMEDIAEVENTGENERATOR || *iid == IID_IMFMEDIASTREAM || *iid == IID_IMFMEDIASTREAM2 {
        *out = this;
        stream_add_ref(this);
        return S_OK;
    }
    *out = null_mut();
    E_NOINTERFACE
}

unsafe extern "system" fn stream_add_ref(this: *mut c_void) -> u32 {
    (*(this as *mut Stream)).refs.fetch_add(1, Ordering::AcqRel) + 1
}

unsafe extern "system" fn stream_release(this: *mut c_void) -> u32 {
    let s = this as *mut Stream;
    let n = (*s).refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if n == 0 {
        let b = Box::from_raw(s);
        let mut r = b.run.lock().unwrap_or_else(|e| e.into_inner());
        for t in r.tokens.drain(..) {
            release(t as *mut c_void);
        }
        drop(r);
        release(b.queue);
        release(b.attrs);
        release(b.sd);
    }
    n
}

unsafe extern "system" fn stream_get_event(this: *mut c_void, flags: u32, out: *mut *mut c_void) -> i32 {
    let q = (*(this as *mut Stream)).queue;
    m::<unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32>(q, 3)(q, flags, out)
}

unsafe extern "system" fn stream_begin_get_event(this: *mut c_void, cb: *mut c_void, state: *mut c_void) -> i32 {
    let q = (*(this as *mut Stream)).queue;
    m::<unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) -> i32>(q, 4)(q, cb, state)
}

unsafe extern "system" fn stream_end_get_event(this: *mut c_void, result: *mut c_void, out: *mut *mut c_void) -> i32 {
    let q = (*(this as *mut Stream)).queue;
    m::<unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void) -> i32>(q, 5)(q, result, out)
}

unsafe extern "system" fn stream_queue_event(this: *mut c_void, met: u32, ext: *const Guid, hr: i32, v: *const PropVariant) -> i32 {
    let q = (*(this as *mut Stream)).queue;
    m::<unsafe extern "system" fn(*mut c_void, u32, *const Guid, i32, *const PropVariant) -> i32>(q, 7)(q, met, ext, hr, v)
}

unsafe extern "system" fn stream_source(this: *mut c_void, out: *mut *mut c_void) -> i32 {
    let s = &*(this as *mut Stream);
    if out.is_null() {
        return E_POINTER;
    }
    if s.shut.load(Ordering::Acquire) || s.source.is_null() {
        return MF_E_SHUTDOWN;
    }
    source_add_ref(s.source.cast());
    *out = s.source.cast();
    S_OK
}

unsafe extern "system" fn stream_descriptor(this: *mut c_void, out: *mut *mut c_void) -> i32 {
    let s = &*(this as *mut Stream);
    if out.is_null() {
        return E_POINTER;
    }
    add_ref(s.sd);
    *out = s.sd;
    S_OK
}

unsafe extern "system" fn stream_request(this: *mut c_void, token: *mut c_void) -> i32 {
    let s = &*(this as *mut Stream);
    if s.shut.load(Ordering::Acquire) {
        return MF_E_SHUTDOWN;
    }
    let mut r = s.run.lock().unwrap_or_else(|e| e.into_inner());
    if !r.running {
        return MF_E_INVALIDREQUEST;
    }
    add_ref(token);
    r.tokens.push_back(token as usize);
    S_OK
}

unsafe extern "system" fn stream_set_state(this: *mut c_void, state: u32) -> i32 {
    let s = &*(this as *mut Stream);
    let format = {
        let r = s.run.lock().unwrap_or_else(|e| e.into_inner());
        if r.state == state {
            return S_OK;
        }
        r.format
    };
    match state {
        2 => s.start(format),
        0 => s.stop(),
        _ => {
            // paused: no frames, requests kept
            let mut r = s.run.lock().unwrap_or_else(|e| e.into_inner());
            r.state = 1;
        }
    }
    S_OK
}

unsafe extern "system" fn stream_get_state(this: *mut c_void, out: *mut u32) -> i32 {
    let s = &*(this as *mut Stream);
    if out.is_null() {
        return E_POINTER;
    }
    *out = s.run.lock().unwrap_or_else(|e| e.into_inner()).state;
    S_OK
}
