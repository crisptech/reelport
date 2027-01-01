//! Direct3D 11 device, flip-model swap chain and the draw: each decoded picture is sampled straight out of
//! the decoder's NV12 texture array (an R8 view of the luma plane and an R8G8 view of the chroma plane per
//! array slice) and converted to RGB in the pixel shader with the stream's colour matrix and range.

use crate::dxva::check;
use crate::flags;
use crate::sys::*;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::{Condvar, Mutex, MutexGuard};

static VS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/nv12_vs.cso"));
static PS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/nv12_ps.cso"));
static OVERLAY_VS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/overlay_vs.cso"));
static OVERLAY_PS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/overlay_ps.cso"));

type Hr = Result<(), String>;

pub struct Device {
    pub device: Com,
    pub context: Com,
    /// The adapter's name, as the driver reports it.
    pub adapter: String,
    /// Back to the pool when dropped (the creation flags that matter), or freed (None).
    pool: Option<u32>,
}

/// Devices of closed sessions, kept for the next ones. Measured in stage 8b: the RTX 4060's driver (32.0.16.1714)
/// leaves a mutex and a section handle and about 0.4 MB behind for every device that made a video decoder, so a
/// player stepping through a playlist grew by 2 handles and 0.2 to 0.3 MB a file without end; a device kept and
/// cleared between files grows by nothing (dxvaprobe2.py, 20 decoders: +0.0 MB, no handles). Each entry: the
/// creation flags that matter, the device.
static POOL: std::sync::Mutex<Vec<(u32, Device)>> = std::sync::Mutex::new(Vec::new());
/// Idle devices kept at most (beyond it the oldest is freed).
const POOL_MAX: usize = 2;
const POOL_FLAGS: u32 = flags::ON_PROCESSOR | flags::NO_VIDEO_SUPPORT | flags::DRIVER_THREADS | flags::LEVEL_11_0 | flags::EXPLICIT_ADAPTER | flags::INTEGRATED_GPU;

/// Whether the device still works (not removed by a driver reset or update).
unsafe fn alive(device: &Com) -> bool {
    let reason: unsafe extern "system" fn(*mut c_void) -> i32 = device.method(slot::DEV_GET_DEVICE_REMOVED_REASON);
    reason(device.0) == 0
}

/// A kept device made with the same flags, when one is there and still works.
fn pooled(key: u32) -> Option<Device> {
    let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
    while let Some(i) = pool.iter().position(|(k, _)| *k == key) {
        let (_, mut d) = pool.remove(i);
        // SAFETY: a device made by create_device, idle in the pool
        if unsafe { alive(&d.device) } {
            return Some(d);
        }
        d.pool = None;
    }
    None
}

impl Drop for Device {
    fn drop(&mut self) {
        let Some(key) = self.pool.take() else { return };
        if self.device.0.is_null() || self.context.0.is_null() {
            return;
        }
        // SAFETY: the immediate context of a device whose users have all gone (sessions drop their decoder,
        // views, swap chain and shaders before the device): what they released is destroyed now
        unsafe {
            let clear: unsafe extern "system" fn(*mut c_void) = self.context.method(slot::CTX_CLEAR_STATE);
            clear(self.context.0);
            let flush: unsafe extern "system" fn(*mut c_void) = self.context.method(slot::CTX_FLUSH);
            flush(self.context.0);
            if !alive(&self.device) {
                return;
            }
            // the driver's working memory for the device, given back while it waits (IDXGIDevice3::Trim)
            if let Ok(d3) = self.device.query(&IID_IDXGIDEVICE3) {
                let trim: unsafe extern "system" fn(*mut c_void) = d3.method(slot::DXGIDEV3_TRIM);
                trim(d3.0);
            }
        }
        let d = Device {
            device: std::mem::replace(&mut self.device, Com::null()),
            context: std::mem::replace(&mut self.context, Com::null()),
            adapter: std::mem::take(&mut self.adapter),
            pool: Some(key),
        };
        let mut pool = POOL.lock().unwrap_or_else(|e| e.into_inner());
        pool.push((key, d));
        while pool.len() > POOL_MAX {
            let (_, mut old) = pool.remove(0);
            old.pool = None;
        }
    }
}

/// Picks the first adapter whose vendor is Intel (0x8086), for flags::INTEGRATED_GPU.
unsafe fn intel_adapter() -> Result<Com, String> {
    let dxgi = LoadLibraryW(wide("dxgi.dll").as_ptr());
    let p = GetProcAddress(dxgi, c"CreateDXGIFactory1".as_ptr().cast());
    if p.is_null() {
        return Err("CreateDXGIFactory1 not found".into());
    }
    let make: CreateDXGIFactory1 = std::mem::transmute(p);
    let mut factory = Com::null();
    check(make(&IID_IDXGIFACTORY1, &mut factory.0), "CreateDXGIFactory1")?;
    let enum1: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32 = factory.method(slot::FAC_ENUM_ADAPTERS1);
    for i in 0..8 {
        let mut a = Com::null();
        if enum1(factory.0, i, &mut a.0) < 0 {
            break;
        }
        if adapter_desc(&a).is_some_and(|d| d.VendorId == 0x8086) {
            return Ok(a);
        }
    }
    Err("no Intel graphics adapter found".into())
}

unsafe fn adapter_desc(adapter: &Com) -> Option<DXGI_ADAPTER_DESC1> {
    let mut d: DXGI_ADAPTER_DESC1 = std::mem::zeroed();
    let get: unsafe extern "system" fn(*mut c_void, *mut DXGI_ADAPTER_DESC1) -> i32 = adapter.method(slot::ADAPTER_GET_DESC1);
    (get(adapter.0, &mut d) >= 0).then_some(d)
}

/// Held while warm() makes a device: create_device waits for it, so a session opened meanwhile takes that device
/// instead of making a second one beside it.
static WARMING: Mutex<()> = Mutex::new(());

/// Makes the device sessions opened with these flags will use and leaves it in the pool, so the first session of
/// the process does not wait for it (M10: about 195 ms of a first open's 216 ms here). False when one waits there
/// already (nothing made). Blocks while the device is made: hosts call it from a thread of their own.
pub fn warm(f: u32) -> Result<bool, String> {
    let _held = WARMING.lock().unwrap_or_else(|e| e.into_inner());
    let key = f & POOL_FLAGS;
    if POOL.lock().unwrap_or_else(|e| e.into_inner()).iter().any(|(k, _)| *k == key) {
        return Ok(false);
    }
    drop(make_device(f & !flags::TEST_NO_DEVICE_POOL, &|_| {})?);
    Ok(true)
}

/// Loads d3d11.dll (here, on this thread, so the driver load runs beside the window's creation) and creates
/// the device the flags ask for, or takes a pooled one (waiting for a warm-up in progress first). `mark` adds
/// moments to the trace.
pub fn create_device(f: u32, mark: &dyn Fn(&str)) -> Result<Device, String> {
    let key = f & POOL_FLAGS;
    if f & flags::TEST_NO_DEVICE_POOL == 0 {
        if WARMING.try_lock().is_err() {
            mark("waiting for the warm-up");
            drop(WARMING.lock().unwrap_or_else(|e| e.into_inner()));
        }
        if let Some(d) = pooled(key) {
            mark("device reused");
            return Ok(d);
        }
    }
    make_device(f, mark)
}

/// Whether pictures are drawn on the processor: off Windows, with the flag, and with REELPORT_TEST_ON_PROCESSOR=1 in the
/// environment (which has every test of the pictures hold for it too).
pub fn on_processor(f: u32) -> bool {
    static ALL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    cfg!(not(windows)) || f & flags::ON_PROCESSOR != 0 || *ALL.get_or_init(|| std::env::var_os("REELPORT_TEST_ON_PROCESSOR").is_some_and(|v| v == "1"))
}

/// A new device for the flags (never one from the pool); it goes to the pool when dropped unless
/// flags::TEST_NO_DEVICE_POOL is set.
fn make_device(f: u32, mark: &dyn Fn(&str)) -> Result<Device, String> {
    let key = f & POOL_FLAGS;
    if on_processor(f) {
        let (device, context) = crate::cpu3d::create();
        mark("drawing on the processor");
        return Ok(Device { device, context, adapter: crate::cpu3d::NAME.into(), pool: (f & flags::TEST_NO_DEVICE_POOL == 0).then_some(key) });
    }
    // SAFETY: system DLLs loaded by name; the function pointers are the documented exports
    unsafe {
        let d3d11 = LoadLibraryW(wide("d3d11.dll").as_ptr());
        if d3d11 == 0 {
            return Err("d3d11.dll not found".into());
        }
        let p = GetProcAddress(d3d11, c"D3D11CreateDevice".as_ptr().cast());
        if p.is_null() {
            return Err("D3D11CreateDevice not found".into());
        }
        let create: D3D11CreateDevice = std::mem::transmute(p);
        mark("d3d11.dll loaded");
        let mut adapter = Com::null();
        let mut driver = D3D_DRIVER_TYPE_HARDWARE;
        if f & flags::INTEGRATED_GPU != 0 {
            adapter = intel_adapter()?;
            driver = D3D_DRIVER_TYPE_UNKNOWN;
            mark("adapter found");
        } else if f & flags::EXPLICIT_ADAPTER != 0 {
            let dxgi = LoadLibraryW(wide("dxgi.dll").as_ptr());
            let p = GetProcAddress(dxgi, c"CreateDXGIFactory1".as_ptr().cast());
            if p.is_null() {
                return Err("CreateDXGIFactory1 not found".into());
            }
            let make: CreateDXGIFactory1 = std::mem::transmute(p);
            let mut factory = Com::null();
            check(make(&IID_IDXGIFACTORY1, &mut factory.0), "CreateDXGIFactory1")?;
            let enum1: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32 = factory.method(slot::FAC_ENUM_ADAPTERS1);
            check(enum1(factory.0, 0, &mut adapter.0), "EnumAdapters1")?;
            driver = D3D_DRIVER_TYPE_UNKNOWN;
            mark("adapter found");
        }
        let mut cflags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
        if f & flags::NO_VIDEO_SUPPORT == 0 {
            cflags |= D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        }
        if f & flags::DRIVER_THREADS == 0 {
            // every call to the device comes from the render thread; with the driver's own worker thread the
            // presents spin-wait for it (M2: 4.3 % of a core for 1080p30 against 1.7 % without)
            cflags |= D3D11_CREATE_DEVICE_SINGLETHREADED | D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS;
        }
        let levels: &[u32] =
            if f & flags::LEVEL_11_0 != 0 { &[D3D_FEATURE_LEVEL_11_0] } else { &[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0] };
        let (mut device, mut context, mut level) = (Com::null(), Com::null(), 0u32);
        let hr = create(
            adapter.0,
            driver,
            0,
            cflags,
            levels.as_ptr(),
            levels.len() as u32,
            D3D11_SDK_VERSION,
            &mut device.0,
            &mut level,
            &mut context.0,
        );
        check(hr, "D3D11CreateDevice")?;
        let mut name = String::from("?");
        if let Ok(dxgi_device) = device.query(&IID_IDXGIDEVICE) {
            let mut a = Com::null();
            let get: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 = dxgi_device.method(slot::DXGIDEV_GET_ADAPTER);
            if get(dxgi_device.0, &mut a.0) >= 0 {
                if let Some(d) = adapter_desc(&a) {
                    let n = d.Description.iter().position(|&c| c == 0).unwrap_or(128);
                    name = String::from_utf16_lossy(&d.Description[..n]).trim().to_string();
                }
            }
        }
        Ok(Device { device, context, adapter: name, pool: (f & flags::TEST_NO_DEVICE_POOL == 0).then_some(key) })
    }
}

/// A 512 x 512 BGRA texture (the session memory check's planted leak).
pub fn test_texture(device: &Com) -> Result<Com, String> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: 512,
        Height: 512,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = Com::null();
    // SAFETY: CreateTexture2D on a live device with a valid description and no initial data
    unsafe {
        let make: unsafe extern "system" fn(*mut c_void, *const D3D11_TEXTURE2D_DESC, *const c_void, *mut *mut c_void) -> i32 =
            device.method(slot::DEV_CREATE_TEXTURE2D);
        check(make(device.0, &desc, null(), &mut texture.0), "CreateTexture2D (test)")?;
    }
    Ok(texture)
}

/// Colour conversion and where the picture sits in the texture, as the pixel shader's constant buffer.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Colour {
    /// R, G, B = dot(row, (Y, Cb, Cr, 1)) with samples in 0..1
    pub rows: [[f32; 4]; 3],
    /// texture coordinate = uv * xy + zw (the visible part of the coded picture)
    pub uv: [f32; 4],
    /// How the numbers stand for light (light::of_transfer), then how far to look aside for the colours (in texture
    /// coordinates), then nothing.
    pub light: [f32; 4],
}

impl Colour {
    /// The same for a stream whose numbers stand for light in this way (light::of_transfer).
    pub fn lit(mut self, light: u8) -> Colour {
        self.light[0] = light as f32;
        self
    }

    /// The same for a stream whose colour samples lie so (H.264's chroma_sample_loc_type, Figure E-1) in pictures of
    /// this coded size. Sampled like the brightness, they are taken to lie in the middle of their four pixels.
    pub fn sited(mut self, siting: u8, coded: (u32, u32)) -> Colour {
        let (across, down) = aside(siting);
        self.light[1] = across / coded.0 as f32;
        self.light[2] = down / coded.1 as f32;
        self
    }
}

/// How many pixels to look aside (across, down) for the colours when their samples lie so (chroma_sample_loc_type) and are
/// looked up as if they lay in the middle of their four pixels.
pub fn aside(siting: u8) -> (f32, f32) {
    let down = match siting {
        2 | 3 => 0.5,
        4 | 5 => -0.5,
        _ => 0.0,
    };
    (if matches!(siting, 0 | 2 | 4) { 0.5 } else { 0.0 }, down)
}

/// Whether a picture of this size (as stored, before any turn) that names no colour matrix is HD: 1280 or more
/// wide, or more than 576 lines. Such a picture is read with BT.709, a smaller one with BT.601.
pub fn hd_size(width: u32, height: u32) -> bool {
    width >= 1280 || height > 576
}

/// The luma weights (Kr, Kb) of matrix_coefficients `matrix` (1 BT.709, 4 FCC, 5 and 6 BT.601, 7 SMPTE 240M, 9
/// and 10 BT.2020); for any other (2: unspecified) BT.709 when the picture's stored size is HD (`hd_size`), else
/// BT.601. The one rule for the renderer, host frames, timeline pictures and snapshots.
pub fn luma_weights(matrix: u8, width: u32, height: u32) -> (f64, f64) {
    match matrix {
        1 => (0.2126, 0.0722),
        4 => (0.30, 0.11),
        5 | 6 => (0.299, 0.114),
        7 => (0.212, 0.087),
        9 | 10 => (0.2627, 0.0593),
        _ if hd_size(width, height) => (0.2126, 0.0722),
        _ => (0.299, 0.114),
    }
}

/// The conversion for an H.264 stream: matrix_coefficients and video_full_range_flag from the VUI; when
/// the stream does not say, by its size (`luma_weights`), limited range.
#[cfg(test)]
pub fn colour(matrix: u8, full_range: bool, visible: (u32, u32, u32, u32), coded: (u32, u32)) -> Colour {
    colour_bits(matrix, full_range, visible, coded, 8)
}

/// The same for `bits` per sample: 8 (NV12, sampled as R8/R8G8) or 10 (P010, sampled as R16/R16G16, the value
/// in the top 10 bits). A sample s in 0..1 is code value s * k, with k = 255 for 8 bits and 65535 / 64 for 10.
pub fn colour_bits(matrix: u8, full_range: bool, visible: (u32, u32, u32, u32), coded: (u32, u32), bits: u32) -> Colour {
    let (x, y, w, h) = visible;
    let (kr, kb) = luma_weights(matrix, w, h);
    let kg = 1.0 - kr - kb;
    let (k, m) = if bits == 8 { (255.0, 1.0) } else { (65535.0 / (1u32 << (16 - bits)) as f64, (1u32 << (bits - 8)) as f64) };
    let max = ((1u32 << bits) - 1) as f64;
    let (sy, oy, sc, oc) = if full_range {
        (k / max, 0.0, k / max, -((1u32 << (bits - 1)) as f64) / max)
    } else {
        (k / (219.0 * m), -16.0 / 219.0, k / (224.0 * m), -128.0 / 224.0)
    };
    let (rv, gu, gv, bu) = (2.0 * (1.0 - kr), 2.0 * kb * (1.0 - kb) / kg, 2.0 * kr * (1.0 - kr) / kg, 2.0 * (1.0 - kb));
    let f = |v: f64| v as f32;
    Colour {
        rows: [
            [f(sy), 0.0, f(rv * sc), f(oy + rv * oc)],
            [f(sy), f(-gu * sc), f(-gv * sc), f(oy - (gu + gv) * oc)],
            [f(sy), f(bu * sc), 0.0, f(oy + bu * oc)],
        ],
        uv: [
            w as f32 / coded.0 as f32,
            h as f32 / coded.1 as f32,
            x as f32 / coded.0 as f32,
            y as f32 / coded.1 as f32,
        ],
        light: [0.0; 4],
    }
}

/// The picture's turn for showing, as the vertex shader's constant buffer (`Turn` in nv12.hlsl): picture uv =
/// (dot(m.xy, uv), dot(m.zw, uv)) + at.xy for uv in the turned picture.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Turn {
    pub m: [f32; 4],
    pub at: [f32; 4],
}

impl Turn {
    /// For a picture shown turned `degrees` counter-clockwise (0, 90, 180, -90; anything else: not turned).
    pub fn of(degrees: i32) -> Turn {
        match degrees {
            // the turned picture's left column is the stored picture's top row, read from its right end
            90 => Turn { m: [0.0, -1.0, 1.0, 0.0], at: [1.0, 0.0, 0.0, 0.0] },
            -90 | 270 => Turn { m: [0.0, 1.0, -1.0, 0.0], at: [0.0, 1.0, 0.0, 0.0] },
            180 | -180 => Turn { m: [-1.0, 0.0, 0.0, -1.0], at: [1.0, 1.0, 0.0, 0.0] },
            _ => Turn { m: [1.0, 0.0, 0.0, 1.0], at: [0.0; 4] },
        }
    }

    /// Where uv of the turned picture comes from in the stored one.
    #[cfg(test)]
    pub fn apply(&self, u: f32, v: f32) -> (f32, f32) {
        (self.m[0] * u + self.m[1] * v + self.at[0], self.m[2] * u + self.m[3] * v + self.at[1])
    }
}

/// A turn of a quarter or three (90, -90): the shown picture's width is the stored height.
pub fn sideways(degrees: i32) -> bool {
    matches!(degrees, 90 | -90 | 270)
}

pub struct Renderer {
    vs: Com,
    ps: Com,
    sampler: Com,
    /// Per decode surface: (luma view, chroma view).
    views: Vec<(Com, Com)>,
    constants: Com,
    /// The vertex shader's turn (identity unless set_turn says otherwise) and the turn in degrees.
    turn: Com,
    degrees: i32,
    frame_size: (u32, u32),
    /// The shape of a stored pixel: pictures are drawn at their display shape (crate::shape).
    sar: crate::shape::Sar,
    swap: Com,
    output: Com,
    /// No output to wait on for the vertical blank (frames for the host on an adapter without a screen).
    no_output: bool,
    size: (u32, u32),
    /// Frames for the host (RP_HOST_FRAMES) instead of a swap chain.
    host: Option<Host>,
    /// What the frames for the host drawn from now on are: a seek's keyframe on the way to its frame, and the seek
    /// they are drawn for (Shared::asked's count).
    pub preview: bool,
    pub stamp: u64,
    /// The file's subtitles (drawn by their own thread; laid over each picture here), and the graphics card's side
    /// of that, made on first use.
    pub subs: Option<std::sync::Arc<crate::subs::live::Live>>,
    overlay: Option<OverlayGpu>,
    /// Last, so it is dropped after everything made on it (it goes back to the pool).
    pub dev: Device,
}

/// What laying subtitle overlays over pictures takes on the graphics card: the shaders, a premultiplied blend
/// (ONE, INV_SRC_ALPHA), the overlay's place, and a texture holding the last overlay uploaded (`id`), grown as
/// overlays need.
struct OverlayGpu {
    vs: Com,
    ps: Com,
    blend: Com,
    place: Com,
    tex: Com,
    view: Com,
    cap: (u32, u32),
    id: u64,
}

impl OverlayGpu {
    fn new(device: &Com) -> Result<OverlayGpu, String> {
        let mut g = OverlayGpu { vs: Com::null(), ps: Com::null(), blend: Com::null(), place: Com::null(), tex: Com::null(), view: Com::null(), cap: (0, 0), id: 0 };
        // SAFETY: ID3D11Device methods with valid bytecode and descriptions
        unsafe {
            let make_vs: unsafe extern "system" fn(*mut c_void, *const u8, usize, *mut c_void, *mut *mut c_void) -> i32 =
                device.method(slot::DEV_CREATE_VERTEX_SHADER);
            check(make_vs(device.0, OVERLAY_VS.as_ptr(), OVERLAY_VS.len(), null_mut(), &mut g.vs.0), "CreateVertexShader (subtitles)")?;
            let make_ps: unsafe extern "system" fn(*mut c_void, *const u8, usize, *mut c_void, *mut *mut c_void) -> i32 =
                device.method(slot::DEV_CREATE_PIXEL_SHADER);
            check(make_ps(device.0, OVERLAY_PS.as_ptr(), OVERLAY_PS.len(), null_mut(), &mut g.ps.0), "CreatePixelShader (subtitles)")?;
            let rt = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: 1,
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ZERO,
                DestBlendAlpha: D3D11_BLEND_ONE,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL,
            };
            let desc = D3D11_BLEND_DESC { AlphaToCoverageEnable: 0, IndependentBlendEnable: 0, RenderTarget: [rt; 8] };
            let make_blend: unsafe extern "system" fn(*mut c_void, *const D3D11_BLEND_DESC, *mut *mut c_void) -> i32 =
                device.method(slot::DEV_CREATE_BLEND_STATE);
            check(make_blend(device.0, &desc, &mut g.blend.0), "CreateBlendState (subtitles)")?;
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: 16,
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER,
                CPUAccessFlags: 0,
                MiscFlags: 0,
                StructureByteStride: 0,
            };
            let make: unsafe extern "system" fn(*mut c_void, *const D3D11_BUFFER_DESC, *const D3D11_SUBRESOURCE_DATA, *mut *mut c_void) -> i32 =
                device.method(slot::DEV_CREATE_BUFFER);
            check(make(device.0, &desc, null(), &mut g.place.0), "CreateBuffer (subtitle place)")?;
        }
        Ok(g)
    }

    /// Puts overlay `ov` in the texture (nothing to do when it is the one there already).
    fn upload(&mut self, device: &Com, ctx: &Com, ov: &crate::subs::live::Overlay) -> Hr {
        if self.id == ov.id && !self.tex.is_null() {
            return Ok(());
        }
        if self.tex.is_null() || self.cap.0 < ov.w || self.cap.1 < ov.h {
            let cap = (ov.w.max(self.cap.0).next_multiple_of(64), ov.h.max(self.cap.1).next_multiple_of(64));
            self.view = Com::null();
            self.tex = texture(device, cap, D3D11_USAGE_DYNAMIC, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_WRITE)?;
            self.cap = cap;
            // SAFETY: a view of a texture made with the shader resource binding (its own format, all of it)
            unsafe {
                let view: unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, *mut *mut c_void) -> i32 =
                    device.method(slot::DEV_CREATE_SHADER_RESOURCE_VIEW);
                check(view(device.0, self.tex.0, null(), &mut self.view.0), "CreateShaderResourceView (subtitles)")?;
            }
        }
        // SAFETY: the texture is mapped for writing; every row written lies inside its pitch and height (the overlay
        // fits the texture: grown above when it would not)
        unsafe {
            let map: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32, u32, *mut D3D11_MAPPED_SUBRESOURCE) -> i32 = ctx.method(slot::CTX_MAP);
            let mut m = D3D11_MAPPED_SUBRESOURCE { pData: null_mut(), RowPitch: 0, DepthPitch: 0 };
            check(map(ctx.0, self.tex.0, 0, D3D11_MAP_WRITE_DISCARD, 0, &mut m), "Map (subtitles)")?;
            let (pitch, row) = (m.RowPitch as usize, ov.w as usize * 4);
            let base = m.pData as *mut u8;
            if !base.is_null() && pitch >= row {
                for (y, src) in ov.px.chunks_exact(row).enumerate() {
                    std::slice::from_raw_parts_mut(base.add(y * pitch), row).copy_from_slice(src);
                }
            }
            unmap(ctx, &self.tex);
        }
        self.id = ov.id;
        Ok(())
    }
}

// ---- frames for the host (RP_HOST_FRAMES) -------------------------------------------------------------------------

/// Staging textures the frames for the host go through: one the host may be copying out of, the newest one
/// waiting, and one being drawn, so neither side ever waits for the other's copy.
pub const RING: usize = 3;

#[derive(Clone, Copy)]
struct Slot {
    /// The mapped staging texture's first row (null: nothing readable) and the octets from row to row.
    data: *const u8,
    pitch: usize,
    size: (u32, u32),
    pts: f64,
    seq: u64,
    preview: bool,
}

impl Slot {
    const EMPTY: Slot = Slot { data: null(), pitch: 0, size: (0, 0), pts: 0.0, seq: 0, preview: false };
}

struct Slots {
    ring: [Slot; RING],
    /// The newest frame, and the one the host is copying out of right now.
    latest: Option<usize>,
    reading: Option<usize>,
    /// Frames published so far (the last one's number), the number of the last one the host took, and how many
    /// were replaced by a newer one before the host took them.
    seq: u64,
    taken: u64,
    skipped: u64,
    /// The newest seek asked (Shared::asked's count; 0: none since the file was loaded): a frame drawn for an
    /// earlier one is not handed over. And how many such frames were held back.
    wanted: u64,
    held_back: u64,
}

// SAFETY: the pointers point into staging textures the render thread keeps mapped for as long as they are listed
// here; the host reads one only while it is marked `reading`, and the render thread neither draws into nor unmaps
// that one (`begin` skips it, `retire` waits for the mark to go)
unsafe impl Send for Slots {}

/// A frame for the host: its size (BGRA, rows top down, width * 4 octets each), time and number (1, 2, 3, ... in
/// the order they were drawn), how many frames were replaced by newer ones before the host took them so far, and
/// whether it is a seek's keyframe shown on the way to the seek's own frame (which follows).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct FrameInfo {
    pub width: u32,
    pub height: u32,
    pub pts: f64,
    pub seq: u64,
    pub skipped: u64,
    pub preview: bool,
}

/// Tells the host that a frame waits: on Windows an auto-reset event, elsewhere a file descriptor that can be read from
/// until the host comes for the frame (what event loops there watch).
pub struct Bell {
    #[cfg(windows)]
    event: Event,
    #[cfg(not(windows))]
    ends: Option<(std::os::unix::net::UnixStream, std::os::unix::net::UnixStream)>,
}

#[cfg(windows)]
impl Bell {
    fn new() -> Bell {
        Bell { event: Event::new() }
    }

    fn ring(&self) {
        self.event.set();
    }

    fn heard(&self) {}

    /// The event, or the descriptor.
    pub fn handle(&self) -> isize {
        self.event.0
    }
}

#[cfg(not(windows))]
impl Bell {
    fn new() -> Bell {
        let ends = std::os::unix::net::UnixStream::pair().ok().filter(|(a, b)| a.set_nonblocking(true).is_ok() && b.set_nonblocking(true).is_ok());
        Bell { ends }
    }

    fn ring(&self) {
        // (full: it rings already)
        if let Some((_, to)) = &self.ends {
            let _ = std::io::Write::write(&mut &*to, &[1]);
        }
    }

    /// The host is here: quiet until the next frame.
    fn heard(&self) {
        if let Some((from, _)) = &self.ends {
            while std::io::Read::read(&mut &*from, &mut [0; 256]).is_ok_and(|n| n == 256) {}
        }
    }

    /// The event, or the descriptor.
    pub fn handle(&self) -> isize {
        self.ends.as_ref().map_or(0, |(from, _)| std::os::fd::AsRawFd::as_raw_fd(from) as isize)
    }
}

/// The frames a session hands its host: only the newest is kept (a slow host skips frames, it never falls
/// behind). The render thread draws each picture scaled into a staging texture and leaves it mapped; the host's
/// copy out of it (`take`) is the only copy on the processor.
pub struct FrameOut {
    /// Rung whenever a new frame waits.
    pub bell: Bell,
    slots: Mutex<Slots>,
    done: Condvar,
    /// The box frames are scaled to fit, aspect kept and never above the video's own size (0: no limit).
    pub size: Mutex<(u32, u32)>,
}

impl FrameOut {
    pub fn new(size: (u32, u32)) -> FrameOut {
        FrameOut {
            bell: Bell::new(),
            slots: Mutex::new(Slots { ring: [Slot::EMPTY; RING], latest: None, reading: None, seq: 0, taken: 0, skipped: 0, wanted: 0, held_back: 0 }),
            done: Condvar::new(),
            size: Mutex::new(size),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Slots> {
        self.slots.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn box_size(&self) -> (u32, u32) {
        *self.size.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A ring slot the render thread may draw into (neither the newest frame nor the one being copied); what it
    /// held stops being readable.
    fn begin(&self) -> usize {
        let mut s = self.lock();
        let k = (0..RING).find(|&k| Some(k) != s.latest && Some(k) != s.reading).unwrap_or(0);
        s.ring[k] = Slot::EMPTY;
        k
    }

    /// Hands over the frame drawn into slot `k`; `drawn`: whether it is a seek's keyframe on the way to its frame (a
    /// preview), and the seek it was drawn for: held back when a newer one has been asked since.
    fn publish(&self, k: usize, data: *const u8, pitch: usize, size: (u32, u32), pts: f64, drawn: (bool, u64)) {
        let (preview, stamp) = drawn;
        {
            let mut s = self.lock();
            if stamp < s.wanted {
                s.held_back += 1;
                return;
            }
            s.seq += 1;
            if let Some(j) = s.latest {
                if s.ring[j].seq > s.taken && !s.ring[j].data.is_null() {
                    s.skipped += 1;
                }
            }
            s.ring[k] = Slot { data, pitch, size, pts, seq: s.seq, preview };
            s.latest = Some(k);
        }
        self.bell.ring();
    }

    /// Seek `n` was asked (0: a file was just loaded): frames drawn for an earlier one are not handed over from now
    /// on, and the one waiting (if the host is not copying it right now) is withdrawn, counted as replaced.
    pub fn want(&self, n: u64) {
        let mut s = self.lock();
        s.wanted = n;
        if let Some((k, slot)) = Self::waiting(&s) {
            if s.reading != Some(k) {
                s.taken = slot.seq;
                s.skipped += 1;
            }
        }
    }

    /// Frames held back because a newer seek was asked before they were drawn.
    #[cfg(test)]
    pub fn held_back(&self) -> u64 {
        self.lock().held_back
    }

    /// Nothing is readable any more (the render thread unmaps next): waits for a copy in progress to end.
    fn retire(&self) {
        let mut s = self.lock();
        while s.reading.is_some() {
            s = self.done.wait(s).unwrap_or_else(|e| e.into_inner());
        }
        s.latest = None;
        s.ring = [Slot::EMPTY; RING];
    }

    fn waiting(s: &Slots) -> Option<(usize, Slot)> {
        let k = s.latest?;
        let slot = s.ring[k];
        (!slot.data.is_null() && slot.seq > s.taken).then_some((k, slot))
    }

    /// The newest frame not taken yet, without taking it.
    #[cfg(test)]
    pub fn peek(&self) -> Option<FrameInfo> {
        let s = self.lock();
        Self::waiting(&s).map(|(_, f)| FrameInfo { width: f.size.0, height: f.size.1, pts: f.pts, seq: f.seq, skipped: s.skipped, preview: f.preview })
    }

    /// Frames drawn so far, and how many of them were replaced before the host took them.
    pub fn counts(&self) -> (u64, u64) {
        let s = self.lock();
        (s.seq, s.skipped)
    }

    /// Copies the newest frame not taken yet into `buf` (rows top down, width * 4 octets each, no padding).
    /// Ok(Some): copied and taken; Ok(None): no new frame; Err: `buf` is null or smaller than width * height * 4
    /// (the frame stays waiting).
    ///
    /// # Safety
    /// `buf` is null or has room for `cap` octets.
    pub unsafe fn take(&self, buf: *mut u8, cap: usize) -> Result<Option<FrameInfo>, FrameInfo> {
        self.bell.heard();
        let (slot, info) = {
            let mut s = self.lock();
            let Some((k, slot)) = Self::waiting(&s) else { return Ok(None) };
            let info = FrameInfo { width: slot.size.0, height: slot.size.1, pts: slot.pts, seq: slot.seq, skipped: s.skipped, preview: slot.preview };
            if buf.is_null() || cap < slot.size.0 as usize * slot.size.1 as usize * 4 {
                return Err(info);
            }
            s.reading = Some(k);
            (slot, info)
        };
        let row = slot.size.0 as usize * 4;
        for y in 0..slot.size.1 as usize {
            std::ptr::copy_nonoverlapping(slot.data.add(y * slot.pitch), buf.add(y * row), row);
        }
        {
            let mut s = self.lock();
            s.reading = None;
            s.taken = s.taken.max(slot.seq);
        }
        self.done.notify_all();
        Ok(Some(info))
    }
}

/// The render thread's side of the frames for the host: the render target the pictures are scaled into and the
/// ring of staging textures they are copied to (each with its size and whether it is mapped).
struct Host {
    out: std::sync::Arc<FrameOut>,
    target: Com,
    rtv: Com,
    size: (u32, u32),
    staging: [(Com, (u32, u32), bool); RING],
    /// A reference to the device's context (to unmap when dropped).
    context: Com,
}

impl Drop for Host {
    fn drop(&mut self) {
        self.out.retire();
        for (tex, _, mapped) in &mut self.staging {
            if *mapped {
                // SAFETY: a staging texture this thread mapped; nothing points into it any more (retired)
                unsafe { unmap(&self.context, tex) };
                *mapped = false;
            }
        }
    }
}

/// The largest size inside `boxed` (0: no limit) with the aspect of `frame`, never above `frame` itself.
pub fn fit_size(frame: (u32, u32), boxed: (u32, u32)) -> (u32, u32) {
    let (fw, fh) = (frame.0.max(1), frame.1.max(1));
    let bw = if boxed.0 == 0 { fw } else { boxed.0.min(fw) };
    let bh = if boxed.1 == 0 { fh } else { boxed.1.min(fh) };
    let s = (bw as f64 / fw as f64).min(bh as f64 / fh as f64).min(1.0);
    (((fw as f64 * s).round() as u32).clamp(1, fw), ((fh as f64 * s).round() as u32).clamp(1, fh))
}

/// A BGRA 2D texture.
fn texture(device: &Com, size: (u32, u32), usage: u32, bind: u32, cpu: u32) -> Result<Com, String> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: size.0.max(1),
        Height: size.1.max(1),
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: usage,
        BindFlags: bind,
        CPUAccessFlags: cpu,
        MiscFlags: 0,
    };
    let mut t = Com::null();
    // SAFETY: CreateTexture2D on a live device with a valid description and no initial data
    unsafe {
        let make: unsafe extern "system" fn(*mut c_void, *const D3D11_TEXTURE2D_DESC, *const c_void, *mut *mut c_void) -> i32 =
            device.method(slot::DEV_CREATE_TEXTURE2D);
        check(make(device.0, &desc, null(), &mut t.0), "CreateTexture2D (frames)")?;
    }
    Ok(t)
}

/// A BGRA texture the processor reads (a picture drawn off the screen is copied into it).
pub fn staging(device: &Com, size: (u32, u32)) -> Result<Com, String> {
    texture(device, size, D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ)
}

/// Maps a staging texture for reading (waits for the copy into it): its first row and the octets between rows.
///
/// # Safety
/// `tex` is a staging texture of the context's device, not mapped yet; only the render thread calls this.
pub unsafe fn map_read(context: &Com, tex: &Com) -> Result<(*const u8, usize), String> {
    let map: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32, u32, *mut D3D11_MAPPED_SUBRESOURCE) -> i32 = context.method(slot::CTX_MAP);
    let mut m = D3D11_MAPPED_SUBRESOURCE { pData: null_mut(), RowPitch: 0, DepthPitch: 0 };
    check(map(context.0, tex.0, 0, D3D11_MAP_READ, 0, &mut m), "Map (frames)")?;
    if m.pData.is_null() {
        return Err("Map (frames) gave no memory".into());
    }
    Ok((m.pData as *const u8, m.RowPitch as usize))
}

/// # Safety
/// `tex` is mapped by this context; nothing reads through the mapping any more.
pub unsafe fn unmap(context: &Com, tex: &Com) {
    let unmap: unsafe extern "system" fn(*mut c_void, *mut c_void, u32) = context.method(slot::CTX_UNMAP);
    unmap(context.0, tex.0, 0);
}

/// The vertex shader's turn as an immutable constant buffer.
fn turn_buffer(device: &Com, turn: &Turn) -> Result<Com, String> {
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: std::mem::size_of::<Turn>() as u32,
        Usage: D3D11_USAGE_IMMUTABLE,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER,
        CPUAccessFlags: 0,
        MiscFlags: 0,
        StructureByteStride: 0,
    };
    let data = D3D11_SUBRESOURCE_DATA { pSysMem: (turn as *const Turn).cast(), SysMemPitch: 0, SysMemSlicePitch: 0 };
    let mut cb = Com::null();
    // SAFETY: CreateBuffer with a 32-octet description and its initial data
    unsafe {
        let make: unsafe extern "system" fn(*mut c_void, *const D3D11_BUFFER_DESC, *const D3D11_SUBRESOURCE_DATA, *mut *mut c_void) -> i32 =
            device.method(slot::DEV_CREATE_BUFFER);
        check(make(device.0, &desc, &data, &mut cb.0), "CreateBuffer (turn)")?;
    }
    Ok(cb)
}

/// A flip-model swap chain for the window (DXGI factory taken from the device, so it is the same adapter),
/// at most one frame queued so a present lands on the next vertical blank.
pub fn swap_chain(dev: &Device, hwnd: HWND, (w, h): (u32, u32)) -> Result<Com, String> {
    if dev.adapter == crate::cpu3d::NAME {
        return Err("pictures drawn on the processor go to the host (RP_HOST_FRAMES), not to a window".into());
    }
    let mut swap = Com::null();
    // SAFETY: DXGI methods on live objects with valid descriptions
    unsafe {
        let dxgi_device = dev.device.query(&IID_IDXGIDEVICE).map_err(|hr| format!("IDXGIDevice ({hr:#x})"))?;
        if let Ok(d1) = dev.device.query(&IID_IDXGIDEVICE1) {
            let latency: unsafe extern "system" fn(*mut c_void, u32) -> i32 = d1.method(slot::DXGIDEV1_SET_MAXIMUM_FRAME_LATENCY);
            latency(d1.0, 1);
        }
        let mut adapter = Com::null();
        let get_adapter: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 = dxgi_device.method(slot::DXGIDEV_GET_ADAPTER);
        check(get_adapter(dxgi_device.0, &mut adapter.0), "GetAdapter")?;
        let mut factory = Com::null();
        let parent: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32 = adapter.method(slot::OBJ_GET_PARENT);
        check(parent(adapter.0, &IID_IDXGIFACTORY2, &mut factory.0), "IDXGIFactory2")?;
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: w,
            Height: h,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: 0,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: 0,
        };
        let make: unsafe extern "system" fn(
            *mut c_void,
            *mut c_void,
            HWND,
            *const DXGI_SWAP_CHAIN_DESC1,
            *const c_void,
            *mut c_void,
            *mut *mut c_void,
        ) -> i32 = factory.method(slot::FAC_CREATE_SWAP_CHAIN_FOR_HWND);
        check(make(factory.0, dev.device.0, hwnd, &desc, null(), null_mut(), &mut swap.0), "CreateSwapChainForHwnd")?;
        let assoc: unsafe extern "system" fn(*mut c_void, HWND, u32) -> i32 = factory.method(slot::FAC_MAKE_WINDOW_ASSOCIATION);
        assoc(factory.0, hwnd, DXGI_MWA_NO_ALT_ENTER);
    }
    Ok(swap)
}

impl Renderer {
    /// Shaders and the sampler: these need only the device, so they are made while the window and the first
    /// picture are still on their way.
    pub fn new(dev: Device) -> Result<Renderer, String> {
        let (mut vs, mut ps, mut sampler) = (Com::null(), Com::null(), Com::null());
        // SAFETY: ID3D11Device methods with valid bytecode and descriptions
        unsafe {
            let make_vs: unsafe extern "system" fn(*mut c_void, *const u8, usize, *mut c_void, *mut *mut c_void) -> i32 =
                dev.device.method(slot::DEV_CREATE_VERTEX_SHADER);
            check(make_vs(dev.device.0, VS.as_ptr(), VS.len(), null_mut(), &mut vs.0), "CreateVertexShader")?;
            let make_ps: unsafe extern "system" fn(*mut c_void, *const u8, usize, *mut c_void, *mut *mut c_void) -> i32 =
                dev.device.method(slot::DEV_CREATE_PIXEL_SHADER);
            check(make_ps(dev.device.0, PS.as_ptr(), PS.len(), null_mut(), &mut ps.0), "CreatePixelShader")?;
            let desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MipLODBias: 0.0,
                MaxAnisotropy: 1,
                ComparisonFunc: D3D11_COMPARISON_NEVER,
                BorderColor: [0.0; 4],
                MinLOD: 0.0,
                MaxLOD: f32::MAX,
            };
            let make_sampler: unsafe extern "system" fn(*mut c_void, *const D3D11_SAMPLER_DESC, *mut *mut c_void) -> i32 =
                dev.device.method(slot::DEV_CREATE_SAMPLER_STATE);
            check(make_sampler(dev.device.0, &desc, &mut sampler.0), "CreateSamplerState")?;
        }
        let turn = turn_buffer(&dev.device, &Turn::of(0))?;
        Ok(Renderer {
            dev,
            vs,
            ps,
            sampler,
            views: Vec::new(),
            constants: Com::null(),
            turn,
            degrees: 0,
            frame_size: (0, 0),
            sar: crate::shape::SQUARE,
            swap: Com::null(),
            output: Com::null(),
            no_output: false,
            size: (0, 0),
            host: None,
            preview: false,
            stamp: 0,
            subs: None,
            overlay: None,
        })
    }

    /// Frames for the host instead of a window: drawn scaled to fit the box `out` holds, handed over through it.
    pub fn attach_host(&mut self, out: std::sync::Arc<FrameOut>) {
        self.size = out.box_size();
        let context = self.dev.context.share();
        let staging = [(); RING].map(|_| (Com::null(), (0, 0), false));
        self.host = Some(Host { out, target: Com::null(), rtv: Com::null(), size: (0, 0), staging, context });
    }

    pub fn hosted(&self) -> bool {
        self.host.is_some()
    }

    /// The picture is shown turned `degrees` counter-clockwise (0, 90, 180, -90).
    pub fn set_turn(&mut self, degrees: i32) -> Hr {
        self.turn = turn_buffer(&self.dev.device, &Turn::of(degrees))?;
        self.degrees = degrees;
        Ok(())
    }

    /// Pictures are shown with stored pixels of this shape (width : height).
    pub fn set_sar(&mut self, sar: crate::shape::Sar) {
        self.sar = sar;
    }

    /// The picture's size as shown: at its display shape (the stored width scaled by the pixels' shape), turned.
    pub fn shown_size(&self) -> (u32, u32) {
        let (w, h) = crate::shape::display_size(self.frame_size.0, self.frame_size.1, self.sar);
        if sideways(self.degrees) { (h, w) } else { (w, h) }
    }

    /// shown_size unrounded (the picture fitted into a window exactly).
    fn shown_shape(&self) -> (f64, f64) {
        let (w, h) = (crate::shape::display_width(self.frame_size.0, self.sar), self.frame_size.1 as f64);
        if sideways(self.degrees) { (h, w) } else { (w, h) }
    }

    /// Draws decode surface `surface` (black for None) into `rtv` within the viewport (x, y, w, h).
    fn draw_picture(&self, rtv: &Com, surface: Option<u32>, vp: (f32, f32, f32, f32)) {
        let ctx = &self.dev.context;
        // SAFETY: device context methods on objects made by this device; arrays live across each call
        unsafe {
            let set_rt: unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void, *mut c_void) = ctx.method(slot::CTX_OM_SET_RENDER_TARGETS);
            set_rt(ctx.0, 1, &rtv.0, null_mut());
            let clear: unsafe extern "system" fn(*mut c_void, *mut c_void, *const [f32; 4]) = ctx.method(slot::CTX_CLEAR_RENDER_TARGET_VIEW);
            clear(ctx.0, rtv.0, &[0.0, 0.0, 0.0, 1.0]);
            if let Some((luma, chroma)) = surface.and_then(|s| self.views.get(s as usize)) {
                let (x, y, w, h) = vp;
                let vp = D3D11_VIEWPORT { TopLeftX: x, TopLeftY: y, Width: w, Height: h, MinDepth: 0.0, MaxDepth: 1.0 };
                let viewports: unsafe extern "system" fn(*mut c_void, u32, *const D3D11_VIEWPORT) = ctx.method(slot::CTX_RS_SET_VIEWPORTS);
                viewports(ctx.0, 1, &vp);
                let topology: unsafe extern "system" fn(*mut c_void, u32) = ctx.method(slot::CTX_IA_SET_PRIMITIVE_TOPOLOGY);
                topology(ctx.0, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                let layout: unsafe extern "system" fn(*mut c_void, *mut c_void) = ctx.method(slot::CTX_IA_SET_INPUT_LAYOUT);
                layout(ctx.0, null_mut());
                let vs: unsafe extern "system" fn(*mut c_void, *mut c_void, *const *mut c_void, u32) = ctx.method(slot::CTX_VS_SET_SHADER);
                vs(ctx.0, self.vs.0, null(), 0);
                let vcbs: unsafe extern "system" fn(*mut c_void, u32, u32, *const *mut c_void) = ctx.method(slot::CTX_VS_SET_CONSTANT_BUFFERS);
                vcbs(ctx.0, 1, 1, &self.turn.0);
                let ps: unsafe extern "system" fn(*mut c_void, *mut c_void, *const *mut c_void, u32) = ctx.method(slot::CTX_PS_SET_SHADER);
                ps(ctx.0, self.ps.0, null(), 0);
                let views = [luma.0, chroma.0];
                let srv: unsafe extern "system" fn(*mut c_void, u32, u32, *const *mut c_void) = ctx.method(slot::CTX_PS_SET_SHADER_RESOURCES);
                srv(ctx.0, 0, 2, views.as_ptr());
                let samplers: unsafe extern "system" fn(*mut c_void, u32, u32, *const *mut c_void) = ctx.method(slot::CTX_PS_SET_SAMPLERS);
                samplers(ctx.0, 0, 1, &self.sampler.0);
                let cbs: unsafe extern "system" fn(*mut c_void, u32, u32, *const *mut c_void) = ctx.method(slot::CTX_PS_SET_CONSTANT_BUFFERS);
                cbs(ctx.0, 0, 1, &self.constants.0);
                let draw: unsafe extern "system" fn(*mut c_void, u32, u32) = ctx.method(slot::CTX_DRAW);
                draw(ctx.0, 3, 0);
                // the decoder writes into these surfaces next: no view of them may stay bound
                let none = [null_mut::<c_void>(); 2];
                srv(ctx.0, 0, 2, none.as_ptr());
            }
        }
    }

    /// Draws decode surface `surface` scaled to `size` (all of it, the picture turned) into a render target of
    /// that size and copies it to `staging` (a BGRA staging texture of the same size). The render target is kept
    /// for the next call of the same size.
    /// With `subs_at` (the picture's time), the subtitle overlay for it is laid over it.
    pub fn draw_off_screen(&mut self, surface: Option<u32>, size: (u32, u32), staging: &Com, keep: &mut (Com, Com, (u32, u32)), subs_at: Option<f64>) -> Hr {
        if keep.0.is_null() || keep.2 != size {
            let tex = texture(&self.dev.device, size, D3D11_USAGE_DEFAULT, D3D11_BIND_RENDER_TARGET, 0)?;
            let mut rtv = Com::null();
            // SAFETY: a render target view of a texture made with the render target binding
            unsafe {
                let make_rtv: unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, *mut *mut c_void) -> i32 =
                    self.dev.device.method(slot::DEV_CREATE_RENDER_TARGET_VIEW);
                check(make_rtv(self.dev.device.0, tex.0, null(), &mut rtv.0), "CreateRenderTargetView (frames)")?;
            }
            *keep = (tex, rtv, size);
        }
        self.draw_picture(&keep.1, surface, (0.0, 0.0, size.0 as f32, size.1 as f32));
        if let Some(pts) = subs_at {
            self.draw_subs(&keep.1, (0.0, 0.0, size.0 as f32, size.1 as f32), pts, size.1 as f32)?;
        }
        let ctx = &self.dev.context;
        // SAFETY: both textures are this device's, of the same size and format; the target is unbound first
        unsafe {
            let set_rt: unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void, *mut c_void) = ctx.method(slot::CTX_OM_SET_RENDER_TARGETS);
            set_rt(ctx.0, 0, null(), null_mut());
            let copy: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void) = ctx.method(slot::CTX_COPY_RESOURCE);
            copy(ctx.0, staging.0, keep.0.0);
        }
        Ok(())
    }

    /// A picture for the host: scaled to fit its box, copied to a free staging texture of the ring, mapped, and
    /// published with its time.
    fn draw_host(&mut self, surface: Option<u32>, pts: f64) -> Hr {
        let Some(mut host) = self.host.take() else { return Ok(()) };
        let r = self.host_frame(&mut host, surface, pts);
        self.host = Some(host);
        r
    }

    fn host_frame(&mut self, host: &mut Host, surface: Option<u32>, pts: f64) -> Hr {
        let size = fit_size(self.shown_size(), self.size);
        let k = host.out.begin();
        {
            let (tex, made, mapped) = &mut host.staging[k];
            if *mapped {
                // SAFETY: mapped by this thread; `begin` made it unreadable and it is not being copied
                unsafe { unmap(&self.dev.context, tex) };
                *mapped = false;
            }
            if tex.is_null() || *made != size {
                *tex = staging(&self.dev.device, size)?;
                *made = size;
            }
        }
        let mut keep = (std::mem::replace(&mut host.target, Com::null()), std::mem::replace(&mut host.rtv, Com::null()), host.size);
        let drawn = self.draw_off_screen(surface, size, &host.staging[k].0, &mut keep, Some(pts));
        (host.target, host.rtv, host.size) = keep;
        drawn?;
        // SAFETY: the staging texture was just copied into and is not mapped
        let (data, pitch) = unsafe { map_read(&self.dev.context, &host.staging[k].0)? };
        host.staging[k].2 = true;
        host.out.publish(k, data, pitch, size, pts, (self.preview, self.stamp));
        Ok(())
    }

    /// Views of every slice of the decoder's texture array, and the colour constants.
    /// The device and its context (the software decoder's pictures are copied to a texture through them).
    pub fn device(&self) -> &Device {
        &self.dev
    }

    pub fn set_source(&mut self, texture: &Com, surfaces: u32, format: u32, colour: &Colour, visible: (u32, u32)) -> Hr {
        let planes = if format == DXGI_FORMAT_P010 { [DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R16G16_UNORM] } else { [DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM] };
        self.views.clear();
        // SAFETY: views of an existing NV12 array within its slice count; the constant buffer is 64 bytes
        unsafe {
            let view: unsafe extern "system" fn(*mut c_void, *mut c_void, *const D3D11_SHADER_RESOURCE_VIEW_DESC, *mut *mut c_void) -> i32 =
                self.dev.device.method(slot::DEV_CREATE_SHADER_RESOURCE_VIEW);
            for i in 0..surfaces {
                let mut pair = (Com::null(), Com::null());
                for (format, out) in [(planes[0], &mut pair.0), (planes[1], &mut pair.1)] {
                    let d = D3D11_SHADER_RESOURCE_VIEW_DESC {
                        Format: format,
                        ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2DARRAY,
                        MostDetailedMip: 0,
                        MipLevels: 1,
                        _union_rest: [i, 1], // FirstArraySlice, ArraySize
                    };
                    check(view(self.dev.device.0, texture.0, &d, &mut out.0), "CreateShaderResourceView (decode surface)")?;
                }
                self.views.push(pair);
            }
            let desc = D3D11_BUFFER_DESC {
                ByteWidth: std::mem::size_of::<Colour>() as u32,
                Usage: D3D11_USAGE_IMMUTABLE,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER,
                CPUAccessFlags: 0,
                MiscFlags: 0,
                StructureByteStride: 0,
            };
            let data = D3D11_SUBRESOURCE_DATA { pSysMem: (colour as *const Colour).cast(), SysMemPitch: 0, SysMemSlicePitch: 0 };
            let make: unsafe extern "system" fn(*mut c_void, *const D3D11_BUFFER_DESC, *const D3D11_SUBRESOURCE_DATA, *mut *mut c_void) -> i32 =
                self.dev.device.method(slot::DEV_CREATE_BUFFER);
            let mut cb = Com::null();
            check(make(self.dev.device.0, &desc, &data, &mut cb.0), "CreateBuffer (colour)")?;
            self.constants = cb;
        }
        self.frame_size = visible;
        Ok(())
    }

    /// A swap chain for the window (`swap_chain`).
    pub fn attach(&mut self, hwnd: HWND, w: u32, h: u32) -> Hr {
        let (w, h) = (w.max(1), h.max(1));
        self.swap = swap_chain(&self.dev, hwnd, (w, h))?;
        self.size = (w, h);
        Ok(())
    }

    /// Clears to black and draws decode surface `surface` scaled to fit (only the black for None), then
    /// presents (`sync` 1: on the next vertical blank). Frames for the host: the picture goes to the host instead,
    /// with its time `pts`.
    pub fn draw(&mut self, surface: Option<u32>, sync: u32, pts: f64) -> Hr {
        if self.host.is_some() {
            return self.draw_host(surface, pts);
        }
        let mut rtv = Com::null();
        // SAFETY: the swap chain's back buffer and a render target view of it, on this device
        unsafe {
            let mut buffer = Com::null();
            let get: unsafe extern "system" fn(*mut c_void, u32, *const GUID, *mut *mut c_void) -> i32 = self.swap.method(slot::SC_GET_BUFFER);
            check(get(self.swap.0, 0, &IID_ID3D11TEXTURE2D, &mut buffer.0), "GetBuffer")?;
            let make_rtv: unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, *mut *mut c_void) -> i32 =
                self.dev.device.method(slot::DEV_CREATE_RENDER_TARGET_VIEW);
            check(make_rtv(self.dev.device.0, buffer.0, null(), &mut rtv.0), "CreateRenderTargetView")?;
        }
        let (sw, sh) = self.shown_shape();
        let vp = fit(sw, sh, self.size.0, self.size.1);
        self.draw_picture(&rtv, surface, vp);
        let subs = self.draw_subs(&rtv, vp, pts, self.size.1 as f32);
        let ctx = &self.dev.context;
        // SAFETY: device context methods on objects made by this device
        unsafe {
            let present: unsafe extern "system" fn(*mut c_void, u32, u32) -> i32 = self.swap.method(slot::SC_PRESENT);
            check(present(self.swap.0, sync, 0), "Present")?;
            // the back buffer's view must not outlive this frame (ResizeBuffers needs every reference gone)
            let set_rt: unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void, *mut c_void) = ctx.method(slot::CTX_OM_SET_RENDER_TARGETS);
            set_rt(ctx.0, 0, null(), null_mut());
        }
        subs
    }

    /// Lays the subtitle overlay for the picture at `pts` (seconds) over the picture drawn into `rtv` within the
    /// viewport `vp` (x, y, w, h): drawn at the size the picture is shown at, by the subtitle thread.
    fn draw_subs(&mut self, rtv: &Com, vp: (f32, f32, f32, f32), pts: f64, target_h: f32) -> Hr {
        let Some(live) = self.subs.clone() else { return Ok(()) };
        let size = (vp.2.round().max(1.0) as u32, vp.3.round().max(1.0) as u32);
        let Some(ov) = live.overlay(crate::subs::live::ms_of(pts), size) else { return Ok(()) };
        if self.overlay.is_none() {
            self.overlay = Some(OverlayGpu::new(&self.dev.device)?);
        }
        let Some(g) = self.overlay.as_mut() else { return Ok(()) };
        g.upload(&self.dev.device, &self.dev.context, &ov)?;
        let (x, mut y) = (vp.0.round() + ov.x as f32, vp.1.round() + ov.y as f32);
        // above the host's controls while they show: up only as far as needed, never above the picture's top
        let above = target_h - live.lift() as f32;
        if y + ov.h as f32 > above {
            y = (above - ov.h as f32).max(vp.1.round()).min(y);
        }
        let ctx = &self.dev.context;
        // SAFETY: device context methods on objects made by this device; arrays live across each call
        unsafe {
            let set_rt: unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void, *mut c_void) = ctx.method(slot::CTX_OM_SET_RENDER_TARGETS);
            set_rt(ctx.0, 1, &rtv.0, null_mut());
            let vp = D3D11_VIEWPORT { TopLeftX: x, TopLeftY: y, Width: ov.w as f32, Height: ov.h as f32, MinDepth: 0.0, MaxDepth: 1.0 };
            let viewports: unsafe extern "system" fn(*mut c_void, u32, *const D3D11_VIEWPORT) = ctx.method(slot::CTX_RS_SET_VIEWPORTS);
            viewports(ctx.0, 1, &vp);
            let topology: unsafe extern "system" fn(*mut c_void, u32) = ctx.method(slot::CTX_IA_SET_PRIMITIVE_TOPOLOGY);
            topology(ctx.0, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            let layout: unsafe extern "system" fn(*mut c_void, *mut c_void) = ctx.method(slot::CTX_IA_SET_INPUT_LAYOUT);
            layout(ctx.0, null_mut());
            let vs: unsafe extern "system" fn(*mut c_void, *mut c_void, *const *mut c_void, u32) = ctx.method(slot::CTX_VS_SET_SHADER);
            vs(ctx.0, g.vs.0, null(), 0);
            let ps: unsafe extern "system" fn(*mut c_void, *mut c_void, *const *mut c_void, u32) = ctx.method(slot::CTX_PS_SET_SHADER);
            ps(ctx.0, g.ps.0, null(), 0);
            let place = [x, y, 0.0f32, 0.0];
            let update: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, *const c_void, *const c_void, u32, u32) = ctx.method(slot::CTX_UPDATE_SUBRESOURCE);
            update(ctx.0, g.place.0, 0, null(), place.as_ptr().cast(), 0, 0);
            let cbs: unsafe extern "system" fn(*mut c_void, u32, u32, *const *mut c_void) = ctx.method(slot::CTX_PS_SET_CONSTANT_BUFFERS);
            cbs(ctx.0, 0, 1, &g.place.0);
            let srv: unsafe extern "system" fn(*mut c_void, u32, u32, *const *mut c_void) = ctx.method(slot::CTX_PS_SET_SHADER_RESOURCES);
            srv(ctx.0, 0, 1, &g.view.0);
            let blend: unsafe extern "system" fn(*mut c_void, *mut c_void, *const [f32; 4], u32) = ctx.method(slot::CTX_OM_SET_BLEND_STATE);
            blend(ctx.0, g.blend.0, null(), 0xFFFF_FFFF);
            let draw: unsafe extern "system" fn(*mut c_void, u32, u32) = ctx.method(slot::CTX_DRAW);
            draw(ctx.0, 3, 0);
            // the picture's own draw blends nothing
            blend(ctx.0, null_mut(), null(), 0xFFFF_FFFF);
            let none = null_mut::<c_void>();
            srv(ctx.0, 0, 1, &none);
        }
        Ok(())
    }

    /// Waits for the next vertical blank of the window's monitor (frames for the host: of the adapter's first
    /// screen, the host's most likely); false when that can't be done.
    pub fn wait_vblank(&mut self) -> bool {
        // SAFETY: IDXGISwapChain::GetContainingOutput, IDXGIAdapter::EnumOutputs and IDXGIOutput::WaitForVBlank on
        // live objects
        unsafe {
            if self.output.is_null() && !self.swap.is_null() {
                let get: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 = self.swap.method(slot::SC_GET_CONTAINING_OUTPUT);
                let mut o = Com::null();
                if get(self.swap.0, &mut o.0) >= 0 {
                    self.output = o;
                }
            }
            if self.output.is_null() && self.host.is_some() && !self.no_output {
                self.no_output = true;
                if let Ok(dxgi_device) = self.dev.device.query(&IID_IDXGIDEVICE) {
                    let mut adapter = Com::null();
                    let get_adapter: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 = dxgi_device.method(slot::DXGIDEV_GET_ADAPTER);
                    if get_adapter(dxgi_device.0, &mut adapter.0) >= 0 {
                        let outputs: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32 = adapter.method(slot::ADAPTER_ENUM_OUTPUTS);
                        let mut o = Com::null();
                        if outputs(adapter.0, 0, &mut o.0) >= 0 && !o.is_null() {
                            self.output = o;
                            self.no_output = false;
                        }
                    }
                }
            }
            if self.output.is_null() {
                return false;
            }
            let wait: unsafe extern "system" fn(*mut c_void) -> i32 = self.output.method(slot::OUTPUT_WAIT_FOR_VBLANK);
            wait(self.output.0) >= 0
        }
    }

    /// Resizes the swap chain's buffers (frames for the host: the box they fit, 0 for no limit); false when
    /// the size is unchanged (nothing to redraw).
    pub fn resize(&mut self, w: u32, h: u32) -> Result<bool, String> {
        if self.host.is_some() {
            let before = fit_size(self.shown_size(), self.size);
            self.size = (w, h);
            return Ok(fit_size(self.shown_size(), self.size) != before);
        }
        let (w, h) = (w.max(1), h.max(1));
        if (w, h) == self.size {
            return Ok(false);
        }
        // SAFETY: no view of the back buffers is alive here (draw unbinds and drops them)
        unsafe {
            let clear_state: unsafe extern "system" fn(*mut c_void) = self.dev.context.method(slot::CTX_CLEAR_STATE);
            clear_state(self.dev.context.0);
            let flush: unsafe extern "system" fn(*mut c_void) = self.dev.context.method(slot::CTX_FLUSH);
            flush(self.dev.context.0);
            let resize: unsafe extern "system" fn(*mut c_void, u32, u32, u32, u32, u32) -> i32 = self.swap.method(slot::SC_RESIZE_BUFFERS);
            check(resize(self.swap.0, 0, w, h, 0, 0), "ResizeBuffers")?;
        }
        // the window may have moved to another monitor
        self.output = Com::null();
        self.size = (w, h);
        Ok(true)
    }
}

/// Lets the window thread ask for a show once the first frame is up (flags::SHOW_AFTER_PRESENT).
pub const MSG_SHOW: u32 = WM_APP + 1;

pub fn client_size(hwnd: HWND) -> (u32, u32) {
    let mut r = RECT::default();
    // SAFETY: one out-parameter
    unsafe { GetClientRect(hwnd, &mut r) };
    ((r.right - r.left).max(0) as u32, (r.bottom - r.top).max(0) as u32)
}

/// Where the picture goes in a window of `win_w` x `win_h`: the frame (its display shape, which need not be whole
/// pixels) scaled to fit, centred, aspect kept. Returns (x, y, w, h) in pixels.
pub fn fit(frame_w: f64, frame_h: f64, win_w: u32, win_h: u32) -> (f32, f32, f32, f32) {
    if frame_w <= 0.0 || frame_h <= 0.0 || win_w == 0 || win_h == 0 {
        return (0.0, 0.0, win_w as f32, win_h as f32);
    }
    let scale = (win_w as f64 / frame_w).min(win_h as f64 / frame_h);
    let (w, h) = ((frame_w * scale).round().min(win_w as f64), (frame_h * scale).round().min(win_h as f64));
    (((win_w as f64 - w) / 2.0).floor() as f32, ((win_h as f64 - h) / 2.0).floor() as f32, w as f32, h as f32)
}

/// A planar 4:2:0 picture of `w` x `h` (luma, then Cb, then Cr, each chroma plane ceil(w/2) x ceil(h/2); one octet a
/// sample, or two for 10 bits in 16-bit little-endian words: FFmpeg's yuv420p and yuv420p10le) packed into NV12 or
/// P010 rows in `dst`: luma row y at `y * pitch`, chroma row y (Cb and Cr interleaved, 10-bit samples shifted up 6
/// bits as P010 holds them) at `uv_at + y * uv_pitch`.
#[allow(clippy::too_many_arguments)]
pub fn pack_planar(src: &[u8], w: usize, h: usize, deep: bool, dst: &mut [u8], pitch: usize, uv_at: usize, uv_pitch: usize) {
    let bytes = if deep { 2 } else { 1 };
    let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
    let (row, crow) = (w * bytes, cw * bytes);
    let (cb, cr) = (w * h * bytes, (w * h + cw * ch) * bytes);
    for y in 0..h {
        let (s, d) = (&src[y * row..][..row], &mut dst[y * pitch..][..row]);
        if deep {
            crate::soft::simd::shift6(d, s, &[]);
        } else {
            d.copy_from_slice(s);
        }
    }
    for y in 0..ch {
        let (u, v) = (&src[cb + y * crow..][..crow], &src[cr + y * crow..][..crow]);
        let d = &mut dst[uv_at + y * uv_pitch..][..2 * crow];
        if deep {
            crate::soft::simd::shift6(d, u, v);
        } else {
            crate::soft::simd::interleave(d, u, v);
        }
    }
}

/// `pack_planar` into a tightly packed NV12 or P010 picture (as dxva::read_back_at gives them).
pub fn packed(src: &[u8], w: u32, h: u32, deep: bool) -> Vec<u8> {
    let (w, h) = (w as usize, h as usize);
    let bytes = if deep { 2 } else { 1 };
    let crow = w.div_ceil(2) * 2 * bytes;
    let mut out = vec![0u8; w * h * bytes + crow * h.div_ceil(2)];
    pack_planar(src, w, h, deep, &mut out, w * bytes, w * h * bytes, crow);
    out
}

/// The texture the software decoder's pictures are copied into for drawing: NV12 of the coded size, written
/// whole for each picture shown.
pub struct Upload {
    pub texture: Com,
    pub coded: (u32, u32),
    /// DXGI_FORMAT_NV12, or DXGI_FORMAT_P010 (FFmpeg's pictures of more than 8 bits).
    pub format: u32,
}

impl Upload {
    pub fn new(device: &Com, coded: (u32, u32)) -> Result<Upload, String> {
        Self::with_format(device, coded, DXGI_FORMAT_NV12)
    }

    /// A texture of `format` (NV12 or P010); `coded` must be even each way.
    pub fn with_format(device: &Com, coded: (u32, u32), format: u32) -> Result<Upload, String> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: coded.0,
            Height: coded.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_SHADER_RESOURCE,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE,
            MiscFlags: 0,
        };
        let mut texture = Com::null();
        // SAFETY: CreateTexture2D on a live device with a valid description and no initial data
        unsafe {
            let make: unsafe extern "system" fn(*mut c_void, *const D3D11_TEXTURE2D_DESC, *const c_void, *mut *mut c_void) -> i32 =
                device.method(slot::DEV_CREATE_TEXTURE2D);
            check(make(device.0, &desc, null(), &mut texture.0), "CreateTexture2D (software pictures)")?;
        }
        Ok(Upload { texture, coded, format })
    }

    /// Copies in a planar 4:2:0 picture of `w` x `h` (FFmpeg's yuv420p, or yuv420p10le for a P010 texture), its
    /// chroma interleaved on the way (`pack_planar`).
    pub fn write_planar(&self, context: &Com, data: &[u8], w: u32, h: u32) -> Hr {
        let deep = self.format == DXGI_FORMAT_P010;
        let bytes = if deep { 2 } else { 1 };
        let (w, h) = (w as usize, h as usize);
        let crow = w.div_ceil(2) * 2 * bytes;
        if data.len() < (w * h + 2 * w.div_ceil(2) * h.div_ceil(2)) * bytes || w > self.coded.0 as usize || h > self.coded.1 as usize {
            return Err(format!("a {w}x{h} picture of {} octets does not fit the {}x{} texture", data.len(), self.coded.0, self.coded.1));
        }
        // SAFETY: the texture is mapped for writing; the slice covers its luma rows and, from `coded.1` rows on, its
        // chroma rows (half as many), all `RowPitch` apart, which is what a mapped NV12 or P010 texture holds
        unsafe {
            let map: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32, u32, *mut D3D11_MAPPED_SUBRESOURCE) -> i32 =
                context.method(slot::CTX_MAP);
            let mut m = D3D11_MAPPED_SUBRESOURCE { pData: null_mut(), RowPitch: 0, DepthPitch: 0 };
            check(map(context.0, self.texture.0, 0, D3D11_MAP_WRITE_DISCARD, 0, &mut m), "Map (FFmpeg's pictures)")?;
            let pitch = m.RowPitch as usize;
            let base = m.pData as *mut u8;
            if !base.is_null() && pitch >= crow.max(w * bytes) {
                // up to the end of the last chroma row written
                let rows = self.coded.1 as usize + h.div_ceil(2);
                let dst = std::slice::from_raw_parts_mut(base, pitch * (rows - 1) + crow);
                pack_planar(data, w, h, deep, dst, pitch, pitch * self.coded.1 as usize, pitch);
                // the rest of each row zeroed: a discarded map hands back memory as it was left (on a pooled device,
                // a larger picture of the file before), and the card's sampling at the right edge reads past the
                // picture's width (a P010 picture after a larger one differed by 1 to 2 on its last column)
                let uv_at = pitch * self.coded.1 as usize;
                for y in 0..h {
                    dst[y * pitch + w * bytes..(y + 1) * pitch].fill(0);
                }
                let ch = h.div_ceil(2);
                for y in 0..ch.saturating_sub(1) {
                    dst[uv_at + y * pitch + crow..uv_at + (y + 1) * pitch].fill(0);
                }
                if ch > 0 && m.DepthPitch as usize >= uv_at + ch * pitch {
                    std::slice::from_raw_parts_mut(base.add(uv_at + (ch - 1) * pitch + crow), pitch - crow).fill(0);
                }
            }
            let unmap: unsafe extern "system" fn(*mut c_void, *mut c_void, u32) = context.method(slot::CTX_UNMAP);
            unmap(context.0, self.texture.0, 0);
        }
        Ok(())
    }

    /// Copies a picture in: `luma(row)` and `chroma(row)` give the rows of the coded picture (chroma as
    /// separate Cb and Cr rows of half the width).
    pub fn write<'a>(&self, context: &Com, luma: impl Fn(usize) -> &'a [u8], chroma: impl Fn(usize) -> (&'a [u8], &'a [u8])) -> Hr {
        let (w, h) = (self.coded.0 as usize, self.coded.1 as usize);
        // SAFETY: the texture is mapped for writing; every row written lies inside its pitch and height
        // (NV12: `h` luma rows, then `h / 2` rows of interleaved chroma, all `RowPitch` apart)
        unsafe {
            let map: unsafe extern "system" fn(*mut c_void, *mut c_void, u32, u32, u32, *mut D3D11_MAPPED_SUBRESOURCE) -> i32 =
                context.method(slot::CTX_MAP);
            let mut m = D3D11_MAPPED_SUBRESOURCE { pData: null_mut(), RowPitch: 0, DepthPitch: 0 };
            check(map(context.0, self.texture.0, 0, D3D11_MAP_WRITE_DISCARD, 0, &mut m), "Map (software pictures)")?;
            let pitch = m.RowPitch as usize;
            let base = m.pData as *mut u8;
            if !base.is_null() && pitch >= w {
                for y in 0..h {
                    let src = luma(y);
                    let n = src.len().min(w);
                    std::slice::from_raw_parts_mut(base.add(y * pitch), n).copy_from_slice(&src[..n]);
                }
                let uv = base.add(pitch * h);
                for y in 0..h / 2 {
                    let (cb, cr) = chroma(y);
                    let dst = std::slice::from_raw_parts_mut(uv.add(y * pitch), w);
                    crate::soft::simd::interleave(dst, cb, cr);
                }
            }
            let unmap: unsafe extern "system" fn(*mut c_void, *mut c_void, u32) = context.method(slot::CTX_UNMAP);
            unmap(context.0, self.texture.0, 0);
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// The pool and the warm-up lock are the process's: the tests that use them (or make devices, which go to the
    /// pool when dropped) run one at a time.
    pub(crate) static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

    #[test]
    fn planar_pictures_pack_into_nv12_and_p010_rows() {
        // odd sizes: chroma rounds up; samples counted so every one is told apart
        for (w, h) in [(5usize, 3usize), (4, 4), (33, 17)] {
            let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
            let n = w * h + 2 * cw * ch;
            let y = |x: usize, r: usize| (r * w + x) as u16;
            let u = |x: usize, r: usize| (w * h + r * cw + x) as u16;
            let v = |x: usize, r: usize| (w * h + cw * ch + r * cw + x) as u16;
            for deep in [false, true] {
                let sample = |i: u16| if deep { i % 1024 } else { i % 256 };
                let src: Vec<u8> = (0..n as u16).flat_map(|i| if deep { sample(i).to_le_bytes().to_vec() } else { vec![sample(i) as u8] }).collect();
                let got = packed(&src, w as u32, h as u32, deep);
                // the reference: NV12 / P010 written out sample by sample
                let mut want = Vec::new();
                let mut put = |s: u16| if deep { want.extend((s << 6).to_le_bytes()) } else { want.push(s as u8) };
                for r in 0..h {
                    for x in 0..w {
                        put(sample(y(x, r)));
                    }
                }
                for r in 0..ch {
                    for x in 0..cw {
                        put(sample(u(x, r)));
                        put(sample(v(x, r)));
                    }
                }
                assert_eq!(got, want, "{w}x{h} deep {deep}");
                // with pitches: rows land at their pitch, the gaps untouched
                let mut dst = vec![0xAAu8; 64 * (h + ch) * 2];
                let pitch = 64 * if deep { 2 } else { 1 };
                pack_planar(&src, w, h, deep, &mut dst, pitch, pitch * h, pitch);
                let b = if deep { 2 } else { 1 };
                assert_eq!(&dst[..w * b], &want[..w * b]);
                assert_eq!(dst[w * b], 0xAA);
                assert_eq!(&dst[pitch * h..pitch * h + 2 * cw * b], &want[w * h * b..w * h * b + 2 * cw * b]);
            }
        }
    }

    /// Frees the device waiting under `key`, if any (dropped as it is, it would go back to the pool).
    fn free_pooled(key: u32) {
        if let Some(mut d) = pooled(key) {
            d.pool = None;
        }
    }

    #[test]
    fn a_warm_device_waits_in_the_pool_for_the_next_session() {
        let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        // a key no other test makes devices under
        let f = flags::LEVEL_11_0 | flags::DRIVER_THREADS;
        let key = f & POOL_FLAGS;
        let waiting = || POOL.lock().unwrap().iter().filter(|(k, _)| *k == key).count();
        // the control: nothing waits under this key before the warm-up
        assert_eq!(waiting(), 0);
        assert_eq!(warm(f), Ok(true));
        assert_eq!(waiting(), 1);
        // one waits already: no second
        assert_eq!(warm(f), Ok(false));
        assert_eq!(waiting(), 1);
        let marks = std::cell::RefCell::new(Vec::new());
        let d = create_device(f, &|m| marks.borrow_mut().push(m.to_string())).unwrap();
        assert_eq!(marks.borrow().as_slice(), ["device reused"]);
        assert_eq!(waiting(), 0);
        // the control: a session that must not use the pool makes its own
        marks.borrow_mut().clear();
        drop(d);
        let own = create_device(f | flags::TEST_NO_DEVICE_POOL, &|m| marks.borrow_mut().push(m.to_string())).unwrap();
        assert!(!marks.borrow().iter().any(|m| m == "device reused"), "{:?}", marks.borrow());
        assert_eq!(waiting(), 1);
        drop(own);
        assert_eq!(waiting(), 1, "a device made outside the pool is freed, not kept");
        free_pooled(key);
    }

    #[test]
    fn a_session_opened_during_the_warm_up_takes_the_warm_device() {
        let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
        let f = flags::LEVEL_11_0 | flags::NO_VIDEO_SUPPORT | flags::DRIVER_THREADS;
        let key = f & POOL_FLAGS;
        // the warm-up in progress, held here so the order is certain
        let held = WARMING.lock().unwrap_or_else(|e| e.into_inner());
        let (tx, rx) = std::sync::mpsc::channel();
        let t = std::thread::spawn(move || {
            let marks = Mutex::new(Vec::new());
            let d = create_device(f, &|m| marks.lock().unwrap().push(m.to_string()));
            let ok = d.is_ok();
            if let Ok(mut d) = d {
                d.pool = None;
            }
            tx.send((ok, marks.into_inner().unwrap())).unwrap();
        });
        // the control: it waits while the warm-up runs (no device of its own made meanwhile)
        assert!(rx.recv_timeout(std::time::Duration::from_millis(300)).is_err());
        drop(make_device(f, &|_| {}).unwrap());
        drop(held);
        let (ok, marks) = rx.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        t.join().unwrap();
        assert!(ok);
        assert_eq!(marks, ["waiting for the warm-up", "device reused"]);
        assert!(POOL.lock().unwrap().iter().all(|(k, _)| *k != key));
    }

    #[test]
    fn frames_fit_their_box_never_above_the_video() {
        assert_eq!(fit_size((1280, 720), (960, 540)), (960, 540));
        assert_eq!(fit_size((1920, 1080), (960, 960)), (960, 540));
        assert_eq!(fit_size((1080, 1920), (960, 540)), (304, 540));
        // a box bigger than the video, or none: the video's own size
        assert_eq!(fit_size((1280, 720), (4000, 4000)), (1280, 720));
        assert_eq!(fit_size((1280, 720), (0, 0)), (1280, 720));
        assert_eq!(fit_size((1280, 720), (0, 360)), (640, 360));
        // the control: a box that fits the width only is not taken whole
        assert_ne!(fit_size((1280, 720), (960, 300)), (960, 300));
        assert_eq!(fit_size((1280, 720), (960, 300)), (533, 300));
    }

    #[test]
    fn turns_take_each_corner_where_it_shows() {
        let near = |a: (f32, f32), b: (f32, f32)| (a.0 - b.0).abs() < 1e-6 && (a.1 - b.1).abs() < 1e-6;
        // shown turned 90 counter-clockwise: the shown top left is the stored top right, the shown bottom left
        // the stored top left
        let t = Turn::of(90);
        assert!(near(t.apply(0.0, 0.0), (1.0, 0.0)) && near(t.apply(0.0, 1.0), (0.0, 0.0)) && near(t.apply(1.0, 0.0), (1.0, 1.0)));
        // 90 clockwise (-90): the shown top left is the stored bottom left
        let t = Turn::of(-90);
        assert!(near(t.apply(0.0, 0.0), (0.0, 1.0)) && near(t.apply(1.0, 0.0), (0.0, 0.0)) && near(t.apply(0.0, 1.0), (1.0, 1.0)));
        assert!(near(Turn::of(180).apply(0.25, 0.0), (0.75, 1.0)));
        assert!(near(Turn::of(0).apply(0.25, 0.5), (0.25, 0.5)));
        // the control: the two quarter turns are not the same
        assert!(!near(Turn::of(90).apply(0.0, 0.0), Turn::of(-90).apply(0.0, 0.0)));
        assert!(sideways(90) && sideways(-90) && !sideways(180) && !sideways(0));
        // the constant buffer is two float4s, as nv12.hlsl's Turn
        assert_eq!(std::mem::size_of::<Turn>(), 32);
    }

    /// The hand-over ring with memory standing in for mapped staging textures.
    #[test]
    fn frames_for_the_host_keep_the_newest_and_count_what_was_replaced() {
        let out = FrameOut::new((0, 0));
        let pics: Vec<Vec<u8>> = (0..6u8).map(|i| vec![i; 4 * 3 * 2]).collect();
        let mut buf = vec![0u8; 4 * 3 * 2];
        // SAFETY: `buf` has room for `cap` octets; the slot memory lives in `pics` for the whole test
        unsafe {
            assert_eq!(out.take(buf.as_mut_ptr(), buf.len()), Ok(None), "nothing drawn yet");
            let k = out.begin();
            out.publish(k, pics[1].as_ptr(), 4 * 3, (3, 2), 0.5, (false, 0));
            // a buffer too small: told the size, the frame stays waiting
            assert_eq!(out.take(buf.as_mut_ptr(), 5).unwrap_err().width, 3);
            assert_eq!(out.peek().map(|f| f.seq), Some(1));
            let got = out.take(buf.as_mut_ptr(), buf.len()).unwrap().unwrap();
            assert_eq!((got.width, got.height, got.pts, got.seq, got.skipped), (3, 2, 0.5, 1, 0));
            assert!(buf.iter().all(|&b| b == 1));
            assert_eq!(out.take(buf.as_mut_ptr(), buf.len()), Ok(None), "taken once only");
            // three drawn before the host looks: it gets the newest, two were replaced
            for (i, p) in pics.iter().enumerate().skip(2).take(3) {
                let k = out.begin();
                out.publish(k, p.as_ptr(), 4 * 3, (3, 2), i as f64, (false, 0));
            }
            let got = out.take(buf.as_mut_ptr(), buf.len()).unwrap().unwrap();
            assert_eq!((got.seq, got.skipped, got.pts), (4, 2, 4.0));
            assert!(buf.iter().all(|&b| b == 4), "the newest frame's octets");
            // rows are copied by pitch: a slot with padding between rows
            let padded: Vec<u8> = (0..2).flat_map(|y| [vec![9 + y as u8; 12], vec![0xEE; 4]].concat()).collect();
            let k = out.begin();
            out.publish(k, padded.as_ptr(), 16, (3, 2), 5.0, (false, 0));
            out.take(buf.as_mut_ptr(), buf.len()).unwrap().unwrap();
            assert_eq!((&buf[..12], &buf[12..]), (&[9u8; 12][..], &[10u8; 12][..]));
        }
        // the slot being copied and the newest are never handed out for drawing
        {
            let mut s = out.lock();
            s.reading = Some(0);
            s.latest = Some(1);
        }
        assert_eq!(out.begin(), 2);
        out.lock().reading = None;
        // retire: nothing readable afterwards; the control: before it, the newest is there
        assert!(out.lock().latest.is_some());
        out.retire();
        assert_eq!(out.peek(), None);
        assert_eq!(out.counts(), (5, 2));
    }

    /// After a seek is asked, nothing drawn for an earlier one reaches the host: the frame waiting is withdrawn and
    /// frames drawn for the older seek are held back; previews say so.
    #[test]
    fn frames_drawn_for_a_seek_a_newer_one_replaced_are_not_handed_over() {
        let out = FrameOut::new((0, 0));
        let pics: Vec<Vec<u8>> = (0..4u8).map(|i| vec![i; 4 * 3 * 2]).collect();
        let mut buf = vec![0u8; 4 * 3 * 2];
        // SAFETY: as above
        unsafe {
            // seek 1's keyframe (a preview), then its frame: the host gets the frame, told it is not a preview
            out.want(1);
            let k = out.begin();
            out.publish(k, pics[0].as_ptr(), 4 * 3, (3, 2), 0.0, (true, 1));
            assert_eq!(out.peek().map(|f| (f.pts, f.preview)), Some((0.0, true)));
            let k = out.begin();
            out.publish(k, pics[1].as_ptr(), 4 * 3, (3, 2), 0.5, (false, 1));
            let got = out.take(buf.as_mut_ptr(), buf.len()).unwrap().unwrap();
            assert_eq!((got.pts, got.preview, got.skipped), (0.5, false, 1));
            // drawn for seek 1, not taken yet: seek 2 withdraws it (counted as replaced)
            let k = out.begin();
            out.publish(k, pics[2].as_ptr(), 4 * 3, (3, 2), 0.6, (false, 1));
            assert!(out.peek().is_some(), "the control: before seek 2 it waits");
            out.want(2);
            assert_eq!(out.take(buf.as_mut_ptr(), buf.len()), Ok(None));
            // seek 1 still drawing after seek 2 was asked: held back; seek 2's own frame comes
            let k = out.begin();
            out.publish(k, pics[2].as_ptr(), 4 * 3, (3, 2), 0.7, (false, 1));
            assert_eq!((out.take(buf.as_mut_ptr(), buf.len()), out.held_back()), (Ok(None), 1));
            let k = out.begin();
            out.publish(k, pics[3].as_ptr(), 4 * 3, (3, 2), 2.0, (false, 2));
            let got = out.take(buf.as_mut_ptr(), buf.len()).unwrap().unwrap();
            assert_eq!((got.pts, got.seq, got.skipped), (2.0, 4, 2));
            assert!(buf.iter().all(|&b| b == 3));
            // a frame being copied out right now is not withdrawn (its copy began before the seek)
            let k = out.begin();
            out.publish(k, pics[0].as_ptr(), 4 * 3, (3, 2), 2.5, (false, 2));
            out.lock().reading = Some(k);
            out.want(3);
            assert!(out.peek().is_some());
            out.lock().reading = None;
            // a new file: its seeks count from 1 again
            out.want(0);
            let k = out.begin();
            out.publish(k, pics[1].as_ptr(), 4 * 3, (3, 2), 0.0, (false, 0));
            assert_eq!(out.peek().map(|f| f.pts), Some(0.0));
        }
        assert_eq!(out.counts(), (6, 3));
    }

    #[test]
    fn fit_keeps_the_aspect_and_centres() {
        assert_eq!(fit(1920.0, 1080.0, 1280, 720), (0.0, 0.0, 1280.0, 720.0));
        assert_eq!(fit(3840.0, 2160.0, 1280, 1000), (0.0, 140.0, 1280.0, 720.0));
        assert_eq!(fit(1920.0, 1080.0, 600, 1080), (0.0, 371.0, 600.0, 338.0));
        assert_eq!(fit(1080.0, 1920.0, 1280, 720), (437.0, 0.0, 405.0, 720.0));
        // a PAL DVD (720 x 576 stored, pixels 64:45): 1024 x 576 shown, 16:9 in a 16:9 window
        assert_eq!(fit(crate::shape::display_width(720, (64, 45)), 576.0, 1280, 720), (0.0, 0.0, 1280.0, 720.0));
        // an NTSC DVD (720 x 480, 32:27): 853.3 x 480, fills 1280 x 720 (the rounding never overshoots the window)
        assert_eq!(fit(crate::shape::display_width(720, (32, 27)), 480.0, 1280, 720), (0.0, 0.0, 1280.0, 720.0));
        // square pixels drawn as before: 720 x 576 at 1.25 : 1
        assert_eq!(fit(720.0, 576.0, 1280, 720), (190.0, 0.0, 900.0, 720.0));
    }

    fn apply(c: &Colour, y: f32, cb: f32, cr: f32) -> [f32; 3] {
        let v = [y, cb, cr, 1.0];
        let dot = |r: &[f32; 4]| r.iter().zip(&v).map(|(a, b)| a * b).sum::<f32>();
        [dot(&c.rows[0]), dot(&c.rows[1]), dot(&c.rows[2])]
    }

    #[test]
    fn colour_matrices_map_black_white_and_primaries() {
        let near = |a: [f32; 3], b: [f32; 3]| a.iter().zip(&b).all(|(x, y)| (x - y).abs() < 0.01);
        // limited range BT.709 (the default for 1080p): 16 is black, 235 is white, 128 is no colour
        let c = colour(2, false, (0, 0, 1920, 1080), (1920, 1088));
        assert!(near(apply(&c, 16.0 / 255.0, 0.502, 0.502), [0.0, 0.0, 0.0]));
        assert!(near(apply(&c, 235.0 / 255.0, 0.502, 0.502), [1.0, 1.0, 1.0]));
        // BT.709 red: Y 63, Cb 102, Cr 240
        assert!(near(apply(&c, 63.0 / 255.0, 102.0 / 255.0, 240.0 / 255.0), [1.0, 0.0, 0.0]));
        // BT.601 (SD default): red is Y 81, Cb 90, Cr 240
        let c = colour(2, false, (0, 0, 640, 480), (640, 480));
        assert!(near(apply(&c, 81.0 / 255.0, 90.0 / 255.0, 240.0 / 255.0), [1.0, 0.0, 0.0]));
        // full range: 0 black, 255 white
        let c = colour(1, true, (0, 0, 1920, 1080), (1920, 1088));
        assert!(near(apply(&c, 0.0, 128.0 / 255.0, 128.0 / 255.0), [0.0, 0.0, 0.0]));
        assert!(near(apply(&c, 1.0, 128.0 / 255.0, 128.0 / 255.0), [1.0, 1.0, 1.0]));
        // the visible part of a 1088-line coded picture
        assert_eq!(c.uv, [1.0, 1080.0 / 1088.0, 0.0, 0.0]);
    }
}
