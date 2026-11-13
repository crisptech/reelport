//! A bit reader for slice data and CAVLC residual decoding (9.2): coeff_token, levels, total_zeros and
//! run_before, with lookup tables built once from the code tables in `tables`.

use super::tables::*;
use super::Result;
use std::sync::OnceLock;

/// MSB-first bit reader over an RBSP (emulation prevention already removed). Reads past the end give zero
/// bits; `overrun` tells the caller the data ran out (checked after each macroblock).
pub struct Reader<'a> {
    d: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(d: &'a [u8], bit: usize) -> Self {
        Reader { d, pos: bit }
    }

    pub fn pos(&self) -> usize {
        self.pos
    }

    pub fn data(&self) -> &'a [u8] {
        self.d
    }

    pub fn overrun(&self) -> bool {
        self.pos > self.d.len() * 8
    }

    /// The next 32 bits (zeros past the end), without moving.
    #[inline]
    pub fn peek32(&self) -> u32 {
        let i = self.pos >> 3;
        let v = if i + 8 <= self.d.len() {
            u64::from_be_bytes([self.d[i], self.d[i + 1], self.d[i + 2], self.d[i + 3], self.d[i + 4], self.d[i + 5], self.d[i + 6], self.d[i + 7]])
        } else {
            let mut b = [0u8; 8];
            for (k, slot) in b.iter_mut().enumerate() {
                *slot = self.d.get(i + k).copied().unwrap_or(0);
            }
            u64::from_be_bytes(b)
        };
        ((v << (self.pos & 7)) >> 32) as u32
    }

    #[inline]
    pub fn skip(&mut self, n: u32) {
        self.pos += n as usize;
    }

    /// n bits (n <= 25).
    #[inline]
    pub fn u(&mut self, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        let v = self.peek32() >> (32 - n);
        self.pos += n as usize;
        v
    }

    #[inline]
    pub fn flag(&mut self) -> bool {
        self.u(1) == 1
    }

    pub fn ue(&mut self) -> Result<u32> {
        let p = self.peek32();
        let lz = p.leading_zeros();
        if lz < 16 {
            // fast path: the whole code is inside the 32 bits
            let len = 2 * lz + 1;
            self.pos += len as usize;
            return Ok((p >> (32 - len)) - 1);
        }
        if lz > 31 {
            return Err("damaged slice: an Exp-Golomb code is too long".into());
        }
        self.pos += lz as usize;
        let v = self.u(1 + lz.min(24)) as u64;
        let rest = if lz > 24 { self.u(lz - 24) as u64 } else { 0 };
        let v = if lz > 24 { (v << (lz - 24)) | rest } else { v };
        Ok((v - 1).min(u32::MAX as u64) as u32)
    }

    pub fn se(&mut self) -> Result<i32> {
        let k = self.ue()? as i64;
        Ok(if k % 2 == 1 { (k + 1) / 2 } else { -(k / 2) } as i32)
    }

    /// te(v) with the given range (9.1.1).
    pub fn te(&mut self, range: u32) -> Result<u32> {
        if range > 1 {
            self.ue()
        } else {
            Ok(!self.flag() as u32)
        }
    }

    pub fn byte_align(&mut self) {
        self.pos = (self.pos + 7) & !7;
    }

    /// more_rbsp_data(): is anything left before the rbsp_stop_one_bit?
    pub fn more_rbsp_data(&self) -> bool {
        let last = match self.d.iter().rposition(|&b| b != 0) {
            Some(i) => i * 8 + 7 - self.d[i].trailing_zeros() as usize,
            None => return false,
        };
        self.pos < last
    }
}

/// A lookup table for a prefix code: indexed by the next `bits` bits, giving (length, symbol); length 0 for
/// bit patterns that are not a code.
pub struct Vlc {
    bits: u32,
    table: Vec<(u8, u8)>,
}

impl Vlc {
    pub fn new(codes: &[(&str, u8)]) -> Vlc {
        let bits = codes.iter().map(|c| c.0.len()).max().unwrap_or(1) as u32;
        let mut table = vec![(0u8, 0u8); 1 << bits];
        for &(code, sym) in codes {
            let len = code.len() as u32;
            let v = u32::from_str_radix(code, 2).unwrap_or(0);
            let base = (v << (bits - len)) as usize;
            for e in &mut table[base..base + (1 << (bits - len))] {
                *e = (len as u8, sym);
            }
        }
        Vlc { bits, table }
    }

    #[inline]
    pub fn read(&self, r: &mut Reader) -> Result<u8> {
        let (len, sym) = self.table[(r.peek32() >> (32 - self.bits)) as usize];
        if len == 0 {
            return Err("damaged slice: not a valid variable length code".into());
        }
        r.skip(len as u32);
        Ok(sym)
    }
}

struct Tables {
    coeff_token: [Vlc; 4],
    total_zeros: Vec<Vlc>,
    total_zeros_cdc: Vec<Vlc>,
    run_before: Vec<Vlc>,
}

fn tables() -> &'static Tables {
    static T: OnceLock<Tables> = OnceLock::new();
    T.get_or_init(|| {
        let token = |codes: &[&str]| -> Vlc {
            let v: Vec<(&str, u8)> = codes
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    let (tc, t1) = coeff_token_pair(i);
                    (*c, tc << 2 | t1)
                })
                .collect();
            Vlc::new(&v)
        };
        let list = |codes: &[&str]| -> Vlc {
            let v: Vec<(&str, u8)> = codes.iter().enumerate().map(|(i, c)| (*c, i as u8)).collect();
            Vlc::new(&v)
        };
        Tables {
            coeff_token: [token(&COEFF_TOKEN_0), token(&COEFF_TOKEN_2), token(&COEFF_TOKEN_4), token(&COEFF_TOKEN_CDC)],
            total_zeros: TOTAL_ZEROS.iter().map(|t| list(t)).collect(),
            total_zeros_cdc: TOTAL_ZEROS_CDC.iter().map(|t| list(t)).collect(),
            run_before: RUN_BEFORE.iter().map(|t| list(t)).collect(),
        }
    })
}

/// Makes sure the lookup tables exist (so the first slice does not pay for them).
pub fn warm() {
    tables();
}

/// residual_block_cavlc (7.3.5.3.2 with 9.2): decodes one block's coefficients into `coef` (indices
/// start..=end of the coefficient list, which the caller has zeroed). `nc` is -1 for chroma DC. Returns
/// TotalCoeff.
pub fn residual_block(r: &mut Reader, nc: i32, start: usize, end: usize, max: usize, coef: &mut [i32]) -> Result<u8> {
    let t = tables();
    let tok = if nc == -1 {
        t.coeff_token[3].read(r)?
    } else if nc < 2 {
        t.coeff_token[0].read(r)?
    } else if nc < 4 {
        t.coeff_token[1].read(r)?
    } else if nc < 8 {
        t.coeff_token[2].read(r)?
    } else {
        let v = r.u(6);
        if v == 3 {
            0
        } else {
            let tc = (v >> 2) + 1;
            let t1 = v & 3;
            if t1 > tc {
                return Err("damaged slice: bad coeff_token".into());
            }
            (tc << 2 | t1) as u8
        }
    };
    let (tc, t1) = ((tok >> 2) as usize, (tok & 3) as usize);
    if tc == 0 {
        return Ok(0);
    }
    let n = end + 1 - start;
    if tc > n || tc > max {
        return Err("damaged slice: more coefficients than the block holds".into());
    }
    let mut level = [0i32; 16];
    let mut suffix_len: u32 = if tc > 10 && t1 < 3 { 1 } else { 0 };
    for (i, lv) in level.iter_mut().enumerate().take(tc) {
        if i < t1 {
            *lv = 1 - 2 * r.u(1) as i32;
            continue;
        }
        let prefix = r.peek32().leading_zeros();
        if prefix > 25 {
            return Err("damaged slice: level_prefix too long".into());
        }
        r.skip(prefix + 1);
        let mut code: i32 = (prefix.min(15) << suffix_len) as i32;
        if suffix_len > 0 || prefix >= 14 {
            let size = if prefix == 14 && suffix_len == 0 {
                4
            } else if prefix >= 15 {
                prefix - 3
            } else {
                suffix_len
            };
            if size > 0 {
                code += r.u(size) as i32;
            }
        }
        if prefix >= 15 && suffix_len == 0 {
            code += 15;
        }
        if prefix >= 16 {
            code += (1 << (prefix - 3)) - 4096;
        }
        if i == t1 && t1 < 3 {
            code += 2;
        }
        *lv = if code % 2 == 0 { (code + 2) >> 1 } else { (-code - 1) >> 1 };
        if suffix_len == 0 {
            suffix_len = 1;
        }
        if lv.unsigned_abs() > (3 << (suffix_len - 1)) && suffix_len < 6 {
            suffix_len += 1;
        }
    }
    let mut zeros_left = if tc < n {
        if max == 4 {
            t.total_zeros_cdc.get(tc - 1).ok_or("damaged slice: bad chroma DC count")?.read(r)? as usize
        } else {
            t.total_zeros[tc - 1].read(r)? as usize
        }
    } else {
        0
    };
    if zeros_left + tc > n {
        return Err("damaged slice: total_zeros too large".into());
    }
    let mut run = [0usize; 16];
    for rv in run.iter_mut().take(tc - 1) {
        if zeros_left == 0 {
            break;
        }
        let v = t.run_before[zeros_left.min(7) - 1].read(r)? as usize;
        if v > zeros_left {
            return Err("damaged slice: run_before too large".into());
        }
        *rv = v;
        zeros_left -= v;
    }
    run[tc - 1] = zeros_left;
    let mut k: isize = -1;
    for i in (0..tc).rev() {
        k += run[i] as isize + 1;
        coef[start + k as usize] = level[i];
    }
    Ok(tc as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bits(s: &str) -> Vec<u8> {
        let mut v = vec![0u8; s.len().div_ceil(8) + 8];
        for (i, c) in s.bytes().enumerate() {
            if c == b'1' {
                v[i / 8] |= 0x80 >> (i % 8);
            }
        }
        v
    }

    #[test]
    fn exp_golomb_and_te() {
        let d = bits("101001100100001010001111");
        let mut r = Reader::new(&d, 0);
        assert_eq!((r.ue().unwrap(), r.ue().unwrap(), r.ue().unwrap(), r.ue().unwrap(), r.ue().unwrap()), (0, 1, 2, 3, 4));
        assert_eq!(r.ue().unwrap(), 14);
        let d = bits("10");
        let mut r = Reader::new(&d, 0);
        assert_eq!((r.te(1).unwrap(), r.te(1).unwrap()), (0, 1));
        let d = [0u8; 8];
        assert!(Reader::new(&d, 0).ue().is_err());
    }

    /// A block worked by hand from 9.2: coeff_token (nC 0) for TotalCoeff 5, TrailingOnes 3 is 0000100;
    /// trailing ones signs 0 1 1 (+1 -1 -1); levels: level_prefix 1 (suffixLength 0, first non-trailing
    /// level with TrailingOnes 3: levelCode 1 -> -1)... chosen so every step of the level rules runs.
    #[test]
    fn residual_block_by_hand() {
        // TotalCoeff 2, TrailingOnes 1 (nC 0): 000100; sign 0 (+1); level: prefix 0 -> "1": levelCode 0,
        // +2 (i == TrailingOnes < 3) -> 2 -> level 2; total_zeros (tc 2) 3 -> "100"; run_before zl 3: 1 -> "10"
        let d = bits(concat!("000100", "0", "1", "100", "10"));
        let mut r = Reader::new(&d, 0);
        let mut c = [0i32; 16];
        assert_eq!(residual_block(&mut r, 0, 0, 15, 16, &mut c).unwrap(), 2);
        // levels in reverse scan: level[0] = +1 (highest frequency), level[1] = 2; runs: run[0] = 1, run[1] = 2
        // coefficient 0+2 = index 2 gets level[1]=2, then index 2+1+1 = 4 gets +1
        assert_eq!(&c[..6], &[0, 0, 2, 0, 1, 0]);
        assert_eq!(r.pos(), 6 + 1 + 1 + 3 + 2);
    }
}
