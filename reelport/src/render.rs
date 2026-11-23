//! Direct3D 11 device, flip-model swap chain and the draw: each decoded picture is sampled straight out of
//! the decoder's NV12 texture array (an R8 view of the luma plane and an R8G8 view of the chroma plane per
//! array slice) and converted to RGB in the pixel shader with the stream's colour matrix and range.

use crate::dxva::check;
use crate::flags;
use crate::sys::*;
use std::ffi::c_void;
use std::ptr::{null, null_mut};

static VS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/nv12_vs.cso"));
static PS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/nv12_ps.cso"));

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
const POOL_FLAGS: u32 = flags::WARP | flags::NO_VIDEO_SUPPORT | flags::DRIVER_THREADS | flags::LEVEL_11_0 | flags::EXPLICIT_ADAPTER | flags::INTEGRATED_GPU;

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

/// Loads d3d11.dll (here, on this thread, so the driver load runs beside the window's creation) and creates
/// the device the flags ask for. `mark` adds moments to the trace.
pub fn create_device(f: u32, mark: &dyn Fn(&str)) -> Result<Device, String> {
    let key = f & POOL_FLAGS;
    if f & flags::TEST_NO_DEVICE_POOL == 0 {
        if let Some(d) = pooled(key) {
            mark("device reused");
            return Ok(d);
        }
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
        let mut driver = if f & flags::WARP != 0 { D3D_DRIVER_TYPE_WARP } else { D3D_DRIVER_TYPE_HARDWARE };
        if f & flags::INTEGRATED_GPU != 0 {
            adapter = intel_adapter()?;
            driver = D3D_DRIVER_TYPE_UNKNOWN;
            mark("adapter found");
        } else if f & flags::EXPLICIT_ADAPTER != 0 && f & flags::WARP == 0 {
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
        // WARP has no video decoding: with VIDEO_SUPPORT it fails with DXGI_ERROR_UNSUPPORTED
        if f & (flags::NO_VIDEO_SUPPORT | flags::WARP) == 0 {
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
}

/// The conversion for an H.264 stream: matrix_coefficients and video_full_range_flag from the VUI; when
/// the stream does not say, BT.709 for HD sizes (720 lines and up) and BT.601 below, limited range.
#[cfg(test)]
pub fn colour(matrix: u8, full_range: bool, visible: (u32, u32, u32, u32), coded: (u32, u32)) -> Colour {
    colour_bits(matrix, full_range, visible, coded, 8)
}

/// The same for `bits` per sample: 8 (NV12, sampled as R8/R8G8) or 10 (P010, sampled as R16/R16G16, the value
/// in the top 10 bits). A sample s in 0..1 is code value s * k, with k = 255 for 8 bits and 65535 / 64 for 10.
pub fn colour_bits(matrix: u8, full_range: bool, visible: (u32, u32, u32, u32), coded: (u32, u32), bits: u32) -> Colour {
    let (x, y, w, h) = visible;
    let (kr, kb) = match matrix {
        1 => (0.2126, 0.0722),
        4 => (0.30, 0.11),
        5 | 6 => (0.299, 0.114),
        7 => (0.212, 0.087),
        9 | 10 => (0.2627, 0.0593),
        _ if h >= 720 => (0.2126, 0.0722),
        _ => (0.299, 0.114),
    };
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
    }
}

pub struct Renderer {
    vs: Com,
    ps: Com,
    sampler: Com,
    /// Per decode surface: (luma view, chroma view).
    views: Vec<(Com, Com)>,
    constants: Com,
    frame_size: (u32, u32),
    swap: Com,
    output: Com,
    size: (u32, u32),
    /// Last, so it is dropped after everything made on it (it goes back to the pool).
    pub dev: Device,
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
        Ok(Renderer {
            dev,
            vs,
            ps,
            sampler,
            views: Vec::new(),
            constants: Com::null(),
            frame_size: (0, 0),
            swap: Com::null(),
            output: Com::null(),
            size: (0, 0),
        })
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

    /// A flip-model swap chain for the window (DXGI factory taken from the device, so it is the same adapter),
    /// at most one frame queued so a present lands on the next vertical blank.
    pub fn attach(&mut self, hwnd: HWND, w: u32, h: u32) -> Hr {
        let (w, h) = (w.max(1), h.max(1));
        // SAFETY: DXGI methods on live objects with valid descriptions
        unsafe {
            let dxgi_device = self.dev.device.query(&IID_IDXGIDEVICE).map_err(|hr| format!("IDXGIDevice ({hr:#x})"))?;
            if let Ok(d1) = self.dev.device.query(&IID_IDXGIDEVICE1) {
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
            check(make(factory.0, self.dev.device.0, hwnd, &desc, null(), null_mut(), &mut self.swap.0), "CreateSwapChainForHwnd")?;
            let assoc: unsafe extern "system" fn(*mut c_void, HWND, u32) -> i32 = factory.method(slot::FAC_MAKE_WINDOW_ASSOCIATION);
            assoc(factory.0, hwnd, DXGI_MWA_NO_ALT_ENTER);
        }
        self.size = (w, h);
        Ok(())
    }

    /// Clears to black and draws decode surface `surface` scaled to fit (only the black for None), then
    /// presents (`sync` 1: on the next vertical blank).
    pub fn draw(&mut self, surface: Option<u32>, sync: u32) -> Hr {
        let (dev, ctx) = (&self.dev.device, &self.dev.context);
        // SAFETY: device context methods on objects made by this device; arrays live across each call
        unsafe {
            let mut buffer = Com::null();
            let get: unsafe extern "system" fn(*mut c_void, u32, *const GUID, *mut *mut c_void) -> i32 = self.swap.method(slot::SC_GET_BUFFER);
            check(get(self.swap.0, 0, &IID_ID3D11TEXTURE2D, &mut buffer.0), "GetBuffer")?;
            let mut rtv = Com::null();
            let make_rtv: unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, *mut *mut c_void) -> i32 =
                dev.method(slot::DEV_CREATE_RENDER_TARGET_VIEW);
            check(make_rtv(dev.0, buffer.0, null(), &mut rtv.0), "CreateRenderTargetView")?;
            let set_rt: unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void, *mut c_void) = ctx.method(slot::CTX_OM_SET_RENDER_TARGETS);
            set_rt(ctx.0, 1, &rtv.0, null_mut());
            let clear: unsafe extern "system" fn(*mut c_void, *mut c_void, *const [f32; 4]) = ctx.method(slot::CTX_CLEAR_RENDER_TARGET_VIEW);
            clear(ctx.0, rtv.0, &[0.0, 0.0, 0.0, 1.0]);
            if let Some((luma, chroma)) = surface.and_then(|s| self.views.get(s as usize)) {
                let (x, y, w, h) = fit(self.frame_size.0, self.frame_size.1, self.size.0, self.size.1);
                let vp = D3D11_VIEWPORT { TopLeftX: x, TopLeftY: y, Width: w, Height: h, MinDepth: 0.0, MaxDepth: 1.0 };
                let viewports: unsafe extern "system" fn(*mut c_void, u32, *const D3D11_VIEWPORT) = ctx.method(slot::CTX_RS_SET_VIEWPORTS);
                viewports(ctx.0, 1, &vp);
                let topology: unsafe extern "system" fn(*mut c_void, u32) = ctx.method(slot::CTX_IA_SET_PRIMITIVE_TOPOLOGY);
                topology(ctx.0, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                let layout: unsafe extern "system" fn(*mut c_void, *mut c_void) = ctx.method(slot::CTX_IA_SET_INPUT_LAYOUT);
                layout(ctx.0, null_mut());
                let vs: unsafe extern "system" fn(*mut c_void, *mut c_void, *const *mut c_void, u32) = ctx.method(slot::CTX_VS_SET_SHADER);
                vs(ctx.0, self.vs.0, null(), 0);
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
            let present: unsafe extern "system" fn(*mut c_void, u32, u32) -> i32 = self.swap.method(slot::SC_PRESENT);
            check(present(self.swap.0, sync, 0), "Present")?;
            // the back buffer's view must not outlive this frame (ResizeBuffers needs every reference gone)
            set_rt(ctx.0, 0, null(), null_mut());
        }
        Ok(())
    }

    /// Waits for the next vertical blank of the window's monitor (false when that can't be done).
    pub fn wait_vblank(&mut self) -> bool {
        // SAFETY: IDXGISwapChain::GetContainingOutput and IDXGIOutput::WaitForVBlank on live objects
        unsafe {
            if self.output.is_null() && !self.swap.is_null() {
                let get: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 = self.swap.method(slot::SC_GET_CONTAINING_OUTPUT);
                let mut o = Com::null();
                if get(self.swap.0, &mut o.0) >= 0 {
                    self.output = o;
                }
            }
            if self.output.is_null() {
                return false;
            }
            let wait: unsafe extern "system" fn(*mut c_void) -> i32 = self.output.method(slot::OUTPUT_WAIT_FOR_VBLANK);
            wait(self.output.0) >= 0
        }
    }

    /// Resizes the swap chain's buffers; false when the size is unchanged (nothing to redraw).
    pub fn resize(&mut self, w: u32, h: u32) -> Result<bool, String> {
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

/// Where the picture goes in a window of `win_w` x `win_h`: the frame scaled to fit, centred, aspect kept.
/// Returns (x, y, w, h) in pixels.
pub fn fit(frame_w: u32, frame_h: u32, win_w: u32, win_h: u32) -> (f32, f32, f32, f32) {
    if frame_w == 0 || frame_h == 0 || win_w == 0 || win_h == 0 {
        return (0.0, 0.0, win_w as f32, win_h as f32);
    }
    let scale = (win_w as f32 / frame_w as f32).min(win_h as f32 / frame_h as f32);
    let (w, h) = ((frame_w as f32 * scale).round(), (frame_h as f32 * scale).round());
    (((win_w as f32 - w) / 2.0).floor(), ((win_h as f32 - h) / 2.0).floor(), w, h)
}

/// The texture the software decoder's pictures are copied into for drawing: NV12 of the coded size, written
/// whole for each picture shown.
pub struct Upload {
    pub texture: Com,
    coded: (u32, u32),
}

impl Upload {
    pub fn new(device: &Com, coded: (u32, u32)) -> Result<Upload, String> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: coded.0,
            Height: coded.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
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
        Ok(Upload { texture, coded })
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
mod tests {
    use super::*;

    #[test]
    fn fit_keeps_the_aspect_and_centres() {
        assert_eq!(fit(1920, 1080, 1280, 720), (0.0, 0.0, 1280.0, 720.0));
        assert_eq!(fit(3840, 2160, 1280, 1000), (0.0, 140.0, 1280.0, 720.0));
        assert_eq!(fit(1920, 1080, 600, 1080), (0.0, 371.0, 600.0, 338.0));
        assert_eq!(fit(1080, 1920, 1280, 720), (437.0, 0.0, 405.0, 720.0));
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
