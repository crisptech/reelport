//! What reelport reads of ALAC (Apple Lossless) itself: the magic cookie that configures the decoder (the
//! decoding is Windows' ALAC decoder, `mf.rs`).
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
    Ok(Cookie { frame, bits, channels, rate, data })
}

/// Windows' ALAC decoder gives the channels in ALAC's own order (centre first), not in WAVE order. Per channel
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
