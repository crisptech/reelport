//! The Win32, DXGI and Direct3D 11 pieces this library uses, declared by hand (no bindings crate).
//! COM methods are called through their vtable slot numbers, which follow the order of the methods in
//! the Windows SDK headers (d3d11.h, dxgi.h, dxgi1_2.h).

#![allow(non_snake_case, clippy::upper_case_acronyms)]

use std::ffi::c_void;

pub type HWND = isize;

#[repr(C)]
pub struct WNDCLASSEXW {
    pub cbSize: u32,
    pub style: u32,
    pub lpfnWndProc: unsafe extern "system" fn(HWND, u32, usize, isize) -> isize,
    pub cbClsExtra: i32,
    pub cbWndExtra: i32,
    pub hInstance: isize,
    pub hIcon: isize,
    pub hCursor: isize,
    pub hbrBackground: isize,
    pub lpszMenuName: *const u16,
    pub lpszClassName: *const u16,
    pub hIconSm: isize,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct RECT {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

#[repr(C)]
pub struct MSG {
    pub hwnd: HWND,
    pub message: u32,
    pub wParam: usize,
    pub lParam: isize,
    pub time: u32,
    pub pt: [i32; 2],
    pub lPrivate: u32,
}

pub const WS_OVERLAPPEDWINDOW: u32 = 0x00CF_0000;
pub const WS_EX_APPWINDOW: u32 = 0x0004_0000;
pub const WS_EX_NOREDIRECTIONBITMAP: u32 = 0x0020_0000;
pub const SW_SHOW: i32 = 5;
pub const WM_DESTROY: u32 = 0x0002;
pub const WM_SIZE: u32 = 0x0005;
pub const WM_CLOSE: u32 = 0x0010;
pub const WM_ERASEBKGND: u32 = 0x0014;
pub const WM_KEYDOWN: u32 = 0x0100;
pub const WM_APP: u32 = 0x8000;
pub const VK_ESCAPE: usize = 0x1B;
pub const VK_SPACE: usize = 0x20;
pub const IDC_ARROW: usize = 32512;
pub const BLACK_BRUSH: i32 = 4;
pub const SPI_GETWORKAREA: u32 = 0x0030;
pub const CS_HREDRAW: u32 = 0x0002;
pub const CS_VREDRAW: u32 = 0x0001;
pub const GWLP_USERDATA: i32 = -21;
pub const DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2: isize = -4;

#[link(name = "user32")]
extern "system" {
    pub fn RegisterClassExW(class: *const WNDCLASSEXW) -> u16;
    pub fn CreateWindowExW(
        ex_style: u32,
        class: *const u16,
        title: *const u16,
        style: u32,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        parent: HWND,
        menu: isize,
        instance: isize,
        param: *mut c_void,
    ) -> HWND;
    pub fn ShowWindow(hwnd: HWND, cmd: i32) -> i32;
    pub fn DestroyWindow(hwnd: HWND) -> i32;
    pub fn DefWindowProcW(hwnd: HWND, msg: u32, w: usize, l: isize) -> isize;
    pub fn GetMessageW(msg: *mut MSG, hwnd: HWND, min: u32, max: u32) -> i32;
    pub fn TranslateMessage(msg: *const MSG) -> i32;
    pub fn DispatchMessageW(msg: *const MSG) -> isize;
    pub fn PostMessageW(hwnd: HWND, msg: u32, w: usize, l: isize) -> i32;
    pub fn PostQuitMessage(code: i32);
    pub fn LoadCursorW(instance: isize, name: usize) -> isize;
    pub fn AdjustWindowRectEx(rect: *mut RECT, style: u32, menu: i32, ex_style: u32) -> i32;
    pub fn SystemParametersInfoW(action: u32, param: u32, data: *mut c_void, ini: u32) -> i32;
    pub fn GetClientRect(hwnd: HWND, rect: *mut RECT) -> i32;
    pub fn SetWindowLongPtrW(hwnd: HWND, index: i32, value: isize) -> isize;
    pub fn GetWindowLongPtrW(hwnd: HWND, index: i32) -> isize;
    pub fn SetThreadDpiAwarenessContext(context: isize) -> isize;
}

#[link(name = "gdi32")]
extern "system" {
    pub fn GetStockObject(kind: i32) -> isize;
}

#[link(name = "kernel32")]
extern "system" {
    pub fn GetModuleHandleW(name: *const u16) -> isize;
    pub fn LoadLibraryW(name: *const u16) -> isize;
    pub fn GetProcAddress(module: isize, name: *const u8) -> *mut c_void;
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

// ---- COM ----------------------------------------------------------------------------------------------------------
#[repr(C)]
pub struct GUID(pub u32, pub u16, pub u16, pub [u8; 8]);

pub const IID_IDXGIDEVICE: GUID = GUID(0x54ec77fa, 0x1377, 0x44e6, [0x8c, 0x32, 0x88, 0xfd, 0x5f, 0x44, 0xc8, 0x4c]);
pub const IID_IDXGIFACTORY1: GUID = GUID(0x770aae78, 0xf26f, 0x4dba, [0xa8, 0x29, 0x25, 0x3c, 0x83, 0xd1, 0xb3, 0x87]);
pub const IID_IDXGIFACTORY2: GUID = GUID(0x50c83a1c, 0xe072, 0x4c48, [0x87, 0xb0, 0x36, 0x30, 0xfa, 0x36, 0xa6, 0xd0]);
pub const IID_ID3D11TEXTURE2D: GUID = GUID(0x6f15aaf2, 0xd208, 0x4e89, [0x9a, 0xb4, 0x48, 0x95, 0x35, 0xd3, 0x4f, 0x9c]);

/// An owned COM pointer: released when dropped.
pub struct Com(pub *mut c_void);

// SAFETY: the Direct3D 11 device and DXGI objects used here are free-threaded; the immediate context is only
// ever used by the render thread that made it.
unsafe impl Send for Com {}

impl Com {
    pub fn null() -> Self {
        Com(std::ptr::null_mut())
    }

    pub fn is_null(&self) -> bool {
        self.0.is_null()
    }

    /// The function in vtable slot `index`.
    ///
    /// # Safety
    /// The pointer must be a live COM object whose vtable has that slot, and `F` its exact signature.
    pub unsafe fn method<F: Copy>(&self, index: usize) -> F {
        let vtbl = *(self.0 as *const *const *const c_void);
        let f = *vtbl.add(index);
        std::mem::transmute_copy(&f)
    }

    /// IUnknown::QueryInterface.
    pub fn query(&self, iid: &GUID) -> Result<Com, i32> {
        let mut out = std::ptr::null_mut();
        // SAFETY: slot 0 of every COM object
        let hr = unsafe {
            let f: unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32 = self.method(0);
            f(self.0, iid, &mut out)
        };
        if hr < 0 || out.is_null() {
            Err(hr)
        } else {
            Ok(Com(out))
        }
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: slot 2 is IUnknown::Release
            unsafe {
                let f: unsafe extern "system" fn(*mut c_void) -> u32 = self.method(2);
                f(self.0);
            }
        }
    }
}

// ---- Direct3D 11 and DXGI structures and constants ---------------------------------------------------------------
pub const D3D_DRIVER_TYPE_UNKNOWN: u32 = 0;
pub const D3D_DRIVER_TYPE_HARDWARE: u32 = 1;
pub const D3D_DRIVER_TYPE_WARP: u32 = 5;
pub const D3D_FEATURE_LEVEL_11_0: u32 = 0xb000;
pub const D3D_FEATURE_LEVEL_11_1: u32 = 0xb100;
pub const D3D11_SDK_VERSION: u32 = 7;
pub const D3D11_CREATE_DEVICE_SINGLETHREADED: u32 = 0x1;
pub const D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS: u32 = 0x8;
pub const D3D11_CREATE_DEVICE_BGRA_SUPPORT: u32 = 0x20;
pub const D3D11_CREATE_DEVICE_VIDEO_SUPPORT: u32 = 0x800;

pub const DXGI_FORMAT_R8G8_UNORM: u32 = 49;
pub const DXGI_FORMAT_R8_UNORM: u32 = 61;
pub const DXGI_FORMAT_B8G8R8A8_UNORM: u32 = 87;
pub const DXGI_FORMAT_NV12: u32 = 103;
pub const DXGI_USAGE_RENDER_TARGET_OUTPUT: u32 = 0x20;
pub const DXGI_SCALING_STRETCH: u32 = 0;
pub const DXGI_SWAP_EFFECT_FLIP_DISCARD: u32 = 4;
pub const DXGI_ALPHA_MODE_IGNORE: u32 = 3;
pub const DXGI_MWA_NO_ALT_ENTER: u32 = 2;

pub const D3D11_USAGE_IMMUTABLE: u32 = 1;
pub const D3D11_BIND_SHADER_RESOURCE: u32 = 0x8;
pub const D3D11_SRV_DIMENSION_TEXTURE2D: u32 = 4;
pub const D3D11_FILTER_MIN_MAG_MIP_LINEAR: u32 = 0x15;
pub const D3D11_TEXTURE_ADDRESS_CLAMP: u32 = 3;
pub const D3D11_COMPARISON_NEVER: u32 = 1;
pub const D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST: u32 = 4;

#[repr(C)]
pub struct DXGI_SAMPLE_DESC {
    pub Count: u32,
    pub Quality: u32,
}

#[repr(C)]
pub struct D3D11_TEXTURE2D_DESC {
    pub Width: u32,
    pub Height: u32,
    pub MipLevels: u32,
    pub ArraySize: u32,
    pub Format: u32,
    pub SampleDesc: DXGI_SAMPLE_DESC,
    pub Usage: u32,
    pub BindFlags: u32,
    pub CPUAccessFlags: u32,
    pub MiscFlags: u32,
}

#[repr(C)]
pub struct D3D11_SUBRESOURCE_DATA {
    pub pSysMem: *const c_void,
    pub SysMemPitch: u32,
    pub SysMemSlicePitch: u32,
}

/// D3D11_SHADER_RESOURCE_VIEW_DESC with the Texture2D member of its union (the union is 16 bytes).
#[repr(C)]
pub struct D3D11_SHADER_RESOURCE_VIEW_DESC {
    pub Format: u32,
    pub ViewDimension: u32,
    pub MostDetailedMip: u32,
    pub MipLevels: u32,
    pub _union_rest: [u32; 2],
}

#[repr(C)]
pub struct D3D11_SAMPLER_DESC {
    pub Filter: u32,
    pub AddressU: u32,
    pub AddressV: u32,
    pub AddressW: u32,
    pub MipLODBias: f32,
    pub MaxAnisotropy: u32,
    pub ComparisonFunc: u32,
    pub BorderColor: [f32; 4],
    pub MinLOD: f32,
    pub MaxLOD: f32,
}

#[repr(C)]
pub struct D3D11_VIEWPORT {
    pub TopLeftX: f32,
    pub TopLeftY: f32,
    pub Width: f32,
    pub Height: f32,
    pub MinDepth: f32,
    pub MaxDepth: f32,
}

#[repr(C)]
pub struct DXGI_SWAP_CHAIN_DESC1 {
    pub Width: u32,
    pub Height: u32,
    pub Format: u32,
    pub Stereo: i32,
    pub SampleDesc: DXGI_SAMPLE_DESC,
    pub BufferUsage: u32,
    pub BufferCount: u32,
    pub Scaling: u32,
    pub SwapEffect: u32,
    pub AlphaMode: u32,
    pub Flags: u32,
}

/// Vtable slots used here.
pub mod slot {
    // ID3D11Device
    pub const DEV_CREATE_TEXTURE2D: usize = 5;
    pub const DEV_CREATE_SHADER_RESOURCE_VIEW: usize = 7;
    pub const DEV_CREATE_RENDER_TARGET_VIEW: usize = 9;
    pub const DEV_CREATE_VERTEX_SHADER: usize = 12;
    pub const DEV_CREATE_PIXEL_SHADER: usize = 15;
    pub const DEV_CREATE_SAMPLER_STATE: usize = 23;
    // ID3D11DeviceContext
    pub const CTX_PS_SET_SHADER_RESOURCES: usize = 8;
    pub const CTX_PS_SET_SHADER: usize = 9;
    pub const CTX_PS_SET_SAMPLERS: usize = 10;
    pub const CTX_VS_SET_SHADER: usize = 11;
    pub const CTX_DRAW: usize = 13;
    pub const CTX_IA_SET_INPUT_LAYOUT: usize = 17;
    pub const CTX_IA_SET_PRIMITIVE_TOPOLOGY: usize = 24;
    pub const CTX_OM_SET_RENDER_TARGETS: usize = 33;
    pub const CTX_RS_SET_VIEWPORTS: usize = 44;
    pub const CTX_CLEAR_RENDER_TARGET_VIEW: usize = 50;
    pub const CTX_CLEAR_STATE: usize = 110;
    pub const CTX_FLUSH: usize = 111;
    // IDXGIObject
    pub const OBJ_GET_PARENT: usize = 6;
    // IDXGIDevice
    pub const DXGIDEV_GET_ADAPTER: usize = 7;
    // IDXGIFactory, IDXGIFactory1, IDXGIFactory2
    pub const FAC_MAKE_WINDOW_ASSOCIATION: usize = 8;
    pub const FAC_ENUM_ADAPTERS1: usize = 12;
    pub const FAC_CREATE_SWAP_CHAIN_FOR_HWND: usize = 15;
    // IDXGISwapChain
    pub const SC_PRESENT: usize = 8;
    pub const SC_GET_BUFFER: usize = 9;
    pub const SC_RESIZE_BUFFERS: usize = 13;
}

pub type D3D11CreateDevice = unsafe extern "system" fn(
    adapter: *mut c_void,
    driver: u32,
    software: isize,
    flags: u32,
    levels: *const u32,
    count: u32,
    sdk: u32,
    device: *mut *mut c_void,
    level: *mut u32,
    context: *mut *mut c_void,
) -> i32;

pub type CreateDXGIFactory1 = unsafe extern "system" fn(iid: *const GUID, factory: *mut *mut c_void) -> i32;
