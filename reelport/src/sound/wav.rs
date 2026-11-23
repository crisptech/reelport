//! WAV: RIFF and RF64/BW64 (the ds64 chunk) with PCM of 8, 16, 24 and 32 bits, 32- and 64-bit floats, and
//! WAVE_FORMAT_EXTENSIBLE with its channel mask; and the PCM sample conversions shared with Matroska. Portable.

use std::io::{Read, Seek, SeekFrom};

pub type Result<T> = std::result::Result<T, String>;

/// How PCM samples are stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pcm {
    /// Bits per sample in the file (8, 16, 24, 32 or 64).
    pub bits: u32,
    pub float: bool,
    pub big_endian: bool,
}

impl Pcm {
    pub fn bytes(&self) -> usize {
        (self.bits / 8) as usize
    }

    /// Integer samples to 32-bit left-justified values (8-bit samples are unsigned, as WAV stores them).
    pub fn to_i32(&self, d: &[u8], out: &mut Vec<i32>) {
        let w = self.bytes();
        let n = d.len() / w;
        out.reserve(n);
        let be = self.big_endian;
        match w {
            1 => out.extend(d.iter().map(|&b| ((b as i32) - 128) << 24)),
            2 => out.extend(d.as_chunks::<2>().0.iter().map(|c| (if be { i16::from_be_bytes([c[0], c[1]]) } else { i16::from_le_bytes([c[0], c[1]]) } as i32) << 16)),
            3 => out.extend(d.as_chunks::<3>().0.iter().map(|c| if be { i32::from_be_bytes([c[0], c[1], c[2], 0]) } else { i32::from_le_bytes([0, c[0], c[1], c[2]]) })),
            _ => out.extend(d.as_chunks::<4>().0.iter().map(|c| if be { i32::from_be_bytes([c[0], c[1], c[2], c[3]]) } else { i32::from_le_bytes([c[0], c[1], c[2], c[3]]) })),
        }
    }

    /// Float samples to f32 (64-bit floats are rounded to the nearest f32).
    pub fn to_f32(&self, d: &[u8], out: &mut Vec<f32>) {
        let be = self.big_endian;
        if self.bits == 64 {
            out.extend(d.as_chunks::<8>().0.iter().map(|c| {
                let a = *c;
                (if be { f64::from_be_bytes(a) } else { f64::from_le_bytes(a) }) as f32
            }));
        } else {
            out.extend(d.as_chunks::<4>().0.iter().map(|c| {
                let a = *c;
                if be {
                    f32::from_be_bytes(a)
                } else {
                    f32::from_le_bytes(a)
                }
            }));
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Wav {
    pub pcm: Pcm,
    pub rate: u32,
    pub channels: u32,
    /// The channel mask (WAVE_FORMAT_EXTENSIBLE), 0 when the file gives none.
    pub mask: u32,
    /// File offset and length of the sample data.
    pub data: u64,
    pub len: u64,
    pub rf64: bool,
}

impl Wav {
    pub fn frame_bytes(&self) -> u64 {
        self.pcm.bytes() as u64 * self.channels as u64
    }
}

fn u16le(d: &[u8], p: usize) -> u16 {
    u16::from_le_bytes([d[p], d[p + 1]])
}
fn u32le(d: &[u8], p: usize) -> u32 {
    u32::from_le_bytes(d[p..p + 4].try_into().unwrap())
}

/// KSDATAFORMAT_SUBTYPE_PCM and _IEEE_FLOAT end in these 14 octets after the format code.
const SUBTYPE_TAIL: [u8; 14] = [0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71];

pub(crate) fn parse_fmt(f: &[u8]) -> Result<(Pcm, u32, u32, u32)> {
    if f.len() < 16 {
        return Err("damaged WAV file: the fmt chunk is short".into());
    }
    let mut tag = u16le(f, 0);
    let channels = u16le(f, 2) as u32;
    let rate = u32le(f, 4);
    let align = u16le(f, 12) as u32;
    let bits = u16le(f, 14) as u32;
    let mut mask = 0;
    if tag == 0xFFFE {
        if f.len() < 40 {
            return Err("damaged WAV file: WAVE_FORMAT_EXTENSIBLE without its extension".into());
        }
        mask = u32le(f, 20);
        if f[26..40] != SUBTYPE_TAIL {
            return Err("WAV with a sub-format reelport does not decode".into());
        }
        tag = u16le(f, 24);
    }
    let float = match tag {
        1 => false,
        3 => true,
        t => return Err(format!("WAV format {t:#06x} is not supported (PCM and IEEE float are)")),
    };
    let ok_bits = if float { matches!(bits, 32 | 64) } else { matches!(bits, 8 | 16 | 24 | 32) };
    if !ok_bits {
        return Err(format!("WAV with {bits}-bit {} samples is not supported", if float { "float" } else { "integer" }));
    }
    if channels == 0 || channels > 32 || rate == 0 || align != channels * bits / 8 {
        return Err("damaged WAV file: the fmt chunk's values do not agree".into());
    }
    if mask.count_ones() != channels {
        mask = 0;
    }
    Ok((Pcm { bits, float, big_endian: false }, rate, channels, mask))
}

/// Reads the chunks up to the sample data.
pub fn read<R: Read + Seek>(r: &mut R) -> Result<Wav> {
    let len = r.seek(SeekFrom::End(0)).map_err(|e| format!("can't read the file: {e}"))?;
    r.seek(SeekFrom::Start(0)).map_err(|e| format!("can't read the file: {e}"))?;
    let mut head = [0u8; 12];
    r.read_exact(&mut head).map_err(|_| "not a WAV file")?;
    let rf64 = match &head[0..4] {
        b"RIFF" => false,
        b"RF64" | b"BW64" => true,
        _ => return Err("not a WAV file".into()),
    };
    if &head[8..12] != b"WAVE" {
        return Err("not a WAV file (no WAVE form)".into());
    }
    let mut pos = 12u64;
    let mut fmt = None;
    let mut ds64_data = None;
    for _ in 0..10_000 {
        if pos + 8 > len {
            break;
        }
        let mut ch = [0u8; 8];
        r.seek(SeekFrom::Start(pos)).map_err(|e| format!("can't read the file: {e}"))?;
        r.read_exact(&mut ch).map_err(|e| format!("can't read the file: {e}"))?;
        let id = [ch[0], ch[1], ch[2], ch[3]];
        let mut size = u32le(&ch, 4) as u64;
        let body = pos + 8;
        match &id {
            b"ds64" if rf64 => {
                let mut d = [0u8; 24];
                r.read_exact(&mut d).map_err(|_| "damaged WAV file: the ds64 chunk is short")?;
                ds64_data = Some(u64::from_le_bytes(d[8..16].try_into().unwrap()));
            }
            b"fmt " => {
                if size > 4096 {
                    return Err("damaged WAV file: the fmt chunk is too large".into());
                }
                let mut d = vec![0u8; size as usize];
                r.read_exact(&mut d).map_err(|_| "damaged WAV file: the fmt chunk is short")?;
                fmt = Some(parse_fmt(&d)?);
            }
            b"data" => {
                let (pcm, rate, channels, mask) = fmt.ok_or("damaged WAV file: the data chunk comes before the fmt chunk")?;
                if size == 0xFFFF_FFFF && rf64 {
                    size = ds64_data.ok_or("damaged RF64 file: no ds64 chunk")?;
                }
                let fb = pcm.bytes() as u64 * channels as u64;
                // a data chunk longer than the file (a recording cut short): what is there
                let size = size.min(len - body);
                let size = size - size % fb;
                return Ok(Wav { pcm, rate, channels, mask, data: body, len: size, rf64 });
            }
            _ => {}
        }
        pos = body + size + (size & 1);
    }
    Err("damaged WAV file: no data chunk".into())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Cursor;

    pub fn file(tag: u16, channels: u16, rate: u32, bits: u16, mask: Option<u32>, data: &[u8]) -> Vec<u8> {
        let mut fmt = Vec::new();
        let ext = mask.is_some();
        fmt.extend_from_slice(&(if ext { 0xFFFEu16 } else { tag }).to_le_bytes());
        fmt.extend_from_slice(&channels.to_le_bytes());
        fmt.extend_from_slice(&rate.to_le_bytes());
        fmt.extend_from_slice(&(rate * channels as u32 * bits as u32 / 8).to_le_bytes());
        fmt.extend_from_slice(&(channels * bits / 8).to_le_bytes());
        fmt.extend_from_slice(&bits.to_le_bytes());
        if let Some(m) = mask {
            fmt.extend_from_slice(&22u16.to_le_bytes());
            fmt.extend_from_slice(&bits.to_le_bytes());
            fmt.extend_from_slice(&m.to_le_bytes());
            fmt.extend_from_slice(&tag.to_le_bytes());
            fmt.extend_from_slice(&SUBTYPE_TAIL);
        }
        let mut d = b"RIFF\0\0\0\0WAVE".to_vec();
        d.extend_from_slice(b"LIST\x04\0\0\0abcd");
        d.extend_from_slice(b"fmt ");
        d.extend_from_slice(&(fmt.len() as u32).to_le_bytes());
        d.extend_from_slice(&fmt);
        d.extend_from_slice(b"data");
        d.extend_from_slice(&(data.len() as u32).to_le_bytes());
        d.extend_from_slice(data);
        let n = d.len() as u32 - 8;
        d[4..8].copy_from_slice(&n.to_le_bytes());
        d
    }

    #[test]
    fn riff_extensible_and_rf64_headers() {
        let w = read(&mut Cursor::new(file(1, 2, 44100, 16, None, &[0; 8]))).unwrap();
        assert_eq!((w.rate, w.channels, w.pcm.bits, w.pcm.float, w.len, w.mask), (44100, 2, 16, false, 8, 0));
        let w = read(&mut Cursor::new(file(3, 6, 48000, 32, Some(0x3F), &[0; 48]))).unwrap();
        assert_eq!((w.channels, w.pcm.float, w.mask), (6, true, 0x3F));
        // RF64: the data size comes from ds64
        let mut d = b"RF64\xff\xff\xff\xffWAVE".to_vec();
        d.extend_from_slice(b"ds64\x1c\0\0\0");
        d.extend_from_slice(&0u64.to_le_bytes());
        d.extend_from_slice(&6u64.to_le_bytes());
        d.extend_from_slice(&3u64.to_le_bytes());
        d.extend_from_slice(&0u32.to_le_bytes());
        let f = file(1, 1, 8000, 16, None, &[]);
        d.extend_from_slice(&f[24..24 + 24]);
        d.extend_from_slice(b"data\xff\xff\xff\xff");
        d.extend_from_slice(&[1, 0, 2, 0, 3, 0]);
        let w = read(&mut Cursor::new(d)).unwrap();
        assert!(w.rf64);
        assert_eq!(w.len, 6);
        assert!(read(&mut Cursor::new(file(2, 2, 44100, 16, None, &[0; 8]))).is_err());
    }

    #[test]
    fn pcm_conversions() {
        let mut out = Vec::new();
        Pcm { bits: 8, float: false, big_endian: false }.to_i32(&[0, 128, 255], &mut out);
        assert_eq!(out, vec![i32::MIN, 0, 127 << 24]);
        out.clear();
        Pcm { bits: 24, float: false, big_endian: false }.to_i32(&[0x01, 0x02, 0x83], &mut out);
        assert_eq!(out, vec![0x8302_0100u32 as i32]);
        out.clear();
        Pcm { bits: 16, float: false, big_endian: true }.to_i32(&[0x80, 0x01], &mut out);
        assert_eq!(out, vec![0x8001_0000u32 as i32]);
        let mut f = Vec::new();
        Pcm { bits: 64, float: true, big_endian: false }.to_f32(&0.5f64.to_le_bytes(), &mut f);
        assert_eq!(f, vec![0.5]);
    }
}
