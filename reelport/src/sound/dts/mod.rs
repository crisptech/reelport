//! DTS Coherent Acoustics core audio (ETSI TS 102 114 V1.6.1, clause 5 and the decoding steps of Annex C).
//!
//! Decoded: core frames of up to five primary channels and LFE (AMODE 0 to 9), every sample rate and bit rate of
//! the core, the 16-bit and 14-bit stream forms in either byte order (the 14-bit form keeps 14 bits of data in
//! each 16-bit word, the words' top two bits copying bit 13), subband samples coded plainly, by block codes or by
//! the Huffman books of Annex D, transients (two scale factors), joint intensity coding, sum/difference coding of
//! the front and surround pairs, both 32-band synthesis filters (FILTS), the 64x and 128x LFE interpolators,
//! dynamic range coefficients (DYNF; their share can be set, 0 turns them off) and dialogue normalization
//! (DNG, VERNUM 6 and 7).
//!
//! Extensions are skipped, the core still plays: XCh, X96 and XXCH data inside a core frame (after the core's
//! audio, inside FSIZE) and DTS-HD extension substreams (sync 0x64582025) that follow a core frame. A DTS-HD
//! stream without a core is refused.
//!
//! Not decoded, said plainly: the code books for ADPCM prediction coefficients (D.10.1) and for high-frequency
//! vector quantization (D.10.2) are not printed in TS 102 114 V1.6.1 ("due to its extensive size"), so a frame
//! that uses either cannot be decoded: a stream whose first frame does is refused, and at a later frame that does
//! decoding stops with that error (rather than playing something wrong). Table D65 as printed lacks the codes
//! of levels +-31 and +-32 (a frame that uses them is counted as damaged). Termination frames with a partial
//! subsubframe (PSC) and AMODE 10 and above (more than five primary channels) are not decoded. Sub-sampled cores
//! (8 to 24 kHz) play at their own rate (the output stage resamples). The DTS core has no checksum over its audio
//! (CPF is obsolete): damage is found where a DSYNC word (0xFFFF at the end of each subframe) is missing or the
//! side information is impossible.

// the loops follow the standard's pseudocode and its indexes
#![allow(clippy::needless_range_loop)]

mod tables;

use super::ac3::{BC, FC, FL, FR, LFE, SL, SR};
use super::bits::Msb;
use std::sync::OnceLock;
use tables::*;

/// Test fault: decode with the other 32-band synthesis filter than the stream asks for.
pub const FAULT_QMF: u8 = 1;

const RATES: [u32; 16] = [0, 8000, 16000, 32000, 0, 0, 11025, 22050, 44100, 0, 0, 12000, 24000, 48000, 0, 0];
const ADJ: [f32; 4] = [1.0, 1.125, 1.25, 1.4375];
const TABLES: &str = "this DTS stream uses ADPCM prediction or high-frequency vector quantization, whose code books ETSI TS 102 114 does not print: it is not supported";
/// 2^7.5: see the end of `frame_bits`.
const QMF_GAIN: f32 = 181.019_34;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Form {
    Be16,
    Le16,
    Be14,
    Le14,
}

fn form(d: &[u8]) -> Option<Form> {
    if d.len() < 6 {
        return None;
    }
    match d[..4] {
        [0x7F, 0xFE, 0x80, 0x01] => Some(Form::Be16),
        [0xFE, 0x7F, 0x01, 0x80] => Some(Form::Le16),
        [0x1F, 0xFF, 0xE8, 0x00] if d[4] == 0x07 && d[5] & 0xF0 == 0xF0 => Some(Form::Be14),
        [0xFF, 0x1F, 0x00, 0xE8] if d[5] == 0x07 && d[4] & 0xF0 == 0xF0 => Some(Form::Le14),
        _ => None,
    }
}

/// The stream's bits in the 16-bit big-endian form (`d` in form `f`).
fn canonical(d: &[u8], f: Form, out: &mut Vec<u8>) {
    out.clear();
    match f {
        Form::Be16 => out.extend_from_slice(d),
        Form::Le16 => {
            for p in d.chunks(2) {
                out.push(*p.get(1).unwrap_or(&0));
                out.push(p[0]);
            }
        }
        Form::Be14 | Form::Le14 => {
            let (mut acc, mut n) = (0u32, 0u32);
            for p in d.as_chunks::<2>().0 {
                let w = if f == Form::Be14 { u16::from_be_bytes(*p) } else { u16::from_le_bytes(*p) };
                acc = (acc << 14) | (w as u32 & 0x3FFF);
                n += 14;
                while n >= 8 {
                    n -= 8;
                    out.push((acc >> n) as u8);
                }
                acc &= (1 << n) - 1;
            }
            if n > 0 {
                out.push((acc << (8 - n)) as u8);
            }
        }
    }
}

/// The frame header (Table 5-1).
#[derive(Clone, Copy, Debug, Default)]
struct Head {
    nblks: u32,
    fsize: usize,
    amode: u32,
    sfreq: u32,
    rate_code: u32,
    dynf: bool,
    cpf: bool,
    aspf: bool,
    lff: u32,
    filts: bool,
    sumf: bool,
    sums: bool,
    dng: i32,
}

fn head(b: &mut Msb) -> Option<Head> {
    if b.u(32) != 0x7FFE_8001 {
        return None;
    }
    let _ftype = b.bit();
    let _short = b.u(5);
    let cpf = b.bit();
    let nblks = b.u(7) as u32;
    let fsize = b.u(14) as usize;
    let amode = b.u(6) as u32;
    let sfreq = b.u(4) as u32;
    let rate_code = b.u(5) as u32;
    let _fixed = b.bit();
    let dynf = b.bit();
    let _timef = b.bit();
    let _auxf = b.bit();
    let _hdcd = b.bit();
    let _ext_id = b.u(3);
    let _ext = b.bit();
    let aspf = b.bit();
    let lff = b.u(2) as u32;
    let _hflag = b.bit();
    if cpf {
        b.u(16);
    }
    let filts = b.bit();
    let vernum = b.u(4) as u32;
    let _chist = b.u(2);
    let _pcmr = b.u(3);
    let sumf = b.bit();
    let sums = b.bit();
    let dn = b.u(4) as i32;
    let dng = match vernum {
        6 => -(16 + dn),
        7 => -dn,
        _ => 0,
    };
    if nblks < 5 || fsize < 95 || RATES[sfreq as usize] == 0 || lff == 3 || (rate_code > 24 && rate_code != 29 && rate_code != 31) {
        return None;
    }
    Some(Head { nblks, fsize, amode, sfreq, rate_code, dynf, cpf, aspf, lff, filts, sumf, sums, dng })
}

/// A core frame at the start of `d`: its length in the file, samples per channel and rate.
#[derive(Clone, Copy, Debug)]
pub struct Sync {
    pub file_len: usize,
    pub samples: u32,
    pub rate: u32,
}

pub fn sync(d: &[u8]) -> Option<Sync> {
    let f = form(d)?;
    let mut c = Vec::with_capacity(20);
    canonical(&d[..d.len().min(24)], f, &mut c);
    let h = head(&mut Msb::new(&c))?;
    let len = h.fsize + 1;
    let file_len = match f {
        Form::Be16 | Form::Le16 => len,
        // 14 data bits in each 16-bit word
        Form::Be14 | Form::Le14 => (len * 8).div_ceil(14) * 2,
    };
    Some(Sync { file_len, samples: 32 * (h.nblks + 1), rate: RATES[h.sfreq as usize] })
}

/// A DTS-HD extension substream at the start of `d` (clause 7.5.2): its length.
pub fn ext_len(d: &[u8]) -> Option<usize> {
    if d.len() < 12 || d[..4] != [0x64, 0x58, 0x20, 0x25] {
        return None;
    }
    let mut b = Msb::new(&d[4..]);
    b.u(8);
    b.u(2);
    let long = b.bit();
    let (hb, fb) = if long { (12, 20) } else { (8, 16) };
    let header = b.u(hb) as usize + 1;
    let size = b.u(fb) as usize + 1;
    (header >= 8 && size >= header).then_some(size)
}

/// A Huffman code book (Annex D.5) with a lookup table for its codes of up to `LUT` bits.
struct Book {
    lut: Vec<(i16, u8)>,
    long: Vec<(u32, u8, i16)>,
}

const LUT: u32 = 10;

impl Book {
    fn new(codes: &[(u32, u8, i16)]) -> Book {
        let mut lut = vec![(0i16, 0u8); 1 << LUT];
        let mut long = Vec::new();
        for &(code, len, level) in codes {
            if len as u32 <= LUT {
                let shift = LUT - len as u32;
                for k in 0..1u32 << shift {
                    lut[((code << shift) | k) as usize] = (level, len);
                }
            } else {
                long.push((code, len, level));
            }
        }
        Book { lut, long }
    }

    #[inline]
    fn read(&self, b: &mut Msb) -> Option<i32> {
        let (level, len) = self.lut[b.look(LUT) as usize];
        if len > 0 {
            b.skip(len as u32);
            return Some(level as i32);
        }
        for &(code, len, level) in &self.long {
            if b.look(len as u32) == code as u64 {
                b.skip(len as u32);
                return Some(level as i32);
            }
        }
        None
    }
}

struct Books {
    tmode: [Book; 4],
    scale: [Book; 5],
    abits: [Book; 5],
    /// The Huffman books of quantizers 1 to 10 (index ABITS - 1).
    q: Vec<Vec<Book>>,
}

fn books() -> &'static Books {
    static B: OnceLock<Books> = OnceLock::new();
    B.get_or_init(|| {
        let set = |c: [&[(u32, u8, i16)]; 7]| c.iter().map(|c| Book::new(c)).collect::<Vec<Book>>();
        Books {
            tmode: [Book::new(&H_A4), Book::new(&H_B4), Book::new(&H_C4), Book::new(&H_D4)],
            scale: [Book::new(&H_SA129), Book::new(&H_SB129), Book::new(&H_SC129), Book::new(&H_SD129), Book::new(&H_SE129)],
            abits: [Book::new(&H_A12), Book::new(&H_B12), Book::new(&H_C12), Book::new(&H_D12), Book::new(&H_E12)],
            q: vec![
                vec![Book::new(&H_A3)],
                vec![Book::new(&H_A5), Book::new(&H_B5), Book::new(&H_C5)],
                vec![Book::new(&H_A7), Book::new(&H_B7), Book::new(&H_C7)],
                vec![Book::new(&H_A9), Book::new(&H_B9), Book::new(&H_C9)],
                vec![Book::new(&H_A13), Book::new(&H_B13), Book::new(&H_C13)],
                set([&H_A17, &H_B17, &H_C17, &H_D17, &H_E17, &H_F17, &H_G17]),
                set([&H_A25, &H_B25, &H_C25, &H_D25, &H_E25, &H_F25, &H_G25]),
                set([&H_A33, &H_B33, &H_C33, &H_D33, &H_E33, &H_F33, &H_G33]),
                set([&H_A65, &H_B65, &H_C65, &H_D65, &H_E65, &H_F65, &H_G65]),
                set([&H_A129, &H_B129, &H_C129, &H_D129, &H_E129, &H_F129, &H_G129]),
            ],
        }
    })
}

/// Levels and code bits of the block codes of quantizers 1 to 7 (Table 5-26, Annex D.6).
const BLOCK: [(i32, u32); 7] = [(3, 7), (5, 10), (7, 12), (9, 13), (13, 15), (17, 17), (25, 19)];

/// The cosine modulation table of clause C.3.6.
fn cos_mod() -> &'static [f32; 544] {
    static C: OnceLock<[f32; 544]> = OnceLock::new();
    C.get_or_init(|| {
        let mut c = [0f32; 544];
        let pi = std::f64::consts::PI;
        let mut j = 0;
        for k in 0..16 {
            for i in 0..16 {
                c[j] = ((2 * i + 1) as f64 * (2 * k + 1) as f64 * pi / 64.0).cos() as f32;
                j += 1;
            }
        }
        for k in 0..16 {
            for i in 0..16 {
                c[j] = (i as f64 * (2 * k + 1) as f64 * pi / 32.0).cos() as f32;
                j += 1;
            }
        }
        for k in 0..16 {
            c[j] = (0.25 / (2.0 * ((2 * k + 1) as f64 * pi / 128.0).cos())) as f32;
            j += 1;
        }
        for k in 0..16 {
            c[j] = (-0.25 / (2.0 * ((2 * k + 1) as f64 * pi / 128.0).sin())) as f32;
            j += 1;
        }
        c
    })
}

/// One channel's 32-band synthesis filter (clause C.3.6).
#[derive(Clone)]
struct Qmf {
    x: [f32; 512],
    z: [f32; 64],
}

impl Qmf {
    fn new() -> Qmf {
        Qmf { x: [0.0; 512], z: [0.0; 64] }
    }

    /// 32 subband samples in, 32 PCM samples out.
    fn run(&mut self, xin: &[f32; 32], coef: &[f32; 512], out: &mut [f32]) {
        let cm = cos_mod();
        let mut a = [0f32; 16];
        let mut s = [0f32; 16];
        let mut d = [0f32; 16];
        let mut j = 0;
        for ak in a.iter_mut() {
            let mut v = 0.0;
            for i in 0..16 {
                v += (xin[2 * i] + xin[2 * i + 1]) * cm[j];
                j += 1;
            }
            *ak = v;
        }
        for k in 0..16 {
            let mut v = xin[0] * cm[j];
            j += 1;
            for i in 1..16 {
                v += (xin[2 * i] + xin[2 * i - 1]) * cm[j];
                j += 1;
            }
            s[k] = a[k] + v;
            d[k] = a[k] - v;
        }
        // the history moves on by 32 and the new 32 values go in front
        self.x.copy_within(0..480, 32);
        for k in 0..16 {
            self.x[k] = cm[j] * s[k];
            j += 1;
        }
        for k in 0..16 {
            self.x[31 - k] = cm[j] * d[k];
            j += 1;
        }
        for i in 0..32 {
            let k = 31 - i;
            let (mut lo, mut hi) = (0f32, 0f32);
            for jj in (0..512).step_by(64) {
                lo += coef[i + jj] * (self.x[i + jj] - self.x[jj + k]);
                hi += coef[32 + i + jj] * (-self.x[i + jj] - self.x[jj + k]);
            }
            self.z[i] += lo;
            self.z[32 + i] += hi;
        }
        out[..32].copy_from_slice(&self.z[..32]);
        self.z.copy_within(32..64, 0);
        self.z[32..].fill(0.0);
    }
}

/// Speakers of the primary channels in coded order (Table 5-4).
fn amode_speakers(amode: u32) -> Option<&'static [u32]> {
    Some(match amode {
        0 => &[FC],
        1..=4 => &[FL, FR],
        5 => &[FC, FL, FR],
        6 => &[FL, FR, BC],
        7 => &[FC, FL, FR, BC],
        8 => &[FL, FR, SL, SR],
        9 => &[FC, FL, FR, SL, SR],
        _ => return None,
    })
}

/// What `Decoder::tools` counts: subframes using Huffman-coded ABITS, Huffman-coded scale factors, transients,
/// joint intensity, sum/difference, dynamic range; subband sample groups coded by Huffman, block or plain codes;
/// frames with an LFE.
pub const TOOL_NAMES: [&str; 10] = ["abits_huffman", "scales_huffman", "transients", "joint", "sum_difference", "dynamic_range", "samples_huffman", "samples_block", "samples_plain", "lfe"];

/// Why a frame could not be decoded.
#[derive(Debug, PartialEq, Eq)]
enum Bad {
    /// ADPCM prediction or high-frequency VQ: code books not in the standard.
    Tables,
    Damaged,
}

/// The primary audio coding header (Table 5-21).
struct Coding {
    nsubfs: usize,
    nch: usize,
    subs: [usize; 5],
    vq: [usize; 5],
    joinx: [usize; 5],
    thuff: [usize; 5],
    shuff: [usize; 5],
    bhuff: [usize; 5],
    sel: [[usize; 10]; 5],
    adj: [[f32; 10]; 5],
}

fn coding(b: &mut Msb, h: &Head) -> Result<Coding, Bad> {
    let nsubfs = b.u(4) as usize + 1;
    let nch = b.u(3) as usize + 1;
    if nch > 5 {
        return Err(Bad::Damaged);
    }
    let mut co = Coding {
        nsubfs,
        nch,
        subs: [0; 5],
        vq: [0; 5],
        joinx: [0; 5],
        thuff: [0; 5],
        shuff: [0; 5],
        bhuff: [0; 5],
        sel: [[0; 10]; 5],
        adj: [[1.0; 10]; 5],
    };
    for ch in 0..nch {
        co.subs[ch] = b.u(5) as usize + 2;
    }
    for ch in 0..nch {
        co.vq[ch] = b.u(5) as usize + 1;
    }
    for ch in 0..nch {
        co.joinx[ch] = b.u(3) as usize;
    }
    for ch in 0..nch {
        co.thuff[ch] = b.u(2) as usize;
    }
    for ch in 0..nch {
        co.shuff[ch] = b.u(3) as usize;
    }
    for ch in 0..nch {
        co.bhuff[ch] = b.u(3) as usize;
    }
    for ch in 0..nch {
        co.sel[ch][0] = b.u(1) as usize;
    }
    for n in 1..5 {
        for ch in 0..nch {
            co.sel[ch][n] = b.u(2) as usize;
        }
    }
    for n in 5..10 {
        for ch in 0..nch {
            co.sel[ch][n] = b.u(3) as usize;
        }
    }
    // a scale factor adjustment for each quantizer whose samples are Huffman coded
    for n in 0..10 {
        let huff = match n {
            0 => 1,
            1..=4 => 3,
            _ => 7,
        };
        for ch in 0..nch {
            if co.sel[ch][n] < huff {
                co.adj[ch][n] = ADJ[b.u(2) as usize];
            }
        }
    }
    if h.cpf {
        b.u(16);
    }
    for ch in 0..nch {
        if co.subs[ch] > 32 || co.joinx[ch] > ch || co.shuff[ch] == 7 || co.bhuff[ch] == 7 {
            return Err(Bad::Damaged);
        }
    }
    Ok(co)
}

/// Eight quantization indexes of quantizer `a` coded with code book `sel` (Table 5-26).
/// Which coding it was: 0 Huffman, 1 block, 2 plain.
fn read_samples(b: &mut Msb, a: usize, sel: usize, q: &mut [i32; 8], bk: &Books) -> Result<usize, Bad> {
    let huff = if a <= 10 { bk.q[a - 1].len() } else { 0 };
    if sel < huff {
        let book = &bk.q[a - 1][sel];
        for v in q.iter_mut() {
            *v = book.read(b).ok_or(Bad::Damaged)?;
        }
        Ok(0)
    } else if a <= 7 {
        let (levels, bits) = BLOCK[a - 1];
        let off = (levels - 1) / 2;
        for half in 0..2 {
            let mut code = b.u(bits) as i32;
            for v in q[4 * half..4 * half + 4].iter_mut() {
                *v = code % levels - off;
                code /= levels;
            }
            if code != 0 {
                return Err(Bad::Damaged);
            }
        }
        Ok(1)
    } else {
        let bits = a as u32 - 3;
        for v in q.iter_mut() {
            *v = b.s(bits) as i32;
        }
        Ok(2)
    }
}

pub struct Decoder {
    pub rate: u32,
    pub frames: u64,
    pub bad_frames: u64,
    /// Frames that needed code books the standard does not print (decoding stops with an error there).
    pub unsupported_frames: u64,
    pub dialnorm: bool,
    /// The share of the dynamic range coefficients applied (1 by default, 0 off).
    pub drc: f32,
    pub fault: u8,
    /// Tools: how often each coding tool was met (`TOOL_NAMES`).
    pub tools: [u64; 10],
    amode: u32,
    lff: u32,
    /// Output speakers in WAVE order and, for each, its coded primary channel (None: the LFE).
    out: Vec<u32>,
    src: Vec<Option<usize>>,
    qmf: Vec<Qmf>,
    lfe_hist: [f32; 8],
    canon: Vec<u8>,
    /// Subband samples of one subframe: [channel][subband][sample].
    sb: Vec<[[f32; 32]; 32]>,
    pcm: Vec<Vec<f32>>,
    lfe: Vec<f32>,
}

impl Decoder {
    pub fn new(first: &[u8]) -> Result<Decoder, String> {
        let f = form(first).ok_or("not a DTS core frame")?;
        let mut c = Vec::new();
        canonical(&first[..first.len().min(24)], f, &mut c);
        let h = head(&mut Msb::new(&c)).ok_or("damaged DTS frame header")?;
        let spk = amode_speakers(h.amode).ok_or_else(|| {
            format!("DTS core channel arrangement {} (more than five primary channels, or user defined) is not supported", h.amode)
        })?;
        let mut speakers: Vec<(u32, Option<usize>)> = spk.iter().enumerate().map(|(i, &s)| (s, Some(i))).collect();
        if h.lff > 0 {
            speakers.push((LFE, None));
        }
        speakers.sort_by_key(|s| s.0);
        let mut d = Decoder {
            rate: RATES[h.sfreq as usize],
            frames: 0,
            bad_frames: 0,
            unsupported_frames: 0,
            dialnorm: true,
            drc: 1.0,
            fault: 0,
            tools: [0; 10],
            amode: h.amode,
            lff: h.lff,
            out: speakers.iter().map(|s| s.0).collect(),
            src: speakers.iter().map(|s| s.1).collect(),
            qmf: vec![Qmf::new(); spk.len()],
            lfe_hist: [0.0; 8],
            canon: Vec::new(),
            sb: vec![[[0.0; 32]; 32]; spk.len()],
            pcm: vec![Vec::new(); spk.len()],
            lfe: Vec::new(),
        };
        // the first frame must decode: a stream that starts with ADPCM or high-frequency VQ is refused
        let len = sync(first).map_or(first.len(), |s| s.file_len.min(first.len()));
        match d.frame(&first[..len]) {
            Ok(_) => {}
            Err(Bad::Tables) => return Err(TABLES.into()),
            Err(Bad::Damaged) => return Err("damaged DTS frame".into()),
        }
        d.tools = [0; 10];
        d.reset();
        Ok(d)
    }

    /// The output is the stream's own layout (the output stage mixes it to the device).
    pub fn set_output(&mut self, _mask: u32, _channels: usize) {}

    pub fn out_channels(&self) -> usize {
        self.out.len()
    }

    pub fn out_mask(&self) -> u32 {
        self.out.iter().fold(0, |a, &s| a | s)
    }

    /// Clears the filter histories (after a seek; the caller decodes from a frame earlier and drops it).
    pub fn reset(&mut self) {
        for q in &mut self.qmf {
            *q = Qmf::new();
        }
        self.lfe_hist = [0.0; 8];
    }

    /// Decodes a packet (core frames, each possibly followed by an extension substream) and appends
    /// interleaved samples in the output layout to `out`; the number of samples per channel.
    pub fn decode(&mut self, packet: &[u8], out: &mut Vec<f32>) -> Result<usize, String> {
        let mut at = 0;
        let mut total = 0;
        let mut any = false;
        while at + 16 <= packet.len() {
            if let Some(s) = sync(&packet[at..]) {
                let end = (at + s.file_len).min(packet.len());
                any = true;
                self.frames += 1;
                let n = match self.frame(&packet[at..end]) {
                    Ok(n) => n,
                    Err(Bad::Tables) => {
                        self.unsupported_frames += 1;
                        return Err(TABLES.into());
                    }
                    Err(Bad::Damaged) => {
                        self.bad_frames += 1;
                        self.silence(s.samples as usize)
                    }
                };
                self.emit(n, out);
                total += n;
                at += s.file_len;
            } else if let Some(l) = ext_len(&packet[at..]) {
                at += l;
            } else {
                break;
            }
        }
        if !any {
            return Err("damaged packet: no DTS core frame in it".into());
        }
        Ok(total)
    }

    fn silence(&mut self, n: usize) -> usize {
        for p in &mut self.pcm {
            p.clear();
            p.resize(n, 0.0);
        }
        self.lfe.clear();
        self.lfe.resize(n, 0.0);
        self.reset();
        n
    }

    fn emit(&mut self, n: usize, out: &mut Vec<f32>) {
        let base = out.len();
        let k = self.out.len();
        out.resize(base + n * k, 0.0);
        for (o, src) in self.src.iter().enumerate() {
            let v: &[f32] = match src {
                Some(c) => &self.pcm[*c],
                None => &self.lfe,
            };
            for (i, &x) in v.iter().take(n).enumerate() {
                out[base + i * k + o] = x;
            }
        }
    }

    /// Decodes one core frame into `pcm` and `lfe`; the samples per channel.
    fn frame(&mut self, raw: &[u8]) -> Result<usize, Bad> {
        let f = form(raw).ok_or(Bad::Damaged)?;
        let mut canon = std::mem::take(&mut self.canon);
        canonical(raw, f, &mut canon);
        let r = self.frame_bits(&canon);
        self.canon = canon;
        r
    }

    fn frame_bits(&mut self, data: &[u8]) -> Result<usize, Bad> {
        let mut b = Msb::new(data);
        let h = head(&mut b).ok_or(Bad::Damaged)?;
        if h.amode != self.amode || h.lff != self.lff || h.fsize + 1 > data.len() {
            return Err(Bad::Damaged);
        }
        let co = coding(&mut b, &h)?;
        let nch = co.nch;
        if nch != self.qmf.len() {
            return Err(Bad::Damaged);
        }
        let total = 32 * (h.nblks as usize + 1);
        for p in &mut self.pcm {
            p.clear();
        }
        self.lfe.clear();
        let step: &[u32; 32] = if h.rate_code == 31 { &STEP_LOSSLESS } else { &STEP_LOSSY };
        let coef: &[f32; 512] = if h.filts != (self.fault == FAULT_QMF) { &QMF_PERFECT } else { &QMF_LOSSY };
        let bk = books();
        let mut blocks = 0;
        for _ in 0..co.nsubfs {
            // side information (Table 5-28)
            let nssc = b.u(2) as usize + 1;
            let _psc = b.u(3);
            let mut pmode = false;
            for ch in 0..nch {
                for _ in 0..co.subs[ch] {
                    pmode |= b.bit();
                }
            }
            if pmode {
                return Err(Bad::Tables);
            }
            let mut abits = [[0usize; 32]; 5];
            let t = &mut self.tools;
            t[0] += co.bhuff[..nch].iter().any(|&x| x < 5) as u64;
            t[1] += co.shuff[..nch].iter().any(|&x| x < 5) as u64;
            t[3] += co.joinx[..nch].iter().any(|&x| x > 0) as u64;
            t[4] += (h.sumf || h.sums || self.amode == 3) as u64;
            t[5] += h.dynf as u64;
            t[9] += (self.lff > 0) as u64;
            for ch in 0..nch {
                for a in abits[ch].iter_mut().take(co.vq[ch]) {
                    *a = match co.bhuff[ch] {
                        k @ 0..=4 => bk.abits[k].read(&mut b).ok_or(Bad::Damaged)? as usize,
                        5 => b.u(4) as usize,
                        _ => b.u(5) as usize,
                    };
                    if *a > 26 {
                        return Err(Bad::Damaged);
                    }
                }
            }
            let mut tmode = [[0usize; 32]; 5];
            if nssc > 1 {
                for ch in 0..nch {
                    for n in 0..co.vq[ch] {
                        if abits[ch][n] > 0 {
                            tmode[ch][n] = bk.tmode[co.thuff[ch]].read(&mut b).ok_or(Bad::Damaged)? as usize;
                            self.tools[2] += (tmode[ch][n] > 0) as u64;
                        }
                    }
                }
            }
            let mut scales = [[[0f32; 2]; 32]; 5];
            for ch in 0..nch {
                let table: &[u32] = if co.shuff[ch] == 6 { &RMS7 } else { &RMS6 };
                let shuff = co.shuff[ch];
                let mut sum = 0i32;
                let mut next = |b: &mut Msb| -> Result<f32, Bad> {
                    let v = match shuff {
                        k @ 0..=4 => {
                            sum += bk.scale[k].read(b).ok_or(Bad::Damaged)?;
                            sum
                        }
                        5 => b.u(6) as i32,
                        _ => b.u(7) as i32,
                    };
                    match table.get(v.max(0) as usize) {
                        Some(&x) if v >= 0 && x > 0 => Ok(x as f32),
                        _ => Err(Bad::Damaged),
                    }
                };
                for n in 0..co.vq[ch] {
                    if abits[ch][n] > 0 {
                        scales[ch][n][0] = next(&mut b)?;
                        if tmode[ch][n] > 0 {
                            scales[ch][n][1] = next(&mut b)?;
                        }
                    }
                }
                for n in co.vq[ch]..co.subs[ch] {
                    scales[ch][n][0] = next(&mut b)?;
                }
            }
            let mut join_shuff = [0usize; 5];
            for ch in 0..nch {
                if co.joinx[ch] > 0 {
                    join_shuff[ch] = b.u(3) as usize;
                }
            }
            let mut join = [[0f32; 32]; 5];
            for ch in 0..nch {
                if co.joinx[ch] > 0 {
                    let src = co.joinx[ch] - 1;
                    for n in co.subs[ch]..co.subs[src] {
                        // the Huffman books give -64 to 64, biased by 64 into Table D.3; what the linear codes
                        // (JOIN SHUFF 5 and 6) mean here the standard leaves open: such frames are not decoded
                        let v = match join_shuff[ch] {
                            k @ 0..=4 => bk.scale[k].read(&mut b).ok_or(Bad::Damaged)? + 64,
                            _ => return Err(Bad::Damaged),
                        };
                        join[ch][n] = *JOINT_SCALE.get(v as usize).ok_or(Bad::Damaged)?;
                    }
                }
            }
            let range = if h.dynf { Some(b.u(8) as usize) } else { None };
            if h.cpf {
                b.u(16);
            }
            // audio data (Table 5-29): high-frequency VQ subbands need the D.10.2 code book
            for ch in 0..nch {
                if co.vq[ch] < co.subs[ch] {
                    return Err(Bad::Tables);
                }
            }
            if self.lff > 0 {
                let n = 2 * self.lff as usize * nssc;
                let mut q = [0i32; 16];
                for v in q.iter_mut().take(n) {
                    *v = b.s(8) as i32;
                }
                let idx = b.u(8) as usize;
                let s = *RMS7.get(idx).filter(|&&x| x > 0).ok_or(Bad::Damaged)? as f32 * 0.035;
                self.interpolate_lfe(&q[..n], s);
            }
            for ssf in 0..nssc {
                for ch in 0..nch {
                    let sel = &co.sel[ch];
                    let top = co.vq[ch].min(32);
                    for n in 0..top {
                        let a = abits[ch][n];
                        let mut q = [0i32; 8];
                        if a > 0 {
                            let k = read_samples(&mut b, a, if a <= 10 { sel[a - 1] } else { 0 }, &mut q, bk)?;
                            self.tools[6 + k] += 1;
                        }
                        let t = if tmode[ch][n] == 0 { nssc } else { tmode[ch][n] };
                        let sc = scales[ch][n][if ssf < t { 0 } else { 1 }];
                        let adj = if (1..=10).contains(&a) { co.adj[ch][a - 1] } else { 1.0 };
                        let g = step[a] as f32 * (1.0 / 4_194_304.0) * sc * adj;
                        let dst = &mut self.sb[ch][n][8 * ssf..8 * ssf + 8];
                        for (d, &v) in dst.iter_mut().zip(&q) {
                            *d = v as f32 * g;
                        }
                    }
                    for n in top..32 {
                        self.sb[ch][n][8 * ssf..8 * ssf + 8].fill(0.0);
                    }
                }
                if (ssf == nssc - 1 || h.aspf) && b.u(16) != 0xFFFF {
                    return Err(Bad::Damaged);
                }
            }
            if b.over() {
                return Err(Bad::Damaged);
            }
            // joint intensity (C.3.4), then sum/difference (C.3.5)
            let mut active = [0usize; 5];
            for ch in 0..nch {
                active[ch] = co.subs[ch];
                if co.joinx[ch] > 0 {
                    let src = co.joinx[ch] - 1;
                    for n in co.subs[ch]..co.subs[src] {
                        for m in 0..8 * nssc {
                            self.sb[ch][n][m] = join[ch][n] * self.sb[src][n][m];
                        }
                    }
                    active[ch] = active[ch].max(co.subs[src]);
                }
            }
            let front = match self.amode {
                2..=4 | 8 => Some((0, 1)),
                5 | 9 => Some((1, 2)),
                _ => None,
            };
            let surround = match self.amode {
                8 => Some((2, 3)),
                9 => Some((3, 4)),
                _ => None,
            };
            for (on, pair) in [(h.sumf || self.amode == 3, front), (h.sums, surround)] {
                if let (true, Some((l, r))) = (on, pair) {
                    let n = active[l].max(active[r]);
                    for k in 0..n {
                        for m in 0..8 * nssc {
                            let (x, y) = (self.sb[l][k][m], self.sb[r][k][m]);
                            self.sb[l][k][m] = x + y;
                            self.sb[r][k][m] = x - y;
                        }
                    }
                    active[l] = n;
                    active[r] = n;
                }
            }
            // synthesis, then the dynamic range coefficient
            let gain = range.map_or(1.0, |i| 10f32.powf(DRC_DB[i] * self.drc / 20.0));
            for ch in 0..nch {
                let base = self.pcm[ch].len();
                self.pcm[ch].resize(base + 256 * nssc, 0.0);
                let mut xin = [0f32; 32];
                for m in 0..8 * nssc {
                    for (n, x) in xin.iter_mut().enumerate() {
                        *x = if n < active[ch] { self.sb[ch][n][m] } else { 0.0 };
                    }
                    let o = &mut self.pcm[ch][base + 32 * m..base + 32 * m + 32];
                    self.qmf[ch].run(&xin, coef, o);
                    if gain != 1.0 {
                        for v in o.iter_mut() {
                            *v *= gain;
                        }
                    }
                }
            }
            blocks += 8 * nssc;
        }
        if blocks * 32 != total {
            return Err(Bad::Damaged);
        }
        // the PCM is in 24-bit units: scaled to +-1, with dialogue normalization. Clause C.3.6 leaves the synthesis
        // output's scale (rScale) unstated: QMF_GAIN makes a decoded file as loud as its source PCM (measured on
        // a 5.1 file: source / output = 2^7.499 without it) and as FFmpeg's decoder plays it.
        let g = (1.0 / 8_388_608.0) * if self.dialnorm { 10f32.powf(h.dng as f32 / 20.0) } else { 1.0 };
        for p in &mut self.pcm {
            for v in p.iter_mut() {
                *v *= g * QMF_GAIN;
            }
        }
        for v in self.lfe.iter_mut() {
            *v *= g;
        }
        if self.lff == 0 {
            self.lfe.resize(total, 0.0);
        }
        Ok(total)
    }

    /// The LFE's decimated samples of one subframe, interpolated 64 or 128 times (clause C.3.7).
    fn interpolate_lfe(&mut self, q: &[i32], scale: f32) {
        let (factor, coef): (usize, &[f32; 512]) = if self.lff == 1 { (128, &LFE_FIR128) } else { (64, &LFE_FIR64) };
        let taps = 512 / factor;
        for &v in q {
            self.lfe_hist.copy_within(0..7, 1);
            self.lfe_hist[0] = v as f32 * scale;
            for k in 0..factor {
                let mut acc = 0f32;
                for j in 0..taps {
                    acc += self.lfe_hist[j] * coef[k + j * factor];
                }
                self.lfe.push(acc);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fourteen_bit_words_unpack_to_the_sync_word() {
        // 0x7FFE8001 then FTYPE 1, SHORT 31: as 14-bit words 0x1FFF 0xE800 0x07F.
        let be = [0x1F, 0xFF, 0xE8, 0x00, 0x07, 0xF0];
        let mut c = Vec::new();
        canonical(&be, Form::Be14, &mut c);
        assert_eq!(&c[..5], &[0x7F, 0xFE, 0x80, 0x01, 0xFC]);
        let le = [0xFF, 0x1F, 0x00, 0xE8, 0xF0, 0x07];
        canonical(&le, Form::Le14, &mut c);
        assert_eq!(&c[..5], &[0x7F, 0xFE, 0x80, 0x01, 0xFC]);
    }

    #[test]
    fn huffman_books_decode_every_code() {
        let bk = books();
        for (book, codes) in [(&bk.q[9][3], &H_D129[..]), (&bk.scale[4], &H_SE129[..]), (&bk.q[0][0], &H_A3[..])] {
            for &(code, len, level) in codes {
                let v = (code as u64) << (64 - len as u32);
                let d = v.to_be_bytes();
                let mut b = Msb::new(&d);
                assert_eq!(book.read(&mut b), Some(level as i32));
                assert_eq!(b.pos(), len as usize);
            }
        }
    }

    #[test]
    fn block_codes_follow_clause_c32() {
        // the worked example: 64 in the 3-level book is (0, -1, 0, +1); the second code, 0, is four -1s
        let d = [64u8 << 1, 0, 0, 0, 0, 0, 0, 0];
        let mut b = Msb::new(&d);
        let mut q = [0i32; 8];
        read_samples(&mut b, 1, 1, &mut q, books()).unwrap();
        assert_eq!(q, [0, -1, 0, 1, -1, -1, -1, -1]);
    }
}
