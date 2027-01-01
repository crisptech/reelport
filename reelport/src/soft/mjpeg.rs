//! Motion JPEG pictures: baseline and extended sequential JPEG (ITU-T T.81 / T.871), Huffman coded, 8 bits,
//! grey or three components, as AVI, MOV and webcams carry them.
//!
//! The samples come out as stored: JPEG's colour is full range (0 to 255) BT.601 YCbCr and its chroma samples sit
//! in the centre of the luma samples they cover. Nothing here rescales or moves them.
//!
//! Damage never panics: a broken scan stops, carries on at the next restart marker if there is one, and leaves the
//! rest of the picture as the frame held it before (grey 128 in a new frame).

/// Who decodes Motion JPEG, as the test switch REELPORT_TEST_MJPEG asks: "ffmpeg"; None: this decoder.
pub fn forced() -> Option<&'static str> {
    (std::env::var("REELPORT_TEST_MJPEG").as_deref() == Ok("ffmpeg")).then_some("ffmpeg")
}

/// Why a Motion JPEG track goes to FFmpeg with the test switch REELPORT_TEST_MJPEG=ffmpeg.
pub const FFMPEG_ONLY: &str = "Motion JPEG is decoded by FFmpeg (test switch REELPORT_TEST_MJPEG=ffmpeg)";

/// The largest width or height taken.
const MAX_SIDE: usize = 16384;
/// Bits looked up at once in the Huffman tables.
const LOOK: u32 = 10;
/// A table entry that holds the whole symbol: code, extra bits and the value they spell.
const WHOLE: u32 = 0x80;
/// Pictures smaller than this are not worth starting threads for.
const THREAD_PIXELS: usize = 640 * 360;

/// Where coefficient k of the zigzag order belongs, `row * 8 + column` (T.81 figure 5).
const ZIGZAG: [u8; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20, 13, 6, 7, 14, 21, 28,
    35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59, 52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47,
    55, 62, 63,
];

/// The same, `column * 8 + row`: the block is kept turned over, so that the transform turns it only once.
const PLACE: [u8; 64] = {
    let mut t = [0u8; 64];
    let mut k = 0;
    while k < 64 {
        t[k] = (ZIGZAG[k] % 8) * 8 + ZIGZAG[k] / 8;
        k += 1;
    }
    t
};

// ---------------------------------------------------------------------------------------------------------------
// The standard Huffman tables of Annex K.3, which AVI files and webcams leave out.

const STD_DC_LUMA_COUNTS: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
const STD_DC_CHROMA_COUNTS: [u8; 16] = [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0];
const STD_DC_VALUES: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
const STD_AC_LUMA_COUNTS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7d];
const STD_AC_CHROMA_COUNTS: [u8; 16] = [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 0x77];
#[rustfmt::skip]
const STD_AC_LUMA_VALUES: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07,
    0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 0x08, 0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52, 0xd1, 0xf0,
    0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0a, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x25, 0x26, 0x27, 0x28,
    0x29, 0x2a, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
    0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
    0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7,
    0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5,
    0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2,
    0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8,
    0xf9, 0xfa,
];
#[rustfmt::skip]
const STD_AC_CHROMA_VALUES: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71,
    0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33, 0x52, 0xf0,
    0x15, 0x62, 0x72, 0xd1, 0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17, 0x18, 0x19, 0x1a, 0x26,
    0x27, 0x28, 0x29, 0x2a, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48,
    0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
    0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
    0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5,
    0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3,
    0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda,
    0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8,
    0xf9, 0xfa,
];

/// The table a picture that gives none means: luma's for the even numbers, chroma's for the odd.
fn standard(class: u8, id: usize) -> (&'static [u8; 16], &'static [u8]) {
    match (class, id % 2) {
        (0, 0) => (&STD_DC_LUMA_COUNTS, &STD_DC_VALUES),
        (0, _) => (&STD_DC_CHROMA_COUNTS, &STD_DC_VALUES),
        (_, 0) => (&STD_AC_LUMA_COUNTS, &STD_AC_LUMA_VALUES),
        _ => (&STD_AC_CHROMA_COUNTS, &STD_AC_CHROMA_VALUES),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// What a picture is.

/// How the chroma planes are sampled against the luma.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Layout {
    /// One component: luma only.
    #[default]
    Gray,
    Yuv420,
    Yuv422,
    Yuv444,
    Yuv440,
    Yuv411,
    /// Four components, or sampling factors none of the above has.
    Other,
}

impl Layout {
    /// Luma samples per chroma sample, across and down.
    pub fn ratio(self) -> (usize, usize) {
        match self {
            Layout::Yuv420 => (2, 2),
            Layout::Yuv422 => (2, 1),
            Layout::Yuv440 => (1, 2),
            Layout::Yuv411 => (4, 1),
            _ => (1, 1),
        }
    }
}

/// What the headers say.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Info {
    pub width: usize,
    /// The height of one picture: an AVI field is half the frame's.
    pub height: usize,
    pub components: u8,
    pub bits: u8,
    pub layout: Layout,
    pub progressive: bool,
    pub arithmetic: bool,
    pub lossless: bool,
    /// The polarity byte of an "AVI1" APP0 segment: 0 not interlaced, 1 or 2 which field this is.
    pub avi1: Option<u8>,
    /// A comment says that the levels are those of ITU-R BT.601 (16 to 235), not JPEG's full ones.
    pub limited: bool,
}

/// The second picture of a chunk that holds two fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fields {
    /// Where the second picture begins.
    pub second: usize,
    /// Whether the first picture is the top field (lines 0, 2, 4...).
    pub top_first: bool,
    /// Whether the first picture says it is AVI's (`Decoder::decode` weaves the two only then).
    pub avi1: bool,
}

#[derive(Clone, Copy, Default)]
struct Component {
    id: u8,
    h: usize,
    v: usize,
    quant: usize,
}

#[derive(Clone, Copy, Default)]
struct Head {
    info: Info,
    comps: [Component; 3],
    /// The sequential Huffman process (SOF0 or SOF1).
    sequential: bool,
    /// Adobe's marker says that three components are red, green and blue (transform 0).
    rgb: bool,
}

/// The marker after `at` and where its contents begin, or None at the end of the data.
fn marker(data: &[u8], mut at: usize) -> Option<(u8, usize)> {
    loop {
        while *data.get(at)? != 0xff {
            at += 1;
        }
        while *data.get(at)? == 0xff {
            at += 1;
        }
        let m = *data.get(at)?;
        if m != 0 {
            return Some((m, at + 1));
        }
    }
}

/// A segment's contents and where the next one begins.
fn segment(data: &[u8], at: usize) -> Result<(&[u8], usize), String> {
    let cut = || "the JPEG headers are cut short".to_string();
    let n = data.get(at..at + 2).ok_or_else(cut)?;
    let n = u16::from_be_bytes([n[0], n[1]]) as usize;
    if n < 2 {
        return Err("a JPEG segment has an impossible length".into());
    }
    Ok((data.get(at + 2..at + n).ok_or_else(cut)?, at + n))
}

fn starts_picture(data: &[u8]) -> Result<(), String> {
    match data {
        [0xff, 0xd8, ..] => Ok(()),
        _ => Err("this is not a JPEG picture".into()),
    }
}

/// The frame header (SOFn) of type `m`.
fn frame_header(m: u8, s: &[u8], head: &mut Head) -> Result<(), String> {
    let bad = || "the JPEG frame header is broken".to_string();
    if s.len() < 6 {
        return Err(bad());
    }
    let n = s[5] as usize;
    if n == 0 || s.len() < 6 + n * 3 {
        return Err(bad());
    }
    let info = &mut head.info;
    info.bits = s[0];
    info.height = u16::from_be_bytes([s[1], s[2]]) as usize;
    info.width = u16::from_be_bytes([s[3], s[4]]) as usize;
    info.components = n as u8;
    info.progressive = matches!(m, 0xc2 | 0xc6 | 0xca | 0xce);
    info.arithmetic = m >= 0xc9;
    info.lossless = matches!(m, 0xc3 | 0xc7 | 0xcb | 0xcf);
    head.sequential = matches!(m, 0xc0 | 0xc1);
    info.layout = Layout::Other;
    if n != 1 && n != 3 {
        return Ok(());
    }
    for (c, p) in head.comps.iter_mut().zip(s[6..6 + n * 3].as_chunks::<3>().0) {
        *c = Component { id: p[0], h: (p[1] >> 4) as usize, v: (p[1] & 15) as usize, quant: p[2] as usize };
        if !(1..=4).contains(&c.h) || !(1..=4).contains(&c.v) || c.quant > 3 {
            return Err(bad());
        }
    }
    if n == 1 {
        // one component alone is never interleaved, so its sampling factors mean nothing
        (head.comps[0].h, head.comps[0].v) = (1, 1);
        info.layout = Layout::Gray;
        return Ok(());
    }
    let [y, b, r] = head.comps;
    if b.h == r.h && b.v == r.v && y.h % b.h == 0 && y.v % b.v == 0 && y.h * y.v + 2 * b.h * b.v <= 10 {
        info.layout = match (y.h / b.h, y.v / b.v) {
            (2, 2) => Layout::Yuv420,
            (2, 1) => Layout::Yuv422,
            (1, 1) => Layout::Yuv444,
            (1, 2) => Layout::Yuv440,
            (4, 1) => Layout::Yuv411,
            _ => Layout::Other,
        };
    }
    Ok(())
}

fn avi1(s: &[u8]) -> Option<u8> {
    s.strip_prefix(b"AVI1").map(|r| r.first().copied().unwrap_or(0))
}

/// The picture's size and kind, from its headers only.
pub fn info(data: &[u8]) -> Result<Info, String> {
    headers(data).map(|h| h.info)
}

/// Why the picture can't be decoded here, by its headers; None when it can.
pub fn refusal_of(data: &[u8]) -> Option<String> {
    match headers(data) {
        Ok(h) => refusal(&h).map(String::from),
        Err(e) => Some(e),
    }
}

fn headers(data: &[u8]) -> Result<Head, String> {
    starts_picture(data)?;
    let mut head = Head::default();
    let mut at = 2;
    while let Some((m, next)) = marker(data, at) {
        at = next;
        match m {
            0x01 | 0xd0..=0xd8 => continue,
            0xd9 | 0xda => break,
            _ => {}
        }
        let (s, next) = segment(data, at)?;
        at = next;
        match m {
            0xe0 => head.info.avi1 = avi1(s).or(head.info.avi1),
            0xfe if s.starts_with(b"CS=ITU601") => head.info.limited = true,
            0xee if s.starts_with(b"Adobe") => head.rgb = s.get(11) == Some(&0),
            0xc0..=0xcf if !matches!(m, 0xc4 | 0xc8 | 0xcc) => {
                frame_header(m, s, &mut head)?;
                return Ok(head);
            }
            _ => {}
        }
    }
    Err("the JPEG has no frame header".into())
}

/// Where the picture that begins at `data[0]` ends (just after its EOI).
fn picture_end(data: &[u8]) -> Option<usize> {
    let mut at = 2;
    loop {
        let (m, next) = marker(data, at)?;
        at = next;
        match m {
            0xd9 => return Some(at),
            0x01 | 0xd0..=0xd8 => {}
            // entropy data after SOS holds no marker but restarts, so the search above walks over it
            _ => at = segment(data, at).ok()?.1,
        }
    }
}

/// Finds a second picture of the same shape after the first one: AVI's way of storing interlaced frames.
pub fn fields(data: &[u8]) -> Option<Fields> {
    let first = info(data).ok()?;
    let mut second = picture_end(data)?;
    // writers pad the first field to an even or a wider boundary
    while matches!(data.get(second), Some(0x00 | 0xff)) && data.get(second..second + 2) != Some(&[0xff, 0xd8]) {
        second += 1;
    }
    let other = info(data.get(second..)?).ok()?;
    let shape = |i: Info| (i.width, i.height, i.components, i.layout, i.bits);
    (shape(first) == shape(other)).then_some(Fields { second, top_first: first.avi1 != Some(2), avi1: first.avi1.is_some() })
}

// ---------------------------------------------------------------------------------------------------------------
// The decoded picture.

/// One component's samples. The plane covers whole MCUs, so it is often larger than the picture shown.
#[derive(Clone, Debug, Default)]
pub struct Plane {
    pub data: Vec<u8>,
    pub pitch: usize,
    pub rows: usize,
}

impl Plane {
    fn shape(&mut self, pitch: usize, rows: usize) -> Result<(), String> {
        if (self.pitch, self.rows) == (pitch, rows) && self.data.len() == pitch * rows {
            return Ok(());
        }
        self.data.clear();
        self.data.try_reserve_exact(pitch * rows).map_err(|_| "not enough memory for the picture".to_string())?;
        self.data.resize(pitch * rows, 128);
        (self.pitch, self.rows) = (pitch, rows);
        Ok(())
    }

    /// Row `y`, `n` samples of it.
    pub fn row(&self, y: usize, n: usize) -> &[u8] {
        &self.data[y * self.pitch..y * self.pitch + n]
    }
}

/// A decoded picture. Keep one and hand it to every `decode`: what damage keeps from being decoded stays as the
/// picture before left it.
#[derive(Clone, Debug, Default)]
pub struct Frame {
    /// The size shown.
    pub width: usize,
    pub height: usize,
    pub layout: Layout,
    /// Whether two fields were woven into the lines.
    pub interlaced: bool,
    pub y: Plane,
    pub cb: Plane,
    pub cr: Plane,
}

impl Frame {
    /// The size of each chroma plane's shown part (0 by 0 for grey).
    pub fn chroma_size(&self) -> (usize, usize) {
        if self.layout == Layout::Gray {
            return (0, 0);
        }
        let (h, v) = self.layout.ratio();
        (self.width.div_ceil(h), self.height.div_ceil(v))
    }

    /// Writes the picture as NV12: `height` rows of `width` luma samples, then `(height + 1) / 2` rows of
    /// `(width + 1) / 2` Cb, Cr pairs. Still full range and centre sited. Chroma rows or columns too many are
    /// averaged (within one field when the frame is interlaced); 4:1:1's are repeated across; grey gives 128.
    pub fn to_nv12(&self, y: &mut [u8], y_pitch: usize, uv: &mut [u8], uv_pitch: usize) -> Result<(), String> {
        let (w, h) = (self.width, self.height);
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        let fits = |len: usize, pitch: usize, row: usize, rows: usize| {
            rows == 0 || (pitch >= row && pitch.checked_mul(rows - 1).and_then(|n| n.checked_add(row)).is_some_and(|n| n <= len))
        };
        if !fits(y.len(), y_pitch, w, h) || !fits(uv.len(), uv_pitch, cw * 2, ch) {
            return Err("the NV12 buffers are too small".into());
        }
        if w == 0 || h == 0 {
            return Ok(());
        }
        for row in 0..h {
            y[row * y_pitch..][..w].copy_from_slice(self.y.row(row, w));
        }
        let (sw, sh) = self.chroma_size();
        for row in 0..ch {
            let out = &mut uv[row * uv_pitch..][..cw * 2];
            if self.layout == Layout::Gray {
                out.fill(128);
                continue;
            }
            // the two source rows this one covers
            let (a, b) = match self.layout.ratio().1 {
                2 => (row, row),
                _ if self.interlaced => {
                    let a = (row / 2 * 4 + row % 2).min(sh - 1);
                    (a, if a + 2 < sh { a + 2 } else { a })
                }
                _ => (row * 2, (row * 2 + 1).min(sh - 1)),
            };
            for (k, plane) in [&self.cb, &self.cr].into_iter().enumerate() {
                let (a, b) = (plane.row(a, sw), plane.row(b, sw));
                let out = out[k..].iter_mut().step_by(2);
                let mean = |p: u8, q: u8| ((p as u16 + q as u16 + 1) >> 1) as u8;
                match self.layout {
                    Layout::Yuv444 | Layout::Yuv440 => {
                        for (x, o) in out.enumerate() {
                            let (i, j) = (2 * x, (2 * x + 1).min(sw - 1));
                            *o = ((a[i] as u16 + a[j] as u16 + b[i] as u16 + b[j] as u16 + 2) >> 2) as u8;
                        }
                    }
                    Layout::Yuv411 => {
                        for (x, o) in out.enumerate() {
                            *o = mean(a[x / 2], b[x / 2]);
                        }
                    }
                    _ => {
                        for ((o, &p), &q) in out.zip(a).zip(b) {
                            *o = mean(p, q);
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The inverse transform: 15-bit fixed point, the eight columns of a block at once. The plain version does the very
// same sums, wrapping where the vector instructions wrap (only absurd coefficients get that far), so both give the
// same samples bit for bit.

/// cos(k pi / 16) / 2 in 15 bits (C4 is also the weight of the first coefficient).
const C1: i16 = 16069;
const C2: i16 = 15137;
const C3: i16 = 13623;
const C4: i16 = 11585;
const C5: i16 = 9102;
const C6: i16 = 6270;
const C7: i16 = 3196;

/// What coefficients 0, 2, 4, 6 give to samples 0 to 3.
const EVEN: [[i16; 4]; 4] = [[C4, C2, C4, C6], [C4, C6, -C4, -C2], [C4, -C6, -C4, C2], [C4, -C2, C4, -C6]];
/// What coefficients 1, 3, 5, 7 give to samples 0 to 3 (and, negated, to samples 7 to 4).
const ODD: [[i16; 4]; 4] = [[C1, C3, C5, C7], [C3, -C7, -C1, -C5], [C5, -C1, C7, C3], [C7, -C5, C3, -C1]];

/// The first pass keeps 5 extra bits: enough for samples' columns reaching 1023 before it saturates.
const SHIFT1: i32 = 10;
const SHIFT2: i32 = 20;
const ROUND1: i32 = 1 << (SHIFT1 - 1);
/// Rounding, and the level shift of 128.
const ROUND2: i32 = (1 << (SHIFT2 - 1)) + (128 << SHIFT2);

/// The samples of a block that holds only its first coefficient.
#[inline(always)]
fn flat(dc: i16) -> u8 {
    let t = ((dc as i32 * C4 as i32 + ROUND1) >> SHIFT1).clamp(-32768, 32767);
    (t.wrapping_mul(C4 as i32).wrapping_add(ROUND2) >> SHIFT2).clamp(0, 255) as u8
}

/// Eight one-dimensional transforms: `x[u][i]` is coefficient u of transform i, the result `[n][i]` its sample n.
#[inline(always)]
fn pass(x: &[[i16; 8]; 8], round: i32, shift: i32) -> [[i32; 8]; 8] {
    let mut out = [[0i32; 8]; 8];
    for i in 0..8 {
        for n in 0..4 {
            let (mut e, mut o) = (round, 0i32);
            for k in 0..4 {
                e = e.wrapping_add(EVEN[n][k] as i32 * x[2 * k][i] as i32);
                o = o.wrapping_add(ODD[n][k] as i32 * x[2 * k + 1][i] as i32);
            }
            out[n][i] = e.wrapping_add(o) >> shift;
            out[7 - n][i] = e.wrapping_sub(o) >> shift;
        }
    }
    out
}

/// The plain inverse transform of a turned block (`[column * 8 + row]`) into eight rows of eight samples.
///
/// # Safety
/// `dst` and the seven rows `stride` apart after it each hold eight writable bytes.
unsafe fn idct_plain(block: &[i16; 64], dst: *mut u8, stride: usize) {
    let x: [[i16; 8]; 8] = std::array::from_fn(|u| std::array::from_fn(|v| block[u * 8 + v]));
    let t = pass(&x, ROUND1, SHIFT1);
    let t: [[i16; 8]; 8] = std::array::from_fn(|v| std::array::from_fn(|n| t[n][v].clamp(-32768, 32767) as i16));
    let t = pass(&t, ROUND2, SHIFT2);
    for (n, row) in t.iter().enumerate() {
        let row: [u8; 8] = std::array::from_fn(|i| row[i].clamp(0, 255) as u8);
        // SAFETY: as the function's.
        unsafe { std::ptr::copy_nonoverlapping(row.as_ptr(), dst.add(n * stride), 8) };
    }
}

#[cfg(target_arch = "x86_64")]
mod avx2 {
    use super::{EVEN, ODD, ROUND1, ROUND2, SHIFT1, SHIFT2};
    use std::arch::x86_64::*;

    /// Two 16-bit factors as `madd` wants them in every 32-bit lane.
    #[inline(always)]
    fn pair(a: i16, b: i16) -> i32 {
        (a as u16 as u32 | (b as u16 as u32) << 16) as i32
    }

    /// Two rows of eight 16-bit numbers, interleaved.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn zip(a: __m128i, b: __m128i) -> __m256i {
        _mm256_set_m128i(_mm_unpackhi_epi16(a, b), _mm_unpacklo_epi16(a, b))
    }

    /// One pass over the columns. `HALF` says coefficients 4 to 7 are all zero.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn pass<const HALF: bool>(x: &[__m128i; 8], round: i32) -> [__m256i; 8] {
        let zero = _mm256_setzero_si256();
        let (p02, p13) = (zip(x[0], x[2]), zip(x[1], x[3]));
        let (p46, p57) = if HALF { (zero, zero) } else { (zip(x[4], x[6]), zip(x[5], x[7])) };
        let round = _mm256_set1_epi32(round);
        let mut out = [zero; 8];
        for n in 0..4 {
            let m = |p: __m256i, a: i16, b: i16| _mm256_madd_epi16(p, _mm256_set1_epi32(pair(a, b)));
            let mut e = _mm256_add_epi32(round, m(p02, EVEN[n][0], EVEN[n][1]));
            let mut o = m(p13, ODD[n][0], ODD[n][1]);
            if !HALF {
                e = _mm256_add_epi32(e, m(p46, EVEN[n][2], EVEN[n][3]));
                o = _mm256_add_epi32(o, m(p57, ODD[n][2], ODD[n][3]));
            }
            out[n] = _mm256_add_epi32(e, o);
            out[7 - n] = _mm256_sub_epi32(e, o);
        }
        out
    }

    /// Rows become columns.
    #[inline]
    #[target_feature(enable = "avx2")]
    fn turn(r: [__m128i; 8]) -> [__m128i; 8] {
        let a: [__m128i; 8] = std::array::from_fn(|i| {
            let (p, q) = (r[i / 2 * 2], r[i / 2 * 2 + 1]);
            if i % 2 == 0 { _mm_unpacklo_epi16(p, q) } else { _mm_unpackhi_epi16(p, q) }
        });
        // a[0], a[2], a[4], a[6] hold columns 0 to 3 of row pairs; the odd ones columns 4 to 7
        let b = [
            _mm_unpacklo_epi32(a[0], a[2]),
            _mm_unpackhi_epi32(a[0], a[2]),
            _mm_unpacklo_epi32(a[4], a[6]),
            _mm_unpackhi_epi32(a[4], a[6]),
            _mm_unpacklo_epi32(a[1], a[3]),
            _mm_unpackhi_epi32(a[1], a[3]),
            _mm_unpacklo_epi32(a[5], a[7]),
            _mm_unpackhi_epi32(a[5], a[7]),
        ];
        [
            _mm_unpacklo_epi64(b[0], b[2]),
            _mm_unpackhi_epi64(b[0], b[2]),
            _mm_unpacklo_epi64(b[1], b[3]),
            _mm_unpackhi_epi64(b[1], b[3]),
            _mm_unpacklo_epi64(b[4], b[6]),
            _mm_unpackhi_epi64(b[4], b[6]),
            _mm_unpacklo_epi64(b[5], b[7]),
            _mm_unpackhi_epi64(b[5], b[7]),
        ]
    }

    /// As `idct_plain`, with `HALF` for a block whose coefficients are all in its first four rows and columns.
    ///
    /// # Safety
    /// `dst` and the seven rows `stride` apart after it each hold eight writable bytes.
    #[inline]
    #[target_feature(enable = "avx2")]
    pub unsafe fn idct<const HALF: bool>(block: &[i16; 64], dst: *mut u8, stride: usize) {
        let zero = _mm_setzero_si128();
        let mut x = [zero; 8];
        for (u, x) in x.iter_mut().enumerate().take(if HALF { 4 } else { 8 }) {
            // SAFETY: `u * 8 + 7` is below 64, and the load needs no alignment.
            *x = unsafe { _mm_loadu_si128(block.as_ptr().add(u * 8) as *const __m128i) };
        }
        let t = pass::<HALF>(&x, ROUND1);
        let mut rows = [zero; 8];
        for n in 0..4 {
            let a = _mm256_srai_epi32::<SHIFT1>(t[2 * n]);
            let b = _mm256_srai_epi32::<SHIFT1>(t[2 * n + 1]);
            let p = _mm256_permute4x64_epi64::<0xd8>(_mm256_packs_epi32(a, b));
            rows[2 * n] = _mm256_castsi256_si128(p);
            rows[2 * n + 1] = _mm256_extracti128_si256::<1>(p);
        }
        let t = pass::<HALF>(&turn(rows), ROUND2);
        let order = _mm256_setr_epi32(0, 4, 1, 5, 2, 6, 3, 7);
        for n in 0..2 {
            let s = |i: usize| _mm256_srai_epi32::<SHIFT2>(t[4 * n + i]);
            let bytes = _mm256_packus_epi16(_mm256_packs_epi32(s(0), s(1)), _mm256_packs_epi32(s(2), s(3)));
            let bytes = _mm256_permutevar8x32_epi32(bytes, order);
            let (low, high) = (_mm256_castsi256_si128(bytes), _mm256_extracti128_si256::<1>(bytes));
            // SAFETY: each store writes eight bytes of one of the eight rows the caller vouches for.
            unsafe {
                let d = dst.add(4 * n * stride);
                _mm_storel_epi64(d as *mut __m128i, low);
                _mm_storel_epi64(d.add(stride) as *mut __m128i, _mm_unpackhi_epi64(low, low));
                _mm_storel_epi64(d.add(2 * stride) as *mut __m128i, high);
                _mm_storel_epi64(d.add(3 * stride) as *mut __m128i, _mm_unpackhi_epi64(high, high));
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Huffman tables.

/// One table: by the next `LOOK` bits, and by code length for the longer codes.
struct Huff {
    /// Bits 0 to 4: bits used; `WHOLE`; bits 8 to 15: the symbol; bits 16 to 31: the value. 0: a longer code.
    look: [u32; 1 << LOOK],
    /// The first 16 bits that are past every code of each length.
    limit: [u32; 17],
    /// What to add to a code of each length to get its symbol's place.
    delta: [i32; 17],
    symbols: [u8; 256],
    /// What it was built from, so that a picture repeating its tables costs nothing.
    counts: [u8; 16],
    used: usize,
}

/// The value `size` extra bits spell (T.81 F.2.2.1).
#[inline(always)]
fn extend(bits: u32, size: u32) -> i32 {
    let v = bits as i32;
    if size != 0 && v < 1 << (size - 1) { v - (1 << size) + 1 } else { v }
}

impl Huff {
    /// Fills the table. `dc`: symbols are sizes, not run and size. False if the codes do not fit their lengths.
    fn build(&mut self, counts: &[u8; 16], symbols: &[u8], dc: bool) -> bool {
        if self.used == symbols.len() && self.counts == *counts && self.symbols[..self.used] == *symbols {
            return true;
        }
        self.used = usize::MAX;
        self.look.fill(0);
        if symbols.len() > 256 {
            return false;
        }
        self.symbols[..symbols.len()].copy_from_slice(symbols);
        let (mut code, mut at) = (0u32, 0usize);
        for len in 1..=16u32 {
            let n = counts[len as usize - 1] as u32;
            if code + n > 1 << len || at + n as usize > symbols.len() {
                return false;
            }
            self.delta[len as usize] = at as i32 - code as i32;
            for _ in 0..n {
                if len <= LOOK {
                    self.fill(code, len, symbols[at], dc);
                }
                code += 1;
                at += 1;
            }
            self.limit[len as usize] = code << (16 - len);
            code <<= 1;
        }
        (self.counts, self.used) = (*counts, symbols.len());
        true
    }

    fn fill(&mut self, code: u32, len: u32, symbol: u8, dc: bool) {
        let size = if dc { symbol as u32 } else { symbol as u32 & 15 };
        let first = (code << (LOOK - len)) as usize;
        for i in first..first + (1 << (LOOK - len)) {
            self.look[i] = if size <= 15 && len + size <= LOOK {
                let bits = (i as u32 >> (LOOK - len - size)) & ((1 << size) - 1);
                WHOLE | (len + size) | (symbol as u32) << 8 | (extend(bits, size) as u32) << 16
            } else {
                len | (symbol as u32) << 8
            };
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The entropy coded data, its stuffed bytes and markers already taken out.

struct Bits<'a> {
    data: &'a [u8],
    at: usize,
    /// The next bits, the first of them at the top.
    held: u64,
    n: u32,
}

impl Bits<'_> {
    /// Makes at least 56 bits ready. Past the end they are zeros, which `overrun` tells.
    #[inline(always)]
    fn refill(&mut self) {
        if let Some(b) = self.data.get(self.at..).and_then(|d| d.first_chunk::<8>()) {
            self.held |= u64::from_be_bytes(*b) >> self.n;
            self.at += ((63 - self.n) >> 3) as usize;
            self.n |= 56;
        } else {
            while self.n <= 56 {
                let b = self.data.get(self.at).copied().unwrap_or(0);
                self.held |= (b as u64) << (56 - self.n);
                self.at += 1;
                self.n += 8;
            }
        }
    }

    #[inline(always)]
    fn skip(&mut self, n: u32) {
        self.held <<= n;
        self.n -= n;
    }

    #[inline(always)]
    fn take(&mut self, n: u32) -> u32 {
        // two shifts, so that n = 0 is allowed
        let v = ((self.held >> 1) >> (63 - n)) as u32;
        self.skip(n);
        v
    }

    #[inline(always)]
    fn overrun(&self) -> bool {
        self.at * 8 - self.n as usize > self.data.len() * 8
    }

    /// The next symbol and its value, or None for bits no code has. Needs 32 bits ready.
    #[inline(always)]
    fn symbol(&mut self, t: &Huff, dc: bool) -> Option<(u32, i32)> {
        let e = t.look[(self.held >> (64 - LOOK)) as usize];
        if e & WHOLE != 0 {
            self.skip(e & 31);
            return Some(((e >> 8) & 255, (e as i32) >> 16));
        }
        let symbol = if e != 0 {
            self.skip(e & 31);
            (e >> 8) & 255
        } else {
            self.long(t)?
        };
        let size = if dc { symbol } else { symbol & 15 };
        if size > 15 {
            return None;
        }
        Some((symbol, extend(self.take(size), size)))
    }

    /// A code longer than the lookup.
    #[cold]
    fn long(&mut self, t: &Huff) -> Option<u32> {
        let next = (self.held >> 48) as u32;
        let len = (LOOK as usize + 1..=16).find(|&l| next < t.limit[l])?;
        let at = (next >> (16 - len)) as i32 + t.delta[len];
        self.skip(len as u32);
        t.symbols.get(at as usize).map(|&s| s as u32)
    }
}

// ---------------------------------------------------------------------------------------------------------------
// A scan.

/// One component's part in a scan.
#[derive(Clone, Copy)]
struct Part {
    /// Blocks in an MCU, across and down.
    h: usize,
    v: usize,
    dc: usize,
    ac: usize,
    quant: usize,
    /// Where the component's first sample goes, and from one line of it to the next.
    dst: *mut u8,
    stride: usize,
}

struct Scan<'a> {
    parts: [Part; 3],
    count: usize,
    /// MCUs across, and in all.
    across: usize,
    mcus: usize,
    /// MCUs in a restart interval.
    interval: usize,
    dc: &'a [Box<Huff>; 4],
    ac: &'a [Box<Huff>; 4],
    quant: &'a [[u16; 64]; 4],
}

// SAFETY: the raw pointers are only written through `run`, and threads are given restart intervals that do not
// overlap, so no two of them write the same sample.
unsafe impl Sync for Scan<'_> {}

/// A restart interval's bytes and which interval of the scan they are.
#[derive(Clone, Copy)]
struct Piece {
    start: usize,
    end: usize,
    index: usize,
}

#[inline(always)]
fn dequantise(v: i32, q: u16) -> i16 {
    // v is within 16 bits, so the product stays within 32
    (v * q as i32).clamp(-32768, 32767) as i16
}

impl Scan<'_> {
    /// Decodes one block into `block`: None if the data is broken, else the OR of the places filled after the first.
    #[inline(always)]
    fn block(&self, bits: &mut Bits, part: &Part, pred: &mut i32, block: &mut [i16; 64]) -> Option<u32> {
        let q = &self.quant[part.quant];
        if bits.n < 32 {
            bits.refill();
        }
        let (_, diff) = bits.symbol(&self.dc[part.dc], true)?;
        *pred = (*pred + diff).clamp(-32768, 32767);
        block[0] = dequantise(*pred, q[0]);
        let ac = &self.ac[part.ac];
        let (mut k, mut used) = (1usize, 0u32);
        while k < 64 {
            if bits.n < 32 {
                bits.refill();
            }
            let (symbol, value) = bits.symbol(ac, false)?;
            let run = (symbol >> 4) as usize;
            if symbol & 15 != 0 {
                k += run;
                if k > 63 {
                    return None;
                }
                let place = PLACE[k] as usize;
                block[place] = dequantise(value, q[k]);
                used |= place as u32;
                k += 1;
            } else if run == 15 {
                k += 16;
            } else if run == 0 {
                break;
            } else {
                return None;
            }
        }
        Some(used)
    }

    /// Transforms `block` into place and leaves it all zeros again.
    ///
    /// # Safety
    /// `dst` and the seven rows `stride` apart after it each hold eight writable bytes; with `AVX` the processor
    /// has AVX2.
    #[inline(always)]
    unsafe fn put<const AVX: bool>(block: &mut [i16; 64], used: u32, dst: *mut u8, stride: usize) {
        if used == 0 {
            let v = flat(block[0]);
            for n in 0..8 {
                // SAFETY: as the function's.
                unsafe { std::ptr::write_bytes(dst.add(n * stride), v, 8) };
            }
            block[0] = 0;
            return;
        }
        #[cfg(target_arch = "x86_64")]
        if AVX {
            // SAFETY: as the function's.
            unsafe {
                // bit 2 or 5 of a place means a row or column past the fourth
                if used & 0x24 == 0 {
                    avx2::idct::<true>(block, dst, stride);
                } else {
                    avx2::idct::<false>(block, dst, stride);
                }
            }
            block.fill(0);
            return;
        }
        // SAFETY: as the function's.
        unsafe { idct_plain(block, dst, stride) };
        block.fill(0);
    }

    /// Decodes the restart interval in `data`, stopping where it breaks.
    ///
    /// # Safety
    /// Every part's `dst` covers all the blocks of `mcus` MCUs; with `AVX` the processor has AVX2.
    #[inline(always)]
    unsafe fn run<const AVX: bool>(&self, data: &[u8], index: usize) {
        let mut bits = Bits { data, at: 0, held: 0, n: 0 };
        let mut preds = [0i32; 3];
        let mut block = [0i16; 64];
        let first = index.saturating_mul(self.interval);
        let end = first.saturating_add(self.interval).min(self.mcus);
        if first >= end {
            return;
        }
        let (mut x, mut y) = (first % self.across, first / self.across);
        for _ in first..end {
            for (part, pred) in self.parts[..self.count].iter().zip(&mut preds) {
                for v in 0..part.v {
                    for h in 0..part.h {
                        let Some(used) = self.block(&mut bits, part, pred, &mut block) else { return };
                        if bits.overrun() {
                            return;
                        }
                        // SAFETY: (x, y) is below the MCU counts, so the block is inside the plane.
                        unsafe {
                            let dst = part.dst.add((y * part.v + v) * 8 * part.stride + (x * part.h + h) * 8);
                            Self::put::<AVX>(&mut block, used, dst, part.stride);
                        }
                    }
                }
            }
            x += 1;
            if x == self.across {
                (x, y) = (0, y + 1);
            }
        }
    }

    /// # Safety
    /// As `run::<true>`, and the processor has BMI2 too.
    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,bmi2")]
    unsafe fn run_avx2(&self, data: &[u8], index: usize) {
        // SAFETY: as the function's.
        unsafe { self.run::<true>(data, index) }
    }

    /// # Safety
    /// Every part's `dst` covers all the blocks of `mcus` MCUs; `avx` only where the processor has AVX2 and BMI2.
    unsafe fn pieces(&self, clean: &[u8], pieces: &[Piece], avx: bool) {
        for p in pieces {
            let data = &clean[p.start..p.end];
            #[cfg(target_arch = "x86_64")]
            if avx {
                // SAFETY: as the function's.
                unsafe { self.run_avx2(data, p.index) };
                continue;
            }
            // SAFETY: as the function's.
            unsafe { self.run::<false>(data, p.index) };
        }
    }
}

/// Where the next 0xFF is.
fn next_ff(data: &[u8]) -> Option<usize> {
    let mut at = 0;
    for chunk in data.as_chunks::<32>().0 {
        if chunk.iter().fold(false, |found, &b| found | (b == 0xff)) {
            break;
        }
        at += 32;
    }
    data[at..].iter().position(|&b| b == 0xff).map(|i| at + i)
}

/// Copies the scan that begins at `at` into `clean`, without its stuffed zeros and markers, cut at the restart
/// markers. Returns where the marker that ends it begins (or the end of the data).
fn unstuff(data: &[u8], mut at: usize, restarts: bool, intervals: usize, clean: &mut Vec<u8>, pieces: &mut Vec<Piece>) -> usize {
    clean.clear();
    pieces.clear();
    let (mut start, mut index, mut open) = (0, 0usize, true);
    let end = loop {
        let Some(n) = next_ff(&data[at..]) else {
            if open {
                clean.extend_from_slice(&data[at..]);
            }
            break data.len();
        };
        if open {
            clean.extend_from_slice(&data[at..at + n]);
        }
        let marker_at = at + n;
        let mut m = marker_at + 1;
        while data.get(m) == Some(&0xff) {
            m += 1;
        }
        match data.get(m) {
            None => break data.len(),
            Some(0) => {
                if open {
                    clean.push(0xff);
                }
            }
            Some(&r @ 0xd0..=0xd7) => {
                if open {
                    pieces.push(Piece { start, end: clean.len(), index });
                    // a marker out of turn tells how many intervals were lost
                    index += 1 + ((r - 0xd0) as usize + 8 - index % 8) % 8;
                    start = clean.len();
                    open = restarts && index < intervals;
                }
            }
            Some(_) => break marker_at,
        }
        at = m + 1;
    };
    if open {
        pieces.push(Piece { start, end: clean.len(), index });
    }
    end
}

// ---------------------------------------------------------------------------------------------------------------
// The decoder.

/// Keeps its tables and buffers from picture to picture: one for each stream.
pub struct Decoder {
    dc: [Box<Huff>; 4],
    ac: [Box<Huff>; 4],
    quant: [[u16; 64]; 4],
    quant_set: [bool; 4],
    clean: Vec<u8>,
    pieces: Vec<Piece>,
    avx: bool,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

/// Where a picture's lines go: all of them, or every other one from line 0 or 1.
#[derive(Clone, Copy)]
struct Lines {
    step: usize,
    first: usize,
}

fn refusal(head: &Head) -> Option<&'static str> {
    let i = head.info;
    Some(if i.progressive {
        "progressive JPEG is not supported"
    } else if i.arithmetic {
        "arithmetic coded JPEG is not supported"
    } else if i.lossless {
        "lossless JPEG is not supported"
    } else if !head.sequential {
        "hierarchical JPEG is not supported"
    } else if i.bits != 8 {
        "only 8-bit JPEG is supported"
    } else if i.components == 4 {
        "four-component (CMYK) JPEG is not supported"
    } else if i.components != 1 && i.components != 3 {
        "JPEG with this number of components is not supported"
    } else if i.layout == Layout::Other {
        "this chroma layout is not supported"
    } else if i.width == 0 || i.height == 0 {
        "the JPEG has no size"
    } else if i.width > MAX_SIDE || i.height > MAX_SIDE {
        "the JPEG is larger than 16384 on a side"
    } else if i.components == 3 && (head.comps.map(|c| c.id) == *b"RGB" || (head.rgb && i.layout == Layout::Yuv444)) {
        "RGB JPEG is not supported"
    } else {
        return None;
    })
}

impl Decoder {
    pub fn new() -> Decoder {
        let table = |class: u8, i: usize| {
            let (counts, symbols) = standard(class, i);
            let mut t = Box::new(Huff { look: [0; 1 << LOOK], limit: [0; 17], delta: [0; 17], symbols: [0; 256], counts: [0; 16], used: 0 });
            t.build(counts, symbols, class == 0);
            t
        };
        #[cfg(target_arch = "x86_64")]
        let avx = std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("bmi2");
        #[cfg(not(target_arch = "x86_64"))]
        let avx = false;
        Decoder {
            dc: std::array::from_fn(|i| table(0, i)),
            ac: std::array::from_fn(|i| table(1, i)),
            quant: [[0; 64]; 4],
            quant_set: [false; 4],
            clean: Vec::new(),
            pieces: Vec::new(),
            avx,
        }
    }

    /// Decodes one chunk into `out`. A chunk with two AVI fields gives one interlaced frame of twice the height.
    /// Up to `threads` threads are used, and only for pictures with restart markers.
    pub fn decode(&mut self, data: &[u8], out: &mut Frame, threads: usize) -> Result<(), String> {
        // looking for a second picture walks the whole chunk, so only AVI's marker sets it off
        let head = info(data).ok();
        if let Some(i) = head.filter(|i| i.avi1.is_some()) {
            if let Some(f) = fields(data) {
                return self.decode_fields(data, f, out, threads);
            }
            // a lone field after whole interlaced frames: the chunk was cut short, so the frame keeps its shape
            if let Some(p @ (1 | 2)) = i.avi1 {
                if out.interlaced && (out.width, out.height) == (i.width, i.height * 2) {
                    return self.picture(data, out, Lines { step: 2, first: usize::from(p == 2) }, threads);
                }
            }
        }
        out.interlaced = false;
        self.picture(data, out, Lines { step: 1, first: 0 }, threads)
    }

    /// Decodes the two pictures `fields` found into alternate lines of `out`. Change `f.top_first` to swap them.
    /// A broken second field leaves its lines as they were.
    pub fn decode_fields(&mut self, data: &[u8], f: Fields, out: &mut Frame, threads: usize) -> Result<(), String> {
        let second = data.get(f.second..).ok_or("there is no second field")?;
        let first = usize::from(!f.top_first);
        out.interlaced = true;
        self.picture(data, out, Lines { step: 2, first }, threads)?;
        let _ = self.picture(second, out, Lines { step: 2, first: 1 - first }, threads);
        Ok(())
    }

    fn picture(&mut self, data: &[u8], out: &mut Frame, lines: Lines, threads: usize) -> Result<(), String> {
        starts_picture(data)?;
        let mut head: Option<Head> = None;
        let mut restart = 0;
        let mut done = [false; 3];
        let mut at = 2;
        let result = loop {
            let Some((m, next)) = marker(data, at) else { break Err("the JPEG ends before its picture".to_string()) };
            at = next;
            match m {
                0x01 | 0xd0..=0xd8 => continue,
                0xd9 => break Err("the JPEG holds no picture".to_string()),
                _ => {}
            }
            let (s, next) = match segment(data, at) {
                Ok(s) => s,
                Err(e) => break Err(e),
            };
            at = next;
            let step = match m {
                0xc4 => self.huffman_tables(s),
                0xdb => self.quant_tables(s),
                0xcc => Err("arithmetic coded JPEG is not supported".into()),
                0xdd if s.len() >= 2 => {
                    restart = u16::from_be_bytes([s[0], s[1]]) as usize;
                    Ok(())
                }
                0xc0..=0xcf if m != 0xc8 => {
                    let mut h = Head::default();
                    match frame_header(m, s, &mut h) {
                        _ if head.is_some() => Err("the JPEG has two frame headers".into()),
                        Err(e) => Err(e),
                        Ok(()) => match refusal(&h) {
                            Some(e) => Err(e.into()),
                            None => {
                                head = Some(h);
                                Ok(())
                            }
                        },
                    }
                }
                0xda => match &head {
                    None => Err("the JPEG has a scan before its frame header".into()),
                    Some(h) => match self.scan(data, at, s, h, restart, &mut done, out, lines, threads) {
                        Ok(_) if done[..h.info.components as usize].iter().all(|&d| d) => return Ok(()),
                        Ok(end) => {
                            at = end;
                            Ok(())
                        }
                        Err(e) => Err(e),
                    },
                },
                _ => Ok(()),
            };
            if let Err(e) = step {
                break Err(e);
            }
        };
        // once a scan has been decoded, what follows it cannot take it away
        if done.contains(&true) { Ok(()) } else { result }
    }

    fn quant_tables(&mut self, mut s: &[u8]) -> Result<(), String> {
        let bad = || "a JPEG quantiser table is broken".to_string();
        while let Some((&first, rest)) = s.split_first() {
            let (wide, id) = ((first >> 4) as usize, (first & 15) as usize);
            if wide > 1 || id > 3 || rest.len() < 64 << wide {
                return Err(bad());
            }
            for k in 0..64 {
                self.quant[id][k] = if wide == 1 { u16::from_be_bytes([rest[2 * k], rest[2 * k + 1]]) } else { rest[k] as u16 };
            }
            self.quant_set[id] = true;
            s = &rest[64 << wide..];
        }
        Ok(())
    }

    fn huffman_tables(&mut self, mut s: &[u8]) -> Result<(), String> {
        let bad = || "a JPEG Huffman table is broken".to_string();
        while let Some((&first, rest)) = s.split_first() {
            let (class, id) = (first >> 4, (first & 15) as usize);
            let counts: &[u8; 16] = rest.first_chunk().ok_or_else(bad)?;
            let n: usize = counts.iter().map(|&c| c as usize).sum();
            let symbols = rest.get(16..16 + n).ok_or_else(bad)?;
            if class > 1 || id > 3 {
                return Err(bad());
            }
            let table = if class == 0 { &mut self.dc[id] } else { &mut self.ac[id] };
            if !table.build(counts, symbols, class == 0) {
                // the standard table again, so that the pictures after this one are not lost with it
                let (counts, symbols) = standard(class, id);
                table.build(counts, symbols, class == 0);
                return Err(bad());
            }
            s = &rest[16 + n..];
        }
        Ok(())
    }

    /// The scan whose header is `s` and whose data begins at `at`. Returns where the data ends.
    #[allow(clippy::too_many_arguments)]
    fn scan(
        &mut self,
        data: &[u8],
        at: usize,
        s: &[u8],
        head: &Head,
        restart: usize,
        done: &mut [bool; 3],
        out: &mut Frame,
        lines: Lines,
        threads: usize,
    ) -> Result<usize, String> {
        let bad = || "a JPEG scan header is broken".to_string();
        let info = head.info;
        let total = info.components as usize;
        let count = *s.first().ok_or_else(bad)? as usize;
        if count == 0 || count > total || s.len() < 1 + count * 2 + 3 {
            return Err(bad());
        }
        let comps = &head.comps[..total];
        let max_h = comps.iter().map(|c| c.h).max().unwrap_or(1);
        let max_v = comps.iter().map(|c| c.v).max().unwrap_or(1);
        let (across, down) = (info.width.div_ceil(8 * max_h), info.height.div_ceil(8 * max_v));

        // the frame takes the picture's shape
        (out.width, out.height, out.layout) = (info.width, info.height * lines.step, info.layout);
        for (i, plane) in [&mut out.y, &mut out.cb, &mut out.cr].into_iter().enumerate() {
            match comps.get(i) {
                Some(c) => plane.shape(across * c.h * 8, down * c.v * 8 * lines.step)?,
                None => plane.shape(0, 0)?,
            }
        }

        let none = Part { h: 0, v: 0, dc: 0, ac: 0, quant: 0, dst: std::ptr::null_mut(), stride: 0 };
        let mut parts = [none; 3];
        let planes = [&mut out.y, &mut out.cb, &mut out.cr];
        let mut planes = planes.map(|p| (p.data.as_mut_ptr(), p.pitch));
        for (part, p) in parts.iter_mut().zip(s[1..1 + count * 2].as_chunks::<2>().0) {
            let i = comps.iter().position(|c| c.id == p[0]).ok_or_else(bad)?;
            let (dc, ac) = ((p[1] >> 4) as usize, (p[1] & 15) as usize);
            let (dst, pitch) = std::mem::replace(&mut planes[i], (std::ptr::null_mut(), 0));
            if dc > 3 || ac > 3 || dst.is_null() {
                return Err(bad());
            }
            let c = comps[i];
            if !self.quant_set[c.quant] {
                return Err("the JPEG uses a quantiser table it never gave".into());
            }
            // SAFETY: `first` is 0 or 1, and then the plane has at least two lines.
            let dst = unsafe { dst.add(lines.first * pitch) };
            *part = Part { h: c.h, v: c.v, dc, ac, quant: c.quant, dst, stride: pitch * lines.step };
            done[i] = true;
        }
        let (across, down) = if count == 1 {
            // a lone component's MCU is one block, and only the blocks the picture reaches are coded
            let c = comps[comps.iter().position(|c| c.id == s[1]).ok_or_else(bad)?];
            (parts[0].h, parts[0].v) = (1, 1);
            ((info.width * c.h).div_ceil(max_h).div_ceil(8), (info.height * c.v).div_ceil(max_v).div_ceil(8))
        } else {
            (across, down)
        };
        let mcus = across * down;
        let interval = if restart == 0 { mcus } else { restart };
        let end = unstuff(data, at, restart != 0, mcus.div_ceil(interval), &mut self.clean, &mut self.pieces);

        let scan = Scan { parts, count, across, mcus, interval, dc: &self.dc, ac: &self.ac, quant: &self.quant };
        let (clean, pieces, avx) = (&self.clean[..], &self.pieces[..], self.avx);
        let threads = if info.width * info.height < THREAD_PIXELS { 1 } else { threads.clamp(1, pieces.len().max(1)) };
        if threads == 1 {
            // SAFETY: the planes were shaped for these MCUs above, and `avx` was detected.
            unsafe { scan.pieces(clean, pieces, avx) };
        } else {
            // each thread takes a run of intervals of about the same number of bytes
            let share = clean.len().div_ceil(threads).max(1);
            std::thread::scope(|scope| {
                let mut rest = pieces;
                for t in 1..=threads {
                    let n = if t == threads { rest.len() } else { rest.partition_point(|p| p.start < t * share) };
                    let (mine, later) = rest.split_at(n);
                    rest = later;
                    if mine.is_empty() {
                        continue;
                    }
                    let scan = &scan;
                    // SAFETY: as above; the intervals' numbers only rise, so no two threads share a block.
                    let work = move || unsafe { scan.pieces(clean, mine, avx) };
                    if rest.is_empty() {
                        work();
                    } else {
                        scope.spawn(work);
                    }
                }
            });
        }
        Ok(end)
    }
}

#[cfg(test)]
#[path = "mjpeg_tests.rs"]
mod tests;
