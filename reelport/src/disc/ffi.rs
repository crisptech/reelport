//! The C interface for discs (reelport.h, DISCS): handles are numbers in a registry, as sessions' are.

use super::block::{Host, RpBlockSource, SECTOR};
use super::{Disc, Options};
use crate::session::{copy_out, fail, next_id, wstr, RP_E_ARG, RP_E_HANDLE, RP_E_IO, RP_E_NOT_FOUND, RP_E_UNSUPPORTED, RP_OK};
use std::collections::HashMap;
use std::ffi::{c_char, c_void, CStr};
use std::sync::{Arc, Mutex, OnceLock};

fn registry() -> &'static Mutex<HashMap<u64, Arc<Disc>>> {
    static R: OnceLock<Mutex<HashMap<u64, Arc<Disc>>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lookup(h: *mut c_void) -> Result<Arc<Disc>, i32> {
    let id = h as usize as u64;
    let d = registry().lock().unwrap_or_else(|e| e.into_inner()).get(&id).cloned();
    d.ok_or_else(|| fail(RP_E_HANDLE, "not a live disc handle (closed, or never made)"))
}

fn register(d: Disc) -> *mut c_void {
    let id = next_id();
    registry().lock().unwrap_or_else(|e| e.into_inner()).insert(id, Arc::new(d));
    id as usize as *mut c_void
}

/// Discs open now (a test aid: every rp_disc_open must be closed).
pub fn live() -> usize {
    registry().lock().unwrap_or_else(|e| e.into_inner()).len()
}

/// Opens a disc: an image file, a folder (VIDEO_TS or BDMV laid out as files), or a drive or volume read as raw
/// sectors (`\\.\X:`, `\\?\Volume{...}` without a trailing backslash). Null on failure (rp_last_error says why).
///
/// # Safety
/// `path` is null or a NUL-terminated UTF-16 string.
#[no_mangle]
pub unsafe extern "C" fn rp_disc_open(path: *const u16, flags: u32) -> *mut c_void {
    let Some(p) = wstr(path) else {
        fail(RP_E_ARG, "no path");
        return std::ptr::null_mut();
    };
    match Disc::open(&p, &Options::from_flags(flags)) {
        Ok(d) => register(d),
        Err(e) => {
            let missing = !super::block::is_device(&p) && std::fs::metadata(&p).is_err();
            fail(if missing { RP_E_NOT_FOUND } else { RP_E_IO }, &e);
            std::ptr::null_mut()
        }
    }
}

/// Opens a disc whose sectors the host supplies. reelport owns the source from this call on, whatever it returns:
/// its close is called once, when the disc is closed (or here, when opening fails).
///
/// # Safety
/// `src` is null or points at an rp_block_source as reelport.h describes it.
#[no_mangle]
pub unsafe extern "C" fn rp_disc_open_source(src: *const RpBlockSource, flags: u32) -> *mut c_void {
    let host = match Host::take(src) {
        Ok(h) => h,
        Err(e) => {
            fail(RP_E_ARG, &e);
            return std::ptr::null_mut();
        }
    };
    match Disc::from_source(Box::new(host), &Options::from_flags(flags)) {
        Ok(d) => register(d),
        Err(e) => {
            fail(RP_E_IO, &e);
            std::ptr::null_mut()
        }
    }
}

/// Closes a disc (a host's source is closed once nothing reads it any more).
#[no_mangle]
pub extern "C" fn rp_disc_close(h: *mut c_void) -> i32 {
    let id = h as usize as u64;
    let d = registry().lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
    match d {
        Some(d) => {
            drop(d);
            RP_OK
        }
        None => fail(RP_E_HANDLE, "not a live disc handle (closed, or never made)"),
    }
}

/// The disc as JSON (Disc::json).
///
/// # Safety
/// `buf` is null or has room for `cap` octets.
#[no_mangle]
pub unsafe extern "C" fn rp_disc_json(h: *mut c_void, buf: *mut u8, cap: usize) -> usize {
    match lookup(h) {
        Ok(d) => copy_out(&d.json(), buf, cap),
        Err(_) => 0,
    }
}

/// (interface version 13) A DVD's titles as JSON (dvd::Dvd::json); (15) a Blu-ray's playlists (bd::Bluray::json): 0
/// with RP_E_UNSUPPORTED for a disc that holds neither, RP_E_PROTECTED for one whose titles are marked scrambled, RP_E_IO when its information files can't be
/// read.
///
/// # Safety
/// `buf` is null or has room for `cap` octets.
#[no_mangle]
pub unsafe extern "C" fn rp_disc_titles_json(h: *mut c_void, buf: *mut u8, cap: usize) -> usize {
    let d = match lookup(h) {
        Ok(d) => d,
        Err(_) => return 0,
    };
    if d.layout() == "bluray" {
        // (interface version 15) a Blu-ray's playlists and title list (bd::Bluray::json)
        let name = std::path::PathBuf::from(&d.name);
        return match super::bd::Bluray::from_disc(d, &name) {
            Ok(b) => copy_out(&b.json(), buf, cap),
            Err(e) => {
                fail(crate::session::error_code(&e), &e);
                0
            }
        };
    }
    if d.layout() != "dvd" {
        fail(RP_E_UNSUPPORTED, "the disc holds no DVD-Video or Blu-ray (no VIDEO_TS/VIDEO_TS.IFO, no BDMV/index.bdmv)");
        return 0;
    }
    let name = std::path::PathBuf::from(&d.name);
    match super::dvd::Dvd::from_disc(d, &name).and_then(|v| v.json()) {
        Ok(j) => copy_out(&j, buf, cap),
        Err(e) => {
            fail(crate::session::error_code(&e), &e);
            0
        }
    }
}

/// Reads up to `len` octets from `offset` of the file at `path` (UTF-8, "/" or "\" between names, any case) into
/// `buf`; *got: the octets read (fewer than len only at the end of the file).
///
/// # Safety
/// `path` is null or NUL-terminated; `buf` has room for `len` octets; `got` is null or writable.
#[no_mangle]
pub unsafe extern "C" fn rp_disc_read(h: *mut c_void, path: *const c_char, offset: u64, buf: *mut u8, len: usize, got: *mut usize) -> i32 {
    if !got.is_null() {
        *got = 0;
    }
    let d = match lookup(h) {
        Ok(d) => d,
        Err(c) => return c,
    };
    if path.is_null() || (buf.is_null() && len > 0) {
        return fail(RP_E_ARG, "no path or no buffer");
    }
    let p = CStr::from_ptr(path).to_string_lossy();
    let Some(e) = d.find(&p) else {
        return fail(RP_E_NOT_FOUND, &format!("no file {p} on the disc"));
    };
    if e.dir {
        return fail(RP_E_UNSUPPORTED, &format!("{p} is a folder"));
    }
    let out: &mut [u8] = if len == 0 { &mut [] } else { std::slice::from_raw_parts_mut(buf, len) };
    match d.read(&p, offset, out) {
        Ok(n) => {
            if !got.is_null() {
                *got = n;
            }
            RP_OK
        }
        Err(e) => fail(RP_E_IO, &e),
    }
}

/// `count` sectors from `sector` on, straight from the disc's block source, into `buf` (count * 2,048 octets).
/// RP_E_UNSUPPORTED for a folder.
///
/// # Safety
/// `buf` has room for count * 2,048 octets.
#[no_mangle]
pub unsafe extern "C" fn rp_disc_sectors(h: *mut c_void, sector: u64, count: u32, buf: *mut u8) -> i32 {
    let d = match lookup(h) {
        Ok(d) => d,
        Err(c) => return c,
    };
    if d.sectors.is_none() {
        return fail(RP_E_UNSUPPORTED, "a folder has no sectors");
    }
    if buf.is_null() || count == 0 {
        return fail(RP_E_ARG, "no buffer, or no sectors asked for");
    }
    let out = std::slice::from_raw_parts_mut(buf, count as usize * SECTOR);
    match d.sectors(sector, out) {
        Ok(()) => RP_OK,
        Err(e) => fail(RP_E_IO, &e),
    }
}

/// Discs open now (a test aid).
#[no_mangle]
pub extern "C" fn rp_debug_discs() -> i32 {
    live() as i32
}
