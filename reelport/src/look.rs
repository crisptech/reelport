//! How a video track's pictures are stored, for the media probe: the pixel format and the colour matrix by the
//! names FFmpeg's ffprobe gives them (pix_fmt: yuv420p, yuvj420p, yuv422p10le, gbrp, rgb24, ...; color_space:
//! bt709, smpte170m, ..., "unknown" when the file names none), so a host can take reelport's word for them. Read
//! from the codec's own headers (H.264 and HEVC VUI, the AV1 sequence header, the VP9 key frame header, Theora's
//! identification header, MPEG-4 Part 2's visual object header, a PNG's IHDR, the depth of a QuickTime RLE or
//! uncompressed AVI picture) and the container's colour (MP4 colr and vpcC, Matroska Colour). An empty name means
//! reelport does not read that codec's headers (FFV1, DNxHD, ...): ask another tool.
//!
//! How the names and the precedence were found (ffprobe 9.0.1 run as a program on files made for it, some with
//! their headers changed by hand; Latheport work/m10/bb10b5*.py):
//! - a matrix the container names wins over the codec's: MP4 colr (nclx or nclc) or vpcC with any value but 2
//!   (3 is "reserved"); Matroska Colour with any value but 2 and 3 (3 falls back to the codec's);
//! - H.264 and HEVC at 8 bits in full range are "yuvj" formats; the codec's VUI decides the range when it gives
//!   one, else the container's (nclx full_range_flag; Matroska Range 1 broadcast, 2 full); 10 bits and up, VP9, AV1
//!   and Theora never are;
//! - H.264 4:0:0 comes out as 4:2:0, HEVC and AV1 4:0:0 as gray; 4:4:4 with matrix 0 (identity) is gbrp, 4:2:0
//!   with matrix 0 stays yuv420p (named gbr); VP9's color_space 7 (CS_RGB) is gbrp.
//!
//! Portable: no Windows types.

/// ffprobe's color_space for each matrix_coefficients value of ITU-T H.273 (Table 4), 0 to 17.
const MATRIX: [&str; 18] = [
    "gbr", "bt709", "unknown", "reserved", "fcc", "bt470bg", "smpte170m", "smpte240m", "ycgco", "bt2020nc", "bt2020c", "smpte2085", "chroma-derived-nc", "chroma-derived-c", "ictcp", "ipt-c2", "ycgco-re", "ycgco-ro",
];

/// ffprobe's name for an H.273 matrix_coefficients value ("" past the table: not known here).
pub fn matrix_name(m: u16) -> &'static str {
    MATRIX.get(m as usize).copied().unwrap_or("")
}

/// The H.273 matrix_coefficients value of an ffprobe color_space name (None for a name not in the table).
pub fn matrix_number(name: &str) -> Option<u8> {
    MATRIX.iter().position(|&m| m == name).map(|i| i as u8)
}

/// The pixel format and colour matrix as ffprobe names them ("" when not known here).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Look {
    pub pix_fmt: String,
    pub color_space: String,
}

impl Look {
    pub fn new(pix_fmt: &str, color_space: &str) -> Look {
        Look { pix_fmt: pix_fmt.into(), color_space: color_space.into() }
    }
}

/// What the container says about the colours, already filtered by its own rule (see the module notes): the
/// matrix it names and its range (Some(true) full, Some(false) broadcast, None not said).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Boxed {
    pub matrix: Option<u16>,
    pub full: Option<bool>,
}

impl Boxed {
    /// MP4's colr box (matrix, nclx's full-range flag) and, for VP9, its vpcC box's (matrix, full range).
    pub fn mp4(colr: Option<(u16, Option<bool>)>, vpcc: Option<(u8, bool)>) -> Boxed {
        let matrix = colr.map(|c| c.0).filter(|&m| m != 2).or_else(|| vpcc.map(|v| v.0 as u16).filter(|&m| m != 2));
        Boxed { matrix, full: colr.and_then(|c| c.1).or(vpcc.map(|v| v.1)) }
    }

    /// Matroska's Colour element: MatrixCoefficients and Range (0 unspecified, 1 broadcast, 2 full, 3 derived).
    pub fn mkv(matrix: Option<u8>, range: Option<u8>) -> Boxed {
        let full = match range {
            Some(1) => Some(false),
            Some(2) => Some(true),
            _ => None,
        };
        Boxed { matrix: matrix.filter(|&m| m != 2 && m != 3).map(u16::from), full }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chroma {
    Gray,
    C420,
    C422,
    C440,
    C444,
}

impl Chroma {
    /// From subsampling_x and subsampling_y (AV1, VP9).
    pub fn from_subsampling(x: bool, y: bool) -> Chroma {
        match (x, y) {
            (true, true) => Chroma::C420,
            (true, false) => Chroma::C422,
            (false, true) => Chroma::C440,
            (false, false) => Chroma::C444,
        }
    }

    /// From chroma_format_idc (H.264, HEVC).
    pub fn from_idc(idc: u32) -> Chroma {
        [Chroma::Gray, Chroma::C420, Chroma::C422, Chroma::C444][idc.min(3) as usize]
    }
}

/// A codec's own description of its pictures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Coded {
    pub chroma: Chroma,
    pub depth: u32,
    /// Identity matrix on 4:4:4 (or VP9's CS_RGB): the planes are G, B, R.
    pub rgb: bool,
    /// The codec's matrix_coefficients (2 when it names none).
    pub matrix: u16,
    /// The codec's range when it gives one.
    pub full: Option<bool>,
    /// H.264 and HEVC: 8-bit full range has its own name (yuvj...).
    pub j_names: bool,
    /// H.264: 4:0:0 is handed out as 4:2:0.
    pub gray_as_420: bool,
    /// There is an alpha channel beside the colours.
    pub alpha: bool,
}

impl Coded {
    fn new(chroma: Chroma, depth: u32, matrix: u16) -> Coded {
        Coded { chroma, depth, rgb: false, matrix, full: None, j_names: false, gray_as_420: false, alpha: false }
    }

    /// The pixel format and colour matrix with the container's colour applied.
    pub fn look(&self, b: Boxed) -> Look {
        let bits = match self.depth {
            8 => "",
            10 => "10le",
            12 => "12le",
            _ => return Look { pix_fmt: String::new(), color_space: matrix_name(b.matrix.unwrap_or(self.matrix)).into() },
        };
        let full = self.full.or(b.full).unwrap_or(false);
        let pix = if self.rgb {
            format!("gbrp{bits}")
        } else {
            let chroma = if self.chroma == Chroma::Gray && self.gray_as_420 { Chroma::C420 } else { self.chroma };
            let j = self.j_names && full && self.depth == 8 && chroma != Chroma::Gray && chroma != Chroma::C440;
            match chroma {
                Chroma::Gray => format!("gray{bits}"),
                Chroma::C420 => format!("yuv{}420p{bits}", if j { "j" } else { "" }),
                Chroma::C422 => format!("yuv{}422p{bits}", if self.alpha { "a" } else if j { "j" } else { "" }),
                Chroma::C440 => format!("yuv440p{bits}"),
                Chroma::C444 => format!("yuv{}444p{bits}", if self.alpha { "a" } else if j { "j" } else { "" }),
            }
        };
        Look { pix_fmt: pix, color_space: matrix_name(b.matrix.unwrap_or(self.matrix)).into() }
    }
}

pub fn h264(s: &crate::h264::Sps) -> Coded {
    let matrix = if s.vui.colour_described { s.vui.matrix as u16 } else { 2 };
    let chroma = Chroma::from_idc(s.chroma_format_idc as u32);
    Coded {
        rgb: chroma == Chroma::C444 && matrix == 0,
        full: s.vui.range_given.then_some(s.vui.full_range),
        j_names: true,
        gray_as_420: true,
        ..Coded::new(chroma, s.bit_depth_luma as u32, matrix)
    }
}

pub fn hevc(s: &crate::hevc::Sps) -> Coded {
    let chroma = Chroma::from_idc(s.chroma_format_idc);
    Coded { rgb: chroma == Chroma::C444 && s.matrix == 0, full: s.range_given.then_some(s.full_range), j_names: true, ..Coded::new(chroma, s.bit_depth_luma as u32, s.matrix as u16) }
}

/// MPEG-2 video: 8 bits, the sequence extension's chroma format, the sequence display extension's matrix.
pub fn mpeg2(s: &crate::mpeg2::Sequence) -> Coded {
    let chroma = Chroma::from_idc(s.ext.map_or(1, |e| e.chroma_format as u32));
    Coded::new(chroma, 8, s.matrix().map_or(2, u16::from))
}

/// VP8 is always 8-bit 4:2:0 and names no matrix (RFC 6386 section 9.2).
pub fn vp8() -> Coded {
    Coded::new(Chroma::C420, 8, 2)
}

/// JPEG's own colours: BT.601's matrix at full range (T.871), whatever the picture says. Nothing for a damaged one.
pub fn mjpeg(first: &[u8]) -> Coded {
    use crate::soft::mjpeg::Layout;
    let i = crate::soft::mjpeg::info(first).unwrap_or_default();
    let chroma = match i.layout {
        Layout::Gray => Chroma::Gray,
        Layout::Yuv422 => Chroma::C422,
        Layout::Yuv444 => Chroma::C444,
        Layout::Yuv440 => Chroma::C440,
        _ => Chroma::C420,
    };
    Coded { full: Some(!i.limited), j_names: true, ..Coded::new(chroma, i.bits as u32, 5) }
}

/// ProRes: 4:2:2 in 10 bits or 4:4:4 in 12, with its alpha channel, and the matrix its frame header names. Nothing for a
/// damaged one.
pub fn prores(first: &[u8]) -> Option<Coded> {
    let i = crate::soft::prores::info(first).ok()?;
    let matrix = if i.matrix == 0 { 2 } else { i.matrix as u16 };
    let (chroma, depth) = if i.c444 { (Chroma::C444, 12) } else { (Chroma::C422, 10) };
    Some(Coded { alpha: i.alpha != 0, ..Coded::new(chroma, depth, matrix) })
}

pub fn av1(s: &crate::av1::SequenceHeader) -> Coded {
    let chroma = if s.mono_chrome { Chroma::Gray } else { Chroma::from_subsampling(s.subsampling_x, s.subsampling_y) };
    Coded { rgb: chroma == Chroma::C444 && s.matrix_coefficients == 0, full: Some(s.color_range), ..Coded::new(chroma, s.bit_depth, s.matrix_coefficients as u16) }
}

/// VP9's color_space (7.2.2) as an H.273 matrix: CS_UNKNOWN 0, CS_BT_601 1 (ffprobe: bt470bg), CS_BT_709 2,
/// CS_SMPTE_170 3, CS_SMPTE_240 4, CS_BT_2020 5 (bt2020nc), CS_RGB 7; CS_RESERVED 6 is not known here.
pub fn vp9(s: &crate::vp9::Stored) -> Option<Coded> {
    let matrix = [2u16, 5, 1, 6, 7, 9, u16::MAX, 0][s.color_space.min(7) as usize];
    if matrix == u16::MAX {
        return None;
    }
    let chroma = if s.color_space == crate::vp9::CS_RGB { Chroma::C444 } else { Chroma::from_subsampling(s.subsampling_x, s.subsampling_y) };
    Some(Coded { rgb: s.color_space == crate::vp9::CS_RGB, full: Some(s.color_range), ..Coded::new(chroma, s.bit_depth, matrix) })
}

/// Theora's identification header (Theora I specification 6.2): the picture size (PICW, PICH), frames a second
/// (FRN / FRD), and how the pictures are stored (CS: 1 Rec. 470M and 2 Rec. 470BG both read as bt470bg; PF: 0
/// 4:2:0, 2 4:2:2, 3 4:4:4).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Theora {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub look: Look,
    /// KFGSHIFT and whether granule positions count from 1 (version 3.2.1 on).
    pub shift: u32,
    pub from_one: bool,
}

pub fn theora(h: &[u8]) -> Option<Theora> {
    if h.len() < 42 || &h[..7] != b"\x80theora" || h[7] != 3 {
        return None;
    }
    let be = |at: usize, n: usize| h[at..at + n].iter().fold(0u32, |v, &b| (v << 8) | b as u32);
    let (vmin, vrev) = (h[8], h[9]);
    let (picw, pich) = (be(14, 3), be(17, 3));
    let (frn, frd) = (be(22, 4), be(26, 4));
    let cs = h[36];
    // NOMBR (24), QUAL (6), KFGSHIFT (5), PF (2), reserved (3)
    let tail = be(40, 2);
    let shift = (tail >> 5) & 31;
    let pf = (tail >> 3) & 3;
    let pix = match pf {
        0 => "yuv420p",
        2 => "yuv422p",
        3 => "yuv444p",
        _ => "",
    };
    let space = match cs {
        0 | 3 => "unknown",
        1 | 2 => "bt470bg",
        _ => "",
    };
    Some(Theora {
        width: picw,
        height: pich,
        fps: if frd > 0 { frn as f64 / frd as f64 } else { 0.0 },
        look: Look::new(pix, space),
        shift,
        from_one: (vmin, vrev) >= (2, 1),
    })
}

/// MPEG-4 Part 2 (ISO/IEC 14496-2): 4:2:0, the matrix from the visual object header's video_signal_type (6.2.2)
/// when it has a colour description. `parts`: where the stream's headers are (an AVI's or Matroska's extra data,
/// the first frame), each read up to its video object layer. Studio profiles (other formats) are not known here.
pub fn mpeg4_part2(parts: &[&[u8]]) -> Look {
    let mut matrix = 2u16;
    for d in parts {
        let starts = d.windows(4).enumerate().filter(|(_, w)| w[..3] == [0, 0, 1]).map(|(i, _)| i);
        for i in starts {
            match d[i + 3] {
                // visual_object_sequence: profile_and_level_indication; 0xE1 to 0xE8 are the studio profiles
                0xB0 if d.get(i + 4).is_some_and(|p| (0xE1..=0xE8).contains(p)) => return Look::default(),
                0xB5 => match visual_object_matrix(&d[i + 4..]) {
                    Ok(Some(m)) => matrix = m,
                    Ok(None) => {}
                    Err(_) => return Look::default(),
                },
                // the video object layer: the headers before it have been read
                0x20..=0x2F => break,
                _ => {}
            }
        }
    }
    Look::new("yuv420p", matrix_name(matrix))
}

/// visual_object( ) after its start code, as far as the colour description's matrix_coefficients.
fn visual_object_matrix(d: &[u8]) -> Result<Option<u16>, String> {
    let mut b = crate::h264::Bits::new(d);
    if b.u(1)? == 1 {
        b.u(7)?; // visual_object_verid, visual_object_priority
    }
    let kind = b.u(4)?;
    // video ID 1 and still texture ID 2 carry a video_signal_type
    if (kind == 1 || kind == 2) && b.u(1)? == 1 {
        b.u(4)?; // video_format, video_range
        if b.u(1)? == 1 {
            b.u(16)?; // colour_primaries, transfer_characteristics
            return Ok(Some(b.u(8)? as u16));
        }
    }
    Ok(None)
}

/// A PNG picture's IHDR (bit depth, colour type): the formats ffprobe was seen to give (all named gbr).
pub fn png(d: &[u8]) -> Look {
    if d.len() < 26 || &d[..8] != b"\x89PNG\r\n\x1a\n" || &d[12..16] != b"IHDR" {
        return Look::default();
    }
    let pix = match (d[24], d[25]) {
        (8, 2) => "rgb24",
        (16, 2) => "rgb48be",
        (8, 6) => "rgba",
        (8, 0) => "gray",
        (1, 0) => "monob",
        (8, 3) => "pal8",
        _ => return Look::default(),
    };
    Look::new(pix, "gbr")
}

/// QuickTime RLE ('rle ') by the sample description's depth.
pub fn qtrle(depth: u16) -> Look {
    match depth {
        16 => Look::new("rgb555le", "unknown"),
        24 => Look::new("rgb24", "unknown"),
        32 => Look::new("argb", "unknown"),
        // QuickTime's 8-bit grey (32 + 8) comes as a palette
        40 => Look::new("pal8", "unknown"),
        _ => Look::default(),
    }
}

/// Uncompressed AVI pictures (BI_RGB) by biBitCount.
pub fn avi_rgb(bits: u16) -> Look {
    match bits {
        8 => Look::new("pal8", "unknown"),
        16 => Look::new("rgb555le", "unknown"),
        24 => Look::new("bgr24", "unknown"),
        32 => Look::new("bgra", "unknown"),
        _ => Look::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_precedence() {
        assert_eq!((matrix_name(0), matrix_name(1), matrix_name(2), matrix_name(6), matrix_name(17), matrix_name(18)), ("gbr", "bt709", "unknown", "smpte170m", "ycgco-ro", ""));
        for m in 0..18u8 {
            assert_eq!(matrix_number(matrix_name(m as u16)), Some(m));
        }
        assert_eq!((matrix_number(""), matrix_number("bt601")), (None, None));
        let c = Coded { j_names: true, ..Coded::new(Chroma::C420, 8, 1) };
        // the container's matrix wins unless it says unspecified (MP4) or unspecified/reserved (Matroska)
        assert_eq!(c.look(Boxed::mp4(Some((6, Some(false))), None)).color_space, "smpte170m");
        assert_eq!(c.look(Boxed::mp4(Some((2, Some(false))), None)).color_space, "bt709");
        assert_eq!(c.look(Boxed::mp4(Some((3, None)), None)).color_space, "reserved");
        assert_eq!(c.look(Boxed::mkv(Some(3), None)).color_space, "bt709");
        assert_eq!(c.look(Boxed::mkv(Some(5), None)).color_space, "bt470bg");
        assert_eq!(c.look(Boxed::mp4(None, Some((6, false)))).color_space, "smpte170m");
        // the codec's range when it gives one, else the container's
        assert_eq!(c.look(Boxed::mp4(Some((2, Some(true))), None)).pix_fmt, "yuvj420p");
        assert_eq!(Coded { full: Some(false), ..c }.look(Boxed::mkv(None, Some(2))).pix_fmt, "yuv420p");
        assert_eq!(Coded { full: Some(true), ..c }.look(Boxed::mkv(None, Some(1))).pix_fmt, "yuvj420p");
        // control: no "j" at 10 bits or for codecs without the names
        assert_eq!(Coded { full: Some(true), depth: 10, ..c }.look(Boxed::default()).pix_fmt, "yuv420p10le");
        assert_eq!(Coded { full: Some(true), j_names: false, ..c }.look(Boxed::default()).pix_fmt, "yuv420p");
        assert_eq!(Coded { rgb: true, chroma: Chroma::C444, ..c }.look(Boxed::default()).pix_fmt, "gbrp");
        assert_eq!(Coded { chroma: Chroma::Gray, ..c }.look(Boxed::default()).pix_fmt, "gray");
        assert_eq!(Coded { chroma: Chroma::Gray, gray_as_420: true, ..c }.look(Boxed::default()).pix_fmt, "yuv420p");
        assert_eq!(Coded { depth: 9, ..c }.look(Boxed::default()).pix_fmt, "");
    }
}
