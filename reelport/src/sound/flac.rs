//! FLAC (RFC 9639): metadata blocks (streaminfo, seek table, the Vorbis comment's channel mask), frame headers
//! and frames with every subframe type (constant, verbatim, fixed orders 0 to 4, linear prediction of orders 1
//! to 32, wasted bits), the three stereo decorrelations, 4 to 32 bits and 1 to 8 channels. Samples come out
//! interleaved, left-justified in 32 bits. Portable.

use super::bits::Msb;

pub type Result<T> = std::result::Result<T, String>;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StreamInfo {
    pub min_block: u32,
    pub max_block: u32,
    pub min_frame: u32,
    pub max_frame: u32,
    pub rate: u32,
    pub channels: u32,
    pub bits: u32,
    /// Interchannel samples in the stream, 0 when unknown.
    pub total: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeekPoint {
    pub sample: u64,
    /// Octets from the first frame's header.
    pub offset: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Metadata {
    pub info: StreamInfo,
    pub seek: Vec<SeekPoint>,
    /// WAVEFORMATEXTENSIBLE_CHANNEL_MASK from the Vorbis comment (8.6.2), when there is one.
    pub mask: Option<u32>,
    /// The Vorbis comment's fields (tags), names upper-cased.
    pub comments: Vec<(String, String)>,
}

/// The WAVE channel mask of FLAC's default channel orders (Table 16).
pub fn default_mask(channels: u32) -> u32 {
    match channels {
        1 => 0x4,
        2 => 0x3,
        3 => 0x7,
        4 => 0x33,
        5 => 0x37,
        6 => 0x3F,
        7 => 0x70F,
        _ => 0x63F,
    }
}

pub fn parse_streaminfo(d: &[u8]) -> Result<StreamInfo> {
    if d.len() < 34 {
        return Err("damaged FLAC stream: the streaminfo block is short".into());
    }
    let mut b = Msb::new(d);
    let info = StreamInfo {
        min_block: b.u(16) as u32,
        max_block: b.u(16) as u32,
        min_frame: b.u(24) as u32,
        max_frame: b.u(24) as u32,
        rate: b.u(20) as u32,
        channels: b.u(3) as u32 + 1,
        bits: b.u(5) as u32 + 1,
        total: b.u(36),
    };
    if info.rate == 0 {
        return Err("damaged FLAC stream: sample rate 0".into());
    }
    if info.bits < 4 {
        return Err(format!("damaged FLAC stream: {} bits per sample (4 to 32 are allowed)", info.bits));
    }
    if info.max_block > 0 && info.max_block < 16 {
        return Err("damaged FLAC stream: a maximum block size below 16".into());
    }
    Ok(info)
}

/// The NAME=value fields of a Vorbis comment block (RFC 9639 8.6; the same layout as Vorbis' and Opus' comment
/// headers after their signatures): at most 1000 fields, fields over 64 KiB left out; names upper-cased.
pub fn comments(d: &[u8]) -> Vec<(String, String)> {
    let le = |p: usize| d.get(p..p + 4).map(|s| u32::from_le_bytes(s.try_into().unwrap()) as usize);
    let mut out = Vec::new();
    let Some(vendor) = le(0) else { return out };
    let mut p = 4usize.saturating_add(vendor);
    let Some(n) = le(p) else { return out };
    p += 4;
    for _ in 0..n.min(1000) {
        let Some(len) = le(p) else { break };
        let Some(s) = d.get(p + 4..(p + 4).saturating_add(len)) else { break };
        p += 4 + len;
        if len > 1 << 16 {
            continue;
        }
        if let Some((k, v)) = String::from_utf8_lossy(s).split_once('=') {
            out.push((k.to_ascii_uppercase(), v.to_string()));
        }
    }
    out
}

fn comment_mask(d: &[u8]) -> Option<u32> {
    let le = |p: usize| d.get(p..p + 4).map(|s| u32::from_le_bytes(s.try_into().unwrap()) as usize);
    let vendor = le(0)?;
    let mut p = 4 + vendor;
    let n = le(p)?;
    p += 4;
    for _ in 0..n.min(10_000) {
        let len = le(p)?;
        let s = d.get(p + 4..p + 4 + len)?;
        p += 4 + len;
        let text = std::str::from_utf8(s).ok()?;
        if let Some((k, v)) = text.split_once('=') {
            if k.eq_ignore_ascii_case("WAVEFORMATEXTENSIBLE_CHANNEL_MASK") {
                let v = v.trim();
                let v = v.strip_prefix("0x").or_else(|| v.strip_prefix("0X")).unwrap_or(v);
                return u32::from_str_radix(v, 16).ok();
            }
        }
    }
    None
}

/// One metadata block's type and body into `m`; returns whether it was the last block.
pub fn add_block(m: &mut Metadata, kind: u8, body: &[u8], first: bool) -> Result<()> {
    match kind {
        0 => m.info = parse_streaminfo(body)?,
        _ if first => return Err("damaged FLAC stream: the first metadata block is not the streaminfo".into()),
        3 => {
            for p in body.as_chunks::<18>().0 {
                let sample = u64::from_be_bytes(p[0..8].try_into().unwrap());
                if sample != u64::MAX {
                    m.seek.push(SeekPoint { sample, offset: u64::from_be_bytes(p[8..16].try_into().unwrap()) });
                }
            }
            m.seek.sort_by_key(|s| s.sample);
        }
        4 => {
            m.mask = comment_mask(body).or(m.mask);
            m.comments = comments(body);
        }
        127 => return Err("damaged FLAC stream: metadata block type 127".into()),
        _ => {}
    }
    Ok(())
}

/// The metadata blocks after the `fLaC` signature (in Matroska's CodecPrivate and MP4's dfLa, which hold the
/// same blocks): the metadata and the octets read.
pub fn parse_metadata(d: &[u8]) -> Result<(Metadata, usize)> {
    let mut m = Metadata::default();
    let mut p = 0;
    let mut first = true;
    loop {
        let h = d.get(p..p + 4).ok_or("damaged FLAC stream: a metadata block header is cut short")?;
        let last = h[0] & 0x80 != 0;
        let len = u32::from_be_bytes([0, h[1], h[2], h[3]]) as usize;
        let body = d.get(p + 4..p + 4 + len).ok_or("damaged FLAC stream: a metadata block is cut short")?;
        add_block(&mut m, h[0] & 0x7F, body, first)?;
        first = false;
        p += 4 + len;
        if last {
            break;
        }
    }
    if m.info.rate == 0 {
        return Err("damaged FLAC stream: no streaminfo".into());
    }
    Ok((m, p))
}

// ---- CRCs ------------------------------------------------------------------------------------------------------
const fn crc8_table() -> [u8; 256] {
    let mut t = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = i as u8;
        let mut k = 0;
        while k < 8 {
            c = if c & 0x80 != 0 { (c << 1) ^ 0x07 } else { c << 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

const fn crc16_table() -> [u16; 256] {
    let mut t = [0u16; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u16) << 8;
        let mut k = 0;
        while k < 8 {
            c = if c & 0x8000 != 0 { (c << 1) ^ 0x8005 } else { c << 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

static CRC8: [u8; 256] = crc8_table();
static CRC16: [u16; 256] = crc16_table();

pub fn crc8(d: &[u8]) -> u8 {
    d.iter().fold(0u8, |c, &b| CRC8[(c ^ b) as usize])
}

pub fn crc16(d: &[u8]) -> u16 {
    d.iter().fold(0u16, |c, &b| (c << 8) ^ CRC16[((c >> 8) as u8 ^ b) as usize])
}

// ---- frames ----------------------------------------------------------------------------------------------------
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameHeader {
    /// Variable block size: `number` is a sample number, else a frame number.
    pub variable: bool,
    pub block: u32,
    pub rate: u32,
    pub channels: u32,
    /// Channels bits (Table 16): 0-7 independent, 8 left-side, 9 side-right, 10 mid-side.
    pub assign: u32,
    pub bits: u32,
    pub number: u64,
    /// Octets of the header, its CRC-8 included.
    pub len: usize,
}

impl FrameHeader {
    /// The number of the frame's first sample (a fixed block size stream numbers frames).
    pub fn first_sample(&self, info: &StreamInfo) -> u64 {
        if self.variable {
            self.number
        } else {
            let block = if info.min_block == info.max_block && info.max_block > 0 { info.max_block } else { self.block };
            self.number.saturating_mul(block as u64)
        }
    }
}

/// The frame header at the start of `d`, checked by its CRC-8; None when `d` does not start with one.
pub fn frame_header(d: &[u8], info: &StreamInfo) -> Option<FrameHeader> {
    if d.len() < 6 || d[0] != 0xFF || d[1] & 0xFE != 0xF8 {
        return None;
    }
    let variable = d[1] & 1 != 0;
    let bs = d[2] >> 4;
    let sr = d[2] & 15;
    let ch = (d[3] >> 4) as u32;
    let bd = (d[3] >> 1) & 7;
    if bs == 0 || sr == 15 || ch > 10 || bd == 3 || d[3] & 1 != 0 {
        return None;
    }
    // the coded number: UTF-8-like, up to 7 octets and 36 bits
    let lead = d[4];
    let extra = match lead.leading_ones() {
        0 => 0,
        n @ 2..=7 => n as usize - 1,
        _ => return None,
    };
    let mut number = if extra == 0 { lead as u64 } else { (lead & (0x7F >> (extra + 1))) as u64 };
    let mut p = 5;
    for _ in 0..extra {
        let c = *d.get(p)?;
        if c & 0xC0 != 0x80 {
            return None;
        }
        number = (number << 6) | (c & 0x3F) as u64;
        p += 1;
    }
    if !variable && extra > 5 {
        return None;
    }
    let block = match bs {
        1 => 192,
        2..=5 => 144 << bs,
        6 => {
            p += 1;
            *d.get(p - 1)? as u32 + 1
        }
        7 => {
            p += 2;
            u16::from_be_bytes([*d.get(p - 2)?, *d.get(p - 1)?]) as u32 + 1
        }
        _ => 1 << bs,
    };
    let rate = match sr {
        0 => info.rate,
        1 => 88200,
        2 => 176400,
        3 => 192000,
        4 => 8000,
        5 => 16000,
        6 => 22050,
        7 => 24000,
        8 => 32000,
        9 => 44100,
        10 => 48000,
        11 => 96000,
        12 => {
            p += 1;
            *d.get(p - 1)? as u32 * 1000
        }
        13 => {
            p += 2;
            u16::from_be_bytes([*d.get(p - 2)?, *d.get(p - 1)?]) as u32
        }
        _ => {
            p += 2;
            u16::from_be_bytes([*d.get(p - 2)?, *d.get(p - 1)?]) as u32 * 10
        }
    };
    let bits = match bd {
        0 => info.bits,
        1 => 8,
        2 => 12,
        4 => 16,
        5 => 20,
        6 => 24,
        _ => 32,
    };
    if crc8(d.get(..p)?) != *d.get(p)? {
        return None;
    }
    let channels = if ch >= 8 { 2 } else { ch + 1 };
    Some(FrameHeader { variable, block, rate, channels, assign: ch, bits, number, len: p + 1 })
}

/// Why a frame did not decode: its data ran out (more may follow in the file) or it is damaged.
#[derive(Debug, PartialEq, Eq)]
pub enum FrameError {
    Short,
    Bad(String),
}

impl From<String> for FrameError {
    fn from(s: String) -> Self {
        FrameError::Bad(s)
    }
}

/// Decodes frames; keeps its per-channel buffers between frames.
#[derive(Default)]
pub struct Decoder {
    pub info: StreamInfo,
    chans: Vec<Vec<i64>>,
}

const FIXED: [&[i64]; 5] = [&[], &[1], &[2, -1], &[3, -3, 1], &[4, -6, 4, -1]];

impl Decoder {
    pub fn new(info: StreamInfo) -> Decoder {
        Decoder { info, chans: Vec::new() }
    }

    /// Decodes the frame at the start of `d` and appends its samples to `out` (interleaved, left-justified in
    /// 32 bits). Returns the header and the frame's length in octets.
    pub fn decode(&mut self, d: &[u8], out: &mut Vec<i32>) -> std::result::Result<(FrameHeader, usize), FrameError> {
        let h = match frame_header(d, &self.info) {
            Some(h) => h,
            None if d.len() < 16 => return Err(FrameError::Short),
            None => return Err(FrameError::Bad("damaged FLAC frame: no valid frame header".into())),
        };
        if h.channels != self.info.channels {
            return Err(FrameError::Bad(format!("FLAC frame with {} channels in a {}-channel stream", h.channels, self.info.channels)));
        }
        if h.bits != self.info.bits {
            return Err(FrameError::Bad(format!("FLAC frame of {} bits in a {}-bit stream", h.bits, self.info.bits)));
        }
        let n = h.block as usize;
        if self.info.max_block > 0 && n > self.info.max_block as usize {
            return Err(FrameError::Bad(format!("damaged FLAC frame: block of {n} samples (streaminfo says at most {})", self.info.max_block)));
        }
        let mut b = Msb::new(&d[h.len..]);
        self.chans.resize_with(h.channels as usize, Vec::new);
        for c in 0..h.channels as usize {
            let side = matches!((h.assign, c), (8, 1) | (9, 0) | (10, 1));
            let bits = h.bits + side as u32;
            let x = &mut self.chans[c];
            x.clear();
            x.resize(n, 0);
            subframe(&mut b, x, bits)?;
            if b.over() {
                return Err(FrameError::Short);
            }
        }
        b.align();
        let body = h.len + b.pos() / 8;
        let Some(crc) = d.get(body..body + 2) else { return Err(FrameError::Short) };
        if crc16(&d[..body]) != u16::from_be_bytes([crc[0], crc[1]]) {
            return Err(FrameError::Bad("damaged FLAC frame: CRC-16 mismatch".into()));
        }
        // stereo decorrelation (4.2)
        if h.assign >= 8 {
            let (a, rest) = self.chans.split_at_mut(1);
            let (l, r) = (&mut a[0], &mut rest[0]);
            match h.assign {
                8 => l.iter().zip(r.iter_mut()).for_each(|(l, r)| *r = *l - *r),
                9 => l.iter_mut().zip(r.iter()).for_each(|(l, r)| *l += *r),
                _ => l.iter_mut().zip(r.iter_mut()).for_each(|(m, s)| {
                    let mid = (*m << 1) | (*s & 1);
                    let (left, right) = ((mid + *s) >> 1, (mid - *s) >> 1);
                    *m = left;
                    *s = right;
                }),
            }
        }
        let shift = 32 - h.bits;
        let ch = h.channels as usize;
        let start = out.len();
        out.resize(start + n * ch, 0);
        let lo = -(1i64 << (h.bits - 1));
        let hi = (1i64 << (h.bits - 1)) - 1;
        for (c, x) in self.chans.iter().enumerate() {
            for (i, &v) in x.iter().enumerate() {
                if v < lo || v > hi {
                    out.truncate(start);
                    return Err(FrameError::Bad("damaged FLAC frame: a sample out of range".into()));
                }
                out[start + i * ch + c] = ((v as i32 as u32) << shift) as i32;
            }
        }
        Ok((h, body + 2))
    }
}

/// One subframe into `x` (its length is the block size); `bits` is the subframe's bit depth.
fn subframe(b: &mut Msb, x: &mut [i64], bits: u32) -> std::result::Result<(), FrameError> {
    let bad = |s: &str| Err(FrameError::Bad(format!("damaged FLAC frame: {s}")));
    if b.bit() {
        return bad("a subframe header's first bit is set");
    }
    let kind = b.u(6) as u32;
    let wasted = if b.bit() { b.unary() as u32 + 1 } else { 0 };
    if wasted >= bits {
        return bad("wasted bits leave no bits");
    }
    let bits = bits - wasted;
    let n = x.len();
    match kind {
        0 => {
            let v = b.s(bits);
            x.iter_mut().for_each(|s| *s = v);
        }
        1 => x.iter_mut().for_each(|s| *s = b.s(bits)),
        8..=12 => {
            let order = (kind - 8) as usize;
            if order > n {
                return bad("more warm-up samples than the block holds");
            }
            for s in x.iter_mut().take(order) {
                *s = b.s(bits);
            }
            residual(b, x, order)?;
            let c = FIXED[order];
            predict(x, c, 0);
        }
        32..=63 => {
            let order = (kind - 31) as usize;
            if order > n {
                return bad("more warm-up samples than the block holds");
            }
            for s in x.iter_mut().take(order) {
                *s = b.s(bits);
            }
            let precision = b.u(4) as u32 + 1;
            if precision == 16 {
                return bad("coefficient precision 0b1111");
            }
            let shift = b.s(5);
            if shift < 0 {
                return bad("a negative prediction shift");
            }
            let mut c = [0i64; 32];
            for v in c.iter_mut().take(order) {
                *v = b.s(precision);
            }
            residual(b, x, order)?;
            predict(x, &c[..order], shift as u32);
        }
        _ => return bad("a reserved subframe type"),
    }
    if wasted > 0 {
        x.iter_mut().for_each(|s| *s <<= wasted);
    }
    Ok(())
}

/// Adds the prediction to the residual in place: x[i] += (sum c[j] * x[i-1-j]) >> shift.
#[inline(always)]
fn predict(x: &mut [i64], c: &[i64], shift: u32) {
    let order = c.len();
    match order {
        0 => {}
        1 => {
            for i in 1..x.len() {
                x[i] = x[i].wrapping_add(c[0].wrapping_mul(x[i - 1]) >> shift);
            }
        }
        2 => {
            for i in 2..x.len() {
                x[i] = x[i].wrapping_add(c[0].wrapping_mul(x[i - 1]).wrapping_add(c[1].wrapping_mul(x[i - 2])) >> shift);
            }
        }
        _ => {
            for i in order..x.len() {
                let mut s = 0i64;
                for (j, &cj) in c.iter().enumerate() {
                    s = s.wrapping_add(cj.wrapping_mul(x[i - 1 - j]));
                }
                x[i] = x[i].wrapping_add(s >> shift);
            }
        }
    }
}

/// The coded residual (9.2.7) into x[order..].
fn residual(b: &mut Msb, x: &mut [i64], order: usize) -> std::result::Result<(), FrameError> {
    let bad = |s: &str| Err(FrameError::Bad(format!("damaged FLAC frame: {s}")));
    let method = b.u(2);
    if method > 1 {
        return bad("a reserved residual coding method");
    }
    let (pbits, escape) = if method == 0 { (4, 15) } else { (5, 31) };
    let porder = b.u(4) as u32;
    let n = x.len();
    let parts = 1usize << porder;
    if !n.is_multiple_of(parts) || (n >> porder) < order {
        return bad("a partition order that does not fit the block");
    }
    let mut i = order;
    for p in 0..parts {
        let end = (p + 1) * (n >> porder);
        let k = b.u(pbits) as u32;
        if k == escape {
            let w = b.u(5) as u32;
            for s in &mut x[i..end] {
                *s = b.s(w);
            }
        } else {
            for s in &mut x[i..end] {
                let q = b.unary();
                if q > (1 << 32) {
                    return Err(FrameError::Short);
                }
                let v = (q << k) | b.u(k);
                *s = ((v >> 1) as i64) ^ -((v & 1) as i64);
            }
        }
        if b.over() {
            return Err(FrameError::Short);
        }
        i = end;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// MSB-first bit writer for building frames in tests.
    pub struct W {
        pub d: Vec<u8>,
        acc: u64,
        n: u32,
    }

    impl W {
        pub fn new() -> W {
            W { d: Vec::new(), acc: 0, n: 0 }
        }
        pub fn put(&mut self, v: u64, bits: u32) {
            for i in (0..bits).rev() {
                self.acc = (self.acc << 1) | ((v >> i) & 1);
                self.n += 1;
                if self.n == 8 {
                    self.d.push(self.acc as u8);
                    self.acc = 0;
                    self.n = 0;
                }
            }
        }
        pub fn align(&mut self) {
            while self.n != 0 {
                self.put(0, 1);
            }
        }
    }

    pub fn info(channels: u32, bits: u32) -> StreamInfo {
        StreamInfo { min_block: 16, max_block: 4096, rate: 44100, channels, bits, ..Default::default() }
    }

    /// A frame: fixed block size, block size code 7 (16-bit), 44.1 kHz from the code, then the subframes.
    pub fn frame(block: u32, assign: u32, bits_code: u32, number: u8, subframes: impl FnOnce(&mut W)) -> Vec<u8> {
        let mut w = W::new();
        w.put(0xFFF8, 16);
        w.put(7, 4);
        w.put(9, 4);
        w.put(assign as u64, 4);
        w.put(bits_code as u64, 3);
        w.put(0, 1);
        w.put(number as u64, 8);
        w.put(block as u64 - 1, 16);
        let c = crc8(&w.d);
        w.put(c as u64, 8);
        subframes(&mut w);
        w.align();
        let c = crc16(&w.d);
        w.put(c as u64, 16);
        w.d
    }

    #[test]
    fn crcs_match_their_check_values() {
        // CRC-8/SMBUS and CRC-16/UMTS (BUYPASS) of "123456789"
        assert_eq!(crc8(b"123456789"), 0xF4);
        assert_eq!(crc16(b"123456789"), 0xFEE8);
    }

    #[test]
    fn verbatim_constant_fixed_and_lpc_subframes_with_side_stereo() {
        // left: verbatim 1..=16 with 1 wasted bit (coded 2..=32 >> 1); side: constant -1 (17 bits)
        let d = frame(16, 8, 4, 0, |w| {
            w.put(0, 1);
            w.put(1, 6);
            w.put(1, 1);
            w.put(1, 1); // unary 0: 1 wasted bit
            for v in 1..=16u64 {
                w.put(v, 15);
            }
            w.put(0, 1);
            w.put(0, 6);
            w.put(0, 1);
            w.put((-1i64 as u64) & 0x1FFFF, 17);
        });
        let mut dec = Decoder::new(info(2, 16));
        let mut out = Vec::new();
        let (h, len) = dec.decode(&d, &mut out).unwrap();
        assert_eq!((h.block, h.channels, len), (16, 2, d.len()));
        for i in 0..16 {
            let l = 2 * (i as i32 + 1);
            assert_eq!(out[2 * i] >> 16, l);
            assert_eq!(out[2 * i + 1] >> 16, l + 1, "right = left - side");
        }
        // fixed order 2 on a ramp: warm-up 10, 13, then residual 0 (rice k=0: a single 1 bit each zigzag 0)
        let d = frame(8, 0, 4, 1, |w| {
            w.put(0, 1);
            w.put(10, 6);
            w.put(0, 1);
            w.put(10, 16);
            w.put(13, 16);
            w.put(0, 2);
            w.put(0, 4);
            w.put(0, 4);
            for _ in 0..6 {
                w.put(1, 1);
            }
        });
        let mut dec = Decoder::new(info(1, 16));
        let mut out = Vec::new();
        dec.decode(&d, &mut out).unwrap();
        assert_eq!(out.iter().map(|v| v >> 16).collect::<Vec<_>>(), vec![10, 13, 16, 19, 22, 25, 28, 31]);
        // LPC order 1, coefficient 1 (precision 2), shift 0, escaped partition of 3-bit residuals +1
        let d = frame(4, 0, 4, 2, |w| {
            w.put(0, 1);
            w.put(32, 6);
            w.put(0, 1);
            w.put(5, 16);
            w.put(1, 4);
            w.put(0, 5);
            w.put(1, 2);
            w.put(0, 2);
            w.put(0, 4);
            w.put(15, 4);
            w.put(3, 5);
            for _ in 0..3 {
                w.put(1, 3);
            }
        });
        let mut out = Vec::new();
        dec.decode(&d, &mut out).unwrap();
        assert_eq!(out.iter().map(|v| v >> 16).collect::<Vec<_>>(), vec![5, 6, 7, 8]);
        // the CRC-16 catches one changed bit
        let mut bad = d.clone();
        bad[d.len() - 3] ^= 1;
        assert!(matches!(dec.decode(&bad, &mut Vec::new()), Err(FrameError::Bad(_))));
        // cut short
        assert_eq!(dec.decode(&d[..d.len() - 4], &mut Vec::new()), Err(FrameError::Short));
    }

    #[test]
    fn metadata_and_channel_mask() {
        let mut si = W::new();
        si.put(4096, 16);
        si.put(4096, 16);
        si.put(0, 24);
        si.put(0, 24);
        si.put(48000, 20);
        si.put(5, 3);
        si.put(23, 5);
        si.put(1000, 36);
        si.put(0, 64);
        si.put(0, 64);
        let mut d = vec![0u8, 0, 0, 34];
        d.extend_from_slice(&si.d);
        let tag = b"WAVEFORMATEXTENSIBLE_CHANNEL_MASK=0x060F";
        let mut c = Vec::new();
        c.extend_from_slice(&0u32.to_le_bytes());
        c.extend_from_slice(&1u32.to_le_bytes());
        c.extend_from_slice(&(tag.len() as u32).to_le_bytes());
        c.extend_from_slice(tag);
        d.extend_from_slice(&[0x84, 0, 0, c.len() as u8]);
        d.extend_from_slice(&c);
        let (m, len) = parse_metadata(&d).unwrap();
        assert_eq!(len, d.len());
        assert_eq!((m.info.rate, m.info.channels, m.info.bits, m.info.total), (48000, 6, 24, 1000));
        assert_eq!(m.mask, Some(0x60F));
        assert_eq!(default_mask(6), 0x3F);
    }
}
