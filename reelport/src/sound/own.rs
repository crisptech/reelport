//! One face for the decoders that take a frame at a time: AAC (`aacdec/`), MPEG audio (`mpadec/`) and ALAC (`alac.rs`).

use super::{aac, aacdec, alac, flac, mpadec, Out};

pub type Result<T> = std::result::Result<T, String>;

/// What to decode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    /// Raw AAC frames (raw_data_block) with their AudioSpecificConfig: the core (before SBR) rate and channels.
    Aac { config: Vec<u8>, rate: u32, channels: u32 },
    /// MPEG audio layer 3 frames, header included.
    Mp3 { rate: u32, channels: u32 },
    /// MPEG audio layer I or II frames (MPEG-1 or MPEG-2 rates), header included.
    Mpa { layer: u8, rate: u32, channels: u32 },
    /// ALAC packets with their magic cookie (`alac.rs`) and its fields: samples per packet, rate, channels, bits.
    Alac { cookie: Vec<u8>, frame: u32, rate: u32, channels: u32, bits: u32 },
}

enum Kind {
    Alac(Box<alac::Decoder>),
    Mpa(Box<mpadec::Decoder>),
    Aac(Box<aacdec::Decoder>),
}

/// A decoder set up for one input format, giving floats (ALAC: integers).
pub struct Decoder {
    kind: Kind,
    input: Input,
    pub rate: u32,
    pub channels: u32,
    pub mask: u32,
    /// SBR doubled the rate.
    doubled: bool,
    /// The output format changed (SBR or parametric stereo turned up): set until the owner clears it.
    pub changed: bool,
    /// Test-only: the first two output channels swapped (a control that must fail a comparison).
    pub swap_channels: bool,
    /// ALAC: packets decoded, and those that gave no samples (damage).
    pub packets: u64,
    pub empty: u64,
}

impl Decoder {
    pub fn new(input: Input) -> Result<Decoder> {
        let (kind, rate, channels, mask, doubled) = match &input {
            Input::Alac { cookie, rate, channels, .. } => (Kind::Alac(Box::new(alac::Decoder::new(alac::parse(cookie)?))), *rate, *channels, alac::wave_order(*channels).1, false),
            Input::Mp3 { rate, channels } | Input::Mpa { rate, channels, .. } => (Kind::Mpa(Box::new(mpadec::Decoder::new(*channels))), *rate, *channels, flac::default_mask(*channels), false),
            Input::Aac { config, rate, .. } => {
                let c = aac::parse_config(config)?;
                if let Some(why) = c.unsupported() {
                    return Err(why);
                }
                let d = aacdec::Decoder::new(aacdec::rate_index(c.rate), c.program, c.sbr, c.ps);
                let (channels, mask, twice) = (d.channels() as u32, d.mask(), d.twice());
                (Kind::Aac(Box::new(d)), rate * (1 + twice as u32), channels, mask, twice)
            }
        };
        Ok(Decoder { kind, input, rate, channels, mask, doubled, changed: false, swap_channels: false, packets: 0, empty: 0 })
    }

    /// Decodes one compressed frame, appending interleaved samples (floats, or for ALAC 32-bit left-justified integers);
    /// returns the frames per channel added.
    pub fn decode(&mut self, data: &[u8], out: &mut Out) -> Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        let (int, float) = (out.int.len(), out.float.len());
        let n = match &mut self.kind {
            Kind::Alac(d) => {
                let n = d.decode(data, &mut out.int).unwrap_or(0);
                self.packets += 1;
                self.empty += (n == 0) as u64;
                n
            }
            Kind::Mpa(d) => d.decode(data, &mut out.float).unwrap_or(0),
            Kind::Aac(d) => {
                let n = d.decode(data, &mut out.float);
                if d.channels() as u32 != self.channels || d.twice() != self.doubled {
                    (self.channels, self.mask, self.changed) = (d.channels() as u32, d.mask(), true);
                    if d.twice() != self.doubled {
                        (self.rate, self.doubled) = (2 * self.rate, true);
                    }
                }
                n
            }
        };
        if self.swap_channels && self.channels >= 2 {
            let ch = self.channels as usize;
            out.int[int..].chunks_exact_mut(ch).for_each(|f| f.swap(0, 1));
            out.float[float..].chunks_exact_mut(ch).for_each(|f| f.swap(0, 1));
        }
        Ok(n)
    }

    /// Whether this is ALAC, whose packets are counted.
    pub fn is_alac(&self) -> bool {
        matches!(self.kind, Kind::Alac(_))
    }

    /// Whether the next frames may still change the output's format (SBR or parametric stereo that nothing named).
    pub fn may_change(&self) -> bool {
        matches!(&self.kind, Kind::Aac(d) if d.may_change())
    }

    /// The output's format is taken as it is now: it stays from here on.
    pub fn settle(&mut self) {
        if let Kind::Aac(d) = &mut self.kind {
            d.settle();
            (self.channels, self.mask) = (d.channels() as u32, d.mask());
        }
        self.changed = false;
    }

    /// Whether frames build on more frames before them than the last (SBR's levels are steps from the frame before).
    pub fn reaches_back(&self) -> bool {
        self.doubled
    }

    /// The input's sampling rate (the AAC core's, before SBR).
    pub fn input_rate(&self) -> u32 {
        match &self.input {
            Input::Aac { rate, .. } | Input::Mp3 { rate, .. } | Input::Mpa { rate, .. } | Input::Alac { rate, .. } => *rate,
        }
    }

    /// Drops everything in the decoder (a seek).
    pub fn flush(&mut self) {
        match &mut self.kind {
            Kind::Alac(_) => {} // packets stand alone
            Kind::Mpa(d) => d.flush(),
            Kind::Aac(d) => d.flush(),
        }
    }
}
