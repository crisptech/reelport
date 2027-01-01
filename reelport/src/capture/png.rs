//! A snapshot written as PNG through Windows Imaging Component (Windows' own encoder, as Media Foundation is for
//! recording): 24-bit BGR, the picture's own size.

use super::{Error, Kind};
use crate::sys::*;
use std::ffi::c_void;
use std::ptr::null_mut;

const CLSID_WIC_IMAGING_FACTORY: GUID = GUID(0xcacaf262, 0x9370, 0x4615, [0xa1, 0x3b, 0x9f, 0x55, 0x39, 0xda, 0x4c, 0x0a]);
const IID_IWIC_IMAGING_FACTORY: GUID = GUID(0xec5ec8a9, 0xc395, 0x4314, [0x9c, 0x77, 0x54, 0xd7, 0xa9, 0x35, 0xff, 0x70]);
const CONTAINER_PNG: GUID = GUID(0x1b7cfaf4, 0x713f, 0x473c, [0xbb, 0xcd, 0x61, 0x37, 0x42, 0x5f, 0xae, 0xaf]);
const PIXEL_24BPP_BGR: GUID = GUID(0x6fddc324, 0x4e03, 0x4bfe, [0xb1, 0x85, 0x3d, 0x77, 0x76, 0x8d, 0xc9, 0x0c]);
const GENERIC_WRITE: u32 = 0x4000_0000;
/// WICBitmapEncoderNoCache
const NO_CACHE: u32 = 2;

fn failed(hr: i32, doing: &str) -> Error {
    match hr as u32 {
        0x8007_0003 => Error::new(Kind::NotFound, "The folder for the snapshot doesn't exist."),
        0x8007_0005 => Error::new(Kind::Denied, "Windows refused to let the snapshot be written there."),
        _ => Error::new(Kind::Device, format!("The snapshot couldn't be written ({doing}: {:#010x}).", hr as u32)),
    }
}

/// Writes `bgra` (`w` x `h`, 4 octets a pixel, top row first) to `path` as PNG. A file already there is refused,
/// never written over.
pub fn write(path: &str, bgra: &[u8], w: u32, h: u32) -> Result<(), Error> {
    if std::path::Path::new(path).exists() {
        return Err(Error::new(Kind::Format, "A file of that name is there already; a snapshot never writes over a file."));
    }
    let (wu, hu) = (w as usize, h as usize);
    if wu == 0 || hu == 0 || bgra.len() < wu * hu * 4 {
        return Err(Error::new(Kind::Format, "The picture is empty."));
    }
    let row = (wu * 3 + 3) & !3;
    let mut bgr = vec![0u8; row * hu];
    for y in 0..hu {
        for x in 0..wu {
            bgr[y * row + 3 * x..y * row + 3 * x + 3].copy_from_slice(&bgra[(y * wu + x) * 4..(y * wu + x) * 4 + 3]);
        }
    }
    // SAFETY: Windows Imaging Component calls on objects made here, released when their Com drops
    let r = unsafe { encode(path, &bgr, w, h, row as u32) };
    if r.is_err() {
        let _ = std::fs::remove_file(path);
    }
    r
}

unsafe fn encode(path: &str, bgr: &[u8], w: u32, h: u32, stride: u32) -> Result<(), Error> {
    CoInitializeEx(null_mut(), COINIT_MULTITHREADED);
    let mut f = Com::null();
    let hr = CoCreateInstance(&CLSID_WIC_IMAGING_FACTORY, null_mut(), CLSCTX_ALL, &IID_IWIC_IMAGING_FACTORY, &mut f.0);
    if hr < 0 || f.is_null() {
        return Err(failed(hr, "Windows Imaging Component"));
    }
    let create_stream: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32 = f.method(14);
    let mut stream = Com::null();
    let hr = create_stream(f.0, &mut stream.0);
    if hr < 0 || stream.is_null() {
        return Err(failed(hr, "a stream"));
    }
    let from_file: unsafe extern "system" fn(*mut c_void, *const u16, u32) -> i32 = stream.method(15);
    let hr = from_file(stream.0, wide(path).as_ptr(), GENERIC_WRITE);
    if hr < 0 {
        return Err(failed(hr, "making the file"));
    }
    let create_encoder: unsafe extern "system" fn(*mut c_void, *const GUID, *const GUID, *mut *mut c_void) -> i32 = f.method(8);
    let mut enc = Com::null();
    let hr = create_encoder(f.0, &CONTAINER_PNG, std::ptr::null(), &mut enc.0);
    if hr < 0 || enc.is_null() {
        return Err(failed(hr, "the PNG encoder"));
    }
    let init: unsafe extern "system" fn(*mut c_void, *mut c_void, u32) -> i32 = enc.method(3);
    let hr = init(enc.0, stream.0, NO_CACHE);
    if hr < 0 {
        return Err(failed(hr, "starting the PNG encoder"));
    }
    let new_frame: unsafe extern "system" fn(*mut c_void, *mut *mut c_void, *mut *mut c_void) -> i32 = enc.method(10);
    let (mut frame, mut bag) = (Com::null(), Com::null());
    let hr = new_frame(enc.0, &mut frame.0, &mut bag.0);
    if hr < 0 || frame.is_null() {
        return Err(failed(hr, "a frame"));
    }
    let frame_init: unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32 = frame.method(3);
    let set_size: unsafe extern "system" fn(*mut c_void, u32, u32) -> i32 = frame.method(4);
    let set_format: unsafe extern "system" fn(*mut c_void, *mut GUID) -> i32 = frame.method(6);
    let write_pixels: unsafe extern "system" fn(*mut c_void, u32, u32, u32, *const u8) -> i32 = frame.method(10);
    let frame_commit: unsafe extern "system" fn(*mut c_void) -> i32 = frame.method(12);
    let commit: unsafe extern "system" fn(*mut c_void) -> i32 = enc.method(11);
    let mut fmt = PIXEL_24BPP_BGR;
    for (hr, doing) in [(frame_init(frame.0, bag.0), "the frame"), (set_size(frame.0, w, h), "the size"), (set_format(frame.0, &mut fmt), "the pixel format")] {
        if hr < 0 {
            return Err(failed(hr, doing));
        }
    }
    if fmt != PIXEL_24BPP_BGR {
        return Err(Error::new(Kind::Device, "The PNG encoder doesn't take 24-bit pictures."));
    }
    for (hr, doing) in [(write_pixels(frame.0, h, stride, bgr.len() as u32, bgr.as_ptr()), "the pixels"), (frame_commit(frame.0), "the frame"), (commit(enc.0), "the file")] {
        if hr < 0 {
            return Err(failed(hr, doing));
        }
    }
    Ok(())
}
