//! `reelport-host.exe [--flags N] VIDEO`: calls rp_quickstart first thing (the video plays) and waits for the
//! window to close. The floor for a fully native launcher: nothing runs before the library starts. Windows only.

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
use std::{ffi::c_void, os::windows::ffi::OsStrExt};

#[cfg(windows)]
#[link(name = "reelport.dll", kind = "raw-dylib", modifiers = "+verbatim")]
extern "C" {
    fn rp_quickstart(video: *const u16, reserved: *const u16, flags: u32) -> *mut c_void;
    fn rp_wait(h: *mut c_void, ms: u32) -> i32;
    fn rp_close(h: *mut c_void);
}

#[cfg(windows)]
fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

#[cfg(not(windows))]
fn main() {
    eprintln!("reelport-host runs on Windows only");
    std::process::exit(2);
}

#[cfg(windows)]
fn main() {
    let mut args = std::env::args_os().skip(1);
    let (mut flags, mut video) = (0u32, None);
    while let Some(a) = args.next() {
        match a.to_str() {
            Some("--flags") => flags = args.next().and_then(|v| v.to_str()?.parse().ok()).unwrap_or(0),
            Some("--raw") => {
                args.next(); // M1's raw first frame: no longer used
            }
            _ => video = Some(a),
        }
    }
    let Some(video) = video else { std::process::exit(2) };
    let video = wide(&video);
    // SAFETY: a NUL-terminated UTF-16 string that outlives the call; the handle is closed once
    unsafe {
        let h = rp_quickstart(video.as_ptr(), std::ptr::null(), flags);
        if h.is_null() {
            std::process::exit(1);
        }
        while rp_wait(h, 60_000) == 0 {}
        rp_close(h);
    }
}
