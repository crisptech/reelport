//! NAL units of a byte stream (Annex B) and of length-prefixed samples, and the emulation prevention bytes of a NAL
//! unit's payload (7.3.1, 7.4.2), remembering where they were (the entry points of slice data count them). From
//! pixport's HEVC decoder.

use super::{bad, Result};

/// Where the NAL units of a byte stream (Annex B) start and end (start codes and trailing zero bytes taken off).
pub fn annexb_units(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let n = data.len();
    let mut i = 0;
    let mut start: Option<usize> = None;
    fn push<'a>(data: &'a [u8], s: usize, mut e: usize, out: &mut Vec<&'a [u8]>) {
        while e > s && data[e - 1] == 0 {
            e -= 1; // trailing_zero_8bits and the zero_byte of a 4-byte start code
        }
        if e > s {
            out.push(&data[s..e]);
        }
    }
    while i + 2 < n {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            if let Some(s) = start {
                push(data, s, i, &mut out);
            }
            i += 3;
            start = Some(i);
        } else {
            i += 1;
        }
    }
    if let Some(s) = start {
        push(data, s, n, &mut out);
    }
    out
}

/// The NAL units of a length-prefixed sample (ISO/IEC 14496-15).
pub fn length_units(data: &[u8], size_len: usize) -> Result<Vec<&[u8]>> {
    let mut out = Vec::new();
    let mut i = 0;
    if !(1..=4).contains(&size_len) {
        return Err(bad("an HEVC sample's NAL unit length size is impossible"));
    }
    while i < data.len() {
        if i + size_len > data.len() {
            return Err(bad("an HEVC sample is cut short (a NAL unit length)"));
        }
        let mut len = 0usize;
        for k in 0..size_len {
            len = (len << 8) | data[i + k] as usize;
        }
        i += size_len;
        if len > data.len() - i {
            return Err(bad("an HEVC sample is cut short (a NAL unit runs past its end)"));
        }
        if len > 0 {
            out.push(&data[i..i + len]);
        }
        i += len;
    }
    Ok(out)
}

/// A NAL unit's payload without its emulation prevention bytes, and where those bytes were (offsets in the escaped
/// payload), which the entry points of slice data count.
pub fn unescape(payload: &[u8]) -> (Vec<u8>, Vec<usize>) {
    let mut out = Vec::with_capacity(payload.len());
    let mut removed = Vec::new();
    let mut zeros = 0;
    for (i, &b) in payload.iter().enumerate() {
        if zeros >= 2 && b == 3 {
            removed.push(i);
            zeros = 0;
            continue;
        }
        if b == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
        out.push(b);
    }
    (out, removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emulation_prevention_and_start_codes() {
        let (out, removed) = unescape(&[1, 0, 0, 3, 1, 0, 0, 3, 0, 3]);
        assert_eq!(out, vec![1, 0, 0, 1, 0, 0, 0, 3]);
        assert_eq!(removed, vec![3, 7]);
        let units = annexb_units(&[0, 0, 0, 1, 0x40, 1, 0, 0, 1, 0x42, 1, 0, 0]);
        assert_eq!(units, vec![&[0x40u8, 1][..], &[0x42u8, 1][..]]);
        let units = length_units(&[0, 2, 0x40, 1, 0, 1, 0x42], 2).unwrap();
        assert_eq!(units, vec![&[0x40u8, 1][..], &[0x42u8][..]]);
        assert!(length_units(&[0, 9, 1], 2).is_err());
    }
}
