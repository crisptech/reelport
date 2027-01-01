//! Audio IFF 1.3 and uncompressed AIFF-C (Apple Computer, Common and Sound Data chunks).
//! Only the location of the samples is needed. Like WAV they can be read and sought a block at a time.

use super::wav::{Pcm, Result, Wav};
use std::io::{Read, Seek, SeekFrom};

// The 80-bit extended rate has an explicit integer bit. Reelport uses whole Hz.
fn sample_rate(d: &[u8]) -> Result<u32> {
    let exponent = u16::from_be_bytes([d[0], d[1]]) as i32 - 16383;
    let mantissa = u64::from_be_bytes(d[2..10].try_into().unwrap());
    if !(0..20).contains(&exponent) || mantissa >> 63 == 0 {
        return Err("damaged AIFF file: invalid sample rate".into());
    }
    let rate = (mantissa as f64 * 2.0_f64.powi(exponent - 63)).round() as u32;
    if rate > 768_000 {
        return Err(format!("AIFF sample rate {rate} Hz is not supported"));
    }
    Ok(rate)
}

struct Common {
    channels: u32,
    frames: u32,
    bits: u32,
    rate: u32,
    pcm: Pcm,
}

fn common(r: &mut impl Read, size: u64, aifc: bool) -> Result<Common> {
    let mut d = [0u8; 23];
    let need = if aifc { 23 } else { 18 };
    if size < need as u64 || r.read_exact(&mut d[..need]).is_err() {
        return Err("damaged AIFF file: the COMM chunk is short".into());
    }
    let channels = u16::from_be_bytes([d[0], d[1]]) as u32;
    let frames = u32::from_be_bytes(d[2..6].try_into().unwrap());
    let bits = u16::from_be_bytes([d[6], d[7]]) as u32;
    let rate = sample_rate(&d[8..])?;
    if !(1..=32).contains(&channels) {
        return Err(format!("AIFF with {channels} channels is not supported"));
    }
    // The compression name is a Pascal string. Only the four-character code selects the decoder.
    if aifc && 23 + d[22] as u64 > size {
        return Err("damaged AIFF-C file: short compression name".into());
    }
    let code = if aifc { &d[18..22] } else { b"NONE" };
    let (float, big_endian) = match code {
        b"NONE" | b"twos" => (false, true),
        b"sowt" => (false, false),
        b"fl32" | b"FL32" if bits == 32 => (true, true),
        b"fl64" | b"FL64" if bits == 64 => (true, true),
        _ => return Err(format!("AIFF-C compression {:?} with {bits}-bit samples is not supported", String::from_utf8_lossy(code))),
    };
    if !float && !(1..=32).contains(&bits) {
        return Err(format!("AIFF with {bits}-bit integer samples is not supported"));
    }
    // Non-byte widths are left justified, e.g. 20 bits occupy the top 20 bits of three bytes.
    let pcm = Pcm { bits: bits.next_multiple_of(8), float, big_endian };
    Ok(Common { channels, frames, bits, rate, pcm })
}

/// The contiguous PCM span, container name and significant bits per sample.
pub(super) fn read<R: Read + Seek>(r: &mut R) -> Result<(Wav, &'static str, u32)> {
    let len = r.seek(SeekFrom::End(0)).map_err(|e| format!("can't read the file: {e}"))?;
    r.seek(SeekFrom::Start(0)).map_err(|e| format!("can't read the file: {e}"))?;
    let mut head = [0u8; 12];
    r.read_exact(&mut head).map_err(|_| "not an AIFF file")?;
    let aifc = &head[8..] == b"AIFC";
    if &head[..4] != b"FORM" || (!aifc && &head[8..] != b"AIFF") {
        return Err("not an AIFF file".into());
    }
    let end = 8 + u32::from_be_bytes(head[4..8].try_into().unwrap()) as u64;
    if end < 12 || end > len {
        return Err("damaged AIFF file: invalid FORM size".into());
    }

    let (mut fmt, mut sound) = (None, None);
    let mut pos = 12;
    while pos < end {
        r.seek(SeekFrom::Start(pos)).map_err(|e| format!("can't read the file: {e}"))?;
        let mut h = [0u8; 8];
        if end - pos < 8 || r.read_exact(&mut h).is_err() {
            return Err("damaged AIFF file: short chunk header".into());
        }
        let size = u32::from_be_bytes(h[4..].try_into().unwrap()) as u64;
        let body = pos + 8;
        pos = body + size + (size & 1);
        if pos > end {
            return Err("damaged AIFF file: chunk extends past FORM".into());
        }
        match &h[..4] {
            b"COMM" => {
                if fmt.is_some() {
                    return Err("damaged AIFF file: two COMM chunks".into());
                }
                fmt = Some(common(r, size, aifc)?);
            }
            b"SSND" => {
                if sound.is_some() {
                    return Err("damaged AIFF file: two SSND chunks".into());
                }
                let mut prefix = [0u8; 8];
                if size < 8 || r.read_exact(&mut prefix).is_err() {
                    return Err("damaged AIFF file: the SSND chunk is short".into());
                }
                let offset = u32::from_be_bytes(prefix[..4].try_into().unwrap()) as u64;
                if offset > size - 8 {
                    return Err("damaged AIFF file: offset past the SSND chunk".into());
                }
                sound = Some((body + 8 + offset, size - 8 - offset));
            }
            _ => {}
        }
    }
    // Either chunk may come first. Block alignment can leave unused bytes after the last frame.
    let c = fmt.ok_or("damaged AIFF file: no COMM chunk")?;
    let (data, available) = match sound {
        Some(s) => s,
        None if c.frames == 0 => (end, 0),
        None => return Err("damaged AIFF file: no SSND chunk".into()),
    };
    let len = c.frames as u64 * c.channels as u64 * c.pcm.bytes() as u64;
    if len > available {
        return Err("damaged AIFF file: fewer sample frames than COMM declares".into());
    }
    let w = Wav { pcm: c.pcm, rate: c.rate, channels: c.channels, mask: 0, data, len, rf64: false };
    Ok((w, if aifc { "AIFF-C" } else { "AIFF" }, c.bits))
}
