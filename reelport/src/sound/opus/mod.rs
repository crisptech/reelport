//! Opus (RFC 6716 with the RFC 8251 updates), decoded by reelport itself: the TOC and the four packet codes
//! (section 3) with self-delimited framing for multistream packets (appendix B), SILK, CELT and hybrid frames,
//! the normative mode transitions with redundant CELT frames (4.5), loss concealment (4.4), and the
//! multistream decoder of RFC 7845's channel mapping families 0 and 1 (up to 8 channels, Vorbis channel
//! order, given out in WAVE order). Always 48 kHz.
//!
//! Written from the RFC's text and the logic of the reference code it prints (appendix A, which the RFC makes
//! normative); the numeric tables are generated from it by tools/opus_tables.py.

// indices here name the RFC's bands, subframes, taps and channels; iterators would hide them
#![allow(clippy::needless_range_loop)]

pub mod celt;
pub mod range;
pub mod silk;
mod tables;

use celt::Celt;
use range::Dec as Ec;
use silk::{Loss, Silk};

/// Samples per channel per second (always: Opus decodes at 48 kHz here).
pub const RATE: u32 = 48000;
/// The longest packet: 120 ms.
pub const MAX_FRAME: usize = 5760;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    Silk,
    Hybrid,
    Celt,
}

/// Audio bandwidth (3.1): narrow, medium, wide, super-wide, full.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Bandwidth {
    Nb,
    Mb,
    Wb,
    Swb,
    Fb,
}

/// The TOC octet's fields (3.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Toc {
    pub mode: Mode,
    pub bandwidth: Bandwidth,
    /// Samples per frame at 48 kHz.
    pub frame_size: usize,
    pub stereo: bool,
    pub code: u8,
}

pub fn toc(b: u8) -> Toc {
    let config = b >> 3;
    let (mode, bandwidth, frame_size) = if b & 0x80 != 0 {
        let bw = match (b >> 5) & 3 {
            0 => Bandwidth::Nb,
            1 => Bandwidth::Wb,
            2 => Bandwidth::Swb,
            _ => Bandwidth::Fb,
        };
        (Mode::Celt, bw, (48000usize << ((b >> 3) & 3)) / 400)
    } else if b & 0x60 == 0x60 {
        (Mode::Hybrid, if b & 0x10 != 0 { Bandwidth::Fb } else { Bandwidth::Swb }, if b & 0x08 != 0 { 960 } else { 480 })
    } else {
        let bw = match (b >> 5) & 3 {
            0 => Bandwidth::Nb,
            1 => Bandwidth::Mb,
            _ => Bandwidth::Wb,
        };
        let s = (b >> 3) & 3;
        (Mode::Silk, bw, if s == 3 { 2880 } else { (48000usize << s) / 100 })
    };
    let _ = config;
    Toc { mode, bandwidth, frame_size, stereo: b & 4 != 0, code: b & 3 }
}

fn parse_size(d: &[u8]) -> Option<(usize, usize)> {
    match d {
        [] => None,
        [a, ..] if *a < 252 => Some((*a as usize, 1)),
        [_] => None,
        [a, b, ..] => Some((4 * *b as usize + *a as usize, 2)),
    }
}

/// A packet split into its frames (3.2), and the octets it used (for self-delimited packets).
pub struct Frames<'a> {
    pub toc: Toc,
    pub frames: Vec<&'a [u8]>,
    pub used: usize,
}

/// Parses a packet; `self_delimited` for all but the last stream of a multistream packet (appendix B).
pub fn parse(data: &[u8], self_delimited: bool) -> Result<Frames<'_>, &'static str> {
    const BAD: &str = "damaged Opus packet";
    let first = *data.first().ok_or(BAD)?;
    let t = toc(first);
    let mut p = 1usize;
    let mut len = data.len() as isize - 1;
    let mut sizes = [0usize; 48];
    let count;
    let mut cbr = false;
    let mut last_size = len;
    match t.code {
        0 => count = 1,
        1 => {
            count = 2;
            cbr = true;
            if !self_delimited {
                if len & 1 != 0 {
                    return Err(BAD);
                }
                last_size = len / 2;
                sizes[0] = last_size as usize;
            }
        }
        2 => {
            count = 2;
            let (s, n) = parse_size(&data[p..]).ok_or(BAD)?;
            len -= n as isize;
            if s as isize > len {
                return Err(BAD);
            }
            sizes[0] = s;
            p += n;
            last_size = len - s as isize;
        }
        _ => {
            if len < 1 {
                return Err(BAD);
            }
            let ch = data[p];
            p += 1;
            count = (ch & 0x3F) as usize;
            if count == 0 || t.frame_size * count > MAX_FRAME {
                return Err(BAD);
            }
            len -= 1;
            if ch & 0x40 != 0 {
                // padding (RFC 8251 section 4: counted down from len, so it cannot overflow)
                loop {
                    if len <= 0 {
                        return Err(BAD);
                    }
                    let v = data[p];
                    p += 1;
                    len -= 1;
                    len -= if v == 255 { 254 } else { v as isize };
                    if v != 255 {
                        break;
                    }
                }
            }
            if len < 0 {
                return Err(BAD);
            }
            cbr = ch & 0x80 == 0;
            if !cbr {
                last_size = len;
                for s in sizes.iter_mut().take(count - 1) {
                    let (v, n) = parse_size(&data[p..]).ok_or(BAD)?;
                    len -= n as isize;
                    if v as isize > len {
                        return Err(BAD);
                    }
                    *s = v;
                    p += n;
                    last_size -= (n + v) as isize;
                }
                if last_size < 0 {
                    return Err(BAD);
                }
            } else if !self_delimited {
                last_size = len / count as isize;
                if last_size * count as isize != len {
                    return Err(BAD);
                }
                for s in sizes.iter_mut().take(count - 1) {
                    *s = last_size as usize;
                }
            }
        }
    }
    if self_delimited {
        let (v, n) = parse_size(data.get(p..).unwrap_or(&[])).ok_or(BAD)?;
        len -= n as isize;
        if v as isize > len {
            return Err(BAD);
        }
        p += n;
        if cbr {
            if (v * count) as isize > len {
                return Err(BAD);
            }
            for s in sizes.iter_mut().take(count) {
                *s = v;
            }
        } else if v as isize > last_size {
            return Err(BAD);
        }
        sizes[count - 1] = v;
    } else {
        if last_size > 1275 {
            return Err(BAD);
        }
        sizes[count - 1] = last_size as usize;
    }
    let mut frames = Vec::with_capacity(count);
    for &s in &sizes[..count] {
        let f = data.get(p..p + s).ok_or(BAD)?;
        frames.push(f);
        p += s;
    }
    Ok(Frames { toc: t, frames, used: p })
}

/// One Opus stream (1 or 2 channels): the SILK and CELT decoders and the state that joins them.
pub struct Stream {
    pub channels: usize,
    silk: Silk,
    celt: Celt,
    stream_channels: usize,
    bandwidth: Bandwidth,
    mode: Mode,
    prev_mode: Option<Mode>,
    frame_size: usize,
    prev_redundancy: bool,
    silk_internal_ch: usize,
    silk_internal_khz: usize,
    pub final_range: u32,
    silk_pcm: Vec<i16>,
}

const F20: usize = 960;
const F5: usize = 240;
const F2_5: usize = 120;

fn smooth_fade(in1: &[f32], in2: &[f32], out: &mut [f32], overlap: usize, channels: usize) {
    let w = &tables::WINDOW;
    for c in 0..channels {
        for i in 0..overlap {
            let g = w[i] * w[i];
            let k = i * channels + c;
            out[k] = g * in2[k] + (1.0 - g) * in1[k];
        }
    }
}

impl Stream {
    pub fn new(channels: usize) -> Stream {
        Stream {
            channels,
            silk: Silk::new(),
            celt: Celt::new(channels),
            stream_channels: channels,
            bandwidth: Bandwidth::Fb,
            mode: Mode::Celt,
            prev_mode: None,
            frame_size: 120,
            prev_redundancy: false,
            silk_internal_ch: channels,
            silk_internal_khz: 16,
            final_range: 0,
            silk_pcm: Vec::with_capacity(2 * F20),
        }
    }

    /// OPUS_RESET_STATE.
    pub fn reset(&mut self) {
        let (sb, cb, ni) = (self.silk.broken, self.celt.broken, self.celt.no_phase_inversion);
        *self = Stream::new(self.channels);
        self.silk.broken = sb;
        self.celt.broken = cb;
        self.celt.no_phase_inversion = ni;
    }

    /// The samples per channel of one frame of the last packet (what a lost packet conceals).
    pub fn last_frame_size(&self) -> usize {
        self.frame_size
    }

    /// Test-only: one SILK step (1) or one CELT step (2) deliberately wrong.
    pub fn set_broken(&mut self, what: u8) {
        self.silk.broken = what == 1;
        self.celt.broken = if what == 2 { 1 } else { 0 };
    }

    /// One Opus frame (`data` None or empty for a lost one) into `pcm` (frame_size x channels).
    fn decode_frame(&mut self, data: Option<&[u8]>, pcm: &mut [f32], mut frame_size: usize) -> Result<usize, ()> {
        let ch = self.channels;
        if frame_size < F2_5 {
            return Err(());
        }
        let data = match data {
            Some(d) if d.len() > 1 => Some(d),
            _ => {
                frame_size = frame_size.min(self.frame_size);
                None
            }
        };
        let empty: &[u8] = &[];
        let mut ec = Ec::new(data.unwrap_or(empty));
        let mut len = data.map_or(0, |d| d.len());
        let audiosize;
        let mode;
        if data.is_some() {
            audiosize = self.frame_size;
            mode = self.mode;
        } else {
            audiosize = frame_size;
            match self.prev_mode {
                None => {
                    pcm[..audiosize * ch].fill(0.0);
                    return Ok(audiosize);
                }
                Some(m) => mode = m,
            }
        }
        if data.is_none() && frame_size > F20 && mode != Mode::Silk {
            let mut done = 0;
            while done < frame_size {
                let n = self.decode_frame(None, &mut pcm[done * ch..], F20)?;
                if n != F20 {
                    return Err(());
                }
                done += F20;
            }
            return Ok(frame_size);
        }
        let mut pcm_transition = [0f32; 2 * F5];
        let pcm_transition = &mut pcm_transition[..F5 * ch];
        let mut transition = false;
        if let (Some(_), Some(prev)) = (data, self.prev_mode) {
            if (mode == Mode::Celt && prev != Mode::Celt && !self.prev_redundancy) || (mode != Mode::Celt && prev == Mode::Celt) {
                transition = true;
                if mode == Mode::Celt {
                    self.decode_frame(None, pcm_transition, F5.min(audiosize))?;
                }
            }
        }
        if audiosize > frame_size {
            return Err(());
        }
        frame_size = audiosize;
        // SILK
        self.silk_pcm.clear();
        if mode != Mode::Celt {
            if self.prev_mode == Some(Mode::Celt) {
                self.silk.reset();
            }
            let payload_ms = 10.max(1000 * audiosize / 48000);
            if data.is_some() {
                self.silk_internal_ch = self.stream_channels;
                self.silk_internal_khz = if mode == Mode::Silk {
                    match self.bandwidth {
                        Bandwidth::Nb => 8,
                        Bandwidth::Mb => 12,
                        _ => 16,
                    }
                } else {
                    16
                };
            }
            let loss = if data.is_none() { Loss::Lost } else { Loss::Normal };
            let mut decoded = 0;
            let mut first = true;
            while decoded < frame_size {
                let mut tmp = std::mem::take(&mut self.silk_pcm);
                let r = self.silk.decode(&mut ec, ch, self.silk_internal_ch, self.silk_internal_khz, payload_ms, loss, first, &mut tmp);
                self.silk_pcm = tmp;
                first = false;
                match r {
                    Ok(n) if n > 0 => decoded += n,
                    _ if loss == Loss::Lost => {
                        let need = (frame_size - decoded) * ch;
                        self.silk_pcm.resize(self.silk_pcm.len() + need, 0);
                        decoded = frame_size;
                    }
                    _ => return Err(()),
                }
            }
        }
        let mut start_band = 0;
        let mut redundancy = false;
        let mut redundancy_bytes = 0usize;
        let mut celt_to_silk = false;
        if mode != Mode::Celt && data.is_some() && ec.tell() + 17 + 20 * (self.mode == Mode::Hybrid) as i32 <= 8 * len as i32 {
            redundancy = if mode == Mode::Hybrid { ec.bit_logp(12) } else { true };
            if redundancy {
                celt_to_silk = ec.bit_logp(1);
                redundancy_bytes = if mode == Mode::Hybrid { ec.uint(256) as usize + 2 } else { len.saturating_sub(((ec.tell() + 7) >> 3) as usize) };
                if redundancy_bytes > len {
                    redundancy_bytes = len;
                }
                len -= redundancy_bytes;
                if (len as i32) * 8 < ec.tell() {
                    len = 0;
                    redundancy_bytes = 0;
                    redundancy = false;
                }
                ec.storage -= redundancy_bytes as u32;
            }
        }
        if mode != Mode::Celt {
            start_band = 17;
        }
        self.celt.end = match self.bandwidth {
            Bandwidth::Nb => 13,
            Bandwidth::Mb | Bandwidth::Wb => 17,
            Bandwidth::Swb => 19,
            Bandwidth::Fb => 21,
        };
        self.celt.stream_channels = self.stream_channels;
        if redundancy {
            transition = false;
        }
        if transition && mode != Mode::Celt {
            self.decode_frame(None, pcm_transition, F5.min(audiosize))?;
        }
        let mut redundant_audio = [0f32; 2 * F5];
        let redundant_audio = &mut redundant_audio[..F5 * ch];
        let mut redundant_rng = 0u32;
        let red_data: &[u8] = match data {
            Some(d) if redundancy => &d[len..len + redundancy_bytes],
            _ => &[],
        };
        if redundancy && celt_to_silk {
            self.celt.start = 0;
            let mut rec = Ec::new(red_data);
            let _ = self.celt.decode(Some(&mut rec), redundancy_bytes, redundant_audio, F5);
            redundant_rng = self.celt.final_range();
        }
        self.celt.start = start_band;
        let mut celt_err = false;
        if mode != Mode::Silk {
            let celt_frame = F20.min(frame_size);
            if Some(mode) != self.prev_mode && self.prev_mode.is_some() && !self.prev_redundancy {
                self.celt.reset();
            }
            let r = if data.is_some() { self.celt.decode(Some(&mut ec), len, pcm, celt_frame) } else { self.celt.decode(None, len, pcm, celt_frame) };
            celt_err = r.is_err();
        } else {
            pcm[..frame_size * ch].fill(0.0);
            if self.prev_mode == Some(Mode::Hybrid) && !(redundancy && celt_to_silk && self.prev_redundancy) {
                self.celt.start = 0;
                let silence = [0xFFu8, 0xFF];
                let mut sec = Ec::new(&silence);
                let _ = self.celt.decode(Some(&mut sec), 2, pcm, F2_5);
            }
        }
        if mode != Mode::Celt {
            for (o, &s) in pcm[..frame_size * ch].iter_mut().zip(self.silk_pcm.iter()) {
                *o += (1.0 / 32768.0) * s as f32;
            }
        }
        if redundancy && !celt_to_silk {
            self.celt.reset();
            self.celt.start = 0;
            let mut rec = Ec::new(red_data);
            let _ = self.celt.decode(Some(&mut rec), redundancy_bytes, redundant_audio, F5);
            redundant_rng = self.celt.final_range();
            let at = ch * (frame_size - F2_5);
            let tail: Vec<f32> = pcm[at..at + ch * F2_5].to_vec();
            smooth_fade(&tail, &redundant_audio[ch * F2_5..], &mut pcm[at..], F2_5, ch);
        }
        if redundancy && celt_to_silk {
            pcm[..ch * F2_5].copy_from_slice(&redundant_audio[..ch * F2_5]);
            let cur: Vec<f32> = pcm[ch * F2_5..ch * F5].to_vec();
            smooth_fade(&redundant_audio[ch * F2_5..], &cur, &mut pcm[ch * F2_5..], F2_5, ch);
        }
        if transition {
            if audiosize >= F5 {
                pcm[..ch * F2_5].copy_from_slice(&pcm_transition[..ch * F2_5]);
                let cur: Vec<f32> = pcm[ch * F2_5..ch * F5].to_vec();
                smooth_fade(&pcm_transition[ch * F2_5..], &cur, &mut pcm[ch * F2_5..], F2_5, ch);
            } else {
                let cur: Vec<f32> = pcm[..ch * F2_5].to_vec();
                smooth_fade(pcm_transition, &cur, pcm, F2_5, ch);
            }
        }
        self.final_range = if len <= 1 { 0 } else { ec.rng ^ redundant_rng };
        self.prev_mode = Some(mode);
        self.prev_redundancy = redundancy && !celt_to_silk;
        if celt_err {
            return Err(());
        }
        Ok(audiosize)
    }

    /// One packet (or, with `data` None, `lost` samples of concealment) appended to `pcm`; returns the
    /// samples per channel and the octets used.
    pub fn decode(&mut self, data: Option<&[u8]>, self_delimited: bool, lost: usize, pcm: &mut Vec<f32>) -> Result<(usize, usize), &'static str> {
        let ch = self.channels;
        let base = pcm.len();
        let Some(data) = data.filter(|d| !d.is_empty()) else {
            // concealment frame by frame (each at most the last frame's size) until `lost` samples are made
            pcm.resize(base + lost * ch, 0.0);
            let mut done = 0;
            while done < lost {
                let n = self.decode_frame(None, &mut pcm[base + done * ch..], lost - done).map_err(|_| "Opus concealment failed")?;
                if n == 0 {
                    break;
                }
                done += n;
            }
            pcm.truncate(base + done * ch);
            return Ok((done, 0));
        };
        let f = parse(data, self_delimited)?;
        self.mode = f.toc.mode;
        self.bandwidth = f.toc.bandwidth;
        self.frame_size = f.toc.frame_size;
        self.stream_channels = if f.toc.stereo { 2 } else { 1 };
        let total = f.frames.len() * self.frame_size;
        pcm.resize(base + total * ch, 0.0);
        let mut at = base;
        for fr in &f.frames {
            match self.decode_frame(Some(fr), &mut pcm[at..], self.frame_size) {
                Ok(n) => at += n * ch,
                Err(()) => {
                    // a damaged frame: silence in its place, the stream goes on
                    pcm[at..at + self.frame_size * ch].fill(0.0);
                    at += self.frame_size * ch;
                }
            }
        }
        pcm.truncate(at);
        Ok(((at - base) / ch, f.used))
    }
}

/// The identification header (RFC 7845 section 5.1), also Matroska's A_OPUS CodecPrivate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Head {
    pub channels: usize,
    pub pre_skip: u32,
    pub input_rate: u32,
    /// Output gain, Q7.8 dB.
    pub gain: i16,
    pub family: u8,
    pub streams: usize,
    pub coupled: usize,
    pub mapping: Vec<u8>,
}

impl Head {
    pub fn parse(d: &[u8]) -> Result<Head, String> {
        if d.len() < 19 || &d[..8] != b"OpusHead" {
            return Err("damaged Opus stream: no OpusHead".into());
        }
        if d[8] >> 4 != 0 {
            return Err(format!("Opus header version {} is not supported", d[8]));
        }
        let channels = d[9] as usize;
        let pre_skip = u16::from_le_bytes([d[10], d[11]]) as u32;
        let input_rate = u32::from_le_bytes([d[12], d[13], d[14], d[15]]);
        let gain = i16::from_le_bytes([d[16], d[17]]);
        let family = d[18];
        if channels == 0 {
            return Err("damaged Opus stream: zero channels".into());
        }
        let (streams, coupled, mapping) = if family == 0 {
            if channels > 2 {
                return Err("damaged Opus stream: mapping family 0 with more than two channels".into());
            }
            (1, channels - 1, (0..channels as u8).collect())
        } else {
            if d.len() < 21 + channels {
                return Err("damaged Opus stream: the channel mapping table is short".into());
            }
            let s = d[19] as usize;
            let c = d[20] as usize;
            if s == 0 || c > s || s + c > 255 {
                return Err("damaged Opus stream: bad stream counts".into());
            }
            let m = d[21..21 + channels].to_vec();
            if m.iter().any(|&v| v != 255 && v as usize >= s + c) {
                return Err("damaged Opus stream: the channel mapping names a missing stream".into());
            }
            (s, c, m)
        };
        if family > 1 {
            return Err(format!("Opus channel mapping family {family} is not supported (0 and 1 are)"));
        }
        if family == 1 && channels > 8 {
            return Err("damaged Opus stream: mapping family 1 has at most 8 channels".into());
        }
        Ok(Head { channels, pre_skip, input_rate, gain, family, streams, coupled, mapping })
    }

    /// A family 0 header for `channels` (what a container without OpusHead implies).
    pub fn simple(channels: usize) -> Head {
        Head { channels, pre_skip: 0, input_rate: 48000, gain: 0, family: 0, streams: 1, coupled: channels.saturating_sub(1), mapping: (0..channels as u8).collect() }
    }
}

/// The multistream decoder (RFC 7845 5.1.1): streams to channels, output gain, Vorbis order to WAVE order.
pub struct Decoder {
    pub head: Head,
    streams: Vec<Stream>,
    gain: f32,
    /// wave[k] = the decoded channel that goes to WAVE position k.
    wave: Vec<usize>,
    bufs: Vec<Vec<f32>>,
    /// Test-only: swaps the first two output channels (a control that must fail the comparison).
    pub swap_channels: bool,
}

impl Decoder {
    pub fn new(head: &Head) -> Result<Decoder, String> {
        let mut streams = Vec::new();
        for s in 0..head.streams {
            streams.push(Stream::new(if s < head.coupled { 2 } else { 1 }));
        }
        // a stereo-coded stream decoded to one channel is a mono downmix: no phase inversion (RFC 8251 10)
        for st in streams.iter_mut().filter(|st| st.channels == 1) {
            st.celt.no_phase_inversion = true;
        }
        let gain = 10f64.powf(head.gain as f64 / (20.0 * 256.0)) as f32;
        let wave = if head.family == 1 { super::vorbis::wave_order(head.channels) } else { (0..head.channels).collect() };
        Ok(Decoder { head: head.clone(), bufs: vec![Vec::new(); streams.len()], streams, gain, wave, swap_channels: false })
    }

    pub fn channels(&self) -> usize {
        self.head.channels
    }

    pub fn reset(&mut self) {
        for s in self.streams.iter_mut() {
            s.reset();
        }
    }

    /// The final range coder state of the last packet (OPUS_GET_FINAL_RANGE): each stream's, combined by XOR.
    pub fn final_range(&self) -> u32 {
        self.streams.iter().fold(0, |a, s| a ^ s.final_range)
    }

    /// The samples per channel of one frame of the last packet (what concealing one lost packet makes).
    pub fn last_frame_size(&self) -> usize {
        self.streams.first().map_or(F20, |s| s.last_frame_size())
    }

    /// RFC 8251 section 10: leaves intensity stereo's 180-degree phase shift out (for a mono downmix).
    pub fn set_phase_inversion(&mut self, on: bool) {
        for s in self.streams.iter_mut() {
            s.celt.no_phase_inversion = !on;
        }
    }

    /// Test-only: one decoding step deliberately wrong in every stream (1 SILK, 2 CELT).
    pub fn set_broken(&mut self, what: u8) {
        for s in self.streams.iter_mut() {
            s.set_broken(what);
        }
    }

    /// Test-only controls that must make an accuracy comparison fail: 1 a SILK step wrong, 2 a CELT step
    /// wrong, 3 the channel order wrong (the Vorbis order given out unchanged, or else left and right swapped).
    pub fn set_fault(&mut self, what: u8) {
        self.set_broken(what);
        if what == 3 {
            let identity: Vec<usize> = (0..self.head.channels).collect();
            if self.wave != identity {
                self.wave = identity;
            } else {
                self.swap_channels = true;
            }
        }
    }

    /// The samples per channel a packet holds (0 when its TOC cannot be read).
    pub fn packet_samples(data: &[u8]) -> usize {
        match parse(data, false) {
            Ok(f) => f.frames.len() * f.toc.frame_size,
            Err(_) => {
                if let Some(&b) = data.first() {
                    let t = toc(b);
                    match t.code {
                        0 => t.frame_size,
                        1 | 2 => 2 * t.frame_size,
                        _ => data.get(1).map_or(0, |c| (c & 0x3F) as usize * t.frame_size),
                    }
                } else {
                    0
                }
            }
        }
    }

    /// Decodes a packet, appending interleaved samples (WAVE order, gain applied) to `out`; `None` (or an
    /// empty packet) conceals `lost` samples. Returns the samples per channel.
    pub fn decode(&mut self, packet: Option<&[u8]>, lost: usize, out: &mut Vec<f32>) -> Result<usize, String> {
        let mut data = packet.filter(|p| !p.is_empty());
        if data.is_none() && lost == 0 {
            return Ok(0);
        }
        let n_streams = self.streams.len();
        let mut frames = None;
        for s in 0..n_streams {
            let buf = &mut self.bufs[s];
            buf.clear();
            let last = s + 1 == n_streams;
            let r = self.streams[s].decode(data, !last, lost, buf);
            let (n, used) = match r {
                Ok(v) => v,
                Err(e) => {
                    // a packet that does not parse: concealment in its place
                    if packet.is_some() && frames.is_none() {
                        let n = Self::packet_samples(packet.unwrap_or(&[])).clamp(F2_5, MAX_FRAME);
                        return self.decode(None, n, out);
                    }
                    return Err(e.to_string());
                }
            };
            if let Some(d) = data {
                data = Some(&d[used.min(d.len())..]);
            }
            match frames {
                None => frames = Some(n),
                Some(f) if f != n => return Err("damaged Opus packet: its streams differ in length".into()),
                _ => {}
            }
        }
        let n = frames.unwrap_or(0);
        let ch = self.head.channels;
        let base = out.len();
        // one stream whose channels are the output's, in order (mono and stereo): only the gain
        let as_is = n_streams == 1 && !self.swap_channels && ch == self.streams[0].channels && (0..ch).all(|k| self.wave[k] == k && self.head.mapping[k] as usize == k);
        if as_is && self.bufs[0].len() >= n * ch {
            let gain = self.gain;
            out.extend(self.bufs[0][..n * ch].iter().map(|v| v * gain));
            return Ok(n);
        }
        out.resize(base + n * ch, 0.0);
        for (k, &dc) in self.wave.iter().enumerate() {
            let k = if self.swap_channels && ch >= 2 && k < 2 { 1 - k } else { k };
            let m = self.head.mapping[dc] as usize;
            if m == 255 {
                continue;
            }
            let (s, sub, w) = if m < 2 * self.head.coupled { (m / 2, m % 2, 2) } else { (m - self.head.coupled, 0, 1) };
            let src = &self.bufs[s];
            for i in 0..n {
                out[base + i * ch + k] = src[i * w + sub] * self.gain;
            }
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!("{}/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    /// The packets of a small Ogg file with one stream.
    fn ogg_packets(d: &[u8]) -> Vec<Vec<u8>> {
        let (mut at, mut out, mut cur) = (0usize, Vec::new(), Vec::new());
        while at + 27 <= d.len() && &d[at..at + 4] == b"OggS" {
            let n = d[at + 26] as usize;
            let mut p = at + 27 + n;
            for &l in &d[at + 27..at + 27 + n] {
                cur.extend_from_slice(&d[p..p + l as usize]);
                p += l as usize;
                if l < 255 {
                    out.push(std::mem::take(&mut cur));
                }
            }
            at = p;
        }
        out
    }

    /// An Ogg fixture straight through the decoder with packets lost and cut short in a fixed pattern.
    fn lossy(name: &str, plain: bool) -> Vec<f32> {
        let p = ogg_packets(&fixture(name));
        let mut dec = Decoder::new(&Head::parse(&p[0]).unwrap()).unwrap();
        if plain {
            dec.streams.iter_mut().for_each(|s| s.celt.set_plain());
        }
        let mut out = Vec::new();
        for (i, packet) in p[2..].iter().enumerate() {
            // singles, a run of seven, and a half packet
            let _ = if i % 11 == 5 || (40..47).contains(&(i % 97)) {
                let n = dec.last_frame_size();
                dec.decode(None, n, &mut out)
            } else if i % 53 == 17 {
                dec.decode(Some(&packet[..packet.len() / 2]), 0, &mut out)
            } else {
                dec.decode(Some(packet), 0, &mut out)
            };
        }
        out
    }

    /// A fixture as the player reads it.
    fn played(name: &str) -> Vec<f32> {
        let f = std::io::Cursor::new(fixture(name));
        let mut t = crate::sound::Track::open_choice(Box::new(f), None).unwrap();
        let (mut all, mut out) = (Vec::new(), crate::sound::Out::default());
        while t.next(&mut out).unwrap().is_some() {
            all.append(&mut out.float);
            out.clear();
        }
        all
    }

    /// FNV-1a over the samples' octets.
    fn digest(x: &[f32]) -> u64 {
        x.iter().flat_map(|v| v.to_le_bytes()).fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
    }

    /// The bits the decoder gave before it had fast paths, per fixture: as played, and with packets lost.
    #[test]
    #[cfg(all(target_arch = "x86_64", target_os = "windows"))]
    fn fixtures_decode_to_the_pinned_bits() {
        for (name, samples, pin) in [
            ("s64.opus", 24240, 0x29de_d4df_5674_b5ff_u64),
            ("s64-6ch.opus", 73872, 0x4507_e409_a4d8_ac10),
            ("s64-hybrid.opus", 12312, 0xc66b_0436_7b2b_f637),
            ("s64-silk.opus", 12312, 0x049b_8064_869f_c15c),
            ("s64-opus.mp4", 24240, 0x29de_d4df_5674_b5ff),
            ("s64-opus.webm", 24240, 0x29de_d4df_5674_b5ff),
        ] {
            let x = played(name);
            assert_eq!((x.len(), digest(&x)), (samples, pin), "{name}");
        }
        for (name, samples, pin) in [
            ("s64.opus", 24960, 0x35be_6b72_94fb_2c50_u64),
            ("s64-6ch.opus", 74880, 0x2d51_855a_7e86_c945),
            ("s64-hybrid.opus", 12480, 0x37da_8131_8de9_10ca),
            ("s64-silk.opus", 13440, 0x3a63_45a0_d525_cfe5),
        ] {
            let x = lossy(name, false);
            assert_eq!((x.len(), digest(&x)), (samples, pin), "{name} with losses");
        }
    }

    /// The output gain reaches every sample, for one stream as it stands (mono, stereo) and placed (surround).
    #[test]
    fn the_output_gain_multiplies_every_sample() {
        for name in ["s64.opus", "s64-6ch.opus", "s64-silk.opus"] {
            let p = ogg_packets(&fixture(name));
            let head = Head::parse(&p[0]).unwrap();
            let loud = Head { gain: -1542, ..head.clone() };
            let gain = 10f64.powf(-1542.0 / (20.0 * 256.0)) as f32;
            let (mut a, mut b) = (Decoder::new(&head).unwrap(), Decoder::new(&loud).unwrap());
            let (mut x, mut y) = (Vec::new(), Vec::new());
            for packet in &p[2..] {
                a.decode(Some(packet), 0, &mut x).unwrap();
                b.decode(Some(packet), 0, &mut y).unwrap();
            }
            assert_eq!(x.len(), y.len(), "{name}");
            assert!(x.iter().zip(&y).all(|(x, y)| (x * gain).to_bits() == y.to_bits()), "{name}");
        }
    }

    #[test]
    fn the_avx2_decoder_gives_the_plain_one_bit_for_bit() {
        for name in ["s64.opus", "s64-6ch.opus", "s64-hybrid.opus", "s64-silk.opus"] {
            let (a, b) = (lossy(name, false), lossy(name, true));
            assert_eq!(a.len(), b.len(), "{name}");
            assert!(a.iter().zip(&b).all(|(a, b)| a.to_bits() == b.to_bits()), "{name}");
        }
    }

    #[test]
    fn toc_fields() {
        // config 0: SILK NB 10 ms; config 15: hybrid FB 20 ms; config 31: CELT FB 20 ms
        assert_eq!(toc(0x00), Toc { mode: Mode::Silk, bandwidth: Bandwidth::Nb, frame_size: 480, stereo: false, code: 0 });
        assert_eq!(toc(0x18).frame_size, 2880);
        assert_eq!(toc(15 << 3), Toc { mode: Mode::Hybrid, bandwidth: Bandwidth::Fb, frame_size: 960, stereo: false, code: 0 });
        assert_eq!(toc((16 << 3) | 4 | 3), Toc { mode: Mode::Celt, bandwidth: Bandwidth::Nb, frame_size: 120, stereo: true, code: 3 });
        assert_eq!(toc(31 << 3).bandwidth, Bandwidth::Fb);
    }

    #[test]
    fn packet_codes_split_into_frames() {
        let one = [0xF8u8, 1, 2, 3];
        assert_eq!(parse(&one, false).unwrap().frames, vec![&[1u8, 2, 3][..]]);
        let two_cbr = [0xF9u8, 1, 2, 3, 4];
        assert_eq!(parse(&two_cbr, false).unwrap().frames, vec![&[1u8, 2][..], &[3, 4][..]]);
        assert!(parse(&[0xF9u8, 1, 2, 3], false).is_err());
        let two_vbr = [0xFAu8, 1, 9, 7, 7];
        assert_eq!(parse(&two_vbr, false).unwrap().frames, vec![&[9u8][..], &[7, 7][..]]);
        // code 3, VBR, padding 2 octets, 3 frames of 1, 2 and the rest
        let three = [0xFBu8, 0x80 | 0x40 | 3, 2, 1, 2, 5, 6, 6, 7, 0, 0];
        let f = parse(&three, false).unwrap();
        assert_eq!(f.frames, vec![&[5u8][..], &[6, 6][..], &[7][..]]);
        // code 3 CBR without padding
        let cbr = [0xFBu8, 2, 1, 1, 2, 2];
        assert_eq!(parse(&cbr, false).unwrap().frames, vec![&[1u8, 1][..], &[2, 2][..]]);
        // more than 120 ms is invalid; a huge padding count cannot wrap
        assert!(parse(&[0xFBu8, 49], false).is_err());
        let mut pad = vec![0xFBu8, 0x40 | 1];
        pad.extend(std::iter::repeat_n(255u8, 100));
        assert!(parse(&pad, false).is_err());
        // self-delimited: an extra length for the last frame
        let sd = [0xF8u8, 2, 1, 2, 9, 9];
        let f = parse(&sd, true).unwrap();
        assert_eq!((f.frames, f.used), (vec![&[1u8, 2][..]], 4));
    }

    #[test]
    fn opus_head_parses_and_refuses() {
        let mut h = b"OpusHead".to_vec();
        h.extend([1, 2, 0x38, 0x01, 0x80, 0xBB, 0, 0, 0x00, 0x01, 0]);
        let p = Head::parse(&h).unwrap();
        assert_eq!((p.channels, p.pre_skip, p.input_rate, p.gain, p.family, p.streams, p.coupled), (2, 312, 48000, 256, 0, 1, 1));
        let mut f1 = b"OpusHead".to_vec();
        f1.extend([1, 6, 0x38, 0x01, 0x80, 0xBB, 0, 0, 0, 0, 1, 4, 2, 0, 4, 1, 2, 3, 5]);
        let p = Head::parse(&f1).unwrap();
        assert_eq!((p.streams, p.coupled, p.mapping.clone()), (4, 2, vec![0, 4, 1, 2, 3, 5]));
        let mut bad = f1.clone();
        bad[21] = 9;
        assert!(Head::parse(&bad).is_err());
        let mut fam2 = f1.clone();
        fam2[18] = 2;
        assert!(Head::parse(&fam2).is_err());
        assert!(Head::parse(b"OpusTags").is_err());
    }

    #[test]
    fn phase_inversion_is_left_out_of_a_mono_downmix_only() {
        // RFC 8251 10: a decoder may leave it out; reelport does when a stream is decoded to one channel
        let inv = |d: &Decoder| d.streams.iter().map(|s| !s.celt.no_phase_inversion).collect::<Vec<_>>();
        let mut mono = Decoder::new(&Head::simple(1)).unwrap();
        assert_eq!(inv(&mono), vec![false]);
        mono.reset();
        assert_eq!(inv(&mono), vec![false]);
        let mut stereo = Decoder::new(&Head::simple(2)).unwrap();
        assert_eq!(inv(&stereo), vec![true]);
        stereo.set_phase_inversion(false);
        stereo.reset();
        assert_eq!(inv(&stereo), vec![false]);
    }

    #[test]
    fn concealment_before_any_packet_is_silence() {
        let mut d = Decoder::new(&Head::simple(2)).unwrap();
        let mut out = Vec::new();
        assert_eq!(d.decode(None, 960, &mut out).unwrap(), 960);
        assert!(out.iter().all(|&v| v == 0.0));
    }
}
