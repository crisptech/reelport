//! What an AAC stream says about itself (`aacdec/` decodes it): the start of an
//! AudioSpecificConfig and the esds box of an MP4 sound sample entry.
//!
//! ISO/IEC 14496-3 and 14496-1 are not at hand. The AudioSpecificConfig fields read here are the ones
//! Microsoft's AAC decoder page names (audioObjectType 5 bits, samplingFrequencyIndex 4, channelConfiguration
//! 4, GASpecificConfig's frameLengthFlag, dependsOnCoreCoder and extensionFlag, extensionAudioObjectType 5 for
//! SBR or 29 for PS); the esds layout (ES_Descriptor 3, DecoderConfigDescriptor 4 with the object type,
//! DecoderSpecificInfo 5, sizes in 7-bit groups) was inferred from FFmpeg's MP4 files and checked against them.

use super::aacdec::{self, Element};
use super::mpa::AAC_RATES;
use super::Result;

/// MSB-first bit reader over a short slice (None past the end).
struct Bits<'a> {
    d: &'a [u8],
    p: usize,
}

impl Bits<'_> {
    fn get(&mut self, n: usize) -> Option<u32> {
        let mut v = 0u32;
        for _ in 0..n {
            let b = *self.d.get(self.p / 8)?;
            v = (v << 1) | ((b >> (7 - self.p % 8)) & 1) as u32;
            self.p += 1;
        }
        Some(v)
    }
    fn left(&self) -> usize {
        (self.d.len() * 8).saturating_sub(self.p)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// The core's object type (2: AAC-LC).
    pub object_type: u32,
    pub rate_index: u32,
    /// The core sampling rate (before SBR).
    pub rate: u32,
    pub channel_config: u32,
    pub channels: u32,
    /// SBR or PS signalled explicitly, and the rate after SBR.
    pub sbr: bool,
    pub ps: bool,
    pub sbr_rate: u32,
    /// 960-sample frames.
    pub short_frames: bool,
    /// What each frame holds, by the channel configuration or the program config element after it (empty: unknown).
    pub program: Vec<Element>,
}

fn rate_of(b: &mut Bits) -> Option<(u32, u32)> {
    let i = b.get(4)?;
    if i == 15 {
        let r = b.get(24)?;
        return Some((15, r));
    }
    Some((i, *AAC_RATES.get(i as usize)?))
}

fn object_type(b: &mut Bits) -> Option<u32> {
    let t = b.get(5)?;
    if t == 31 {
        return Some(32 + b.get(6)?);
    }
    Some(t)
}

/// Parses an AudioSpecificConfig as far as the decoder's input type needs.
pub fn parse_config(d: &[u8]) -> Result<Config> {
    let bad = || "damaged file: the AAC configuration (AudioSpecificConfig) does not parse".to_string();
    let mut b = Bits { d, p: 0 };
    let mut aot = object_type(&mut b).ok_or_else(bad)?;
    let (ri, rate) = rate_of(&mut b).ok_or_else(bad)?;
    let cc = b.get(4).ok_or_else(bad)?;
    let mut c = Config { object_type: aot, rate_index: ri, rate, channel_config: cc, channels: 0, sbr: false, ps: false, sbr_rate: rate, short_frames: false, program: aacdec::program(cc) };
    if aot == 5 || aot == 29 {
        // explicit, hierarchical: the extension first, then the core's object type
        c.sbr = true;
        c.ps = aot == 29;
        c.sbr_rate = rate_of(&mut b).ok_or_else(bad)?.1;
        aot = object_type(&mut b).ok_or_else(bad)?;
        c.object_type = aot;
    }
    if aot == 2 {
        c.short_frames = b.get(1).ok_or_else(bad)? == 1;
        if b.get(1).ok_or_else(bad)? == 1 {
            b.get(14).ok_or_else(bad)?;
        }
        b.get(1).ok_or_else(bad)?;
        if cc == 0 {
            c.program = aacdec::program_at(d, b.p as u32).unwrap_or_default();
        }
        // explicit, backward compatible: a sync extension after the core's config
        if cc != 0 && b.left() >= 16 {
            let mut probe = Bits { d, p: b.p };
            if probe.get(11) == Some(0x2b7) {
                let ext = object_type(&mut probe).ok_or_else(bad)?;
                if ext == 5 && probe.get(1) == Some(1) {
                    c.sbr = true;
                    c.sbr_rate = rate_of(&mut probe).ok_or_else(bad)?.1;
                    if probe.left() >= 12 && probe.get(11) == Some(0x548) && probe.get(1) == Some(1) {
                        c.ps = true;
                    }
                }
            }
        }
    }
    c.channels = c.program.iter().flat_map(|e| e.speakers).filter(|&s| s != 0).count() as u32;
    Ok(c)
}

/// The configuration of an ADTS stream whose header names no channels (`config`: what the header says): the first frame's
/// program config element after it.
pub fn with_program(mut config: Vec<u8>, frame: &[u8]) -> Vec<u8> {
    if config.len() == 2 && config[1] >> 3 & 15 == 0 && frame.first().is_some_and(|f| f >> 5 == 5) {
        // (the element's number follows its 3 bits)
        config.extend(frame.windows(2).take(40).map(|w| w[0] << 3 | w[1] >> 5));
    }
    config
}

impl Config {
    /// Whether reelport's own decoder takes the stream.
    pub fn own(&self) -> bool {
        self.object_type == 2 && !self.short_frames && !self.program.is_empty() && (1000..=96000).contains(&self.rate)
    }

    /// Why the stream cannot be played, or None.
    pub fn unsupported(&self) -> Option<String> {
        if self.own() { None } else { self.windows_refuses() }
    }

    /// Why Windows' decoder cannot take this stream (its documented limits), or None.
    pub fn windows_refuses(&self) -> Option<String> {
        if self.object_type != 2 {
            let name = match self.object_type {
                1 => "AAC Main",
                3 => "AAC SSR",
                4 => "AAC LTP",
                _ => "this AAC object type",
            };
            return Some(format!("{name} (object type {}) is not supported (AAC-LC, HE-AAC and HE-AAC v2 are)", self.object_type));
        }
        if self.channel_config == 0 {
            return Some("AAC with its channels in a program config element is not supported".into());
        }
        if self.channels == 0 {
            return Some(format!("AAC channel configuration {} is not supported (1 to 6 are)", self.channel_config));
        }
        // Windows' decoder is given only what its page lists (it does not survive every other value): the
        // standard core rates, and after SBR 8 to 48 kHz
        const OUT: [u32; 9] = [8000, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000];
        if (!AAC_RATES.contains(&self.rate) || (self.sbr && !OUT.contains(&self.sbr_rate))) && self.sbr_rate.max(self.rate) <= 48000 {
            return Some(format!("AAC at {} Hz is not supported", if self.sbr { self.sbr_rate } else { self.rate }));
        }
        if self.channels > 6 {
            return Some(format!("AAC with {} channels is not supported (Windows' decoder takes 1 to 6)", self.channels));
        }
        if self.short_frames {
            return Some("AAC with 960-sample frames is not supported".into());
        }
        if self.sbr_rate.max(self.rate) > 48000 {
            return Some(format!("AAC at {} Hz is not supported (Windows' decoder plays up to 48 kHz)", self.sbr_rate.max(self.rate)));
        }
        None
    }

    /// The configuration in the form Windows' decoder takes: object type 2 first, SBR and PS (when
    /// signalled) as the extension after it.
    pub fn for_decoder(&self, original: &[u8]) -> Vec<u8> {
        let hierarchical = original.first().is_some_and(|b| matches!(b >> 3, 5 | 29));
        if !hierarchical {
            return original.to_vec();
        }
        let mut bits: Vec<(u32, usize)> = vec![(2, 5), (self.rate_index, 4)];
        if self.rate_index == 15 {
            bits.push((self.rate, 24));
        }
        bits.extend([(self.channel_config, 4), (0, 3), (0x2b7, 11), (5, 5), (1, 1)]);
        let ext = AAC_RATES.iter().position(|&r| r == self.sbr_rate);
        match ext {
            Some(i) => bits.push((i as u32, 4)),
            None => bits.extend([(15, 4), (self.sbr_rate, 24)]),
        }
        if self.ps {
            bits.extend([(0x548, 11), (1, 1)]);
        }
        let mut out = Vec::new();
        let (mut acc, mut n) = (0u64, 0usize);
        for (v, w) in bits {
            acc = (acc << w) | v as u64 & ((1u64 << w) - 1);
            n += w;
            while n >= 8 {
                out.push((acc >> (n - 8)) as u8);
                n -= 8;
            }
        }
        if n > 0 {
            out.push((acc << (8 - n)) as u8);
        }
        out
    }
}

/// The object type indication and the DecoderSpecificInfo of an esds box (a full box of descriptors).
pub fn esds(d: &[u8]) -> Result<(u8, Vec<u8>)> {
    let bad = || "damaged file: the esds box does not parse".to_string();
    let mut p = 4usize;
    let desc = |p: &mut usize| -> Option<(u8, usize)> {
        let tag = *d.get(*p)?;
        *p += 1;
        let mut len = 0usize;
        for _ in 0..4 {
            let b = *d.get(*p)?;
            *p += 1;
            len = (len << 7) | (b & 0x7F) as usize;
            if b & 0x80 == 0 {
                break;
            }
        }
        Some((tag, len))
    };
    let (tag, _) = desc(&mut p).ok_or_else(bad)?;
    if tag != 3 {
        return Err(bad());
    }
    p += 2;
    let flags = *d.get(p).ok_or_else(bad)?;
    p += 1;
    if flags & 0x80 != 0 {
        p += 2;
    }
    if flags & 0x40 != 0 {
        p += 1 + *d.get(p).ok_or_else(bad)? as usize;
    }
    if flags & 0x20 != 0 {
        p += 2;
    }
    let (tag, _) = desc(&mut p).ok_or_else(bad)?;
    if tag != 4 {
        return Err(bad());
    }
    let oti = *d.get(p).ok_or_else(bad)?;
    p += 13;
    if p > d.len() {
        return Err(bad());
    }
    let info = match desc(&mut p) {
        Some((5, len)) => d.get(p..p + len).ok_or_else(bad)?.to_vec(),
        _ => Vec::new(),
    };
    Ok((oti, info))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configs_parse() {
        // LC 44.1 kHz stereo (FFmpeg's), LC 48 kHz 5.1 (Microsoft's example)
        let c = parse_config(&[0x12, 0x10]).unwrap();
        assert_eq!((c.object_type, c.rate, c.channels, c.sbr), (2, 44100, 2, false));
        assert_eq!(parse_config(&[0x11, 0xB0]).unwrap().channels, 6);
        // hierarchical HE-AAC: object type 5, 24 kHz core, 48 kHz after SBR, then 2
        let he = [0x2B, 0x11, 0x88, 0x00];
        let c = parse_config(&he).unwrap();
        assert_eq!((c.object_type, c.rate, c.sbr_rate, c.channels, c.sbr, c.ps), (2, 24000, 48000, 2, true, false));
        let back = c.for_decoder(&he);
        let again = parse_config(&back).unwrap();
        assert_eq!((back[0] >> 3, again.rate, again.sbr_rate, again.sbr, again.ps), (2, 24000, 48000, true, false));
        // AAC Main is refused with a reason; 7.1 and 64 kHz by Windows' decoder alone
        assert!(parse_config(&[0x0A, 0x10]).unwrap().unsupported().unwrap().contains("Main"));
        for (config, why) in [([0x13, 0x38], "8 channels"), ([0x11, 0x10], "64000")] {
            let c = parse_config(&config).unwrap();
            assert!(c.unsupported().is_none() && c.windows_refuses().unwrap().contains(why));
        }
        assert!(parse_config(&[0x12]).is_err());
        // configuration 14 is refused; FFmpeg's 7.1 (channel configuration 12) and explicit odd rates never reach Windows'
        // decoder (it crashed the process on configuration 12)
        assert!(parse_config(&[0x11, 0xF0]).unwrap().unsupported().unwrap().contains("configuration 14"));
        assert!(parse_config(&[0x11, 0xE0]).unwrap().windows_refuses().is_some());
        let odd = parse_config(&[0x17, 0x80, 0x00, 0x1F, 0x50]).unwrap();
        assert_eq!(odd.rate_index, 15);
        assert!(odd.windows_refuses().is_some());
    }

    #[test]
    fn esds_of_ffmpeg() {
        // FFmpeg's esds for AAC-LC 44.1 kHz stereo (its configuration has the backward-compatible extension
        // saying "no SBR"), and for MP3 (object type 0x6B, no DecoderSpecificInfo)
        let d = [0, 0, 0, 0, 3, 0x80, 0x80, 0x80, 0x25, 0, 1, 0, 4, 0x80, 0x80, 0x80, 0x17, 0x40, 0x15, 0, 0, 0, 0, 1, 0xF4, 0, 0, 1, 0xF3, 0x0A, 5, 0x80, 0x80, 0x80, 5, 0x12, 0x10, 0x56, 0xE5, 0, 6, 0x80, 0x80, 0x80, 1, 2];
        let (oti, asc) = esds(&d).unwrap();
        assert_eq!((oti, asc.clone()), (0x40, vec![0x12, 0x10, 0x56, 0xE5, 0]));
        let c = parse_config(&asc).unwrap();
        assert_eq!((c.rate, c.channels, c.sbr, c.ps), (44100, 2, false, false));
        let m = [0, 0, 0, 0, 3, 0x80, 0x80, 0x80, 0x1B, 0, 1, 0, 4, 0x80, 0x80, 0x80, 0x0D, 0x6B, 0x15, 0, 0, 0, 0, 1, 0xF6, 0x61, 0, 1, 0xF6, 0x61, 6, 0x80, 0x80, 0x80, 1, 2];
        assert_eq!(esds(&m).unwrap(), (0x6B, vec![]));
        assert!(esds(&d[..20]).is_err());
    }
}
