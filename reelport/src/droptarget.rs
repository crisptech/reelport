//! What is dragged onto a window opened with RP_HOST_INPUT: files from Explorer and links from a browser (interface
//! version 9). An OLE drop target (IDropTarget, its vtable written by hand like the rest of the COM here) is
//! registered on the window's own thread, which is made an OLE apartment for it; each file and each web address
//! dropped goes to the host as an RP_INPUT_DROP event (its path or address as the text). A link comes from the
//! browser as "UniformResourceLocatorW" (or as plain text, one address a line); files as CF_HDROP. Where OLE can't
//! start on the thread, the window keeps WS_EX_ACCEPTFILES (files only, WM_DROPFILES).

#![allow(non_snake_case, clippy::upper_case_acronyms)]

use crate::sys::GUID;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;

const S_OK: i32 = 0;
const E_NOINTERFACE: i32 = 0x8000_4002_u32 as i32;
const CF_UNICODETEXT: u16 = 13;
const CF_HDROP: u16 = 15;
const DVASPECT_CONTENT: u32 = 1;
const TYMED_HGLOBAL: u32 = 1;
const DROPEFFECT_NONE: u32 = 0;
const DROPEFFECT_COPY: u32 = 1;
const DROPEFFECT_LINK: u32 = 4;
const IID_IUNKNOWN: GUID = GUID(0, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);
const IID_IDROPTARGET: GUID = GUID(0x0000_0122, 0, 0, [0xc0, 0, 0, 0, 0, 0, 0, 0x46]);

#[repr(C)]
struct FORMATETC {
    cf: u16,
    ptd: *mut c_void,
    aspect: u32,
    index: i32,
    tymed: u32,
}

#[repr(C)]
struct STGMEDIUM {
    tymed: u32,
    data: *mut c_void,
    release: *mut c_void,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct POINTL {
    x: i32,
    y: i32,
}

windows_api! {
    #[link(name = "ole32")]
    extern "system" {
        fn OleInitialize(reserved: *mut c_void) -> i32;
        fn OleUninitialize();
        fn RegisterDragDrop(hwnd: isize, target: *mut c_void) -> i32;
        fn RevokeDragDrop(hwnd: isize) -> i32;
        fn ReleaseStgMedium(medium: *mut STGMEDIUM);
    }
}

windows_api! {
    #[link(name = "kernel32")]
    extern "system" {
        fn GlobalLock(h: *mut c_void) -> *mut c_void;
        fn GlobalUnlock(h: *mut c_void) -> i32;
        fn GlobalSize(h: *mut c_void) -> usize;
    }
}

windows_api! {
    #[link(name = "user32")]
    extern "system" {
        fn RegisterClipboardFormatW(name: *const u16) -> u32;
    }
}

windows_api! {
    #[link(name = "shell32")]
    extern "system" {
        fn DragQueryFileW(drop: *mut c_void, i: u32, buf: *mut u16, len: u32) -> u32;
    }
}

/// IDataObject's methods by vtable slot (objidl.h): QueryInterface, AddRef, Release, GetData (3), GetDataHere,
/// QueryGetData (5), ...
type GetData = unsafe extern "system" fn(*mut c_void, *const FORMATETC, *mut STGMEDIUM) -> i32;

#[repr(C)]
struct Vtbl {
    query: unsafe extern "system" fn(*mut Target, *const GUID, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut Target) -> u32,
    release: unsafe extern "system" fn(*mut Target) -> u32,
    enter: unsafe extern "system" fn(*mut Target, *mut c_void, u32, POINTL, *mut u32) -> i32,
    over: unsafe extern "system" fn(*mut Target, u32, POINTL, *mut u32) -> i32,
    leave: unsafe extern "system" fn(*mut Target) -> i32,
    drop: unsafe extern "system" fn(*mut Target, *mut c_void, u32, POINTL, *mut u32) -> i32,
}

/// The drop target: COM's layout (the vtable pointer first), a count of references, whether what is over the
/// window can be dropped, and what to do with a drop.
#[repr(C)]
pub struct Target {
    vtbl: *const Vtbl,
    refs: AtomicU32,
    takes: AtomicBool,
    on_drop: Box<dyn Fn(Vec<String>) + Send + Sync>,
}

static VTBL: Vtbl = Vtbl { query, add_ref, release, enter, over, leave, drop: dropped };

unsafe extern "system" fn query(this: *mut Target, iid: *const GUID, out: *mut *mut c_void) -> i32 {
    if out.is_null() {
        return E_NOINTERFACE;
    }
    let id = &*iid;
    if *id == IID_IUNKNOWN || *id == IID_IDROPTARGET {
        add_ref(this);
        *out = this.cast();
        S_OK
    } else {
        *out = std::ptr::null_mut();
        E_NOINTERFACE
    }
}

unsafe extern "system" fn add_ref(this: *mut Target) -> u32 {
    (*this).refs.fetch_add(1, Ordering::AcqRel) + 1
}

unsafe extern "system" fn release(this: *mut Target) -> u32 {
    let left = (*this).refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        drop(Box::from_raw(this));
    }
    left
}

/// The effect shown: copy where the source allows it, else link, else none.
fn effect(allowed: u32, takes: bool) -> u32 {
    if !takes {
        DROPEFFECT_NONE
    } else if allowed & DROPEFFECT_COPY != 0 {
        DROPEFFECT_COPY
    } else if allowed & DROPEFFECT_LINK != 0 {
        DROPEFFECT_LINK
    } else {
        DROPEFFECT_NONE
    }
}

unsafe extern "system" fn enter(this: *mut Target, data: *mut c_void, _keys: u32, _pt: POINTL, eff: *mut u32) -> i32 {
    let takes = !read(data).is_empty();
    (*this).takes.store(takes, Ordering::Release);
    if !eff.is_null() {
        *eff = effect(*eff, takes);
    }
    S_OK
}

unsafe extern "system" fn over(this: *mut Target, _keys: u32, _pt: POINTL, eff: *mut u32) -> i32 {
    if !eff.is_null() {
        *eff = effect(*eff, (*this).takes.load(Ordering::Acquire));
    }
    S_OK
}

unsafe extern "system" fn leave(this: *mut Target) -> i32 {
    (*this).takes.store(false, Ordering::Release);
    S_OK
}

unsafe extern "system" fn dropped(this: *mut Target, data: *mut c_void, _keys: u32, _pt: POINTL, eff: *mut u32) -> i32 {
    let got = read(data);
    if !eff.is_null() {
        *eff = effect(*eff, !got.is_empty());
    }
    (*this).takes.store(false, Ordering::Release);
    if !got.is_empty() {
        ((*this).on_drop)(got);
    }
    S_OK
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Whether a line is a web address (http:// or https://).
fn is_link(s: &str) -> bool {
    let l = s.get(..8).unwrap_or(s).to_ascii_lowercase();
    l.starts_with("http://") || l.starts_with("https://")
}

/// One format of a data object as a global block's octets handed to `f` (None: not offered).
unsafe fn with_global<T>(data: *mut c_void, cf: u16, f: impl FnOnce(*mut c_void, &[u8]) -> T) -> Option<T> {
    if data.is_null() || cf == 0 {
        return None;
    }
    let vtbl = *(data as *const *const usize);
    let get: GetData = std::mem::transmute(*vtbl.add(3));
    let fmt = FORMATETC { cf, ptd: std::ptr::null_mut(), aspect: DVASPECT_CONTENT, index: -1, tymed: TYMED_HGLOBAL };
    let mut m = STGMEDIUM { tymed: 0, data: std::ptr::null_mut(), release: std::ptr::null_mut() };
    if get(data, &fmt, &mut m) != S_OK {
        return None;
    }
    let mut out = None;
    if m.tymed == TYMED_HGLOBAL && !m.data.is_null() {
        let p = GlobalLock(m.data);
        if !p.is_null() {
            let n = GlobalSize(m.data).min(1 << 20);
            out = Some(f(m.data, std::slice::from_raw_parts(p as *const u8, n)));
            GlobalUnlock(m.data);
        }
    }
    ReleaseStgMedium(&mut m);
    out
}

/// UTF-16 text up to its NUL.
fn text_of(b: &[u8]) -> String {
    let w: Vec<u16> = b.as_chunks::<2>().0.iter().map(|&c| u16::from_le_bytes(c)).take_while(|&c| c != 0).collect();
    String::from_utf16_lossy(&w)
}

/// What a drop holds that a player opens: its files (CF_HDROP), else the browser's link, else the web addresses in
/// its text (one a line).
unsafe fn read(data: *mut c_void) -> Vec<String> {
    let files = with_global(data, CF_HDROP, |h, _| {
        let n = DragQueryFileW(h, u32::MAX, std::ptr::null_mut(), 0).min(4096);
        (0..n)
            .map(|i| {
                let len = DragQueryFileW(h, i, std::ptr::null_mut(), 0);
                let mut buf = vec![0u16; len as usize + 1];
                let got = DragQueryFileW(h, i, buf.as_mut_ptr(), len + 1);
                String::from_utf16_lossy(&buf[..got as usize])
            })
            .collect::<Vec<_>>()
    });
    if let Some(f) = files.filter(|f| !f.is_empty()) {
        return f;
    }
    let url_cf = RegisterClipboardFormatW(wide("UniformResourceLocatorW").as_ptr()) as u16;
    if let Some(u) = with_global(data, url_cf, |_, b| text_of(b)).map(|u| u.trim().to_string()).filter(|u| is_link(u)) {
        return vec![u];
    }
    with_global(data, CF_UNICODETEXT, |_, b| text_of(b)).map(|t| t.lines().map(str::trim).filter(|l| is_link(l)).map(str::to_string).collect()).unwrap_or_default()
}

/// The drop targets registered, by window, and whether their thread started OLE.
static REGISTERED: Mutex<Vec<(isize, usize)>> = Mutex::new(Vec::new());

/// Makes `hwnd` take drops (on its own thread, before its messages are run); false when OLE can't start here (the
/// window then keeps WM_DROPFILES for files).
///
/// # Safety
/// Called on the thread that owns `hwnd`, which runs its messages until `revoke`.
pub unsafe fn register(hwnd: isize, on_drop: Box<dyn Fn(Vec<String>) + Send + Sync>) -> bool {
    if OleInitialize(std::ptr::null_mut()) < 0 {
        return false;
    }
    let t = Box::into_raw(Box::new(Target { vtbl: &VTBL, refs: AtomicU32::new(1), takes: AtomicBool::new(false), on_drop }));
    if RegisterDragDrop(hwnd, t.cast()) < 0 {
        release(t);
        OleUninitialize();
        return false;
    }
    REGISTERED.lock().unwrap_or_else(|e| e.into_inner()).push((hwnd, t as usize));
    true
}

/// Takes `hwnd`'s drop target away (while the window still exists: from WM_DESTROY) and ends OLE on the thread.
///
/// # Safety
/// Called on the thread that registered it.
pub unsafe fn revoke(hwnd: isize) {
    let t = {
        let mut r = REGISTERED.lock().unwrap_or_else(|e| e.into_inner());
        let Some(i) = r.iter().position(|(h, _)| *h == hwnd) else { return };
        r.remove(i).1
    };
    RevokeDragDrop(hwnd);
    release(t as *mut Target);
    OleUninitialize();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// A data object of the test's own (IDataObject's first six slots; GetData answers from `formats`).
    #[repr(C)]
    struct Fake {
        vtbl: *const [usize; 6],
        formats: Vec<(u16, Vec<u8>)>,
    }

    windows_api! {
        #[link(name = "kernel32")]
        extern "system" {
            fn GlobalAlloc(flags: u32, n: usize) -> *mut c_void;
        }
    }

    unsafe extern "system" fn f_get(this: *mut c_void, fmt: *const FORMATETC, m: *mut STGMEDIUM) -> i32 {
        let me = &*(this as *const Fake);
        let Some((_, d)) = me.formats.iter().find(|(cf, _)| *cf == (*fmt).cf) else { return 0x8004_0064_u32 as i32 };
        let h = GlobalAlloc(0x0042, d.len().max(2)); // GMEM_MOVEABLE | GMEM_ZEROINIT
        let p = GlobalLock(h);
        std::ptr::copy_nonoverlapping(d.as_ptr(), p as *mut u8, d.len());
        GlobalUnlock(h);
        *m = STGMEDIUM { tymed: TYMED_HGLOBAL, data: h, release: std::ptr::null_mut() };
        S_OK
    }
    unsafe extern "system" fn f_nop(_: *mut c_void) -> u32 {
        1
    }

    fn utf16(s: &str) -> Vec<u8> {
        s.encode_utf16().chain([0]).flat_map(|c| c.to_le_bytes()).collect()
    }

    /// A link dragged from a browser (UniformResourceLocatorW), links in text and files (CF_HDROP: a DROPFILES
    /// header of 20 octets, wide names, a double NUL) each reach the host; text with no address is not taken and
    /// shows "no drop" (the control).
    #[test]
    #[cfg_attr(not(windows), ignore = "needs a window")]
    fn links_and_files_dropped_reach_the_host_and_other_text_is_refused() {
        let vt: [usize; 6] = [0, f_nop as *const () as usize, f_nop as *const () as usize, f_get as *const () as usize, 0, 0];
        let url_cf = unsafe { RegisterClipboardFormatW(wide("UniformResourceLocatorW").as_ptr()) } as u16;
        let mut hdrop = Vec::new();
        hdrop.extend_from_slice(&20u32.to_le_bytes());
        hdrop.extend_from_slice(&[0u8; 12]);
        hdrop.extend_from_slice(&1u32.to_le_bytes()); // fWide
        for n in [r"C:\v\a.mp4", r"C:\v\b.mkv"] {
            hdrop.extend(utf16(n));
        }
        hdrop.extend_from_slice(&[0, 0]);
        type Case = (Vec<(u16, Vec<u8>)>, Vec<String>); // (formats and their data, what reaches the host)
        let cases: Vec<Case> = vec![
            (vec![(url_cf, utf16("https://example.org/film.mp4")), (CF_UNICODETEXT, utf16("Film"))], vec!["https://example.org/film.mp4".into()]),
            (vec![(CF_UNICODETEXT, utf16("http://a/1.mp3\r\nnot a link\r\nhttps://b/2.mp4"))], vec!["http://a/1.mp3".into(), "https://b/2.mp4".into()]),
            (vec![(CF_HDROP, hdrop)], vec![r"C:\v\a.mp4".into(), r"C:\v\b.mkv".into()]),
            (vec![(CF_UNICODETEXT, utf16("just some words"))], vec![]),
        ];
        for (formats, want) in cases {
            let got = Arc::new(Mutex::new(Vec::new()));
            let g = got.clone();
            let t = Box::into_raw(Box::new(Target { vtbl: &VTBL, refs: AtomicU32::new(1), takes: AtomicBool::new(false), on_drop: Box::new(move |v| g.lock().unwrap().extend(v)) }));
            let mut fake = Fake { vtbl: &vt, formats };
            let data = (&mut fake as *mut Fake).cast::<c_void>();
            let (mut e1, mut e2) = (DROPEFFECT_COPY | DROPEFFECT_LINK, DROPEFFECT_LINK);
            unsafe {
                assert_eq!(enter(t, data, 0, POINTL { x: 0, y: 0 }, &mut e1), S_OK);
                dropped(t, data, 0, POINTL { x: 0, y: 0 }, &mut e2);
                // QueryInterface hands out the same object for IDropTarget, nothing for another interface
                let mut out = std::ptr::null_mut();
                assert_eq!(query(t, &IID_IDROPTARGET, &mut out), S_OK);
                assert_eq!(out, t.cast());
                assert_eq!(query(t, &crate::sys::IID_IDXGIDEVICE, &mut out), E_NOINTERFACE);
                assert_eq!(release(t), 1);
                assert_eq!(release(t), 0);
            }
            let takes = !want.is_empty();
            assert_eq!(e1, if takes { DROPEFFECT_COPY } else { DROPEFFECT_NONE }, "{want:?}");
            assert_eq!(e2, if takes { DROPEFFECT_LINK } else { DROPEFFECT_NONE });
            assert_eq!(*got.lock().unwrap(), want);
        }
    }
}
