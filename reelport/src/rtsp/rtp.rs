//! RTP (RFC 3550): packets read, put back in order and their losses counted (the jitter buffer), and the media
//! taken out of them (depacketizing): H.264 (RFC 6184: single NAL units, STAP-A, FU-A), HEVC (RFC 7798: single NAL
//! units, aggregation packets, fragmentation units, DONL skipped when the SDP says it is there), AAC (RFC 3640
//! mpeg4-generic with its AU headers, AUs split over packets; RFC 6416 MP4A-LATM with the configuration in the SDP),
//! Opus (RFC 7587) and G.711 mu-law and A-law (RFC 3551). What comes out is an access unit: a picture in Annex B
//! form (start codes), or one sound frame, with its RTP time stamp.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// A packet's fields (RFC 3550 5.1); the payload with padding, CSRCs and the header extension taken off.
pub struct Packet<'a> {
    pub seq: u16,
    pub ts: u32,
    pub marker: bool,
    pub pt: u8,
    pub ssrc: u32,
    pub payload: &'a [u8],
}

pub fn parse(d: &[u8]) -> Option<Packet<'_>> {
    if d.len() < 12 || d[0] >> 6 != 2 {
        return None;
    }
    let cc = (d[0] & 0x0F) as usize;
    let mut start = 12 + 4 * cc;
    if d[0] & 0x10 != 0 {
        let ext = d.get(start + 2..start + 4)?;
        start += 4 + 4 * u16::from_be_bytes([ext[0], ext[1]]) as usize;
    }
    let mut end = d.len();
    if d[0] & 0x20 != 0 {
        let pad = *d.last()? as usize;
        end = end.checked_sub(pad)?;
    }
    if start > end {
        return None;
    }
    Some(Packet {
        seq: u16::from_be_bytes([d[2], d[3]]),
        ts: u32::from_be_bytes([d[4], d[5], d[6], d[7]]),
        marker: d[1] & 0x80 != 0,
        pt: d[1] & 0x7F,
        ssrc: u32::from_be_bytes([d[8], d[9], d[10], d[11]]),
        payload: &d[start..end],
    })
}

// ---- the jitter buffer ----------------------------------------------------------------------------------------------
/// Packets held at most this long for one that is missing before them (then it is counted lost).
pub const REORDER_WAIT: Duration = Duration::from_millis(100);
/// Packets held at most (a burst over the wait is let go at once).
const HELD_MAX: usize = 1000;

/// Puts one track's packets back in sequence order (sequence numbers extended past their wrap at 65535), counts the
/// lost, late (come after their place was given up) and repeated ones.
#[derive(Default)]
pub struct Jitter {
    next: Option<u64>,
    held: BTreeMap<u64, (Instant, Vec<u8>)>,
    pub received: u64,
    pub lost: u64,
    pub late: u64,
    pub repeated: u64,
    /// The highest extended sequence number seen (the receiver report's).
    pub highest: u64,
    pub base_seq: Option<u64>,
}

impl Jitter {
    /// The extended number of sequence number `seq`: the one nearest the next expected.
    fn extend(&self, seq: u16) -> u64 {
        match self.next {
            None => (1 << 32) + seq as u64,
            Some(n) => {
                let d = seq.wrapping_sub(n as u16) as i16 as i64;
                (n as i64 + d).max(0) as u64
            }
        }
    }

    pub fn push(&mut self, seq: u16, data: Vec<u8>, now: Instant) {
        let e = self.extend(seq);
        if self.next.is_none() {
            self.next = Some(e);
            self.base_seq = Some(e);
        }
        let next = self.next.unwrap_or(e);
        if e < next {
            self.late += 1;
            return;
        }
        if self.held.contains_key(&e) {
            self.repeated += 1;
            return;
        }
        self.received += 1;
        self.highest = self.highest.max(e);
        self.held.insert(e, (now, data));
    }

    /// The next packet in order, and how many were lost just before it; None while one missing is still waited for.
    pub fn pop(&mut self, now: Instant, wait: Duration) -> Option<(Vec<u8>, u64)> {
        let next = self.next?;
        let (&first, (at, _)) = self.held.iter().next()?;
        if first != next && now.duration_since(*at) < wait && self.held.len() < HELD_MAX {
            return None;
        }
        let gap = first - next;
        self.lost += gap;
        let (_, data) = self.held.remove(&first)?;
        self.next = Some(first + 1);
        Some((data, gap))
    }

    /// Everything held let go (the stream ends or starts again).
    pub fn reset(&mut self) {
        *self = Jitter { received: self.received, lost: self.lost, late: self.late, repeated: self.repeated, ..Default::default() };
    }

    /// The expected count (RFC 3550 A.3) from the first packet to the highest.
    pub fn expected(&self) -> u64 {
        self.base_seq.map_or(0, |b| self.highest.saturating_sub(b) + 1)
    }
}

// ---- access units ---------------------------------------------------------------------------------------------------
/// What a depacketizer hands on.
#[derive(Clone, Debug, PartialEq)]
pub struct Unit {
    pub data: Vec<u8>,
    pub ts: u32,
    /// A picture that decoding can start at (an IDR, or HEVC's IRAP).
    pub key: bool,
    /// Something of it was lost (NAL units cut short were left out; the rest is there).
    pub damaged: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
    /// mpeg4-generic: (size length, index length, index delta length) in bits.
    AacGeneric,
    AacLatm,
    Opus,
    Pcmu,
    Pcma,
}

/// The longest access unit kept (a picture over this is damaged data).
const MAX_UNIT: usize = 16 << 20;
const START: [u8; 4] = [0, 0, 0, 1];

/// One track's depacketizer.
pub struct Depack {
    pub codec: Codec,
    /// Parameter sets from the SDP (Annex B, start codes), put before a keyframe that comes without its own.
    pub params: Vec<u8>,
    /// HEVC: two octets of DONL after each unit's header (sprop-max-don-diff above 0).
    pub donl: bool,
    /// mpeg4-generic: AU header field lengths in bits; the size of AUs when constant.
    pub size_len: u32,
    pub index_len: u32,
    pub delta_len: u32,
    pub constant: usize,
    /// Samples a sound frame (AAC 1024, or 960), so each AU of a packet gets its own time stamp.
    pub frame: u32,
    // the unit being made
    nals: Vec<Vec<u8>>,
    fu: Option<Vec<u8>>,
    cur_ts: Option<u32>,
    damaged: bool,
    /// AAC: an AU split over packets (its size, what came).
    frag: Option<(usize, Vec<u8>)>,
    latm: Vec<u8>,
    pub out: Vec<Unit>,
    /// Packets of kinds that aren't played (STAP-B, MTAP, FU-B, PACI) and units refused.
    pub skipped: u64,
    pub damaged_units: u64,
}

impl Depack {
    pub fn new(codec: Codec) -> Depack {
        Depack { codec, params: Vec::new(), donl: false, size_len: 13, index_len: 3, delta_len: 3, constant: 0, frame: 1024, nals: Vec::new(), fu: None, cur_ts: None, damaged: false, frag: None, latm: Vec::new(), out: Vec::new(), skipped: 0, damaged_units: 0 }
    }

    /// Takes the next packet in order; `lost`: packets missing just before it.
    pub fn push(&mut self, p: &Packet, lost: u64) {
        match self.codec {
            Codec::H264 | Codec::Hevc => self.video(p, lost),
            Codec::AacGeneric => self.generic(p, lost),
            Codec::AacLatm => self.latm(p, lost),
            Codec::Opus | Codec::Pcmu | Codec::Pcma => {
                if !p.payload.is_empty() {
                    self.out.push(Unit { data: p.payload.to_vec(), ts: p.ts, key: true, damaged: lost > 0 });
                }
            }
        }
    }

    /// What is held is handed on (the stream ends).
    pub fn flush(&mut self) {
        if matches!(self.codec, Codec::H264 | Codec::Hevc) {
            self.emit();
        }
    }

    // ---- pictures ----
    fn nal_type(&self, n: &[u8]) -> u8 {
        match self.codec {
            Codec::Hevc => n.first().map_or(0, |b| (b >> 1) & 0x3F),
            _ => n.first().map_or(0, |b| b & 0x1F),
        }
    }

    fn video(&mut self, p: &Packet, lost: u64) {
        if self.cur_ts.is_some_and(|t| t != p.ts) {
            // a new picture: the last one ended without its marker (lost, or a sender that doesn't set it)
            self.emit();
        }
        if lost > 0 {
            // a fragment going on is cut short: left out
            self.damaged = true;
            self.fu = None;
        }
        self.cur_ts = Some(p.ts);
        let d = p.payload;
        let hevc = self.codec == Codec::Hevc;
        let hdr = if hevc { 2 } else { 1 };
        if d.len() < hdr {
            return;
        }
        let ty = self.nal_type(d);
        match (hevc, ty) {
            (false, 1..=23) | (true, 0..=47) => self.whole(d.to_vec()),
            (false, 24) | (true, 48) => {
                // STAP-A / AP: 16-bit sizes, each followed by a unit (HEVC: DONL first, DOND between)
                let mut i = hdr + if hevc && self.donl { 2 } else { 0 };
                let mut first = true;
                while i + 2 <= d.len() {
                    if !first && hevc && self.donl {
                        i += 1;
                    }
                    first = false;
                    if i + 2 > d.len() {
                        break;
                    }
                    let n = u16::from_be_bytes([d[i], d[i + 1]]) as usize;
                    i += 2;
                    if n == 0 || i + n > d.len() {
                        self.damaged = true;
                        break;
                    }
                    self.whole(d[i..i + n].to_vec());
                    i += n;
                }
            }
            (false, 28) | (true, 49) => {
                let fh = *d.get(hdr).unwrap_or(&0);
                let (s, e) = (fh & 0x80 != 0, fh & 0x40 != 0);
                let body = hdr + 1 + if hevc && self.donl && s { 2 } else { 0 };
                let body = d.get(body..).unwrap_or(&[]);
                if s {
                    if self.fu.is_some() {
                        self.damaged = true;
                    }
                    let mut nal = if hevc {
                        let t = fh & 0x3F;
                        vec![(d[0] & 0x81) | (t << 1), d[1]]
                    } else {
                        vec![(d[0] & 0xE0) | (fh & 0x1F)]
                    };
                    nal.extend_from_slice(body);
                    self.fu = Some(nal);
                } else if let Some(f) = self.fu.as_mut() {
                    if f.len() + body.len() > MAX_UNIT {
                        self.fu = None;
                        self.damaged = true;
                    } else {
                        f.extend_from_slice(body);
                    }
                } else {
                    // a fragment with no start: what it belongs to was lost
                    self.damaged = true;
                }
                if e {
                    if let Some(f) = self.fu.take() {
                        self.whole(f);
                    }
                }
            }
            _ => self.skipped += 1,
        }
        if p.marker {
            self.emit();
        }
    }

    fn whole(&mut self, nal: Vec<u8>) {
        if self.nals.iter().map(Vec::len).sum::<usize>() + nal.len() > MAX_UNIT {
            self.damaged = true;
            return;
        }
        self.nals.push(nal);
    }

    fn emit(&mut self) {
        if self.fu.take().is_some() {
            // a unit's last fragment never came
            self.damaged = true;
        }
        let Some(ts) = self.cur_ts.take() else { return };
        let nals = std::mem::take(&mut self.nals);
        let damaged = std::mem::replace(&mut self.damaged, false);
        if nals.is_empty() {
            if damaged {
                self.damaged_units += 1;
            }
            return;
        }
        let hevc = self.codec == Codec::Hevc;
        let types: Vec<u8> = nals.iter().map(|n| self.nal_type(n)).collect();
        let key = if hevc { types.iter().any(|t| (16..=21).contains(t)) } else { types.contains(&5) };
        let has_params = if hevc { types.contains(&32) } else { types.contains(&7) };
        let aud = if hevc { types.first() == Some(&35) } else { types.first() == Some(&9) };
        let mut data = Vec::with_capacity(nals.iter().map(|n| n.len() + 4).sum::<usize>() + self.params.len() + 8);
        // an access unit delimiter first (MPEG-TS asks for one), then the SDP's parameter sets before a keyframe
        // that has none of its own
        if !aud {
            if hevc {
                data.extend_from_slice(&[0, 0, 0, 1, 0x46, 0x01, 0x50]);
            } else {
                data.extend_from_slice(&[0, 0, 0, 1, 0x09, 0xF0]);
            }
        }
        let mut params_put = !key || has_params || self.params.is_empty();
        for (n, t) in nals.iter().zip(&types) {
            let is_aud = if hevc { *t == 35 } else { *t == 9 };
            if !params_put && !is_aud {
                data.extend_from_slice(&self.params);
                params_put = true;
            }
            data.extend_from_slice(&START);
            data.extend_from_slice(n);
        }
        if damaged {
            self.damaged_units += 1;
        }
        self.out.push(Unit { data, ts, key, damaged });
    }

    // ---- AAC ----
    fn generic(&mut self, p: &Packet, lost: u64) {
        let d = p.payload;
        if lost > 0 && self.frag.take().is_some() {
            self.damaged_units += 1;
        }
        let head_len = self.size_len + self.index_len.max(self.delta_len);
        if self.size_len == 0 {
            // constant size, no AU headers: the payload is one or more AUs of `constant` octets
            let n = self.constant.max(1);
            for (i, c) in d.chunks(n).enumerate() {
                self.out.push(Unit { data: c.to_vec(), ts: p.ts.wrapping_add(i as u32 * self.frame), key: true, damaged: lost > 0 });
            }
            return;
        }
        if d.len() < 2 {
            return;
        }
        let bits = u16::from_be_bytes([d[0], d[1]]) as usize;
        let hbytes = bits.div_ceil(8);
        let Some(heads) = d.get(2..2 + hbytes) else {
            self.skipped += 1;
            return;
        };
        let mut data = &d[2 + hbytes..];
        let mut r = Bits { d: heads, at: 0 };
        let mut sizes = Vec::new();
        let mut first = true;
        while r.at + head_len as usize <= bits.min(heads.len() * 8) {
            let size = r.read(self.size_len) as usize;
            r.read(if first { self.index_len } else { self.delta_len });
            first = false;
            sizes.push(size);
            if sizes.len() > 1000 {
                break;
            }
        }
        if let Some((want, mut got)) = self.frag.take() {
            // the rest of an AU split over packets (one AU header saying its whole size)
            got.extend_from_slice(data);
            if got.len() >= want || p.marker {
                got.truncate(want);
                self.out.push(Unit { data: got, ts: p.ts, key: true, damaged: false });
            } else {
                self.frag = Some((want, got));
            }
            return;
        }
        for (i, &size) in sizes.iter().enumerate() {
            if size == 0 || size > 1 << 16 {
                self.skipped += 1;
                return;
            }
            if data.len() < size {
                if sizes.len() == 1 && !p.marker {
                    // the AU goes on in the next packets
                    self.frag = Some((size, data.to_vec()));
                } else {
                    self.damaged_units += 1;
                }
                return;
            }
            self.out.push(Unit { data: data[..size].to_vec(), ts: p.ts.wrapping_add(i as u32 * self.frame), key: true, damaged: lost > 0 && i == 0 });
            data = &data[size..];
        }
    }

    fn latm(&mut self, p: &Packet, lost: u64) {
        if lost > 0 && !self.latm.is_empty() {
            self.latm.clear();
            self.damaged_units += 1;
        }
        if self.latm.len() + p.payload.len() > 1 << 20 {
            self.latm.clear();
        }
        self.latm.extend_from_slice(p.payload);
        if !p.marker {
            return;
        }
        let d = std::mem::take(&mut self.latm);
        // PayloadLengthInfo then the payload, for each sub frame in the packet (one program, one layer)
        let mut i = 0;
        let mut k = 0u32;
        while i < d.len() {
            let mut n = 0usize;
            while i < d.len() {
                let b = d[i];
                i += 1;
                n += b as usize;
                if b != 0xFF {
                    break;
                }
            }
            if n == 0 || i + n > d.len() {
                if n > 0 {
                    self.damaged_units += 1;
                }
                break;
            }
            self.out.push(Unit { data: d[i..i + n].to_vec(), ts: p.ts.wrapping_add(k * self.frame), key: true, damaged: lost > 0 && k == 0 });
            i += n;
            k += 1;
        }
    }

    pub fn take(&mut self) -> Vec<Unit> {
        std::mem::take(&mut self.out)
    }
}

/// Reads bits, most significant first.
pub struct Bits<'a> {
    pub d: &'a [u8],
    pub at: usize,
}

impl Bits<'_> {
    pub fn read(&mut self, n: u32) -> u32 {
        let mut v = 0u32;
        for _ in 0..n.min(32) {
            let b = self.d.get(self.at / 8).map_or(0, |x| (x >> (7 - self.at % 8)) & 1);
            v = (v << 1) | b as u32;
            self.at += 1;
        }
        v
    }
}

// ---- AAC configurations ---------------------------------------------------------------------------------------------
/// The parts of an AudioSpecificConfig (ISO/IEC 14496-3 1.6.2.1) an ADTS header needs: object type, sampling index,
/// channel configuration, and the frame length (1024, or 960 with frameLengthFlag).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Asc {
    pub object: u8,
    pub rate_index: u8,
    pub rate: u32,
    pub channels: u8,
    pub frame: u32,
}

const RATES: [u32; 13] = [96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350];

pub fn asc(r: &mut Bits) -> Option<Asc> {
    let mut object = r.read(5) as u8;
    if object == 31 {
        object = 32 + r.read(6) as u8;
    }
    let mut idx = r.read(4) as u8;
    let mut rate = if idx == 15 { r.read(24) } else { *RATES.get(idx as usize)? };
    let channels = r.read(4) as u8;
    if object == 5 || object == 29 {
        // explicit SBR (HE-AAC): the core's rate and object type follow; ADTS carries the core (the decoder finds SBR)
        idx = r.read(4) as u8;
        rate = if idx == 15 { r.read(24) } else { *RATES.get(idx as usize)? };
        object = r.read(5) as u8;
    }
    if !(1..=4).contains(&object) || idx > 12 || rate == 0 {
        return None;
    }
    // GASpecificConfig: frameLengthFlag
    let frame = if r.read(1) == 1 { 960 } else { 1024 };
    Some(Asc { object, rate_index: idx, rate, channels, frame })
}

/// MP4A-LATM's StreamMuxConfig (ISO/IEC 14496-3 1.7.3, audioMuxVersion 0, one program and layer) from the SDP's
/// config: its AudioSpecificConfig.
pub fn latm_config(d: &[u8]) -> Option<Asc> {
    let mut r = Bits { d, at: 0 };
    if r.read(1) != 0 {
        return None; // audioMuxVersion 1: not seen from cameras or FFmpeg
    }
    r.read(1); // allStreamsSameTimeFraming
    r.read(6); // numSubFrames
    if r.read(4) != 0 || r.read(3) != 0 {
        return None; // more than one program or layer
    }
    asc(&mut r)
}

/// A 7-octet ADTS header (no CRC) for a raw AAC frame of `len` octets.
pub fn adts(a: &Asc, len: usize) -> [u8; 7] {
    let full = len + 7;
    let profile = a.object.saturating_sub(1) & 3;
    [
        0xFF,
        0xF1,
        (profile << 6) | (a.rate_index << 2) | ((a.channels >> 2) & 1),
        ((a.channels & 3) << 6) | ((full >> 11) & 3) as u8,
        ((full >> 3) & 0xFF) as u8,
        (((full & 7) << 5) as u8) | 0x1F,
        0xFC,
    ]
}

// ---- G.711 (ITU-T G.711, as RFC 3551 4.5.14) -------------------------------------------------------------------------
pub fn ulaw(b: u8) -> i16 {
    let u = !b;
    let t = ((((u & 0x0F) as i32) << 3) + 0x84) << ((u & 0x70) >> 4);
    (if u & 0x80 != 0 { 0x84 - t } else { t - 0x84 }) as i16
}

pub fn alaw(b: u8) -> i16 {
    let a = b ^ 0x55;
    let mut t = ((a & 0x0F) as i32) << 4;
    let seg = (a & 0x70) >> 4;
    match seg {
        0 => t += 8,
        1 => t += 0x108,
        _ => {
            t += 0x108;
            t <<= seg - 1;
        }
    }
    (if a & 0x80 != 0 { t } else { -t }) as i16
}

pub fn base64(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let (mut acc, mut n) = (0u32, 0u32);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' | b' ' | b'\t' | b'\r' | b'\n' => continue,
            _ => return None,
        } as u32;
        acc = (acc << 6) | v;
        n += 6;
        if n >= 8 {
            n -= 8;
            out.push((acc >> n) as u8);
        }
    }
    Some(out)
}

pub fn base64_encode(d: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::with_capacity(d.len().div_ceil(3) * 4);
    for c in d.chunks(3) {
        let v = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for k in 0..4 {
            if k <= c.len() {
                s.push(T[(v >> (18 - 6 * k)) as usize & 63] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}

pub fn hex(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}
