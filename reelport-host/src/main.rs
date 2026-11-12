//! `reelport-host.exe [--flags N] [--raw FRAME] VIDEO`: calls rp_quickstart first thing and waits for the
//! window to close. The floor for a fully native launcher: nothing runs before the library starts.

#![windows_subsystem = "windows"]

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;

#[link(name = "reelport.dll", kind = "raw-dylib", modifiers = "+verbatim")]
extern "C" {
    fn rp_quickstart(video: *const u16, raw: *const u16, flags: u32) -> *mut c_void;
    fn rp_wait(h: *mut c_void, ms: u32) -> i32;
    fn rp_close(h: *mut c_void);
}

fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn main() {
    let mut args = std::env::args_os().skip(1);
    let (mut flags, mut raw, mut video) = (0u32, None, None);
    while let Some(a) = args.next() {
        match a.to_str() {
            Some("--flags") => flags = args.next().and_then(|v| v.to_str()?.parse().ok()).unwrap_or(0),
            Some("--raw") => raw = args.next(),
            _ => video = Some(a),
        }
    }
    let Some(video) = video else { std::process::exit(2) };
    let video = wide(&video);
    let raw = raw.map(|r| wide(&r));
    // SAFETY: NUL-terminated UTF-16 strings that outlive the call; the handle is closed once
    unsafe {
        let h = rp_quickstart(video.as_ptr(), raw.as_ref().map_or(std::ptr::null(), |r| r.as_ptr()), flags);
        if h.is_null() {
            std::process::exit(1);
        }
        while rp_wait(h, 60_000) == 0 {}
        rp_close(h);
    }
}
