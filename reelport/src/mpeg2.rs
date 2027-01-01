//! MPEG-2 video (ITU-T H.262 | ISO/IEC 13818-2) elementary streams, read as far as decoding on the graphics card
//! needs: the start codes (6.2.1, Table 6-1), the sequence header and its extensions (6.2.2: sequence extension,
//! sequence display extension), the group of pictures header (6.2.2.6), the picture header and picture coding
//! extension (6.2.3, 6.2.3.1), the quant matrix extension (6.2.3.2) and each slice's header and first macroblock
//! address (6.2.4, 6.2.5, Table B.1). The accelerator parses the macroblocks itself (DXVA's VLD mode), so a slice is
//! handed on with its position, its quantiser_scale_code and where its macroblock data starts.
//!
//! The quantiser matrices are kept as the bitstream codes them: in the default zigzag scan (7.3.1, Figure 7-2), the
//! order DXVA_QmatrixData takes for MPEG-2. A sequence header puts them back to their defaults (6.3.11).
//!
//! MPEG-1 video (ISO/IEC 11172-2: a sequence header with no sequence extension) is read too, by the differences H.262
//! Annex D.9 lists; it and the 4:2:2 chroma format are decoded by reelport itself (soft::mpeg2; no graphics card here
//! does). 4:4:4 and scalable streams (their slices carry fields this reader does not read) are refused. Portable: no Windows types. Every length comes from the data and is checked:
//! a damaged stream gives an error, never a panic.

pub type Result<T> = std::result::Result<T, String>;

pub const PICTURE: u8 = 0x00;
pub const USER_DATA: u8 = 0xB2;
pub const SEQUENCE_HEADER: u8 = 0xB3;
pub const EXTENSION: u8 = 0xB5;
pub const SEQUENCE_END: u8 = 0xB7;
pub const GROUP: u8 = 0xB8;

/// picture_coding_type (Table 6-12).
pub const I: u8 = 1;
pub const P: u8 = 2;
pub const B: u8 = 3;

/// picture_structure (Table 6-14).
pub const TOP_FIELD: u8 = 1;
pub const BOTTOM_FIELD: u8 = 2;
pub const FRAME: u8 = 3;

/// scan[0][v][u] of Figure 7-2: the zigzag position of each coefficient (row v, column u).
pub const ZIGZAG: [[u8; 8]; 8] = [
    [0, 1, 5, 6, 14, 15, 27, 28],
    [2, 4, 7, 13, 16, 26, 29, 42],
    [3, 8, 12, 17, 25, 30, 41, 43],
    [9, 11, 18, 24, 31, 40, 44, 53],
    [10, 19, 23, 32, 39, 45, 52, 54],
    [20, 22, 33, 38, 46, 51, 55, 60],
    [21, 34, 37, 47, 50, 56, 59, 61],
    [35, 36, 48, 49, 57, 58, 62, 63],
];

/// The default intra matrix of 6.3.11, as W[v][u] (row v, column u).
const DEFAULT_INTRA: [[u8; 8]; 8] = [
    [8, 16, 19, 22, 26, 27, 29, 34],
    [16, 16, 22, 24, 27, 29, 34, 37],
    [19, 22, 26, 27, 29, 34, 34, 38],
    [22, 22, 26, 27, 29, 34, 37, 40],
    [22, 26, 27, 29, 32, 35, 40, 48],
    [26, 27, 29, 32, 35, 40, 48, 58],
    [26, 27, 29, 34, 38, 46, 56, 69],
    [27, 29, 35, 38, 46, 56, 69, 83],
];

/// A matrix in the order the bitstream codes it (W'[n] of 7.3.1) from W[v][u].
pub fn to_zigzag(w: &[[u8; 8]; 8]) -> [u8; 64] {
    let mut out = [0u8; 64];
    for v in 0..8 {
        for u in 0..8 {
            out[ZIGZAG[v][u] as usize] = w[v][u];
        }
    }
    out
}

/// The four quantiser matrices in use (intra and non-intra, luminance and chrominance), each in zigzag order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Matrices {
    pub intra: [u8; 64],
    pub non_intra: [u8; 64],
    pub chroma_intra: [u8; 64],
    pub chroma_non_intra: [u8; 64],
}

impl Default for Matrices {
    /// 6.3.11: the default intra matrix, and 16 everywhere for non-intra blocks.
    fn default() -> Matrices {
        let intra = to_zigzag(&DEFAULT_INTRA);
        Matrices { intra, non_intra: [16; 64], chroma_intra: intra, chroma_non_intra: [16; 64] }
    }
}

/// An MSB-first bit reader.
pub struct Bits<'a> {
    d: &'a [u8],
    pos: usize,
}

impl<'a> Bits<'a> {
    pub fn new(d: &'a [u8]) -> Bits<'a> {
        Bits { d, pos: 0 }
    }
    /// Bits read so far.
    pub fn pos(&self) -> usize {
        self.pos
    }
    pub fn u(&mut self, n: u32) -> Result<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            let byte = *self.d.get(self.pos / 8).ok_or("damaged stream: a header ends early")?;
            v = (v << 1) | ((byte >> (7 - (self.pos % 8))) & 1) as u32;
            self.pos += 1;
        }
        Ok(v)
    }
    pub fn flag(&mut self) -> Result<bool> {
        Ok(self.u(1)? == 1)
    }
    /// The next `n` bits without reading them (zeros past the end).
    pub fn peek(&self, n: u32) -> u32 {
        let mut v = 0u32;
        for i in 0..n as usize {
            let p = self.pos + i;
            let bit = self.d.get(p / 8).map_or(0, |b| (b >> (7 - (p % 8))) & 1);
            v = (v << 1) | bit as u32;
        }
        v
    }
    fn matrix(&mut self) -> Result<[u8; 64]> {
        let mut m = [0u8; 64];
        for x in &mut m {
            *x = self.u(8)? as u8;
            if *x == 0 {
                return Err("damaged stream: a quantiser matrix holds 0".into());
            }
        }
        Ok(m)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SequenceExtension {
    pub profile_and_level: u8,
    pub progressive_sequence: bool,
    /// Table 6-5: 1 is 4:2:0, 2 is 4:2:2, 3 is 4:4:4.
    pub chroma_format: u8,
    pub low_delay: bool,
    pub frame_rate_extension_n: u8,
    pub frame_rate_extension_d: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SequenceDisplay {
    pub video_format: u8,
    /// colour_primaries, transfer_characteristics, matrix_coefficients when colour_description is set.
    pub colour: Option<(u8, u8, u8)>,
    pub display_horizontal_size: u32,
    pub display_vertical_size: u32,
}

/// A sequence header (6.2.2.1) with the extensions that follow it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sequence {
    horizontal_size_value: u32,
    vertical_size_value: u32,
    pub aspect_ratio_information: u8,
    pub frame_rate_code: u8,
    pub intra: Option<[u8; 64]>,
    pub non_intra: Option<[u8; 64]>,
    pub ext: Option<SequenceExtension>,
    pub display: Option<SequenceDisplay>,
    /// A sequence_scalable_extension follows (refused).
    pub scalable: bool,
}

impl Sequence {
    /// horizontal_size and vertical_size (6.3.3, with the extension's two high bits each): the displayable part.
    pub fn width(&self) -> u32 {
        self.horizontal_size_value
    }
    pub fn height(&self) -> u32 {
        self.vertical_size_value
    }
    pub fn progressive(&self) -> bool {
        self.ext.is_none_or(|e| e.progressive_sequence)
    }
    pub fn mb_width(&self) -> u32 {
        self.width().div_ceil(16)
    }
    /// mb_height of a frame picture (6.3.3: whole field pairs of macroblocks when the sequence is not progressive).
    pub fn mb_height(&self) -> u32 {
        if self.progressive() {
            self.height().div_ceil(16)
        } else {
            2 * self.height().div_ceil(32)
        }
    }
    /// frame_rate (Table 6-4 times the extension's ratio), as a fraction; None for a reserved code.
    pub fn frame_rate(&self) -> Option<(u32, u32)> {
        let (n, d) = match self.frame_rate_code {
            1 => (24000, 1001),
            2 => (24, 1),
            3 => (25, 1),
            4 => (30000, 1001),
            5 => (30, 1),
            6 => (50, 1),
            7 => (60000, 1001),
            8 => (60, 1),
            _ => return None,
        };
        let (en, ed) = self.ext.map_or((0, 0), |e| (e.frame_rate_extension_n as u32, e.frame_rate_extension_d as u32));
        Some((n * (en + 1), d * (ed + 1)))
    }
    /// The shape of a stored sample (6.3.3): square for code 1, else the display aspect ratio of Table 6-3 times
    /// the display size (the sequence display extension's, else the coded horizontal_size and vertical_size)
    /// turned into a sample aspect ratio. None for a forbidden or reserved code.
    pub fn sar(&self) -> Option<crate::shape::Sar> {
        let (dw, dh): (u64, u64) = match self.aspect_ratio_information {
            1 => return Some(crate::shape::SQUARE),
            2 => (4, 3),
            3 => (16, 9),
            4 => (221, 100),
            _ => return None,
        };
        let (w, h) = match self.display {
            Some(d) if d.display_horizontal_size > 0 && d.display_vertical_size > 0 => (d.display_horizontal_size, d.display_vertical_size),
            _ => (self.width(), self.height()),
        };
        if w == 0 || h == 0 {
            return None;
        }
        crate::shape::reduce(dw * h as u64, dh * w as u64)
    }
    /// The matrix_coefficients of the sequence display extension (H.273 codes), when it gives them.
    pub fn matrix(&self) -> Option<u8> {
        self.display.and_then(|d| d.colour).map(|c| c.2)
    }
}

/// The largest picture decoded, in macroblocks: 8192 by 4352 samples (H.262's high levels stop at 1920 by 1152).
pub const MAX_MBS: u32 = 512 * 272;

/// Why a stream is not decoded on the graphics card, though reelport decodes it itself (None: it is).
pub fn card_refusal(s: &Sequence) -> Option<&'static str> {
    match s.ext {
        None => Some("graphics cards don't decode MPEG-1 video"),
        Some(e) if e.chroma_format != 1 => Some("graphics cards don't decode MPEG-2 video in 4:2:2"),
        _ => None,
    }
}

/// Why a stream is not decoded by reelport at all (None: it is, on the graphics card or by soft::mpeg2).
pub fn refusal(s: &Sequence) -> Option<String> {
    if s.ext.is_some_and(|e| !(1..=2).contains(&e.chroma_format)) {
        return Some("MPEG-2 video in 4:4:4 is not decoded by reelport (4:2:0 and 4:2:2 are)".into());
    }
    if s.scalable {
        return Some("scalable MPEG-2 video is not decoded by reelport".into());
    }
    if s.width() == 0 || s.height() == 0 {
        return Some("damaged stream: the MPEG-2 picture has no size".into());
    }
    if s.mb_width() * s.mb_height() > MAX_MBS {
        return Some(format!("an MPEG-2 picture of {}x{} is larger than reelport decodes", s.width(), s.height()));
    }
    None
}

/// The data after a start code (`d` starts with its 00 00 01 xx).
fn body(d: &[u8]) -> &[u8] {
    d.get(4..).unwrap_or(&[])
}

/// sequence_header() (6.2.2.1), from its start code.
pub fn parse_sequence_header(d: &[u8]) -> Result<Sequence> {
    let mut b = Bits::new(body(d));
    let w = b.u(12)?;
    let h = b.u(12)?;
    let aspect = b.u(4)? as u8;
    let rate = b.u(4)? as u8;
    b.u(18)?; // bit_rate_value
    b.u(1)?; // marker_bit
    b.u(10)?; // vbv_buffer_size_value
    b.u(1)?; // constrained_parameters_flag
    let intra = if b.flag()? { Some(b.matrix()?) } else { None };
    let non_intra = if b.flag()? { Some(b.matrix()?) } else { None };
    Ok(Sequence { horizontal_size_value: w, vertical_size_value: h, aspect_ratio_information: aspect, frame_rate_code: rate, intra, non_intra, ext: None, display: None, scalable: false })
}

/// sequence_extension() (6.2.2.3), from its start code; sets the size's high bits.
fn sequence_extension(d: &[u8], s: &mut Sequence) -> Result<()> {
    let mut b = Bits::new(body(d));
    b.u(4)?; // extension_start_code_identifier
    let profile_and_level = b.u(8)? as u8;
    let progressive_sequence = b.flag()?;
    let chroma_format = b.u(2)? as u8;
    let hx = b.u(2)?;
    let vx = b.u(2)?;
    b.u(12)?; // bit_rate_extension
    b.u(1)?;
    b.u(8)?; // vbv_buffer_size_extension
    let low_delay = b.flag()?;
    let frame_rate_extension_n = b.u(2)? as u8;
    let frame_rate_extension_d = b.u(5)? as u8;
    s.horizontal_size_value = (s.horizontal_size_value & 0xFFF) | (hx << 12);
    s.vertical_size_value = (s.vertical_size_value & 0xFFF) | (vx << 12);
    s.ext = Some(SequenceExtension { profile_and_level, progressive_sequence, chroma_format, low_delay, frame_rate_extension_n, frame_rate_extension_d });
    Ok(())
}

/// sequence_display_extension() (6.2.2.4), from its start code.
fn sequence_display(d: &[u8]) -> Result<SequenceDisplay> {
    let mut b = Bits::new(body(d));
    b.u(4)?;
    let video_format = b.u(3)? as u8;
    let colour = if b.flag()? { Some((b.u(8)? as u8, b.u(8)? as u8, b.u(8)? as u8)) } else { None };
    let display_horizontal_size = b.u(14)?;
    b.u(1)?;
    let display_vertical_size = b.u(14)?;
    Ok(SequenceDisplay { video_format, colour, display_horizontal_size, display_vertical_size })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Gop {
    pub closed_gop: bool,
    pub broken_link: bool,
}

/// picture_header() (6.2.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct PictureHeader {
    pub temporal_reference: u16,
    pub coding_type: u8,
    pub full_pel_forward_vector: bool,
    pub forward_f_code: u8,
    pub full_pel_backward_vector: bool,
    pub backward_f_code: u8,
}

pub fn parse_picture_header(d: &[u8]) -> Result<PictureHeader> {
    let mut b = Bits::new(body(d));
    let temporal_reference = b.u(10)? as u16;
    let coding_type = b.u(3)? as u8;
    b.u(16)?; // vbv_delay
    let mut h = PictureHeader { temporal_reference, coding_type, ..Default::default() };
    if coding_type == P || coding_type == B {
        h.full_pel_forward_vector = b.flag()?;
        h.forward_f_code = b.u(3)? as u8;
    }
    if coding_type == B {
        h.full_pel_backward_vector = b.flag()?;
        h.backward_f_code = b.u(3)? as u8;
    }
    Ok(h)
}

/// picture_coding_extension() (6.2.3.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct PictureCoding {
    /// f_code[s][t]: s 0 forward, 1 backward; t 0 horizontal, 1 vertical.
    pub f_code: [[u8; 2]; 2],
    pub intra_dc_precision: u8,
    pub picture_structure: u8,
    pub top_field_first: bool,
    pub frame_pred_frame_dct: bool,
    pub concealment_motion_vectors: bool,
    pub q_scale_type: bool,
    pub intra_vlc_format: bool,
    pub alternate_scan: bool,
    pub repeat_first_field: bool,
    pub chroma_420_type: bool,
    pub progressive_frame: bool,
}

fn picture_coding(d: &[u8]) -> Result<PictureCoding> {
    let mut b = Bits::new(body(d));
    b.u(4)?;
    let mut f_code = [[0u8; 2]; 2];
    for s in &mut f_code {
        for t in s.iter_mut() {
            *t = b.u(4)? as u8;
        }
    }
    Ok(PictureCoding {
        f_code,
        intra_dc_precision: b.u(2)? as u8,
        picture_structure: b.u(2)? as u8,
        top_field_first: b.flag()?,
        frame_pred_frame_dct: b.flag()?,
        concealment_motion_vectors: b.flag()?,
        q_scale_type: b.flag()?,
        intra_vlc_format: b.flag()?,
        alternate_scan: b.flag()?,
        repeat_first_field: b.flag()?,
        chroma_420_type: b.flag()?,
        progressive_frame: b.flag()?,
    })
}

/// What an MPEG-1 picture's coding extension would say (H.262 Annex D.9: a whole progressive frame, one prediction a
/// macroblock, eight bits of DC, the first tables and scan), its f_codes from the picture header.
fn mpeg1_coding(h: &PictureHeader) -> PictureCoding {
    PictureCoding {
        f_code: [[h.forward_f_code; 2], [h.backward_f_code; 2]],
        picture_structure: FRAME,
        frame_pred_frame_dct: true,
        progressive_frame: true,
        ..Default::default()
    }
}

/// quant_matrix_extension() (6.2.3.2): replaces the matrices it loads (4:2:0: the chrominance matrices follow the
/// luminance ones, 6.3.11).
fn quant_matrix_extension(d: &[u8], m: &mut Matrices) -> Result<()> {
    let mut b = Bits::new(body(d));
    b.u(4)?;
    if b.flag()? {
        m.intra = b.matrix()?;
        m.chroma_intra = m.intra;
    }
    if b.flag()? {
        m.non_intra = b.matrix()?;
        m.chroma_non_intra = m.non_intra;
    }
    if b.flag()? {
        m.chroma_intra = b.matrix()?;
    }
    if b.flag()? {
        m.chroma_non_intra = b.matrix()?;
    }
    Ok(())
}

/// One slice: where it is in the access unit (from its start code, `size` octets up to the next start code), the
/// position of its first macroblock, its quantiser_scale_code and how many bits of slice header (start code
/// included) come before its first macroblock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slice {
    pub offset: usize,
    pub size: usize,
    pub row: u32,
    pub column: u32,
    pub quantiser_scale_code: u8,
    pub mb_bit_offset: u32,
}

/// macroblock_address_increment (Table B.1) and the macroblock_escape codes before it: the value and the bits read.
pub fn address_increment(b: &mut Bits) -> Result<u32> {
    let mut add = 0;
    // (0000 0001 111 is MPEG-1's macroblock_stuffing)
    while matches!(b.peek(11), 0b00000001000 | 0b00000001111) {
        add += if b.u(11)? == 0b00000001000 { 33 } else { 0 };
        if add > 33 * 200 {
            return Err("damaged stream: a slice's first macroblock address runs on".into());
        }
    }
    // (code, length, value) for the codes of Table B.1
    const LONG: [(u32, u32, u32); 26] = [
        (0b00000111, 8, 14),
        (0b00000110, 8, 15),
        (0b00001011, 8, 10),
        (0b00001010, 8, 11),
        (0b00001001, 8, 12),
        (0b00001000, 8, 13),
        (0b0000010111, 10, 16),
        (0b0000010110, 10, 17),
        (0b0000010101, 10, 18),
        (0b0000010100, 10, 19),
        (0b0000010011, 10, 20),
        (0b0000010010, 10, 21),
        (0b00000100011, 11, 22),
        (0b00000100010, 11, 23),
        (0b00000100001, 11, 24),
        (0b00000100000, 11, 25),
        (0b00000011111, 11, 26),
        (0b00000011110, 11, 27),
        (0b00000011101, 11, 28),
        (0b00000011100, 11, 29),
        (0b00000011011, 11, 30),
        (0b00000011010, 11, 31),
        (0b00000011001, 11, 32),
        (0b00000011000, 11, 33),
        (0b0000111, 7, 8),
        (0b0000110, 7, 9),
    ];
    const SHORT: [(u32, u32, u32); 7] = [(0b1, 1, 1), (0b011, 3, 2), (0b010, 3, 3), (0b0011, 4, 4), (0b0010, 4, 5), (0b00011, 5, 6), (0b00010, 5, 7)];
    for &(code, len, value) in SHORT.iter().chain(LONG.iter()) {
        if b.peek(len) == code {
            b.u(len)?;
            return Ok(add + value);
        }
    }
    Err("damaged stream: no macroblock_address_increment at a slice's start".into())
}

/// slice() up to its first macroblock's address (6.2.4), from its start code at `offset` of `au`.
fn parse_slice(d: &[u8], offset: usize, size: usize, s: &Sequence) -> Result<Slice> {
    let vertical = *d.get(3).ok_or("damaged stream: a slice ends early")? as u32;
    let mut b = Bits::new(d);
    b.u(32)?;
    let ext = if s.height() > 2800 { b.u(3)? } else { 0 };
    let quantiser_scale_code = b.u(5)? as u8;
    if b.peek(1) == 1 {
        // slice_extension_flag, intra_slice, slice_picture_id_enable, slice_picture_id
        b.u(9)?;
        let mut n = 0;
        while b.peek(1) == 1 {
            b.u(9)?; // extra_bit_slice and extra_information_slice
            n += 1;
            if n > 1 << 16 {
                return Err("damaged stream: a slice header runs on".into());
            }
        }
    }
    b.u(1)?; // extra_bit_slice (0)
    let mb_bit_offset = b.pos() as u32;
    let increment = address_increment(&mut b)?;
    let row = (ext << 7) + vertical - 1;
    Ok(Slice { offset, size, row, column: increment - 1, quantiser_scale_code, mb_bit_offset })
}

/// One coded picture (a frame, or one field of a frame) with what decoding it needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Picture {
    pub header: PictureHeader,
    pub coding: PictureCoding,
    /// The quantiser matrices in use for this picture (after its quant matrix extension, if any).
    pub matrices: Matrices,
    pub slices: Vec<Slice>,
    /// The second field of a frame (the first was the picture before it).
    pub second_field: bool,
}

impl Picture {
    pub fn is_field(&self) -> bool {
        self.coding.picture_structure != FRAME
    }
}

/// The pictures of one access unit (a frame: one frame picture or two field pictures), and the headers it began
/// with.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Frame {
    pub pictures: Vec<Picture>,
    /// A sequence header came in this access unit.
    pub sequence: bool,
    pub gop: Option<Gop>,
}

impl Frame {
    pub fn coding_type(&self) -> u8 {
        self.pictures.first().map_or(0, |p| p.header.coding_type)
    }
    /// The first field's (or the frame picture's) coding extension.
    pub fn coding(&self) -> PictureCoding {
        self.pictures.first().map(|p| p.coding).unwrap_or_default()
    }
    /// A frame others refer to (I or P); B frames are not.
    pub fn is_reference(&self) -> bool {
        self.coding_type() != B
    }
}

/// The start codes in `d`: (position of the 00 00 01, start code value).
pub fn start_codes(d: &[u8]) -> Vec<(usize, u8)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i + 3 < d.len() {
        if d[i + 2] > 1 {
            i += 3;
        } else if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 {
            out.push((i, d[i + 3]));
            i += 4;
        } else {
            i += 1;
        }
    }
    out
}

/// The headers in force while reading a stream: the sequence (with its extensions) and the matrices.
#[derive(Clone, Debug, Default)]
pub struct Parser {
    pub seq: Option<Sequence>,
    pub matrices: Matrices,
    /// The previous picture was the first field of a frame (its parity): the next field completes it.
    open_field: Option<u8>,
}

impl Parser {
    /// Reads the sequence header (and its extensions) at the start of `d`, as a stream's configuration (a Matroska
    /// CodecPrivate, or the first access unit).
    pub fn configure(&mut self, d: &[u8]) -> Result<()> {
        self.frame(d)?;
        if self.seq.is_none() {
            return Err("the MPEG-2 stream has no sequence header".into());
        }
        Ok(())
    }

    /// Forgets a half-decoded field pair (a seek).
    pub fn reset(&mut self) {
        self.open_field = None;
    }

    /// The pictures of an access unit, in decoding order.
    pub fn frame(&mut self, d: &[u8]) -> Result<Frame> {
        let codes = start_codes(d);
        let mut out = Frame::default();
        // which header the extensions that follow belong to: 0 sequence, 2 picture (6.2.2.2.1)
        let mut after = None;
        let mut current: Option<Picture> = None;
        let mut coded = false;
        let finish = |p: Option<Picture>, out: &mut Frame, open: &mut Option<u8>| -> Result<()> {
            if let Some(p) = p {
                if p.slices.is_empty() {
                    return Ok(());
                }
                // the second field of a pair is decoded into the first one's frame (6.1.1.4)
                let mut p = p;
                if p.is_field() {
                    match *open {
                        Some(par) if par != p.coding.picture_structure => {
                            p.second_field = true;
                            *open = None;
                        }
                        _ => *open = Some(p.coding.picture_structure),
                    }
                } else {
                    *open = None;
                }
                out.pictures.push(p);
            }
            Ok(())
        };
        for (k, &(at, code)) in codes.iter().enumerate() {
            let end = codes.get(k + 1).map_or(d.len(), |c| c.0);
            let unit = &d[at..end];
            match code {
                SEQUENCE_HEADER => {
                    finish(current.take(), &mut out, &mut self.open_field)?;
                    let s = parse_sequence_header(unit)?;
                    // 6.3.11: back to the defaults, then the matrices the header loads
                    let mut m = Matrices::default();
                    if let Some(q) = s.intra {
                        (m.intra, m.chroma_intra) = (q, q);
                    }
                    if let Some(q) = s.non_intra {
                        (m.non_intra, m.chroma_non_intra) = (q, q);
                    }
                    self.matrices = m;
                    self.seq = Some(s);
                    out.sequence = true;
                    after = Some(0);
                }
                EXTENSION => {
                    let id = unit.get(4).map_or(0, |b| b >> 4);
                    match (after, id) {
                        (Some(0), 1) => {
                            if let Some(s) = self.seq.as_mut() {
                                sequence_extension(unit, s)?;
                            }
                        }
                        (Some(0), 2) => {
                            if let Some(s) = self.seq.as_mut() {
                                s.display = Some(sequence_display(unit)?);
                            }
                        }
                        (Some(0), 5) => {
                            if let Some(s) = self.seq.as_mut() {
                                s.scalable = true;
                            }
                        }
                        (Some(2), 8) => {
                            if let Some(p) = current.as_mut() {
                                p.coding = picture_coding(unit)?;
                                coded = true;
                            }
                        }
                        (Some(2), 3) => {
                            quant_matrix_extension(unit, &mut self.matrices)?;
                            if let Some(p) = current.as_mut() {
                                p.matrices = self.matrices;
                            }
                        }
                        _ => {}
                    }
                }
                GROUP => {
                    finish(current.take(), &mut out, &mut self.open_field)?;
                    let mut b = Bits::new(body(unit));
                    b.u(25)?;
                    out.gop = Some(Gop { closed_gop: b.flag()?, broken_link: b.flag()? });
                    after = Some(1);
                }
                PICTURE => {
                    finish(current.take(), &mut out, &mut self.open_field)?;
                    let header = parse_picture_header(unit)?;
                    if !(I..=B).contains(&header.coding_type) {
                        return Err(format!("damaged stream: picture_coding_type {}", header.coding_type));
                    }
                    current = Some(Picture { header, coding: PictureCoding::default(), matrices: self.matrices, slices: Vec::new(), second_field: false });
                    coded = false;
                    after = Some(2);
                }
                0x01..=0xAF => {
                    after = None;
                    let Some(p) = current.as_mut() else { continue };
                    let Some(s) = self.seq.as_ref() else { continue };
                    if !coded {
                        if s.ext.is_some() {
                            return Err("damaged stream: an MPEG-2 picture with no coding extension".into());
                        }
                        p.coding = mpeg1_coding(&p.header);
                        coded = true;
                    }
                    let slice = parse_slice(unit, at, end - at, s)?;
                    p.slices.push(slice);
                }
                _ => after = None,
            }
        }
        finish(current.take(), &mut out, &mut self.open_field)?;
        for p in &out.pictures {
            if !(TOP_FIELD..=FRAME).contains(&p.coding.picture_structure) {
                return Err("damaged stream: picture_structure 0".into());
            }
        }
        Ok(out)
    }
}

/// The sequence header (with its extensions) at or after the start of `d`, if any.
pub fn sequence_in(d: &[u8]) -> Option<Sequence> {
    let mut p = Parser::default();
    let at = start_codes(d).into_iter().find(|c| c.1 == SEQUENCE_HEADER)?.0;
    // read only up to the first picture: a damaged picture after it must not hide the header
    let end = start_codes(&d[at..]).into_iter().find(|c| c.1 == PICTURE || c.1 == GROUP).map_or(d.len(), |c| at + c.0);
    p.frame(&d[at..end]).ok()?;
    p.seq
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Writes bits MSB first (test streams).
    #[derive(Default)]
    pub struct Writer {
        pub d: Vec<u8>,
        n: u32,
    }

    impl Writer {
        pub fn put(&mut self, v: u32, bits: u32) {
            for i in (0..bits).rev() {
                if self.n.is_multiple_of(8) {
                    self.d.push(0);
                }
                let last = self.d.len() - 1;
                self.d[last] |= (((v >> i) & 1) as u8) << (7 - self.n % 8);
                self.n += 1;
            }
        }
        /// Pads to a byte and writes a start code.
        pub fn code(&mut self, value: u8) {
            self.n = self.n.div_ceil(8) * 8;
            self.d.extend_from_slice(&[0, 0, 1, value]);
            self.n += 32;
        }
    }

    /// A sequence header (720x576, 16:9, 25 Hz) with a sequence extension (interlaced 4:2:0) and a display
    /// extension (BT.470 colour).
    pub fn sequence(w: &mut Writer, chroma: u32, progressive: bool) {
        w.code(SEQUENCE_HEADER);
        w.put(720, 12);
        w.put(576, 12);
        w.put(3, 4);
        w.put(3, 4);
        w.put(15000, 18);
        w.put(1, 1);
        w.put(112, 10);
        w.put(0, 1);
        w.put(0, 1); // no intra matrix
        w.put(1, 1); // a non-intra matrix of 20s
        for _ in 0..64 {
            w.put(20, 8);
        }
        w.code(EXTENSION);
        w.put(1, 4);
        w.put(0x48, 8);
        w.put(progressive as u32, 1);
        w.put(chroma, 2);
        w.put(0, 2);
        w.put(0, 2);
        w.put(0, 12);
        w.put(1, 1);
        w.put(0, 8);
        w.put(0, 1);
        w.put(0, 2);
        w.put(0, 5);
        w.code(EXTENSION);
        w.put(2, 4);
        w.put(1, 3);
        w.put(1, 1);
        w.put(5, 8);
        w.put(5, 8);
        w.put(5, 8);
        w.put(704, 14);
        w.put(1, 1);
        w.put(576, 14);
    }

    pub fn picture(w: &mut Writer, tr: u32, kind: u8, structure: u32, quant: bool) {
        w.code(PICTURE);
        w.put(tr, 10);
        w.put(kind as u32, 3);
        w.put(0xFFFF, 16);
        if kind == P || kind == B {
            w.put(0, 1);
            w.put(7, 3);
        }
        if kind == B {
            w.put(0, 1);
            w.put(7, 3);
        }
        w.put(0, 1);
        w.code(EXTENSION);
        w.put(8, 4);
        for f in [2, 3, 4, 5] {
            w.put(if kind == I { 15 } else { f }, 4);
        }
        w.put(1, 2); // intra_dc_precision 9 bits
        w.put(structure, 2);
        w.put(1, 1); // top_field_first
        w.put(0, 1);
        w.put(1, 1); // concealment_motion_vectors
        w.put(1, 1); // q_scale_type
        w.put(0, 1);
        w.put(1, 1); // alternate_scan
        w.put(0, 1);
        w.put(0, 1);
        w.put(0, 1); // progressive_frame
        w.put(0, 1);
        if quant {
            w.code(EXTENSION);
            w.put(3, 4);
            w.put(1, 1);
            w.put(8, 8);
            for _ in 1..64 {
                w.put(30, 8);
            }
            w.put(0, 1);
            w.put(0, 1);
            w.put(0, 1);
        }
    }

    /// A slice at `row` (1-based slice_vertical_position) whose first macroblock is `skip` + 1 along, with an
    /// extra slice header byte when `extra`.
    pub fn slice(w: &mut Writer, row: u8, q: u32, skip: u32, extra: bool) {
        w.code(row);
        w.put(q, 5);
        if extra {
            w.put(1, 1);
            w.put(0, 1);
            w.put(0, 1);
            w.put(5, 6);
            w.put(1, 1);
            w.put(0xAB, 8);
        }
        w.put(0, 1);
        for _ in 0..skip / 33 {
            w.put(0b00000001000, 11);
        }
        match skip % 33 + 1 {
            1 => w.put(1, 1),
            2 => w.put(0b011, 3),
            9 => w.put(0b0000110, 7),
            33 => w.put(0b00000011000, 11),
            n => panic!("no code for {n} in this test"),
        }
        w.put(0b10101010, 8); // stands for macroblock data
    }

    #[test]
    fn headers_and_extensions_are_read_as_h262_codes_them() {
        let mut w = Writer::default();
        sequence(&mut w, 1, false);
        w.code(GROUP);
        w.put(0, 25);
        w.put(1, 1);
        w.put(0, 1);
        picture(&mut w, 2, I, 3, true);
        slice(&mut w, 1, 7, 0, false);
        slice(&mut w, 2, 9, 8, true);
        slice(&mut w, 36, 3, 32, false);
        let mut p = Parser::default();
        let f = p.frame(&w.d).unwrap();
        let s = p.seq.clone().unwrap();
        assert_eq!((s.width(), s.height(), s.mb_width(), s.mb_height(), s.progressive()), (720, 576, 45, 36, false));
        assert_eq!(s.frame_rate(), Some((25, 1)));
        // 16:9 over a 704x576 display area (the display extension's): 16 * 576 : 9 * 704
        assert_eq!(s.sar(), crate::shape::reduce(16 * 576, 9 * 704));
        assert_eq!(s.matrix(), Some(5));
        assert_eq!(refusal(&s), None);
        assert!(f.sequence);
        assert_eq!(f.gop, Some(Gop { closed_gop: true, broken_link: false }));
        assert_eq!(f.pictures.len(), 1);
        let pic = &f.pictures[0];
        assert_eq!((pic.header.temporal_reference, pic.header.coding_type), (2, I));
        let c = pic.coding;
        assert_eq!(c.f_code, [[15, 15], [15, 15]]);
        assert_eq!((c.intra_dc_precision, c.picture_structure, c.top_field_first, c.frame_pred_frame_dct), (1, FRAME, true, false));
        assert_eq!((c.concealment_motion_vectors, c.q_scale_type, c.intra_vlc_format, c.alternate_scan, c.progressive_frame), (true, true, false, true, false));
        // the sequence's non-intra matrix, the quant matrix extension's intra matrix (chroma follows luma in 4:2:0)
        assert_eq!(pic.matrices.non_intra, [20; 64]);
        assert_eq!(pic.matrices.intra[0], 8);
        assert_eq!(pic.matrices.intra[1..], [30; 63]);
        assert_eq!(pic.matrices.chroma_intra, pic.matrices.intra);
        // slices: position, quantiser scale, the macroblock data's first bit (32 + 5 + 1; + 18 with the extension)
        let sl: Vec<(u32, u32, u8, u32)> = pic.slices.iter().map(|s| (s.row, s.column, s.quantiser_scale_code, s.mb_bit_offset)).collect();
        assert_eq!(sl, vec![(0, 0, 7, 38), (1, 8, 9, 56), (35, 32, 3, 38)]);
        // each slice runs from its start code to the next one
        assert_eq!(pic.slices[0].offset + pic.slices[0].size, pic.slices[1].offset);
        assert_eq!(pic.slices[2].offset + pic.slices[2].size, w.d.len());
        assert_eq!(&w.d[pic.slices[1].offset..pic.slices[1].offset + 4], &[0, 0, 1, 2]);
    }

    #[test]
    fn a_new_sequence_header_puts_the_matrices_back_to_their_defaults() {
        let mut w = Writer::default();
        sequence(&mut w, 1, false);
        picture(&mut w, 0, I, 3, true);
        slice(&mut w, 1, 7, 0, false);
        let mut p = Parser::default();
        p.frame(&w.d).unwrap();
        assert_eq!(p.matrices.intra[1], 30);
        let mut w = Writer::default();
        sequence(&mut w, 1, false);
        picture(&mut w, 0, I, 3, false);
        slice(&mut w, 1, 7, 0, false);
        let f = p.frame(&w.d).unwrap();
        let m = f.pictures[0].matrices;
        assert_eq!(m.intra, Matrices::default().intra);
        // the default intra matrix in zigzag order: W[0][0], W[0][1], W[1][0], W[2][0], W[1][1], W[0][2] ...
        assert_eq!(m.intra[..6], [8, 16, 16, 19, 16, 19]);
        assert_eq!(m.intra[63], 83);
        assert_eq!(m.non_intra, [20; 64]);
    }

    #[test]
    fn two_field_pictures_make_one_frame_and_the_second_is_marked() {
        let mut w = Writer::default();
        sequence(&mut w, 1, false);
        picture(&mut w, 0, I, TOP_FIELD as u32, false);
        slice(&mut w, 1, 7, 0, false);
        picture(&mut w, 0, P, BOTTOM_FIELD as u32, false);
        slice(&mut w, 1, 7, 0, false);
        let mut p = Parser::default();
        let f = p.frame(&w.d).unwrap();
        assert_eq!(f.pictures.len(), 2);
        assert_eq!((f.pictures[0].second_field, f.pictures[1].second_field), (false, true));
        assert_eq!((f.coding_type(), f.pictures[1].header.coding_type), (I, P));
        assert_eq!(f.pictures[1].coding.f_code, [[2, 3], [4, 5]]);
        // a field pair split over two access units is paired too
        let mut a = Writer::default();
        picture(&mut a, 0, B, BOTTOM_FIELD as u32, false);
        slice(&mut a, 1, 7, 0, false);
        let mut b = Writer::default();
        picture(&mut b, 0, B, TOP_FIELD as u32, false);
        slice(&mut b, 1, 7, 0, false);
        assert!(!p.frame(&a.d).unwrap().pictures[0].second_field);
        assert!(p.frame(&b.d).unwrap().pictures[0].second_field);
    }

    #[test]
    fn mpeg1_444_and_damage_are_told_not_panicked_on() {
        let mut w = Writer::default();
        sequence(&mut w, 3, true);
        let s = sequence_in(&w.d).unwrap();
        assert!(refusal(&s).unwrap().contains("4:4:4"), "{:?}", refusal(&s));
        // a sequence header alone (no extension): MPEG-1, reelport's own decoder's matter
        let mut w = Writer::default();
        sequence(&mut w, 1, true);
        let cut = start_codes(&w.d)[1].0;
        let s = sequence_in(&w.d[..cut]).unwrap();
        assert!(refusal(&s).is_none() && card_refusal(&s).unwrap().contains("MPEG-1"));
        assert_eq!((s.progressive(), s.mb_height()), (true, 36));
        // every cut of a good access unit: an error or fewer slices, never a panic
        let mut w = Writer::default();
        sequence(&mut w, 1, false);
        picture(&mut w, 0, I, 3, true);
        slice(&mut w, 1, 7, 0, true);
        slice(&mut w, 2, 7, 0, false);
        for n in 0..w.d.len() {
            let _ = Parser::default().frame(&w.d[..n]);
            let mut d = w.d.clone();
            d[n] ^= 0x5A;
            let _ = Parser::default().frame(&d);
        }
    }

    /// The control for the reader's tests: a slice header read one bit short would put the first macroblock at a
    /// different place (the tests above pin the right ones).
    #[test]
    fn address_increments_follow_table_b1_with_escapes() {
        for (skip, want) in [(0u32, 1u32), (1, 2), (8, 9), (32, 33), (33, 34), (41, 42), (66, 67)] {
            let mut w = Writer::default();
            for _ in 0..skip / 33 {
                w.put(0b00000001000, 11);
            }
            match skip % 33 + 1 {
                1 => w.put(1, 1),
                2 => w.put(0b011, 3),
                9 => w.put(0b0000110, 7),
                33 => w.put(0b00000011000, 11),
                _ => unreachable!(),
            }
            w.put(0xFF, 8);
            assert_eq!(address_increment(&mut Bits::new(&w.d)).unwrap(), want, "skip {skip}");
        }
        assert!(address_increment(&mut Bits::new(&[0, 0, 0])).is_err());
    }

    /// A Matroska CodecPrivate: the sequence header and its extension alone (22 bytes, as FFmpeg writes them for a
    /// 4:2:2 1080p stream); the size, chroma format and who decodes it come from it.
    #[test]
    fn a_sequence_header_alone_is_read() {
        let d = [0, 0, 1, 0xB3, 0x78, 0x04, 0x38, 0x35, 0xFF, 0xFF, 0xF0, 0x48, 0, 0, 1, 0xB5, 0x18, 0x2C, 0x00, 0x01, 0x00, 0x00];
        let s = sequence_in(&d).expect("read");
        assert_eq!((s.width(), s.height(), s.ext.map(|e| e.chroma_format)), (1920, 1080, Some(2)));
        assert!(refusal(&s).is_none() && card_refusal(&s).unwrap().contains("4:2:2"));
    }
}
