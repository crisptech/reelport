//! ALAC (Apple Lossless): the magic cookie that configures the decoder, and the decoder. A packet holds one element for
//! each channel or pair of channels, each stored as it is or as an adaptive predictor's errors in an adaptive Golomb
//! code. Everything is whole numbers: what comes out is what went in, checked sample for sample against the sources of
//! FFmpeg's files and against Windows' own decoder.
//!
//! Apple's "Magic Cookie" description (which draft-ietf-cellar-codec cites for A_ALAC) is not at hand. The layout
//! read here was inferred black-box from FFmpeg's files of known depth, rate and channels and checked against
//! them: 24 octets, big-endian: frame length (samples per packet) u32, compatible version u8, bit depth u8,
//! three tuning octets, channels u8, a u16, the largest packet's size u32, the average bit rate u32, the
//! sampling rate u32. A channel layout box ('chan') may follow. MP4 carries it in an 'alac' full box (version
//! and flags first); QuickTime files put that box in a 'wave' box after a 'frma' box; Matroska's CodecPrivate
//! holds the cookie itself (some writers keep the boxes before it, which are skipped).

use super::Result;

/// The fields of an ALAC magic cookie that reelport uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cookie {
    /// Samples per channel in a full packet (the last one may hold fewer).
    pub frame: u32,
    pub bits: u32,
    pub channels: u32,
    pub rate: u32,
    /// The Golomb code's tuning: how fast its mean follows (pb), its first mean (mb), its longest suffix (kb).
    pub tuning: [u32; 3],
    /// The cookie as Windows' decoder takes it: the 24 octets, then a channel layout box when there is one.
    pub data: Vec<u8>,
}

/// The largest frame length taken (FFmpeg and Apple write 4096; the field allows more, the decoder's buffers
/// do not have to).
pub const MAX_FRAME: u32 = 1 << 16;

/// Reads a magic cookie: the 24 octets, or the same after 'frma' and 'alac' boxes.
pub fn parse(d: &[u8]) -> Result<Cookie> {
    let mut d = d;
    // boxes some writers leave before the configuration: 'frma' (12 octets), then an 'alac' full box header
    if d.len() >= 12 && &d[4..8] == b"frma" {
        d = &d[12..];
    }
    if d.len() >= 12 && &d[4..8] == b"alac" {
        d = &d[12..];
    }
    if d.len() < 24 {
        return Err(format!("damaged file: the ALAC magic cookie is short ({} octets, 24 needed)", d.len()));
    }
    let u32_at = |i: usize| u32::from_be_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]]);
    let (frame, version, bits, channels, rate) = (u32_at(0), d[4], d[5] as u32, d[9] as u32, u32_at(20));
    if version != 0 {
        return Err(format!("ALAC version {version} is not supported (0 is)"));
    }
    if frame == 0 || frame > MAX_FRAME {
        return Err(format!("damaged file: an ALAC frame length of {frame} samples (1 to {MAX_FRAME} are taken)"));
    }
    if !matches!(bits, 16 | 20 | 24 | 32) {
        return Err(format!("damaged file: ALAC with {bits} bits per sample (16, 20, 24 and 32 exist)"));
    }
    if channels == 0 || channels > 8 {
        return Err(format!("ALAC with {channels} channels is not supported (1 to 8 are)"));
    }
    if rate == 0 || rate > 384_000 {
        return Err(format!("damaged file: ALAC at {rate} Hz"));
    }
    // a channel layout box right after the configuration goes along with it
    let mut data = d[..24].to_vec();
    if d.len() >= 24 + 12 && &d[28..32] == b"chan" {
        let n = u32::from_be_bytes([d[24], d[25], d[26], d[27]]) as usize;
        if n >= 12 && 24 + n <= d.len() {
            data.extend_from_slice(&d[24..24 + n]);
        }
    }
    let tuning = [d[6] as u32, d[7] as u32, d[8] as u32];
    if tuning[2] == 0 || tuning[2] > 24 {
        return Err(format!("damaged file: an ALAC code of {} bits at most", tuning[2]));
    }
    Ok(Cookie { frame, bits, channels, rate, tuning, data })
}

/// The channels of a packet are in ALAC's own order (centre first), not in WAVE order. Per channel
/// count: for each WAVE channel the decoder's channel that holds it, and the WAVE mask. Measured black-box against
/// FFmpeg's files of distinct tones per channel (FFmpeg's layouts for ALAC: 3.0, 4.0, 5.0, 5.1, 6.1 with a back
/// centre, 7.1 with front left and right of centre).
pub fn wave_order(channels: u32) -> (&'static [usize], u32) {
    match channels {
        1 => (&[0], 0x4),
        2 => (&[0, 1], 0x3),
        3 => (&[1, 2, 0], 0x7),
        4 => (&[1, 2, 0, 3], 0x107),
        5 => (&[1, 2, 0, 3, 4], 0x37),
        6 => (&[1, 2, 0, 5, 3, 4], 0x3F),
        7 => (&[1, 2, 0, 6, 3, 4, 5], 0x70F),
        _ => (&[3, 4, 0, 7, 5, 6, 1, 2], 0xFF),
    }
}

/// Bits, most significant first; past the end they are zeros (`over` tells).
struct Bits<'a> {
    d: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    /// The next 32 bits, not taken.
    #[inline(always)]
    fn peek(&self) -> u32 {
        let i = self.at >> 3;
        let w = match self.d.get(i..i + 8) {
            Some(b) => u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
            None => (0..8).fold(0, |w, k| (w << 8) | self.d.get(i + k).copied().unwrap_or(0) as u64),
        };
        ((w << (self.at & 7)) >> 32) as u32
    }

    #[inline(always)]
    fn take(&mut self, n: u32) -> u32 {
        let v = if n == 0 { 0 } else { self.peek() >> (32 - n) };
        self.at += n as usize;
        v
    }

    fn over(&self) -> bool {
        self.at > self.d.len() * 8
    }
}

/// A prefix this long says the value follows as it is.
const MOST_ONES: u32 = 9;

/// Reads `out.len()` prediction errors: Golomb codes whose size follows a running mean of the values, and runs of zeros
/// where that mean is small. A value above 0xFFFF sets the mean to 0xFFFF; encoders differ on whether the one taken off
/// after a run counts there: Apple's say no, FFmpeg's yes (`ffmpeg`). True: such a value came, so the two would differ.
fn errors(b: &mut Bits, out: &mut [i32], [pb, mb, kb]: [u32; 3], width: u32, ffmpeg: bool) -> bool {
    let n = out.len();
    let mut mean = mb;
    let mut after_run = 0;
    let mut differs = false;
    let mut i = 0;
    while i < n {
        let k = (31 - ((mean >> 9) + 3).leading_zeros()).min(kb);
        let w = b.peek();
        let ones = (!w).leading_zeros();
        let v = if ones >= MOST_ONES {
            b.at += MOST_ONES as usize;
            b.take(width)
        } else {
            b.at += ones as usize + 1;
            if k == 1 {
                ones
            } else {
                // (1 + 9 + 24 bits can pass the 32 looked at)
                let low = if ones + 1 + k <= 32 { (w << (ones + 1)) >> (32 - k) } else { b.peek() >> (32 - k) };
                let v = ones * ((1 << k) - 1);
                if low >= 2 {
                    b.at += k as usize;
                    v + low - 1
                } else {
                    b.at += k as usize - 1;
                    v
                }
            }
        };
        // the sign is the lowest bit; after a run of zeros the value is not zero, so one less is stored
        let s = v.wrapping_add(after_run);
        out[i] = ((s >> 1) as i32) ^ -((s & 1) as i32);
        i += 1;
        differs |= v == 0xFFFF && after_run == 1;
        mean = if v > 0xFFFF || (ffmpeg && s > 0xFFFF) { 0xFFFF } else { pb.wrapping_mul(s).wrapping_add(mean).wrapping_sub(pb.wrapping_mul(mean) >> 9) };
        after_run = 0;
        if mean << 2 < 512 && i < n {
            let k = (mean.leading_zeros() - 24 + ((mean + 16) >> 6)).min(16);
            let w = b.peek();
            let ones = (!w).leading_zeros();
            let run = if ones >= MOST_ONES {
                b.at += MOST_ONES as usize;
                b.take(16)
            } else {
                b.at += ones as usize + 1;
                let low = (w << (ones + 1)) >> (32 - k);
                let v = ones * (((1 << k) - 1) & ((1 << kb) - 1));
                if low >= 2 {
                    b.at += k as usize;
                    v + low - 1
                } else {
                    b.at += k as usize - 1;
                    v
                }
            } as usize;
            let Some(zeros) = out.get_mut(i..i + run) else {
                b.at = usize::MAX / 2; // damaged: as if read past the end
                return differs;
            };
            zeros.fill(0);
            i += run;
            after_run = (run < 0xFFFF) as u32;
            mean = 0;
        }
    }
    differs
}

/// The lowest `32 - shift` bits as a signed number.
#[inline(always)]
fn wrap(v: i32, shift: u32) -> i32 {
    (v << shift) >> shift
}

/// Errors to samples, in place: each sample is the last one plus its error.
fn differences(x: &mut [i32], shift: u32) {
    for i in 1..x.len() {
        x[i] = wrap(x[i].wrapping_add(x[i - 1]), shift);
    }
}

/// Errors to samples, in place: an adaptive predictor of N earlier samples, whose weights step towards the sign of each
/// error. (N known when compiled: 4 and 8 are what encoders write.)
fn predict<const N: usize>(x: &mut [i32], weights: &mut [i32], quant: u32, shift: u32) {
    let w: &mut [i32; N] = weights.first_chunk_mut().expect("N weights");
    let half = 1i32 << (quant - 1);
    for i in N + 1..x.len() {
        let (before, rest) = x.split_at_mut(i);
        // before[0]: the sample the others are measured from; then the N earlier ones, oldest first (as w is kept)
        let h: &[i32; N] = before.last_chunk().expect("N samples");
        let top = before[i - N - 1];
        let mut d = [0i32; N];
        let mut sum = 0i32;
        for k in 0..N {
            d[k] = h[k].wrapping_sub(top);
            sum = sum.wrapping_add(w[k].wrapping_mul(d[k]));
        }
        let e = rest[0];
        rest[0] = wrap(e.wrapping_add(top).wrapping_add(sum.wrapping_add(half) >> quant), shift);
        if e == 0 {
            continue;
        }
        let sign = e.signum();
        let mut left = e;
        for k in 0..N {
            let s = d[k].signum() * sign;
            w[k] = (w[k] + s) as i16 as i32;
            left = left.wrapping_sub(((d[k].wrapping_mul(s)) >> quant).wrapping_mul(k as i32 + 1));
            if left.wrapping_mul(sign) <= 0 {
                break;
            }
        }
    }
}

/// The same for any number of weights.
fn predict_any(x: &mut [i32], w: &mut [i32], quant: u32, shift: u32) {
    let n = w.len();
    let half = if quant > 0 { 1i32 << (quant - 1) } else { 0 };
    for i in n + 1..x.len() {
        let top = x[i - n - 1];
        let sum = (0..n).fold(0i32, |s, k| s.wrapping_add(w[k].wrapping_mul(x[i - n + k].wrapping_sub(top))));
        let e = x[i];
        x[i] = wrap(e.wrapping_add(top).wrapping_add(sum.wrapping_add(half) >> quant), shift);
        let sign = e.signum();
        let mut left = e;
        for k in 0..n {
            if left.wrapping_mul(sign) <= 0 {
                break;
            }
            let d = x[i - n + k].wrapping_sub(top);
            let s = d.signum() * sign;
            w[k] = (w[k] + s) as i16 as i32;
            left = left.wrapping_sub((d.wrapping_mul(s) >> quant).wrapping_mul(k as i32 + 1));
        }
    }
}

/// One channel's way back from errors to samples.
#[derive(Default)]
struct Way {
    /// The errors were taken as differences once more.
    twice: bool,
    quant: u32,
    follow: u32,
    /// Oldest sample's first (the packet has them newest first).
    weights: Vec<i32>,
}

impl Way {
    fn read(b: &mut Bits) -> Way {
        let (mode, quant, follow, n) = (b.take(4), b.take(4), b.take(3), b.take(5));
        let mut weights: Vec<i32> = (0..n).map(|_| b.take(16) as i16 as i32).collect();
        weights.reverse();
        Way { twice: mode != 0, quant, follow, weights }
    }

    fn undo(&mut self, x: &mut [i32], shift: u32) {
        if self.twice {
            differences(x, shift);
        }
        let n = self.weights.len();
        if n == 0 {
            return;
        }
        // the first samples have too few before them: differences
        let first = if n == 31 { x.len() } else { x.len().min(n + 1) };
        differences(&mut x[..first], shift);
        match n {
            31 => {}
            4 if self.quant > 0 => predict::<4>(x, &mut self.weights, self.quant, shift),
            8 if self.quant > 0 => predict::<8>(x, &mut self.weights, self.quant, shift),
            _ => predict_any(x, &mut self.weights, self.quant, shift),
        }
    }
}

/// An ALAC decoder: packets stand alone, so it keeps nothing between them but its buffers.
pub struct Decoder {
    c: Cookie,
    /// The samples of one channel or two, and the low bits stored apart from them.
    x: [Vec<i32>; 2],
    low: Vec<u32>,
    /// The mean's rule for this try (`errors`), and whether the two rules differ on this packet.
    ffmpeg: bool,
    differs: bool,
}

impl Decoder {
    pub fn new(c: Cookie) -> Decoder {
        Decoder { c, x: Default::default(), low: Vec::new(), ffmpeg: false, differs: false }
    }

    /// Decodes one packet, appending its samples to `out` (interleaved in WAVE order, left-justified in 32 bits): the
    /// samples per channel, or None for a damaged one (nothing is appended).
    pub fn decode(&mut self, packet: &[u8], out: &mut Vec<i32>) -> Option<usize> {
        let at = out.len();
        (self.ffmpeg, self.differs) = (false, false);
        let mut n = self.packet(packet, out);
        if n.is_none_or(|n| !n.1) && self.differs {
            // read by Apple's rule the packet doesn't end where it should: FFmpeg's encoder wrote it (Windows' decoder
            // gives nothing for these)
            self.ffmpeg = true;
            let first = out.split_off(at);
            match self.packet(packet, out).filter(|n| n.1) {
                Some(better) => n = Some(better),
                None => {
                    out.truncate(at);
                    out.extend(first);
                }
            }
        }
        if n.is_none() {
            out.truncate(at);
        }
        n.map(|n| n.0)
    }

    /// The samples in the packet, and whether it ends right after them.
    fn packet(&mut self, packet: &[u8], out: &mut Vec<i32>) -> Option<(usize, bool)> {
        let mut b = Bits { d: packet, at: 0 };
        let channels = self.c.channels as usize;
        let order = wave_order(self.c.channels).0;
        let (at, mut frames, mut done) = (out.len(), 0, 0);
        while done < channels {
            match b.take(3) {
                kind @ (0 | 1 | 3) => {
                    // one channel, a pair, or the low frequencies
                    let pair = kind == 1;
                    let n = self.element(&mut b, pair)?;
                    if done == 0 {
                        frames = n;
                        out.resize(at + n * channels, 0);
                    } else if n != frames {
                        return None;
                    }
                    for x in &self.x[..1 + pair as usize] {
                        let to = order.iter().position(|&o| o == done)?;
                        out[at + to..].iter_mut().step_by(channels).zip(x).for_each(|(o, &v)| *o = v << (32 - self.c.bits));
                        done += 1;
                    }
                }
                4 => {
                    // data of another kind
                    b.take(4);
                    let aligned = b.take(1) == 1;
                    let mut n = b.take(8) as usize;
                    if n == 255 {
                        n += b.take(8) as usize;
                    }
                    if aligned {
                        b.at = b.at.next_multiple_of(8);
                    }
                    b.at += n * 8;
                }
                6 => {
                    // filling
                    let mut n = b.take(4) as usize;
                    if n == 15 {
                        n += b.take(8) as usize - 1;
                    }
                    b.at += n * 8;
                }
                _ => return None, // the end too soon, or an element no encoder writes
            }
            if b.over() {
                return None;
            }
        }
        Some((frames, b.take(3) == 7 && !b.over()))
    }

    /// One channel's element, or a pair's, into `x`: the samples in it.
    fn element(&mut self, b: &mut Bits, pair: bool) -> Option<usize> {
        let ch = 1 + pair as usize;
        b.take(4);
        if b.take(12) != 0 {
            return None;
        }
        let (partial, apart, plain) = (b.take(1) == 1, b.take(2) * 8, b.take(1) == 1);
        let n = if partial { b.take(32) } else { self.c.frame } as usize;
        if n == 0 || n > self.c.frame as usize || b.over() {
            return None;
        }
        for x in &mut self.x[..ch] {
            x.resize(n, 0);
        }
        let bits = self.c.bits;
        if plain {
            for i in 0..n {
                for x in &mut self.x[..ch] {
                    x[i] = b.take(bits) as i32;
                    x[i] = wrap(x[i], 32 - bits);
                }
            }
            return (!b.over()).then_some(n);
        }
        let width = (bits + pair as u32).checked_sub(apart).filter(|w| (1..=32).contains(w))?;
        let (mix_shift, mix) = (b.take(8), b.take(8) as i8 as i32);
        let mut ways: [Way; 2] = Default::default();
        for w in &mut ways[..ch] {
            *w = Way::read(b);
        }
        self.low.clear();
        if apart > 0 {
            if packet_left(b) < n * ch * apart as usize {
                return None;
            }
            self.low.extend((0..n * ch).map(|_| b.take(apart)));
        }
        let [pb, mb, kb] = self.c.tuning;
        for (x, w) in self.x[..ch].iter_mut().zip(&mut ways) {
            self.differs |= errors(b, x, [pb * w.follow / 4, mb, kb], width, self.ffmpeg);
            if b.over() {
                return None;
            }
            w.undo(x, 32 - width);
        }
        if pair && mix != 0 {
            if mix_shift > 31 {
                return None;
            }
            let (left, right) = self.x.split_at_mut(1);
            for (u, v) in left[0].iter_mut().zip(&mut right[0]) {
                let l = u.wrapping_add(*v).wrapping_sub(mix.wrapping_mul(*v) >> mix_shift);
                *v = l.wrapping_sub(*v);
                *u = l;
            }
        }
        if apart > 0 {
            for (k, x) in self.x[..ch].iter_mut().enumerate() {
                x.iter_mut().zip(self.low[k..].iter().step_by(ch)).for_each(|(v, &l)| *v = (*v << apart) | l as i32);
            }
        }
        Some(n)
    }
}

fn packet_left(b: &Bits) -> usize {
    (b.d.len() * 8).saturating_sub(b.at)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// FFmpeg's cookie of a 16-bit stereo 44.1 kHz file (its 'alac' box without version and flags).
    const FF16: [u8; 24] = [0, 0, 0x10, 0, 0, 0x10, 0x28, 0x0a, 0x0e, 2, 0, 0, 0, 0, 0x40, 4, 0, 0x15, 0x88, 0x80, 0, 0, 0xac, 0x44];

    #[test]
    fn cookies_read_as_ffmpeg_writes_them() {
        let c = parse(&FF16).unwrap();
        assert_eq!((c.frame, c.bits, c.channels, c.rate, c.data.len()), (4096, 16, 2, 44100, 24));
        // the same after the boxes some writers put before it
        let mut boxed = vec![0, 0, 0, 12, b'f', b'r', b'm', b'a', b'a', b'l', b'a', b'c', 0, 0, 0, 36, b'a', b'l', b'a', b'c', 0, 0, 0, 0];
        boxed.extend_from_slice(&FF16);
        assert_eq!(parse(&boxed).unwrap(), c);
        // a channel layout box after it goes along
        let mut chan = FF16.to_vec();
        chan.extend_from_slice(&[0, 0, 0, 24, b'c', b'h', b'a', b'n', 0, 0, 0, 0, 0, 0x65, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(parse(&chan).unwrap().data.len(), 48);
    }

    #[test]
    fn broken_cookies_are_refused_with_a_reason() {
        assert!(parse(&FF16[..23]).unwrap_err().contains("short"));
        let with = |i: usize, v: u8| {
            let mut c = FF16;
            c[i] = v;
            parse(&c)
        };
        assert!(with(4, 1).unwrap_err().contains("version"));
        assert!(with(5, 8).unwrap_err().contains("bits"));
        assert!(with(9, 0).unwrap_err().contains("channels"));
        assert!(with(9, 9).unwrap_err().contains("channels"));
        assert!(with(2, 0).unwrap_err().contains("frame length"));
        assert!(with(1, 2).unwrap_err().contains("frame length"));
        assert!(with(21, 0x10).unwrap_err().contains("Hz"));
        // the control: the cookie unchanged is taken
        assert!(with(5, 24).is_ok());
    }
}
