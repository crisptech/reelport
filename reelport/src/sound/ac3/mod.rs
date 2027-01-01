//! AC-3 and E-AC-3 (Enhanced AC-3), written from ETSI TS 102 366 V1.4.1 (clauses 4 to 6, Annexes D, E and F).
//!
//! What is decoded:
//! - AC-3 (bsid 0 to 8, Annex D's alternate bit stream information at bsid 6): every audio coding mode, the LFE
//!   channel, coupling with phase flags, rematrixing, block switching, dither, delta bit allocation, dynamic
//!   range (dynrng; on by default, a fraction or off on request), dialogue normalization (dialnorm; the output is
//!   brought to a -31 dB dialogue level, which only ever attenuates; can be turned off), and both CRCs: a frame
//!   whose CRC fails (or that does not parse) is concealed by repeating its substream's last good block, halved
//!   block by block (E.2.2), and counted.
//! - E-AC-3 (bsid 11 to 16): frames of 1, 2, 3 or 6 blocks, independent substream 0 and its dependent substreams
//!   (channel maps up to 7.1 and the other channel locations a WAVE mask has), spectral extension, enhanced
//!   coupling, the adaptive hybrid transform with its vector and gain-adaptive quantization, the frame exponent
//!   strategies. Other independent substreams (other programmes) are skipped, as E.2.8.3 allows. Transient
//!   pre-noise processing data is read and not applied (it only shortens pre-echo). Half sample rates (fscod 3,
//!   reserved in this version of the standard) are refused.
//! - Output: the stream's channels in WAVE order (surrounds as side speakers, rear surrounds as back speakers),
//!   or, for a mono or stereo device, the Lo/Ro downmix of clause 6.8 with the stream's centre and surround mix
//!   levels (Annex D/E Lo/Ro levels when present), LFE mixed in only where E.2.9 says (E-AC-3 lfemixlevcod), and
//!   the coefficients scaled down so no output can exceed full scale. A device with six speakers or fewer gets
//!   substream 0 alone, as E.2.8.2 says (it carries the 5.1 downmix of a larger programme).
//! - Byte-swapped (little-endian) streams, which Annex F allows in MP4, are swapped back.

pub mod frame;
mod imdct;
mod tables;

use frame::{Sub, NFCHANS};
pub use frame::{FAULT_CPL, FAULT_EXP};

pub const FL: u32 = 0x1;
pub const FR: u32 = 0x2;
pub const FC: u32 = 0x4;
pub const LFE: u32 = 0x8;
pub const BL: u32 = 0x10;
pub const BR: u32 = 0x20;
pub const BC: u32 = 0x100;
pub const SL: u32 = 0x200;
pub const SR: u32 = 0x400;

const RATES: [u32; 3] = [48000, 44100, 32000];

/// What the first octets of a syncframe say.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sync {
    pub eac3: bool,
    /// The syncframe's length in octets.
    pub size: usize,
    pub rate: u32,
    pub blocks: usize,
    /// E-AC-3 stream type (0 independent, 1 dependent, 2 converted from AC-3); 0 for AC-3.
    pub strmtyp: u8,
    pub substreamid: u8,
    pub acmod: u8,
    pub lfeon: bool,
    pub bsid: u8,
    /// AC-3 frame size code (0 for E-AC-3).
    pub frmsizecod: u8,
}

impl Sync {
    /// Whether this frame starts an access unit: independent substream 0 (every AC-3 frame).
    pub fn starts_unit(&self) -> bool {
        self.strmtyp != 1 && self.substreamid == 0
    }
}

/// Parses a syncframe header (big-endian: 0x0B77 first).
pub fn sync(d: &[u8]) -> Option<Sync> {
    if d.len() < 7 || d[0] != 0x0B || d[1] != 0x77 {
        return None;
    }
    let bsid = d[5] >> 3;
    if bsid <= 8 {
        let fscod = (d[4] >> 6) as usize;
        let frmsizecod = d[4] & 0x3F;
        if fscod == 3 || frmsizecod > 37 {
            return None;
        }
        let size = tables::FRAME_WORDS[frmsizecod as usize][fscod] as usize * 2;
        let acmod = d[6] >> 5;
        let mut skip = 0;
        if acmod & 1 != 0 && acmod != 1 {
            skip += 2;
        }
        if acmod & 4 != 0 {
            skip += 2;
        }
        if acmod == 2 {
            skip += 2;
        }
        let bits = u16::from_be_bytes([d[6], d[7.min(d.len() - 1)]]);
        let lfeon = (bits >> (12 - skip)) & 1 != 0;
        Some(Sync { eac3: false, size, rate: RATES[fscod], blocks: 6, strmtyp: 0, substreamid: 0, acmod, lfeon, bsid, frmsizecod })
    } else if (11..=16).contains(&bsid) {
        let strmtyp = d[2] >> 6;
        let fscod = (d[4] >> 6) as usize;
        if strmtyp == 3 || fscod == 3 {
            return None;
        }
        let frmsiz = (((d[2] & 7) as usize) << 8) | d[3] as usize;
        let size = (frmsiz + 1) * 2;
        if size < 8 {
            return None;
        }
        Some(Sync {
            eac3: true,
            size,
            rate: RATES[fscod],
            blocks: [1, 2, 3, 6][((d[4] >> 4) & 3) as usize],
            strmtyp,
            substreamid: (d[2] >> 3) & 7,
            acmod: (d[4] >> 1) & 7,
            lfeon: d[4] & 1 != 0,
            bsid,
            frmsizecod: 0,
        })
    } else {
        None
    }
}

/// CRC-16 with x^16 + x^15 + x^2 + 1 (clause 6.10.1), most significant bit first, from 0; eight octets at a
/// time.
pub fn crc16(d: &[u8]) -> u16 {
    // t[k][v]: the CRC of the octet v followed by k zero octets
    static TABLES: std::sync::OnceLock<[[u16; 256]; 8]> = std::sync::OnceLock::new();
    let t = TABLES.get_or_init(|| {
        let mut t = [[0u16; 256]; 8];
        for (i, v) in t[0].iter_mut().enumerate() {
            let mut c = (i as u16) << 8;
            for _ in 0..8 {
                c = if c & 0x8000 != 0 { (c << 1) ^ 0x8005 } else { c << 1 };
            }
            *v = c;
        }
        for k in 1..8 {
            for i in 0..256 {
                let c = t[k - 1][i];
                t[k][i] = (c << 8) ^ t[0][(c >> 8) as usize];
            }
        }
        t
    });
    let (eights, rest) = d.as_chunks::<8>();
    let c = eights.iter().fold(0u16, |c, p| {
        t[7][(p[0] ^ (c >> 8) as u8) as usize]
            ^ t[6][(p[1] ^ c as u8) as usize]
            ^ t[5][p[2] as usize]
            ^ t[4][p[3] as usize]
            ^ t[3][p[4] as usize]
            ^ t[2][p[5] as usize]
            ^ t[1][p[6] as usize]
            ^ t[0][p[7] as usize]
    });
    rest.iter().fold(c, |c, &b| (c << 8) ^ t[0][((c >> 8) as u8 ^ b) as usize])
}

/// Whether a syncframe's CRC words check (AC-3: crc1 over the first 5/8 and crc2 over the whole frame; E-AC-3:
/// the one CRC over the whole frame). The sync word is not covered.
pub fn crc_ok(f: &[u8], s: &Sync) -> bool {
    if f.len() < s.size || s.size < 4 {
        return false;
    }
    if !s.eac3 {
        let words = s.size / 2;
        let five8 = (words >> 1) + (words >> 3);
        if crc16(&f[2..2 * five8]) != 0 {
            return false;
        }
    }
    crc16(&f[2..s.size]) == 0
}

/// The speakers of an audio coding mode in coding order.
fn acmod_speakers(acmod: u8) -> &'static [u32] {
    match acmod {
        0 | 2 => &[FL, FR],
        1 => &[FC],
        3 => &[FL, FC, FR],
        4 => &[FL, FR, BC],
        5 => &[FL, FC, FR, BC],
        6 => &[FL, FR, SL, SR],
        _ => &[FL, FC, FR, SL, SR],
    }
}

/// Table E.1.4's locations as WAVE speakers (None: a location a WAVE mask cannot name).
const CHANMAP: [Option<&[u32]>; 16] = [
    Some(&[FL]),
    Some(&[FC]),
    Some(&[FR]),
    Some(&[SL]),
    Some(&[SR]),
    Some(&[0x40, 0x80]),
    Some(&[BL, BR]),
    Some(&[BC]),
    Some(&[0x800]),
    None,
    None,
    Some(&[0x1000, 0x4000]),
    Some(&[0x2000]),
    Some(&[0x8000, 0x20000]),
    None,
    Some(&[LFE]),
];

/// The speakers of a substream's coded channels, in coding order (None: not expressible).
fn speakers(acmod: u8, lfeon: bool, chanmap: Option<u16>) -> Option<Vec<u32>> {
    let n = NFCHANS[acmod as usize] + lfeon as usize;
    let v = match chanmap {
        Some(m) => {
            let mut v = Vec::new();
            for (i, loc) in CHANMAP.iter().enumerate() {
                if m & (0x8000 >> i) != 0 {
                    v.extend_from_slice((*loc)?);
                }
            }
            v
        }
        None => {
            let mut v = acmod_speakers(acmod).to_vec();
            if lfeon {
                v.push(LFE);
            }
            v
        }
    };
    (v.len() == n).then_some(v)
}

/// A dependent substream's chanmap, read from its bit stream information.
fn chanmap_of(f: &[u8], s: &Sync) -> Option<u16> {
    if s.strmtyp != 1 {
        return None;
    }
    let mut b = crate::sound::bits::Msb::new(f);
    b.u(40);
    b.u(5); // bsid
    b.u(5); // dialnorm
    if b.bit() {
        b.u(8);
    }
    if s.acmod == 0 {
        b.u(5);
        if b.bit() {
            b.u(8);
        }
    }
    b.bit().then(|| b.u(16) as u16)
}

/// One access unit split into syncframes: independent substream 0, then its dependent substreams.
fn units(d: &[u8]) -> Vec<(usize, Vec<(usize, Sync)>)> {
    let mut out: Vec<(usize, Vec<(usize, Sync)>)> = Vec::new();
    let mut at = 0;
    let mut in_main = false;
    while at + 7 <= d.len() {
        let Some(s) = sync(&d[at..]) else { break };
        if at + s.size > d.len() {
            break;
        }
        if s.starts_unit() {
            out.push((at, Vec::new()));
            in_main = true;
        } else if s.strmtyp == 1 && in_main {
            if let Some(u) = out.last_mut() {
                u.1.push((at, s));
            }
        } else {
            in_main = false;
        }
        at += s.size;
    }
    out
}

pub struct Decoder {
    main: Sub,
    deps: Vec<Sub>,
    use_deps: bool,
    pub rate: u32,
    /// The native output speakers (WAVE order) and the speakers of each substream's coded channels.
    native: Vec<u32>,
    dep_speakers: Vec<Vec<u32>>,
    main_speakers: Vec<u32>,
    /// The output (native, or a downmix to `out`).
    out: Vec<u32>,
    downmix: bool,
    pub dialnorm: bool,
    /// The share of dynrng applied (1 by default, 0 off).
    pub drc: f32,
    pub fault: u8,
    dither: bool,
    pub frames: u64,
    pub bad_frames: u64,
    pcm: Vec<Vec<f32>>,
    dep_pcm: Vec<Vec<Vec<f32>>>,
    main_dialnorm: f32,
    pub codec: &'static str,
}

impl Decoder {
    /// A decoder for the stream whose first access unit (or first syncframes) is `first`.
    pub fn new(first: &[u8]) -> Result<Decoder, String> {
        let mut first = first;
        let swapped;
        if first.len() >= 2 && first[0] == 0x77 && first[1] == 0x0B {
            swapped = swap16(first);
            first = &swapped;
        }
        let s = sync(first).ok_or_else(|| {
            let bsid = first.get(5).map(|b| b >> 3).unwrap_or(0);
            if first.len() >= 6 && first[..2] == [0x0B, 0x77] && !(0..=8).contains(&bsid) && !(11..=16).contains(&bsid) {
                format!("AC-3 bit stream version {bsid} is not supported (0 to 8 and E-AC-3's 11 to 16 are)")
            } else if first.len() >= 6 && first[..2] == [0x0B, 0x77] && (first[4] >> 6) == 3 {
                "E-AC-3 at half sample rates (24, 22.05, 16 kHz) is not supported".to_string()
            } else {
                "damaged file: no AC-3 or E-AC-3 sync frame where one should start".to_string()
            }
        })?;
        if !s.starts_unit() {
            return Err("damaged file: the E-AC-3 stream does not start with independent substream 0".into());
        }
        let us = units(first);
        let mut main_speakers = speakers(s.acmod, s.lfeon, None).unwrap_or_default();
        if s.acmod == 0 {
            main_speakers = if s.lfeon { vec![FL, FR, LFE] } else { vec![FL, FR] };
        }
        let mut dep_speakers = Vec::new();
        let mut ok = true;
        if let Some((_, deps)) = us.first() {
            for &(at, ds) in deps {
                match speakers(ds.acmod, ds.lfeon, chanmap_of(&first[at..], &ds)) {
                    Some(v) => dep_speakers.push(v),
                    None => ok = false,
                }
            }
        }
        if !ok {
            dep_speakers.clear();
        }
        let mut d = Decoder {
            main: Sub::new(),
            deps: (0..dep_speakers.len()).map(|_| Sub::new()).collect(),
            use_deps: !dep_speakers.is_empty(),
            rate: s.rate,
            native: Vec::new(),
            dep_speakers,
            main_speakers,
            out: Vec::new(),
            downmix: false,
            dialnorm: true,
            drc: 1.0,
            fault: 0,
            dither: true,
            frames: 0,
            bad_frames: 0,
            pcm: vec![Vec::new(); 6],
            dep_pcm: Vec::new(),
            main_dialnorm: 1.0,
            codec: if s.eac3 { "E-AC-3" } else { "AC-3" },
        };
        d.dep_pcm = d.dep_speakers.iter().map(|v| vec![Vec::new(); v.len()]).collect();
        d.native = d.native_speakers();
        d.out = d.native.clone();
        Ok(d)
    }

    fn native_speakers(&self) -> Vec<u32> {
        let mut mask = self.main_speakers.iter().fold(0, |a, &s| a | s);
        if self.use_deps {
            for v in &self.dep_speakers {
                mask |= v.iter().fold(0, |a, &s| a | s);
            }
        }
        (0..32).map(|b| 1u32 << b).filter(|b| mask & b != 0).collect()
    }

    pub fn out_mask(&self) -> u32 {
        self.out.iter().fold(0, |a, &s| a | s)
    }

    pub fn out_channels(&self) -> usize {
        self.out.len()
    }

    /// Fits the output to a sound device: a device with six speakers or fewer gets substream 0 alone (E.2.8.2);
    /// a mono or stereo device without all of the stream's speakers gets the downmix of clause 6.8.
    pub fn set_output(&mut self, mask: u32, channels: usize) {
        if channels <= 6 && self.use_deps {
            self.use_deps = false;
            self.native = self.native_speakers();
        }
        let native_mask = self.native.iter().fold(0, |a, &s| a | s);
        if native_mask & !mask != 0 && channels <= 2 && (mask == FC || mask == FL | FR) {
            self.downmix = true;
            self.out = if mask == FC { vec![FC] } else { vec![FL, FR] };
        } else {
            self.downmix = false;
            self.out = self.native.clone();
        }
    }

    /// Clears the transform overlap (after a seek; the caller decodes from a frame earlier and drops it).
    pub fn reset(&mut self) {
        let fault = self.fault;
        self.main = Sub::new();
        self.deps = (0..self.dep_speakers.len()).map(|_| Sub::new()).collect();
        self.set_fault(fault);
        self.set_dither(self.dither);
    }

    pub fn set_fault(&mut self, what: u8) {
        self.fault = what;
        self.main.fault = what;
        for d in &mut self.deps {
            d.fault = what;
        }
    }

    /// Tools: dither of zero-bit mantissas off (both decoders then give deterministic output).
    pub fn set_dither(&mut self, on: bool) {
        self.dither = on;
        self.main.dither_on = on;
        for d in &mut self.deps {
            d.dither_on = on;
        }
    }

    /// Tools: decodes a packet's first unit and says where independent substream 0's dither flags are.
    pub fn dither_marks(&mut self, packet: &[u8]) -> Result<frame::Marks, String> {
        self.main.marks = Some(frame::Marks::default());
        let mut tmp = Vec::new();
        self.decode_unit(packet, 0, &[], &mut tmp);
        Ok(self.main.marks.take().unwrap_or_default())
    }

    /// Decodes a packet (one or more access units) and appends interleaved samples in the output layout to
    /// `out`; the number of samples per channel. Damaged frames are concealed (`bad_frames` counts them).
    pub fn decode(&mut self, packet: &[u8], out: &mut Vec<f32>) -> Result<usize, String> {
        let swapped;
        let data: &[u8] = if packet.len() >= 2 && packet[0] == 0x77 && packet[1] == 0x0B {
            swapped = swap16(packet);
            &swapped
        } else {
            packet
        };
        let us = units(data);
        if us.is_empty() {
            return Err("damaged packet: no AC-3 or E-AC-3 sync frame in it".into());
        }
        let mut total = 0;
        for (at, deps) in us {
            total += self.decode_unit(data, at, &deps, out);
        }
        Ok(total)
    }

    fn decode_unit(&mut self, data: &[u8], at: usize, deps: &[(usize, Sync)], out: &mut Vec<f32>) -> usize {
        let s = sync(&data[at..]).unwrap();
        let f = &data[at..at + s.size];
        self.frames += 1;
        self.main.drc = self.drc;
        // dependent substreams first: the last one's dynrng applies to the whole programme (E.2.8.5)
        let use_deps = self.use_deps && deps.len() == self.deps.len();
        let mut dep_ok = vec![false; self.deps.len()];
        let mut drc_override: Option<[[f32; 2]; 6]> = None;
        if use_deps {
            for k in (0..deps.len()).rev() {
                let (dat, ds) = deps[k];
                let df = &data[dat..dat + ds.size];
                let sub = &mut self.deps[k];
                sub.drc = self.drc;
                let good = ds.blocks == s.blocks && crc_ok(df, &ds) && sub.decode(df, ds.eac3, &mut self.dep_pcm[k], drc_override.as_ref()).is_ok();
                if !good {
                    self.bad_frames += 1;
                    sub.shape(ds.acmod, ds.lfeon, s.blocks);
                    sub.conceal(&mut self.dep_pcm[k]);
                } else if k == deps.len() - 1 && sub.bsi.compre {
                    drc_override = Some(sub.dyn_used);
                }
                dep_ok[k] = good;
            }
        }
        let good = crc_ok(f, &s) && self.main.decode(f, s.eac3, &mut self.pcm, drc_override.as_ref()).is_ok();
        if !good {
            self.bad_frames += 1;
            self.main.shape(s.acmod, s.lfeon, s.blocks);
            self.main.conceal(&mut self.pcm);
        }
        let n = s.blocks * 256;
        // where each native channel's samples are (None: nothing sends it, silence)
        let nat = &self.native;
        static SILENCE: [f32; 6 * 256] = [0.0; 6 * 256];
        let mut from: Vec<&[f32]> = vec![&SILENCE[..n]; nat.len()];
        let main_spk: Vec<u32> = if s.acmod == 0 { [FL, FR].iter().copied().chain(s.lfeon.then_some(LFE)).collect() } else { speakers(s.acmod, s.lfeon, None).unwrap_or_default() };
        for (c, spk) in main_spk.iter().enumerate() {
            if let (Some(o), Some(p)) = (nat.iter().position(|x| x == spk), self.pcm.get(c)) {
                if p.len() >= n {
                    from[o] = &p[..n];
                }
            }
        }
        if use_deps {
            for (k, spks) in self.dep_speakers.iter().enumerate() {
                for (c, spk) in spks.iter().enumerate() {
                    if let (Some(o), Some(p)) = (nat.iter().position(|x| x == spk), self.dep_pcm[k].get(c)) {
                        if p.len() >= n {
                            from[o] = &p[..n];
                        }
                    }
                }
            }
        }
        let dn = self.main.bsi.dialnorm;
        let gain = if self.dialnorm && good { 10f32.powf((if dn == 0 { 31.0 } else { dn as f32 } - 31.0) / 20.0) } else if self.dialnorm { self.main_dialnorm } else { 1.0 };
        if good {
            self.main_dialnorm = gain;
        }
        if self.downmix {
            let m = self.matrix();
            let oc = self.out.len();
            let base = out.len();
            out.resize(base + n * oc, 0.0);
            for (i, row) in m.iter().enumerate() {
                for (j, &c) in row.iter().enumerate() {
                    if c == 0.0 {
                        continue;
                    }
                    let g = c * gain;
                    // silence too is added: it can turn a -0 into +0
                    out[base..].chunks_exact_mut(oc).zip(from[j]).for_each(|(o, &v)| o[i] += v * g);
                }
            }
        } else {
            match from.len() {
                1 => interleave::<1>(&from, gain, out),
                2 => interleave::<2>(&from, gain, out),
                6 => interleave::<6>(&from, gain, out),
                8 => interleave::<8>(&from, gain, out),
                oc => {
                    let base = out.len();
                    out.resize(base + n * oc, 0.0);
                    for (j, p) in from.iter().enumerate() {
                        out[base..].chunks_exact_mut(oc).zip(*p).for_each(|(o, &v)| o[j] = v * gain);
                    }
                }
            }
        }
        n
    }

    /// The downmix of clause 6.8 (Lo/Ro, or mono) from the native speakers to the output, scaled so no output
    /// sums to more than 1; LFE only as E.2.9 says (E-AC-3 with lfemixlevcod).
    fn matrix(&self) -> Vec<Vec<f32>> {
        let bsi = &self.main.bsi;
        let h = std::f32::consts::FRAC_1_SQRT_2;
        let nfront = match bsi.acmod {
            1 => 1,
            3 | 5 | 7 => 3,
            _ => 2,
        };
        let lfe = bsi.lfemixlevcod.map(|c| 10f32.powf((10.0 - c as f32 - 4.5) / 20.0));
        let stereo = self.out.len() == 2;
        let mut m = vec![vec![0f32; self.native.len()]; self.out.len()];
        for (j, &spk) in self.native.iter().enumerate() {
            // (to left, to right) for stereo; to centre for mono
            let (l, r, c) = match spk {
                FL => (1.0, 0.0, if bsi.acmod == 0 { 0.5 } else { h }),
                FR => (0.0, 1.0, if bsi.acmod == 0 { 0.5 } else { h }),
                FC if nfront == 1 => (h, h, 1.0),
                FC => (bsi.clev, bsi.clev, bsi.clev * h),
                BC => (h * bsi.slev, h * bsi.slev, bsi.slev * h),
                SL | BL => (bsi.slev, 0.0, bsi.slev * h),
                SR | BR => (0.0, bsi.slev, bsi.slev * h),
                LFE => match lfe {
                    Some(g) => (g, g, g),
                    None => (0.0, 0.0, 0.0),
                },
                _ => (0.0, 0.0, 0.0),
            };
            if stereo {
                m[0][j] = l;
                m[1][j] = r;
            } else {
                m[0][j] = c;
            }
        }
        let peak = m.iter().map(|row| row.iter().map(|v| v.abs()).sum::<f32>()).fold(0.0, f32::max);
        if peak > 1.0 {
            m.iter_mut().for_each(|row| row.iter_mut().for_each(|v| *v /= peak));
        }
        m
    }
}

/// Appends the channels' samples (all of one length), each times `gain`, one of each in turn.
fn interleave<const N: usize>(from: &[&[f32]], gain: f32, out: &mut Vec<f32>) {
    let n = from[0].len();
    let from: [&[f32]; N] = std::array::from_fn(|j| &from[j][..n]);
    let base = out.len();
    out.resize(base + n * N, 0.0);
    for (t, o) in out[base..].as_chunks_mut::<N>().0.iter_mut().enumerate() {
        *o = std::array::from_fn(|j| from[j][t] * gain);
    }
}

/// A byte-swapped (little-endian, 0x770B) stream put back in order.
fn swap16(d: &[u8]) -> Vec<u8> {
    let mut v = d.to_vec();
    for p in v.as_chunks_mut::<2>().0 {
        p.swap(0, 1);
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    /// FNV-1a over the samples' octets.
    fn digest(x: &[f32]) -> u64 {
        x.iter().flat_map(|v| v.to_le_bytes()).fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
    }

    /// The decoder's output on the fixtures is pinned to the bit (on each output layout), so that work on its
    /// speed can't change what is heard unnoticed.
    #[test]
    fn the_fixtures_decode_to_the_same_bits() {
        let ac3: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/s64.ac3"));
        let eac3: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/s64.eac3"));
        let dep: &[u8] = include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures/s64-dep.eac3"));
        let stereo = Some((FL | FR, 2));
        let mono = Some((FC, 1));
        for (name, data, output, len, want) in [
            ("s64.ac3", ac3, None, 24576, 0xbc0160bb7d32aa75),
            ("s64.ac3 mono", ac3, mono, 12288, 0x7a17f35ceffb0943),
            ("s64.eac3", eac3, None, 73728, 0x91880223b03b515f),
            ("s64.eac3 stereo", eac3, stereo, 24576, 0x5e2ce6f4f647c550),
            ("s64.eac3 mono", eac3, mono, 12288, 0x2f40e6ebbf143251),
            ("s64-dep.eac3", dep, None, 98304, 0x218788fb15889d48u64),
        ] {
            let mut d = Decoder::new(data).unwrap();
            if let Some((mask, channels)) = output {
                d.set_output(mask, channels);
            }
            let mut out = Vec::new();
            d.decode(data, &mut out).unwrap();
            assert_eq!((out.len(), digest(&out), d.bad_frames), (len, want, 0), "{name}");
        }
    }

    /// The CRC taken eight octets at a time is the CRC taken bit by bit, at every length and start.
    #[test]
    fn the_crc_is_the_bit_by_bit_one() {
        let data: Vec<u8> = (0..600u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
        for from in 0..9 {
            for to in from..data.len() {
                let mut c = 0u16;
                for &b in &data[from..to] {
                    c ^= (b as u16) << 8;
                    for _ in 0..8 {
                        c = if c & 0x8000 != 0 { (c << 1) ^ 0x8005 } else { c << 1 };
                    }
                }
                assert_eq!(crc16(&data[from..to]), c, "{from}..{to}");
            }
        }
    }
}
