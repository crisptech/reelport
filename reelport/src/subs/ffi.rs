//! The C interface for subtitle files (interface version 6): `rp_subs_read` reads a file's bytes
//! and gives the track as one JSON object in a buffer reelport owns, `rp_subs_free` gives it back.

use super::{ass, read, Error, Options, Track};
use crate::media::json_str;

/// A JSON number; null for NaN and the infinities.
fn num(x: f64) -> String {
    if x.is_finite() { format!("{x}") } else { "null".into() }
}

fn style_json(s: &ass::Style) -> String {
    format!(
        "{{\"name\":{},\"font\":{},\"size\":{},\"primary\":{},\"secondary\":{},\"outline_colour\":{},\"back\":{},\
         \"bold\":{},\"italic\":{},\"underline\":{},\"strike\":{},\"scale_x\":{},\"scale_y\":{},\"spacing\":{},\
         \"angle\":{},\"border_style\":{},\"outline\":{},\"shadow\":{},\"alignment\":{},\"margin_l\":{},\
         \"margin_r\":{},\"margin_v\":{},\"encoding\":{}}}",
        json_str(&s.name), json_str(&s.font), num(s.size), s.primary, s.secondary, s.outline_colour, s.back,
        s.bold, s.italic, s.underline, s.strike, num(s.scale_x), num(s.scale_y), num(s.spacing), num(s.angle),
        s.border_style, num(s.outline), num(s.shadow), s.alignment, s.margin_l, s.margin_r, s.margin_v, s.encoding,
    )
}

/// Appends `s` as a JSON string literal (most subtitle text needs no escaping: copied whole).
fn push_str_lit(o: &mut String, s: &str) {
    if s.bytes().any(|b| b == b'"' || b == b'\\' || b < 0x20) {
        o.push_str(&json_str(s));
    } else {
        o.push('"');
        o.push_str(s);
        o.push('"');
    }
}

/// Appends a JSON number (null for NaN and the infinities).
fn push_num(o: &mut String, x: f64) {
    use std::fmt::Write;
    if x.is_finite() {
        let _ = write!(o, "{x}");
    } else {
        o.push_str("null");
    }
}

/// The track as JSON: `{"format", "code_page", "fps", "fps_assumed", "cues": [[start_ms, end_ms, text,
/// raw, settings], ...], "script": null | {"info": [[key, value]], "styles": [{...}], "events": [[layer,
/// style, name, margin_l, margin_r, margin_v, effect], ...]}}` (events line up with cues; `raw` is null
/// when it is the same as `text`).
pub fn track_json(t: &Track) -> String {
    let mut o = String::with_capacity(96 + t.cues.iter().map(|c| c.text.len() + c.raw.len() + 40).sum::<usize>());
    o.push_str(&format!("{{\"format\":\"{:?}\",\"code_page\":{},\"fps\":{},\"fps_assumed\":{},\"cues\":[",
                        t.format, t.code_page, t.fps.map_or("null".into(), num), t.fps_assumed));
    for (i, c) in t.cues.iter().enumerate() {
        o.push_str(if i > 0 { ",[" } else { "[" });
        push_num(&mut o, c.start_ms);
        o.push(',');
        push_num(&mut o, c.end_ms);
        o.push(',');
        push_str_lit(&mut o, &c.text);
        o.push(',');
        if c.raw == c.text {
            o.push_str("null");
        } else {
            push_str_lit(&mut o, &c.raw);
        }
        o.push(',');
        push_str_lit(&mut o, &c.settings);
        o.push(']');
    }
    o.push_str("],\"script\":");
    match &t.script {
        None => o.push_str("null"),
        Some(s) => {
            let info: Vec<String> = s.info.iter().map(|(k, v)| format!("[{},{}]", json_str(k), json_str(v))).collect();
            let styles: Vec<String> = s.styles.iter().map(style_json).collect();
            o.push_str(&format!("{{\"info\":[{}],\"styles\":[{}],\"events\":[", info.join(","), styles.join(",")));
            for (i, e) in s.events.iter().enumerate() {
                use std::fmt::Write;
                o.push_str(if i > 0 { ",[" } else { "[" });
                let _ = write!(o, "{},", e.layer);
                push_str_lit(&mut o, &e.style);
                o.push(',');
                push_str_lit(&mut o, &e.name);
                let _ = write!(o, ",{},{},{},", e.margin_l, e.margin_r, e.margin_v);
                push_str_lit(&mut o, &e.effect);
                o.push(']');
            }
            o.push_str("]}");
        }
    }
    o.push('}');
    o
}

/// Reads a subtitle file's `len` bytes: SubRip, WebVTT, ASS, SSA, SAMI, TTML/DFXP, SBV, SubViewer 2,
/// MicroDVD, MPL2 or LRC, in any Unicode encoding or a Windows code page (`code_page`, 0 to guess).
/// `fps` is the video's frame rate for MicroDVD files that give none (0: none, 23.976 is assumed);
/// `duration_ms` where lyrics' last line ends (0: 5 s after it starts). Returns the track as JSON
/// (track_json) in a buffer of `*out_len` octets, which `rp_subs_free` gives back; null when the
/// bytes aren't a subtitle format reelport reads (rp_last_error says why).
///
/// # Safety
/// `bytes` points at `len` readable octets (or is null with len 0); `out_len` is null or writable.
#[no_mangle]
pub unsafe extern "C" fn rp_subs_read(bytes: *const u8, len: usize, code_page: u32, fps: f64, duration_ms: f64, out_len: *mut usize) -> *mut u8 {
    let data = if bytes.is_null() || len == 0 { &[][..] } else { std::slice::from_raw_parts(bytes, len) };
    let options = Options {
        code_page: (code_page != 0).then_some(code_page),
        fps: (fps > 0.0 && fps.is_finite()).then_some(fps),
        duration_ms: (duration_ms > 0.0 && duration_ms.is_finite()).then_some(duration_ms),
    };
    // a reader bug must not unwind into the host
    let result = std::panic::catch_unwind(|| read(data, &options).map(|t| track_json(&t)));
    let json = match result {
        Ok(Ok(j)) => j,
        Ok(Err(e)) => {
            crate::session::set_error(match e {
                Error::NotText => "these subtitles are not text in any encoding reelport knows",
                Error::UnknownFormat => "this is not a subtitle format reelport reads",
            });
            return std::ptr::null_mut();
        }
        Err(_) => {
            crate::session::set_error("reelport failed reading these subtitles");
            return std::ptr::null_mut();
        }
    };
    let boxed = json.into_bytes().into_boxed_slice();
    if !out_len.is_null() {
        *out_len = boxed.len();
    }
    Box::into_raw(boxed).cast::<u8>()
}

/// The cues of text subtitle track `id` (its number in the track list) of the media file at `path` (Matroska,
/// WebM, MP4, QuickTime), as rp_subs_read gives a file's; null when it can't be read (rp_last_error says why).
///
/// # Safety
/// `path` is a NUL-terminated UTF-16 path; `out_len` is null or writable.
#[no_mangle]
pub unsafe extern "C" fn rp_subs_track(path: *const u16, id: u64, out_len: *mut usize) -> *mut u8 {
    let Some(p) = crate::session::wstr(path) else {
        crate::session::set_error("no path");
        return std::ptr::null_mut();
    };
    let result = std::panic::catch_unwind(|| super::embedded::read_track(std::path::Path::new(&p), id).map(|t| track_json(&t)));
    let json = match result {
        Ok(Ok(j)) => j,
        Ok(Err(e)) => {
            crate::session::set_error(&format!("reelport can't read this subtitle track: {e}"));
            return std::ptr::null_mut();
        }
        Err(_) => {
            crate::session::set_error("reelport failed reading this subtitle track");
            return std::ptr::null_mut();
        }
    };
    let boxed = json.into_bytes().into_boxed_slice();
    if !out_len.is_null() {
        *out_len = boxed.len();
    }
    Box::into_raw(boxed).cast::<u8>()
}

/// Gives back a buffer from `rp_subs_read` or `rp_subs_track`.
///
/// # Safety
/// `buf` and `len` are exactly what one `rp_subs_read` call returned (or `buf` is null), given back once.
#[no_mangle]
pub unsafe extern "C" fn rp_subs_free(buf: *mut u8, len: usize) {
    if !buf.is_null() {
        drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(buf, len)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_through_the_c_interface_and_fails_with_a_reason() {
        let srt = b"1\n00:00:00,500 --> 00:00:02,000\nHi \"you\"\n";
        let mut n = 0usize;
        // SAFETY: the pointers describe `srt` and `n`; the buffer goes back to rp_subs_free once.
        unsafe {
            let p = rp_subs_read(srt.as_ptr(), srt.len(), 0, 0.0, 0.0, &mut n);
            assert!(!p.is_null());
            let json = std::str::from_utf8(std::slice::from_raw_parts(p, n)).unwrap().to_owned();
            rp_subs_free(p, n);
            assert_eq!(json, "{\"format\":\"Srt\",\"code_page\":65001,\"fps\":null,\"fps_assumed\":false,\
                              \"cues\":[[500,2000,\"Hi \\\"you\\\"\",null,\"\"]],\"script\":null}");
            assert!(rp_subs_read(b"nothing".as_ptr(), 7, 0, 0.0, 0.0, &mut n).is_null());
        }
    }
}
