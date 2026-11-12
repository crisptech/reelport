//! The spike's stand-in for decoding: a first frame read from a raw file next to the video
//! (`<video stem>.first.nv12`), a 16-byte header followed by the pixels.
//!
//! Header, little-endian: `RPF1`, width (u32), height (u32), pixel format (`NV12` or `BGRA`).
//! NV12: the full Y plane (width x height bytes) then the interleaved U/V plane (width x height / 2 bytes);
//! width and height even. BGRA: width x height x 4 bytes.

use std::path::{Path, PathBuf};

pub const MAGIC: &[u8; 4] = b"RPF1";
pub const HEADER: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Nv12,
    Bgra,
}

#[derive(Debug)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub format: Format,
    /// The whole file; pixels start at HEADER.
    pub bytes: Vec<u8>,
}

impl Frame {
    pub fn pixels(&self) -> &[u8] {
        &self.bytes[HEADER..]
    }
}

/// Size of the pixel data for a frame of this size and format, or why there can't be one.
pub fn data_size(width: u32, height: u32, format: Format) -> Result<usize, String> {
    if width == 0 || height == 0 || width > 16384 || height > 16384 {
        return Err(format!("frame size {width}x{height} out of range"));
    }
    let (w, h) = (width as usize, height as usize);
    match format {
        Format::Nv12 if width % 2 != 0 || height % 2 != 0 => Err(format!("NV12 needs an even size, got {width}x{height}")),
        Format::Nv12 => Ok(w * h * 3 / 2),
        Format::Bgra => Ok(w * h * 4),
    }
}

/// Reads the header and checks the data length; returns width, height and format.
pub fn parse_header(bytes: &[u8]) -> Result<(u32, u32, Format), String> {
    if bytes.len() < HEADER {
        return Err(format!("{} bytes is shorter than the {HEADER}-byte header", bytes.len()));
    }
    if &bytes[0..4] != MAGIC {
        return Err("not a raw frame (no RPF1 header)".into());
    }
    let word = |i: usize| u32::from_le_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]);
    let (width, height) = (word(4), word(8));
    let format = match &bytes[12..16] {
        b"NV12" => Format::Nv12,
        b"BGRA" => Format::Bgra,
        other => return Err(format!("unknown pixel format {:?}", String::from_utf8_lossy(other))),
    };
    let want = data_size(width, height, format)?;
    let have = bytes.len() - HEADER;
    if have != want {
        return Err(format!("{width}x{height} {format:?} needs {want} bytes of pixels, the file has {have}"));
    }
    Ok((width, height, format))
}

#[cfg(test)]
pub fn header(width: u32, height: u32, format: Format) -> [u8; HEADER] {
    let mut h = [0u8; HEADER];
    h[0..4].copy_from_slice(MAGIC);
    h[4..8].copy_from_slice(&width.to_le_bytes());
    h[8..12].copy_from_slice(&height.to_le_bytes());
    h[12..16].copy_from_slice(match format {
        Format::Nv12 => b"NV12",
        Format::Bgra => b"BGRA",
    });
    h
}

/// `<folder>/<stem>.first.nv12` for a video at `<folder>/<stem>.<ext>`.
pub fn raw_path_for(video: &Path) -> PathBuf {
    let stem = video.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    video.with_file_name(format!("{stem}.first.nv12"))
}

pub fn load(path: &Path) -> Result<Frame, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("couldn't read {}: {e}", path.display()))?;
    let (width, height, format) = parse_header(&bytes)?;
    Ok(Frame { width, height, format, bytes })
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

#[cfg(test)]
mod tests {
    use super::*;

    fn file(width: u32, height: u32, format: Format, extra: isize) -> Vec<u8> {
        let size = data_size(width, height, format).unwrap() as isize + extra;
        let mut v = header(width, height, format).to_vec();
        v.resize(HEADER + size as usize, 7);
        v
    }

    #[test]
    fn nv12_header_round_trips() {
        let v = file(1920, 1080, Format::Nv12, 0);
        assert_eq!(v.len(), HEADER + 1920 * 1080 * 3 / 2);
        assert_eq!(parse_header(&v), Ok((1920, 1080, Format::Nv12)));
    }

    #[test]
    fn bgra_header_round_trips() {
        assert_eq!(parse_header(&file(64, 36, Format::Bgra, 0)), Ok((64, 36, Format::Bgra)));
    }

    #[test]
    fn wrong_length_is_refused() {
        assert!(parse_header(&file(64, 36, Format::Nv12, -1)).unwrap_err().contains("needs 3456 bytes"));
        assert!(parse_header(&file(64, 36, Format::Nv12, 1)).is_err());
    }

    #[test]
    fn bad_headers_are_refused() {
        assert!(parse_header(b"RPF1").unwrap_err().contains("shorter"));
        let mut v = file(64, 36, Format::Nv12, 0);
        v[0] = b'X';
        assert!(parse_header(&v).unwrap_err().contains("no RPF1"));
        let mut v = file(64, 36, Format::Nv12, 0);
        v[12..16].copy_from_slice(b"YUY2");
        assert!(parse_header(&v).unwrap_err().contains("unknown pixel format"));
        assert!(data_size(63, 36, Format::Nv12).unwrap_err().contains("even"));
        assert!(data_size(0, 36, Format::Bgra).is_err());
        assert!(data_size(20000, 36, Format::Bgra).is_err());
    }

    #[test]
    fn raw_file_sits_next_to_the_video() {
        let p = raw_path_for(Path::new("work/corpus/h264-1080p30.mp4"));
        assert_eq!(p, Path::new("work/corpus/h264-1080p30.first.nv12"));
    }

    #[test]
    fn fit_keeps_the_aspect_and_centres() {
        assert_eq!(fit(1920, 1080, 1280, 720), (0.0, 0.0, 1280.0, 720.0));
        assert_eq!(fit(3840, 2160, 1280, 1000), (0.0, 140.0, 1280.0, 720.0));
        assert_eq!(fit(1920, 1080, 600, 1080), (0.0, 371.0, 600.0, 338.0));
        assert_eq!(fit(1080, 1920, 1280, 720), (437.0, 0.0, 405.0, 720.0));
    }
}
