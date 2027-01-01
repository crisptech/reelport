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
#[derive(Default, Clone, Copy)]
pub struct POINT {
    pub x: i32,
    pub y: i32,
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
pub const WS_CHILD: u32 = 0x4000_0000;
pub const WS_POPUP: u32 = 0x8000_0000;
pub const WS_VISIBLE: u32 = 0x1000_0000;
pub const WS_CLIPSIBLINGS: u32 = 0x0400_0000;
pub const WS_CLIPCHILDREN: u32 = 0x0200_0000;
pub const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
pub const WS_EX_NOACTIVATE: u32 = 0x0800_0000;
pub const SW_HIDE: i32 = 0;
pub const WM_MOVE: u32 = 0x0003;
pub const WM_COPYDATA: u32 = 0x004A;
pub const GWL_STYLE: i32 = -16;
pub const GA_ROOT: u32 = 2;
pub const HWND_MESSAGE: HWND = -3;
pub const HWND_TOP: HWND = 0;
pub const SWP_NOZORDER: u32 = 0x0004;
pub const SWP_NOACTIVATE: u32 = 0x0010;
pub const SWP_FRAMECHANGED: u32 = 0x0020;
pub const SWP_SHOWWINDOW: u32 = 0x0040;
pub const SWP_NOOWNERZORDER: u32 = 0x0200;
pub const SWP_ASYNCWINDOWPOS: u32 = 0x4000;
pub const MONITOR_DEFAULTTONEAREST: u32 = 2;
pub const SMTO_BLOCK: u32 = 0x0001;
pub const SMTO_ABORTIFHUNG: u32 = 0x0002;
pub const CS_DBLCLKS: u32 = 0x0008;
pub const WS_EX_ACCEPTFILES: u32 = 0x0000_0010;
pub const WM_SETCURSOR: u32 = 0x0020;
pub const WM_SETTINGCHANGE: u32 = 0x001A;
pub const WM_CONTEXTMENU: u32 = 0x007B;
pub const WM_SYSKEYDOWN: u32 = 0x0104;
pub const WM_TIMER: u32 = 0x0113;
pub const WM_MOUSEMOVE: u32 = 0x0200;
pub const WM_LBUTTONDBLCLK: u32 = 0x0203;
pub const WM_MOUSEWHEEL: u32 = 0x020A;
pub const WM_DROPFILES: u32 = 0x0233;
pub const VK_SHIFT: i32 = 0x10;
pub const VK_CONTROL: i32 = 0x11;
pub const VK_MENU: i32 = 0x12;
pub const HTCLIENT: isize = 1;
pub const IMAGE_ICON: u32 = 1;
pub const SM_CXICON: i32 = 11;
pub const SM_CYICON: i32 = 12;
pub const SM_CXSMICON: i32 = 49;
pub const SM_CYSMICON: i32 = 50;
/// RT_GROUP_ICON (MAKEINTRESOURCE(14)).
pub const RT_GROUP_ICON: usize = 14;
pub const HKEY_CURRENT_USER: isize = 0x8000_0001u32 as i32 as isize;
pub const RRF_RT_REG_DWORD: u32 = 0x0000_0010;
/// DWMWA_USE_IMMERSIVE_DARK_MODE (Windows 10 20H1 and later).
pub const DWMWA_USE_IMMERSIVE_DARK_MODE: u32 = 20;

#[repr(C)]
pub struct COPYDATASTRUCT {
    pub data: usize,
    pub len: u32,
    pub ptr: *const c_void,
}

#[repr(C)]
#[derive(Default)]
pub struct MONITORINFO {
    pub size: u32,
    pub monitor: RECT,
    pub work: RECT,
    pub flags: u32,
}

windows_api! {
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
        pub fn SetWindowPos(hwnd: HWND, after: HWND, x: i32, y: i32, w: i32, h: i32, flags: u32) -> i32;
        pub fn GetWindowRect(hwnd: HWND, rect: *mut RECT) -> i32;
        pub fn ClientToScreen(hwnd: HWND, point: *mut [i32; 2]) -> i32;
        pub fn GetAncestor(hwnd: HWND, flags: u32) -> HWND;
        pub fn MonitorFromWindow(hwnd: HWND, flags: u32) -> isize;
        pub fn GetMonitorInfoW(monitor: isize, info: *mut MONITORINFO) -> i32;
        pub fn FindWindowExW(parent: HWND, after: HWND, class: *const u16, title: *const u16) -> HWND;
        pub fn SendMessageTimeoutW(hwnd: HWND, msg: u32, w: usize, l: isize, flags: u32, ms: u32, result: *mut usize) -> isize;
        pub fn SetWindowTextW(hwnd: HWND, text: *const u16) -> i32;
        pub fn SetThreadDpiAwarenessContext(context: isize) -> isize;
        pub fn GetKeyState(key: i32) -> i16;
        pub fn SetCursor(cursor: isize) -> isize;
        pub fn GetCursorPos(point: *mut POINT) -> i32;
        pub fn WindowFromPoint(point: POINT) -> HWND;
        pub fn SetTimer(hwnd: HWND, id: usize, ms: u32, f: *const c_void) -> usize;
        pub fn KillTimer(hwnd: HWND, id: usize) -> i32;
        pub fn FillRect(dc: isize, rect: *const RECT, brush: isize) -> i32;
        pub fn InvalidateRect(hwnd: HWND, rect: *const RECT, erase: i32) -> i32;
        pub fn LoadImageW(instance: isize, name: *const u16, kind: u32, cx: i32, cy: i32, flags: u32) -> isize;
        pub fn GetSystemMetrics(index: i32) -> i32;
        pub fn IsWindow(hwnd: HWND) -> i32;
        pub fn IsWindowVisible(hwnd: HWND) -> i32;
        pub fn IsIconic(hwnd: HWND) -> i32;
        pub fn GetDpiForWindow(hwnd: HWND) -> u32;
    }
}

windows_api! {
    #[link(name = "gdi32")]
    extern "system" {
        pub fn GetStockObject(kind: i32) -> isize;
        pub fn CreateSolidBrush(color: u32) -> isize;
        pub fn DeleteObject(object: isize) -> i32;
    }
}

windows_api! {
    #[link(name = "advapi32")]
    extern "system" {
        pub fn RegGetValueW(key: isize, sub: *const u16, value: *const u16, flags: u32, kind: *mut u32, data: *mut c_void, size: *mut u32) -> i32;
    }
}

windows_api! {
    #[link(name = "kernel32")]
    extern "system" {
        pub fn GetModuleHandleW(name: *const u16) -> isize;
        pub fn LoadLibraryW(name: *const u16) -> isize;
        pub fn GetProcAddress(module: isize, name: *const u8) -> *mut c_void;
        pub fn QueryPerformanceCounter(count: *mut i64) -> i32;
        pub fn QueryPerformanceFrequency(freq: *mut i64) -> i32;
        pub fn EnumResourceNamesW(module: isize, kind: *const u16, f: unsafe extern "system" fn(isize, *const u16, *const u16, isize) -> i32, param: isize) -> i32;
        pub fn CreatePipe(read: *mut isize, write: *mut isize, attributes: *const c_void, size: u32) -> i32;
        pub fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> isize;
        pub fn SetInformationJobObject(job: isize, class: i32, info: *const c_void, size: u32) -> i32;
        pub fn AssignProcessToJobObject(job: isize, process: isize) -> i32;
    }
}

// (elsewhere: waits.rs)
#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    pub fn CreateEventW(attributes: *const c_void, manual_reset: i32, initial: i32, name: *const u16) -> isize;
    pub fn SetEvent(event: isize) -> i32;
    pub fn CreateWaitableTimerExW(attributes: *const c_void, name: *const u16, flags: u32, access: u32) -> isize;
    pub fn SetWaitableTimer(timer: isize, due: *const i64, period: i32, routine: *const c_void, arg: *const c_void, resume: i32) -> i32;
    pub fn WaitForMultipleObjects(count: u32, handles: *const isize, all: i32, ms: u32) -> u32;
    pub fn CloseHandle(handle: isize) -> i32;
}
#[cfg(not(windows))]
pub use crate::waits::{CloseHandle, CreateEventW, CreateWaitableTimerExW, SetEvent, SetWaitableTimer, WaitForMultipleObjects};

/// JOBOBJECT_EXTENDED_LIMIT_INFORMATION (winnt.h), for JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.
#[repr(C)]
#[derive(Default)]
pub struct JobLimits {
    pub per_process_user_time: i64,
    pub per_job_user_time: i64,
    pub limit_flags: u32,
    pub min_working_set: usize,
    pub max_working_set: usize,
    pub active_process_limit: u32,
    pub affinity: usize,
    pub priority_class: u32,
    pub scheduling_class: u32,
    pub io: [u64; 6],
    pub process_memory_limit: usize,
    pub job_memory_limit: usize,
    pub peak_process_memory: usize,
    pub peak_job_memory: usize,
}

pub const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: i32 = 9;
pub const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x2000;
/// A console program started without a console at all (no window, and no console host process beside it).
pub const DETACHED_PROCESS: u32 = 0x0000_0008;

pub const CREATE_WAITABLE_TIMER_HIGH_RESOLUTION: u32 = 0x2;
pub const TIMER_ALL_ACCESS: u32 = 0x1F_0003;

/// An auto-reset event (closed when dropped).
pub struct Event(pub isize);

impl Event {
    pub fn new() -> Event {
        // SAFETY: an unnamed auto-reset event, not signalled
        Event(unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) })
    }
    pub fn set(&self) {
        // SAFETY: a live event handle
        unsafe { SetEvent(self.0) };
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        if self.0 != 0 {
            // SAFETY: owned handle
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// A high-resolution waitable timer: sleeps to within about a millisecond, unlike the scheduler's tick.
pub struct Timer(pub isize);

impl Timer {
    pub fn new() -> Timer {
        // SAFETY: an unnamed timer; 0 when high resolution is not available (Windows before 10 1803)
        Timer(unsafe { CreateWaitableTimerExW(std::ptr::null(), std::ptr::null(), CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS) })
    }

    /// Waits `seconds` or until `event` is set, whichever comes first.
    pub fn wait_or(&self, seconds: f64, event: &Event) {
        let ms = (seconds * 1000.0).max(0.0);
        // SAFETY: live handles; the due time is relative (negative, 100 ns units)
        unsafe {
            if self.0 != 0 {
                let due = -((seconds.max(0.0) * 1e7) as i64).max(1);
                SetWaitableTimer(self.0, &due, 0, std::ptr::null(), std::ptr::null(), 0);
                let handles = [self.0, event.0];
                WaitForMultipleObjects(2, handles.as_ptr(), 0, ms as u32 + 50);
            } else {
                let handles = [event.0];
                WaitForMultipleObjects(1, handles.as_ptr(), 0, ms as u32);
            }
        }
    }
}

impl Drop for Timer {
    fn drop(&mut self) {
        if self.0 != 0 {
            // SAFETY: owned handle
            unsafe { CloseHandle(self.0) };
        }
    }
}

// SAFETY: kernel handles may be used from any thread
unsafe impl Send for Event {}
unsafe impl Sync for Event {}

windows_api! {
    #[link(name = "ole32")]
    extern "system" {
        pub fn CoInitializeEx(reserved: *mut c_void, coinit: u32) -> i32;
        pub fn CoCreateInstance(clsid: *const GUID, outer: *mut c_void, context: u32, iid: *const GUID, out: *mut *mut c_void) -> i32;
        pub fn CoTaskMemFree(p: *mut c_void);
        pub fn PropVariantClear(pv: *mut c_void) -> i32;
    }
}

pub const COINIT_MULTITHREADED: u32 = 0;
pub const CLSCTX_ALL: u32 = 0x17;

/// Seconds on the system's steady clock, counted from where every other program counts them (Python's perf_counter
/// reads the same clock), so a time handed out by reelport can be compared with one read outside it.
#[cfg(not(windows))]
pub fn qpc_seconds() -> f64 {
    use std::ffi::{c_int, c_long};
    #[repr(C)]
    struct Time {
        seconds: c_long,
        nanos: c_long,
    }
    extern "C" {
        fn clock_gettime(clock: c_int, out: *mut Time) -> c_int;
    }
    // CLOCK_UPTIME_RAW on a Mac, CLOCK_MONOTONIC on Linux
    let clock = if cfg!(target_os = "macos") { 8 } else { 1 };
    let mut t = Time { seconds: 0, nanos: 0 };
    // SAFETY: one out-parameter of the documented shape (both fields are a C long on 64-bit systems)
    unsafe { clock_gettime(clock, &mut t) };
    t.seconds as f64 + t.nanos as f64 / 1e9
}

/// Seconds on the performance counter.
#[cfg(windows)]
pub fn qpc_seconds() -> f64 {
    let (mut c, mut f) = (0i64, 0i64);
    // SAFETY: two out-parameters
    unsafe {
        QueryPerformanceCounter(&mut c);
        QueryPerformanceFrequency(&mut f);
    }
    c as f64 / f.max(1) as f64
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

// ---- COM ----------------------------------------------------------------------------------------------------------
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GUID(pub u32, pub u16, pub u16, pub [u8; 8]);

pub const IID_IDXGIDEVICE: GUID = GUID(0x54ec77fa, 0x1377, 0x44e6, [0x8c, 0x32, 0x88, 0xfd, 0x5f, 0x44, 0xc8, 0x4c]);
pub const IID_IDXGIDEVICE3: GUID = GUID(0x6007896c, 0x3244, 0x4afd, [0xbf, 0x18, 0xa6, 0xd3, 0xbe, 0xda, 0x50, 0x23]);
pub const IID_IDXGIDEVICE1: GUID = GUID(0x77db970f, 0x6276, 0x48ba, [0xba, 0x28, 0x07, 0x01, 0x43, 0xb4, 0x39, 0x2c]);
pub const IID_ID3D11VIDEODEVICE: GUID = GUID(0x10ec4d5b, 0x975a, 0x4689, [0xb9, 0xe4, 0xd0, 0xaa, 0xc3, 0x0f, 0xe3, 0x33]);
pub const IID_ID3D11VIDEOCONTEXT: GUID = GUID(0x61f21c45, 0x3c0e, 0x4a74, [0x9c, 0xea, 0x67, 0x10, 0x0d, 0x9a, 0xd5, 0xe4]);
/// D3D11_DECODER_PROFILE_H264_VLD_NOFGT (DXVA2_ModeH264_E): H.264 variable-length decoding on the accelerator.
pub const H264_VLD_NOFGT: GUID = GUID(0x1b81be68, 0xa0c7, 0x11d3, [0xb9, 0x84, 0x00, 0xc0, 0x4f, 0x2e, 0x73, 0xc5]);
/// D3D11_DECODER_PROFILE_HEVC_VLD_MAIN and _MAIN10 (the same values as Direct3D 12's HEVC_MAIN and HEVC_MAIN10).
pub const HEVC_VLD_MAIN: GUID = GUID(0x5b11d51b, 0x2f4c, 0x4452, [0xbc, 0xc3, 0x09, 0xf2, 0xa1, 0x16, 0x0c, 0xc0]);
pub const HEVC_VLD_MAIN10: GUID = GUID(0x107af0e0, 0xef1a, 0x4d19, [0xab, 0xa8, 0x67, 0xa1, 0x63, 0x07, 0x3d, 0x13]);
/// D3D11_DECODER_PROFILE_AV1_VLD_PROFILE0 (Direct3D 12's AV1_PROFILE0): main profile, 8 and 10 bits.
pub const AV1_VLD_PROFILE0: GUID = GUID(0xb8be4ccb, 0xcf53, 0x46ba, [0x8d, 0x59, 0xd6, 0xb8, 0xa6, 0xda, 0x5d, 0x2a]);
/// Direct3D 12's AV1_PROFILE1 and AV1_PROFILE2 (the adapter test lists them; reelport decodes profile 0 only).
#[cfg(test)]
pub const AV1_VLD_PROFILE1: GUID = GUID(0x6936ff0f, 0x45b1, 0x4163, [0x9c, 0xc1, 0x64, 0x6e, 0xf6, 0x94, 0x61, 0x08]);
#[cfg(test)]
pub const AV1_VLD_PROFILE2: GUID = GUID(0x0c5f2aa1, 0xe541, 0x4089, [0xbb, 0x7b, 0x98, 0x11, 0x0a, 0x19, 0xd7, 0xc8]);
/// DXVA_ModeVP9_VLD_Profile0 (8 bits) and DXVA_ModeVP9_VLD_10bit_Profile2 (Microsoft's DXVA VP8/VP9
/// specification, section 7).
pub const VP9_VLD_PROFILE0: GUID = GUID(0x463707f8, 0xa1d0, 0x4585, [0x87, 0x6d, 0x83, 0xaa, 0x6d, 0x60, 0xb8, 0x9e]);
pub const VP9_VLD_10BIT_PROFILE2: GUID = GUID(0xa4c749ef, 0x6ecf, 0x48aa, [0x84, 0x48, 0x50, 0xa7, 0xa1, 0x16, 0x5f, 0xf7]);
/// D3D11_DECODER_PROFILE_MPEG2_VLD: MPEG-2 main profile, variable-length decoding on the accelerator (both
/// adapters here offer it).
pub const MPEG2_VLD: GUID = GUID(0xee27417f, 0x5e28, 0x4e65, [0xbe, 0xea, 0x1d, 0x26, 0xb5, 0x08, 0xad, 0xc9]);
pub const CLSID_MMDEVICEENUMERATOR: GUID = GUID(0xbcde0395, 0xe52f, 0x467c, [0x8e, 0x3d, 0xc4, 0x57, 0x92, 0x91, 0x69, 0x2e]);
pub const IID_IMMDEVICEENUMERATOR: GUID = GUID(0xa95664d2, 0x9614, 0x4f35, [0xa7, 0x46, 0xde, 0x8d, 0xb6, 0x36, 0x17, 0xe6]);
pub const IID_IAUDIOCLIENT: GUID = GUID(0x1cb9ad4c, 0xdbfa, 0x4c32, [0xb1, 0x78, 0xc2, 0xf5, 0x68, 0xa7, 0x03, 0xb2]);
pub const IID_IAUDIORENDERCLIENT: GUID = GUID(0xf294acfc, 0x3146, 0x4483, [0xa7, 0xbf, 0xad, 0xdc, 0xa7, 0xc2, 0x60, 0xe2]);
pub const IID_IAUDIOCLOCK: GUID = GUID(0xcd63314f, 0x3fba, 0x4a1b, [0x81, 0x2c, 0xef, 0x96, 0x35, 0x87, 0x28, 0xe7]);
pub const IID_IAUDIOCAPTURECLIENT: GUID = GUID(0xc8adbd64, 0xe71e, 0x48a0, [0xa4, 0xde, 0x18, 0x5c, 0x39, 0x5c, 0xd3, 0x17]);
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

    /// Another owned reference to the same object (IUnknown::AddRef).
    pub fn share(&self) -> Com {
        if !self.0.is_null() {
            // SAFETY: slot 1 is IUnknown::AddRef
            unsafe {
                let f: unsafe extern "system" fn(*mut c_void) -> u32 = self.method(1);
                f(self.0);
            }
        }
        Com(self.0)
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
pub const DXGI_FORMAT_P010: u32 = 104;
pub const DXGI_FORMAT_R16_UNORM: u32 = 56;
pub const DXGI_FORMAT_R16G16_UNORM: u32 = 35;
pub const DXGI_USAGE_RENDER_TARGET_OUTPUT: u32 = 0x20;
pub const DXGI_SCALING_STRETCH: u32 = 0;
pub const DXGI_SWAP_EFFECT_FLIP_DISCARD: u32 = 4;
pub const DXGI_ALPHA_MODE_IGNORE: u32 = 3;
pub const DXGI_MWA_NO_ALT_ENTER: u32 = 2;

pub const D3D11_USAGE_DEFAULT: u32 = 0;
pub const D3D11_USAGE_IMMUTABLE: u32 = 1;
pub const D3D11_USAGE_DYNAMIC: u32 = 2;
pub const D3D11_USAGE_STAGING: u32 = 3;
pub const D3D11_BIND_CONSTANT_BUFFER: u32 = 0x4;
pub const D3D11_BIND_SHADER_RESOURCE: u32 = 0x8;
pub const D3D11_BIND_RENDER_TARGET: u32 = 0x20;
pub const D3D11_BIND_DECODER: u32 = 0x200;
pub const D3D11_CPU_ACCESS_READ: u32 = 0x20000;
pub const D3D11_CPU_ACCESS_WRITE: u32 = 0x10000;
pub const D3D11_MAP_READ: u32 = 1;
pub const D3D11_MAP_WRITE_DISCARD: u32 = 4;
pub const D3D11_SRV_DIMENSION_TEXTURE2DARRAY: u32 = 5;
pub const D3D11_VDOV_DIMENSION_TEXTURE2D: u32 = 1;
pub const E_PENDING: i32 = 0x8000_000Au32 as i32;
pub const DXGI_ERROR_WAS_STILL_DRAWING: i32 = 0x887A_000Au32 as i32;

/// D3D11_VIDEO_PROCESSOR_CONTENT_DESC (d3d11.h).
#[repr(C)]
#[derive(Default, Clone, Copy)]
pub struct D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
    pub InputFrameFormat: u32,
    pub InputFrameRate: [u32; 2],
    pub InputWidth: u32,
    pub InputHeight: u32,
    pub OutputFrameRate: [u32; 2],
    pub OutputWidth: u32,
    pub OutputHeight: u32,
    pub Usage: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub struct D3D11_VIDEO_PROCESSOR_CAPS {
    pub DeviceCaps: u32,
    pub FeatureCaps: u32,
    pub FilterCaps: u32,
    pub InputFormatCaps: u32,
    pub AutoStreamCaps: u32,
    pub StereoCaps: u32,
    pub RateConversionCapsCount: u32,
    pub MaxInputStreams: u32,
    pub MaxStreamStates: u32,
}

#[repr(C)]
#[derive(Default, Clone, Copy, Debug)]
pub struct D3D11_VIDEO_PROCESSOR_RATE_CONVERSION_CAPS {
    pub PastFrames: u32,
    pub FutureFrames: u32,
    pub ProcessorCaps: u32,
    pub ITelecineCaps: u32,
    pub CustomRateCount: u32,
}

/// D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC with its Texture2D member (MipSlice, ArraySlice).
#[repr(C)]
pub struct D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
    pub FourCC: u32,
    pub ViewDimension: u32,
    pub MipSlice: u32,
    pub ArraySlice: u32,
}

/// D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC with its Texture2D member (the union is three UINTs wide).
#[repr(C)]
pub struct D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
    pub ViewDimension: u32,
    pub MipSlice: u32,
    pub _rest: [u32; 2],
}

#[repr(C)]
pub struct D3D11_VIDEO_PROCESSOR_STREAM {
    pub Enable: i32,
    pub OutputIndex: u32,
    pub InputFrameOrField: u32,
    pub PastFrames: u32,
    pub FutureFrames: u32,
    pub ppPastSurfaces: *const *mut c_void,
    pub pInputSurface: *mut c_void,
    pub ppFutureSurfaces: *const *mut c_void,
    pub ppPastSurfacesRight: *const *mut c_void,
    pub pInputSurfaceRight: *mut c_void,
    pub ppFutureSurfacesRight: *const *mut c_void,
}

pub const D3D11_VIDEO_FRAME_FORMAT_INTERLACED_TOP_FIELD_FIRST: u32 = 1;
pub const D3D11_VIDEO_FRAME_FORMAT_INTERLACED_BOTTOM_FIELD_FIRST: u32 = 2;
pub const D3D11_VIDEO_USAGE_PLAYBACK_NORMAL: u32 = 0;
pub const D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT: u32 = 1;
pub const D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT: u32 = 2;
pub const D3D11_VIDEO_PROCESSOR_PROCESSOR_CAPS_DEINTERLACE_BLEND: u32 = 1;
pub const D3D11_VIDEO_PROCESSOR_PROCESSOR_CAPS_DEINTERLACE_BOB: u32 = 2;
pub const D3D11_VIDEO_PROCESSOR_PROCESSOR_CAPS_DEINTERLACE_ADAPTIVE: u32 = 4;
pub const D3D11_VIDEO_PROCESSOR_PROCESSOR_CAPS_DEINTERLACE_MOTION_COMPENSATION: u32 = 8;
pub const D3D11_VIDEO_PROCESSOR_OUTPUT_RATE_NORMAL: u32 = 0;
pub const D3D11_VPIV_DIMENSION_TEXTURE2D: u32 = 1;
pub const D3D11_VPOV_DIMENSION_TEXTURE2D: u32 = 1;

/// D3D11_VIDEO_DECODER_BUFFER_TYPE
pub mod buffer {
    pub const PICTURE_PARAMETERS: u32 = 0;
    pub const INVERSE_QUANTIZATION_MATRIX: u32 = 4;
    pub const SLICE_CONTROL: u32 = 5;
    pub const BITSTREAM: u32 = 6;
}

#[repr(C)]
pub struct D3D11_VIDEO_DECODER_DESC {
    pub Guid: GUID,
    pub SampleWidth: u32,
    pub SampleHeight: u32,
    pub OutputFormat: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct D3D11_VIDEO_DECODER_CONFIG {
    pub guidConfigBitstreamEncryption: GUID,
    pub guidConfigMBcontrolEncryption: GUID,
    pub guidConfigResidDiffEncryption: GUID,
    /// 1: long slice format (host-parsed slice headers), 2: short (the accelerator parses them)
    pub ConfigBitstreamRaw: u32,
    pub ConfigMBcontrolRasterOrder: u32,
    pub ConfigResidDiffHost: u32,
    pub ConfigSpatialResid8: u32,
    pub ConfigResid8Subtraction: u32,
    pub ConfigSpatialHost8or9Clipping: u32,
    pub ConfigSpatialResidInterleaved: u32,
    pub ConfigIntraResidUnsigned: u32,
    pub ConfigResidDiffAccelerator: u32,
    pub ConfigHostInverseScan: u32,
    pub ConfigSpecificIDCT: u32,
    pub Config4GroupedCoefs: u32,
    pub ConfigMinRenderTargetBuffCount: u16,
    pub ConfigDecoderSpecific: u16,
}

#[repr(C)]
pub struct D3D11_VIDEO_DECODER_OUTPUT_VIEW_DESC {
    pub DecodeProfile: GUID,
    pub ViewDimension: u32,
    pub ArraySlice: u32,
}

#[repr(C)]
pub struct D3D11_VIDEO_DECODER_BUFFER_DESC {
    pub BufferType: u32,
    pub BufferIndex: u32,
    pub DataOffset: u32,
    pub DataSize: u32,
    pub FirstMBaddress: u32,
    pub NumMBsInBuffer: u32,
    pub Width: u32,
    pub Height: u32,
    pub Stride: u32,
    pub ReservedBits: u32,
    pub pIV: *mut c_void,
    pub IVSize: u32,
    pub PartialEncryption: i32,
    pub EncryptedBlockInfo: [u32; 3],
}

#[repr(C)]
pub struct D3D11_BUFFER_DESC {
    pub ByteWidth: u32,
    pub Usage: u32,
    pub BindFlags: u32,
    pub CPUAccessFlags: u32,
    pub MiscFlags: u32,
    pub StructureByteStride: u32,
}

pub const D3D11_BLEND_ZERO: u32 = 1;
pub const D3D11_BLEND_ONE: u32 = 2;
pub const D3D11_BLEND_INV_SRC_ALPHA: u32 = 6;
pub const D3D11_BLEND_OP_ADD: u32 = 1;
pub const D3D11_COLOR_WRITE_ENABLE_ALL: u8 = 0x0F;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct D3D11_RENDER_TARGET_BLEND_DESC {
    pub BlendEnable: i32,
    pub SrcBlend: u32,
    pub DestBlend: u32,
    pub BlendOp: u32,
    pub SrcBlendAlpha: u32,
    pub DestBlendAlpha: u32,
    pub BlendOpAlpha: u32,
    pub RenderTargetWriteMask: u8,
}

#[repr(C)]
pub struct D3D11_BLEND_DESC {
    pub AlphaToCoverageEnable: i32,
    pub IndependentBlendEnable: i32,
    pub RenderTarget: [D3D11_RENDER_TARGET_BLEND_DESC; 8],
}

#[repr(C)]
pub struct D3D11_MAPPED_SUBRESOURCE {
    pub pData: *mut c_void,
    pub RowPitch: u32,
    pub DepthPitch: u32,
}

#[repr(C)]
pub struct DXGI_ADAPTER_DESC1 {
    pub Description: [u16; 128],
    pub VendorId: u32,
    pub DeviceId: u32,
    pub SubSysId: u32,
    pub Revision: u32,
    pub DedicatedVideoMemory: usize,
    pub DedicatedSystemMemory: usize,
    pub SharedSystemMemory: usize,
    pub AdapterLuid: [u32; 2],
    pub Flags: u32,
}

#[repr(C)]
pub struct WAVEFORMATEX {
    pub wFormatTag: u16,
    pub nChannels: u16,
    pub nSamplesPerSec: u32,
    pub nAvgBytesPerSec: u32,
    pub nBlockAlign: u16,
    pub wBitsPerSample: u16,
    pub cbSize: u16,
}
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
pub struct DXGI_FRAME_STATISTICS {
    pub PresentCount: u32,
    pub PresentRefreshCount: u32,
    pub SyncRefreshCount: u32,
    pub SyncQPCTime: i64,
    pub SyncGPUTime: i64,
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
    pub const DEV_CREATE_BUFFER: usize = 3;
    pub const DEV_CREATE_TEXTURE2D: usize = 5;
    pub const DEV_CREATE_SHADER_RESOURCE_VIEW: usize = 7;
    pub const DEV_CREATE_RENDER_TARGET_VIEW: usize = 9;
    pub const DEV_CREATE_VERTEX_SHADER: usize = 12;
    pub const DEV_CREATE_PIXEL_SHADER: usize = 15;
    pub const DEV_CREATE_BLEND_STATE: usize = 20;
    pub const DEV_CREATE_SAMPLER_STATE: usize = 23;
    pub const DEV_GET_DEVICE_REMOVED_REASON: usize = 39;
    pub const DXGIDEV3_TRIM: usize = 17;
    // ID3D11DeviceContext
    pub const CTX_VS_SET_CONSTANT_BUFFERS: usize = 7;
    pub const CTX_PS_SET_SHADER_RESOURCES: usize = 8;
    pub const CTX_PS_SET_SHADER: usize = 9;
    pub const CTX_PS_SET_SAMPLERS: usize = 10;
    pub const CTX_VS_SET_SHADER: usize = 11;
    pub const CTX_DRAW: usize = 13;
    pub const CTX_MAP: usize = 14;
    pub const CTX_UNMAP: usize = 15;
    pub const CTX_PS_SET_CONSTANT_BUFFERS: usize = 16;
    pub const CTX_IA_SET_INPUT_LAYOUT: usize = 17;
    pub const CTX_COPY_SUBRESOURCE_REGION: usize = 46;
    pub const CTX_COPY_RESOURCE: usize = 47;
    pub const CTX_UPDATE_SUBRESOURCE: usize = 48;
    pub const CTX_IA_SET_PRIMITIVE_TOPOLOGY: usize = 24;
    pub const CTX_OM_SET_RENDER_TARGETS: usize = 33;
    pub const CTX_OM_SET_BLEND_STATE: usize = 35;
    pub const CTX_RS_SET_VIEWPORTS: usize = 44;
    pub const CTX_CLEAR_RENDER_TARGET_VIEW: usize = 50;
    pub const CTX_CLEAR_STATE: usize = 110;
    pub const CTX_FLUSH: usize = 111;
    // IDXGIObject
    pub const OBJ_GET_PARENT: usize = 6;
    // IDXGIDevice, IDXGIDevice1
    pub const DXGIDEV_GET_ADAPTER: usize = 7;
    pub const DXGIDEV1_SET_MAXIMUM_FRAME_LATENCY: usize = 12;
    // IDXGIAdapter, IDXGIAdapter1
    pub const ADAPTER_ENUM_OUTPUTS: usize = 7;
    pub const ADAPTER_GET_DESC1: usize = 10;
    // IDXGIOutput
    pub const OUTPUT_WAIT_FOR_VBLANK: usize = 10;
    // IDXGIFactory, IDXGIFactory1, IDXGIFactory2
    pub const FAC_MAKE_WINDOW_ASSOCIATION: usize = 8;
    pub const FAC_ENUM_ADAPTERS1: usize = 12;
    pub const FAC_CREATE_SWAP_CHAIN_FOR_HWND: usize = 15;
    // IDXGISwapChain
    pub const SC_PRESENT: usize = 8;
    pub const SC_GET_BUFFER: usize = 9;
    pub const SC_RESIZE_BUFFERS: usize = 13;
    pub const SC_GET_CONTAINING_OUTPUT: usize = 15;
    pub const SC_GET_FRAME_STATISTICS: usize = 16;
    pub const SC_GET_LAST_PRESENT_COUNT: usize = 17;
    // ID3D11VideoDevice
    pub const VDEV_CREATE_VIDEO_DECODER: usize = 3;
    pub const VDEV_CREATE_VIDEO_DECODER_OUTPUT_VIEW: usize = 7;
    pub const VDEV_CREATE_VIDEO_PROCESSOR: usize = 4;
    pub const VDEV_CREATE_VIDEO_PROCESSOR_INPUT_VIEW: usize = 8;
    pub const VDEV_CREATE_VIDEO_PROCESSOR_OUTPUT_VIEW: usize = 9;
    pub const VDEV_CREATE_VIDEO_PROCESSOR_ENUMERATOR: usize = 10;
    // ID3D11VideoProcessorEnumerator
    pub const VPE_CHECK_VIDEO_PROCESSOR_FORMAT: usize = 8;
    pub const VPE_GET_VIDEO_PROCESSOR_CAPS: usize = 9;
    pub const VPE_GET_VIDEO_PROCESSOR_RATE_CONVERSION_CAPS: usize = 10;
    pub const VDEV_GET_VIDEO_DECODER_PROFILE_COUNT: usize = 11;
    pub const VDEV_GET_VIDEO_DECODER_PROFILE: usize = 12;
    pub const VDEV_CHECK_VIDEO_DECODER_FORMAT: usize = 13;
    pub const VDEV_GET_VIDEO_DECODER_CONFIG_COUNT: usize = 14;
    pub const VDEV_GET_VIDEO_DECODER_CONFIG: usize = 15;
    // ID3D11VideoContext
    pub const VCTX_GET_DECODER_BUFFER: usize = 7;
    pub const VCTX_RELEASE_DECODER_BUFFER: usize = 8;
    pub const VCTX_DECODER_BEGIN_FRAME: usize = 9;
    pub const VCTX_DECODER_END_FRAME: usize = 10;
    pub const VCTX_SUBMIT_DECODER_BUFFERS: usize = 11;
    pub const VCTX_VP_SET_OUTPUT_TARGET_RECT: usize = 13;
    pub const VCTX_VP_SET_OUTPUT_COLOR_SPACE: usize = 15;
    pub const VCTX_VP_SET_STREAM_FRAME_FORMAT: usize = 27;
    pub const VCTX_VP_SET_STREAM_COLOR_SPACE: usize = 28;
    pub const VCTX_VP_SET_STREAM_OUTPUT_RATE: usize = 29;
    pub const VCTX_VP_SET_STREAM_SOURCE_RECT: usize = 30;
    pub const VCTX_VP_SET_STREAM_DEST_RECT: usize = 31;
    pub const VCTX_VP_SET_STREAM_AUTO_PROCESSING_MODE: usize = 37;
    pub const VCTX_VP_BLT: usize = 53;
    // IMMDeviceEnumerator, IMMDevice
    pub const MMENUM_GET_DEFAULT_AUDIO_ENDPOINT: usize = 4;
    pub const MMENUM_ENUM_AUDIO_ENDPOINTS: usize = 3;
    pub const MMENUM_GET_DEVICE: usize = 5;
    pub const MMDEV_ACTIVATE: usize = 3;
    pub const MMDEV_OPEN_PROPERTY_STORE: usize = 4;
    pub const MMDEV_GET_ID: usize = 5;
    // IMMDeviceCollection, IPropertyStore
    pub const MMCOL_GET_COUNT: usize = 3;
    pub const MMCOL_ITEM: usize = 4;
    pub const PROPS_GET_VALUE: usize = 5;
    // IAudioClient
    pub const AC_INITIALIZE: usize = 3;
    pub const AC_GET_BUFFER_SIZE: usize = 4;
    pub const AC_GET_STREAM_LATENCY: usize = 5;
    pub const AC_GET_CURRENT_PADDING: usize = 6;
    pub const AC_GET_MIX_FORMAT: usize = 8;
    pub const AC_START: usize = 10;
    pub const AC_STOP: usize = 11;
    pub const AC_RESET: usize = 12;
    pub const AC_GET_SERVICE: usize = 14;
    // IAudioRenderClient
    pub const ARC_GET_BUFFER: usize = 3;
    pub const ARC_RELEASE_BUFFER: usize = 4;
    // IAudioCaptureClient
    pub const ACC_GET_BUFFER: usize = 3;
    pub const ACC_RELEASE_BUFFER: usize = 4;
    pub const ACC_GET_NEXT_PACKET_SIZE: usize = 5;
    // IAudioClock
    pub const ACLK_GET_FREQUENCY: usize = 3;
    pub const ACLK_GET_POSITION: usize = 4;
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
