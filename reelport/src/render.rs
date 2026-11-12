//! Direct3D 11 device, flip-model swap chain and the NV12 draw.

use crate::frame::{self, Format, Frame};
use crate::sys::*;
use crate::{flags, Shared};
use std::ffi::c_void;
use std::ptr::{null, null_mut};

static VS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/nv12_vs.cso"));
static PS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/nv12_ps.cso"));

type Hr = Result<(), String>;

fn check(hr: i32, what: &str) -> Hr {
    if hr < 0 {
        Err(format!("{what} failed ({:#010x})", hr as u32))
    } else {
        Ok(())
    }
}

pub struct Device {
    pub device: Com,
    pub context: Com,
}

/// Loads d3d11.dll (here, on this thread, so the driver load runs beside the window's creation) and creates
/// the device the flags ask for.
pub fn create_device(shared: &Shared) -> Result<Device, String> {
    let f = shared.flags;
    // SAFETY: system DLLs loaded by name; the function pointers are the documented exports
    unsafe {
        let d3d11 = LoadLibraryW(wide("d3d11.dll").as_ptr());
        if d3d11 == 0 {
            return Err("d3d11.dll not found".into());
        }
        let p = GetProcAddress(d3d11, b"D3D11CreateDevice\0".as_ptr());
        if p.is_null() {
            return Err("D3D11CreateDevice not found".into());
        }
        let create: D3D11CreateDevice = std::mem::transmute(p);
        shared.mark("d3d11.dll loaded");
        let mut adapter = Com::null();
        let mut driver = if f & flags::WARP != 0 { D3D_DRIVER_TYPE_WARP } else { D3D_DRIVER_TYPE_HARDWARE };
        if f & flags::EXPLICIT_ADAPTER != 0 && f & flags::WARP == 0 {
            let dxgi = LoadLibraryW(wide("dxgi.dll").as_ptr());
            let p = GetProcAddress(dxgi, b"CreateDXGIFactory1\0".as_ptr());
            if p.is_null() {
                return Err("CreateDXGIFactory1 not found".into());
            }
            let make: CreateDXGIFactory1 = std::mem::transmute(p);
            let mut factory = Com::null();
            check(make(&IID_IDXGIFACTORY1, &mut factory.0), "CreateDXGIFactory1")?;
            let enum1: unsafe extern "system" fn(*mut c_void, u32, *mut *mut c_void) -> i32 =
                factory.method(slot::FAC_ENUM_ADAPTERS1);
            check(enum1(factory.0, 0, &mut adapter.0), "EnumAdapters1")?;
            driver = D3D_DRIVER_TYPE_UNKNOWN;
            shared.mark("adapter found");
        }
        let mut cflags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
        // WARP has no video decoding: with VIDEO_SUPPORT it fails with DXGI_ERROR_UNSUPPORTED
        if f & (flags::NO_VIDEO_SUPPORT | flags::WARP) == 0 {
            cflags |= D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
        }
        if f & flags::NO_DRIVER_THREADS != 0 {
            cflags |= D3D11_CREATE_DEVICE_SINGLETHREADED | D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS;
        }
        let levels: &[u32] = if f & flags::LEVEL_11_0 != 0 {
            &[D3D_FEATURE_LEVEL_11_0]
        } else {
            &[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]
        };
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
        Ok(Device { device, context })
    }
}

pub struct Renderer {
    dev: Device,
    vs: Com,
    ps: Com,
    sampler: Com,
    luma: Com,
    chroma: Com,
    frame_size: (u32, u32),
    swap: Com,
    size: (u32, u32),
}

impl Renderer {
    /// Shaders and the sampler: these need only the device, so they are made while the window and frame are
    /// still on their way.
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
            luma: Com::null(),
            chroma: Com::null(),
            frame_size: (0, 0),
            swap: Com::null(),
            size: (0, 0),
        })
    }

    /// The frame as one immutable NV12 texture with a luma (R8) and a chroma (R8G8) view, as a hardware decoder
    /// hands frames over.
    pub fn upload(&mut self, f: &Frame) -> Hr {
        if f.format != Format::Nv12 {
            return Err("the spike draws NV12 frames only".into());
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: f.width,
            Height: f.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_IMMUTABLE,
            BindFlags: D3D11_BIND_SHADER_RESOURCE,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let data = D3D11_SUBRESOURCE_DATA { pSysMem: f.pixels().as_ptr().cast(), SysMemPitch: f.width, SysMemSlicePitch: 0 };
        let mut tex = Com::null();
        // SAFETY: the pixel buffer holds both planes back to back (checked by frame::parse_header)
        unsafe {
            let make: unsafe extern "system" fn(
                *mut c_void,
                *const D3D11_TEXTURE2D_DESC,
                *const D3D11_SUBRESOURCE_DATA,
                *mut *mut c_void,
            ) -> i32 = self.dev.device.method(slot::DEV_CREATE_TEXTURE2D);
            check(make(self.dev.device.0, &desc, &data, &mut tex.0), "CreateTexture2D (NV12)")?;
            let view: unsafe extern "system" fn(
                *mut c_void,
                *mut c_void,
                *const D3D11_SHADER_RESOURCE_VIEW_DESC,
                *mut *mut c_void,
            ) -> i32 = self.dev.device.method(slot::DEV_CREATE_SHADER_RESOURCE_VIEW);
            for (format, out) in [(DXGI_FORMAT_R8_UNORM, &mut self.luma), (DXGI_FORMAT_R8G8_UNORM, &mut self.chroma)] {
                let d = D3D11_SHADER_RESOURCE_VIEW_DESC {
                    Format: format,
                    ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
                    MostDetailedMip: 0,
                    MipLevels: 1,
                    _union_rest: [0; 2],
                };
                let mut v = Com::null();
                check(view(self.dev.device.0, tex.0, &d, &mut v.0), "CreateShaderResourceView")?;
                *out = v;
            }
        }
        self.frame_size = (f.width, f.height);
        Ok(())
    }

    /// A flip-model swap chain for the window (DXGI factory taken from the device, so it is the same adapter).
    pub fn attach(&mut self, hwnd: HWND, w: u32, h: u32) -> Hr {
        let (w, h) = (w.max(1), h.max(1));
        // SAFETY: DXGI methods on live objects with valid descriptions
        unsafe {
            let dxgi_device = self.dev.device.query(&IID_IDXGIDEVICE).map_err(|hr| format!("IDXGIDevice ({hr:#x})"))?;
            let mut adapter = Com::null();
            let get_adapter: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 =
                dxgi_device.method(slot::DXGIDEV_GET_ADAPTER);
            check(get_adapter(dxgi_device.0, &mut adapter.0), "GetAdapter")?;
            let mut factory = Com::null();
            let parent: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32 =
                adapter.method(slot::OBJ_GET_PARENT);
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
            let assoc: unsafe extern "system" fn(*mut c_void, HWND, u32) -> i32 =
                factory.method(slot::FAC_MAKE_WINDOW_ASSOCIATION);
            assoc(factory.0, hwnd, DXGI_MWA_NO_ALT_ENTER);
        }
        self.size = (w, h);
        Ok(())
    }

    /// Clears to black and draws the frame scaled to fit (only the black when `black`), then presents.
    pub fn draw(&mut self, black: bool, sync: u32) -> Hr {
        let (dev, ctx) = (&self.dev.device, &self.dev.context);
        // SAFETY: device context methods on objects made by this device; arrays live across each call
        unsafe {
            let mut buffer = Com::null();
            let get: unsafe extern "system" fn(*mut c_void, u32, *const GUID, *mut *mut c_void) -> i32 =
                self.swap.method(slot::SC_GET_BUFFER);
            check(get(self.swap.0, 0, &IID_ID3D11TEXTURE2D, &mut buffer.0), "GetBuffer")?;
            let mut rtv = Com::null();
            let make_rtv: unsafe extern "system" fn(*mut c_void, *mut c_void, *const c_void, *mut *mut c_void) -> i32 =
                dev.method(slot::DEV_CREATE_RENDER_TARGET_VIEW);
            check(make_rtv(dev.0, buffer.0, null(), &mut rtv.0), "CreateRenderTargetView")?;
            let set_rt: unsafe extern "system" fn(*mut c_void, u32, *const *mut c_void, *mut c_void) =
                ctx.method(slot::CTX_OM_SET_RENDER_TARGETS);
            set_rt(ctx.0, 1, &rtv.0, null_mut());
            let clear: unsafe extern "system" fn(*mut c_void, *mut c_void, *const [f32; 4]) =
                ctx.method(slot::CTX_CLEAR_RENDER_TARGET_VIEW);
            clear(ctx.0, rtv.0, &[0.0, 0.0, 0.0, 1.0]);
            if !black && !self.luma.is_null() {
                let (x, y, w, h) = frame::fit(self.frame_size.0, self.frame_size.1, self.size.0, self.size.1);
                let vp = D3D11_VIEWPORT { TopLeftX: x, TopLeftY: y, Width: w, Height: h, MinDepth: 0.0, MaxDepth: 1.0 };
                let viewports: unsafe extern "system" fn(*mut c_void, u32, *const D3D11_VIEWPORT) =
                    ctx.method(slot::CTX_RS_SET_VIEWPORTS);
                viewports(ctx.0, 1, &vp);
                let topology: unsafe extern "system" fn(*mut c_void, u32) = ctx.method(slot::CTX_IA_SET_PRIMITIVE_TOPOLOGY);
                topology(ctx.0, D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
                let layout: unsafe extern "system" fn(*mut c_void, *mut c_void) = ctx.method(slot::CTX_IA_SET_INPUT_LAYOUT);
                layout(ctx.0, null_mut());
                let vs: unsafe extern "system" fn(*mut c_void, *mut c_void, *const *mut c_void, u32) =
                    ctx.method(slot::CTX_VS_SET_SHADER);
                vs(ctx.0, self.vs.0, null(), 0);
                let ps: unsafe extern "system" fn(*mut c_void, *mut c_void, *const *mut c_void, u32) =
                    ctx.method(slot::CTX_PS_SET_SHADER);
                ps(ctx.0, self.ps.0, null(), 0);
                let views = [self.luma.0, self.chroma.0];
                let srv: unsafe extern "system" fn(*mut c_void, u32, u32, *const *mut c_void) =
                    ctx.method(slot::CTX_PS_SET_SHADER_RESOURCES);
                srv(ctx.0, 0, 2, views.as_ptr());
                let samplers: unsafe extern "system" fn(*mut c_void, u32, u32, *const *mut c_void) =
                    ctx.method(slot::CTX_PS_SET_SAMPLERS);
                samplers(ctx.0, 0, 1, &self.sampler.0);
                let draw: unsafe extern "system" fn(*mut c_void, u32, u32) = ctx.method(slot::CTX_DRAW);
                draw(ctx.0, 3, 0);
            }
            let present: unsafe extern "system" fn(*mut c_void, u32, u32) -> i32 = self.swap.method(slot::SC_PRESENT);
            check(present(self.swap.0, sync, 0), "Present")?;
            // the back buffer's view must not outlive this frame (ResizeBuffers needs every reference gone)
            set_rt(ctx.0, 0, null(), null_mut());
        }
        Ok(())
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
            let resize: unsafe extern "system" fn(*mut c_void, u32, u32, u32, u32, u32) -> i32 =
                self.swap.method(slot::SC_RESIZE_BUFFERS);
            check(resize(self.swap.0, 0, w, h, 0, 0), "ResizeBuffers")?;
        }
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
