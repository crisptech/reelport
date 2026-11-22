//! The range decoder of RFC 6716 section 4.1, with the raw bits read from the end of the frame (4.1.4) and
//! the bit-usage counters of 4.1.6.

const SYM_BITS: u32 = 8;
const CODE_BITS: i32 = 32;
const SYM_MAX: u32 = (1 << SYM_BITS) - 1;
const CODE_TOP: u32 = 1 << (CODE_BITS - 1);
const CODE_BOT: u32 = CODE_TOP >> SYM_BITS;
const CODE_EXTRA: u32 = ((CODE_BITS - 2) % SYM_BITS as i32 + 1) as u32;
/// 1/8 bit resolution of `tell_frac`.
pub const BITRES: i32 = 3;

/// The number of bits needed to write `v` (0 for 0).
#[inline]
pub fn ilog(v: u32) -> i32 {
    32 - v.leading_zeros() as i32
}

pub struct Dec<'a> {
    buf: &'a [u8],
    /// Octets the decoder may use (shrunk when a redundant frame sits at the end).
    pub storage: u32,
    end_offs: u32,
    end_window: u32,
    nend_bits: i32,
    pub nbits_total: i32,
    offs: u32,
    pub rng: u32,
    val: u32,
    ext: u32,
    rem: u32,
    pub error: bool,
}

impl<'a> Dec<'a> {
    pub fn new(buf: &'a [u8]) -> Dec<'a> {
        let mut d = Dec {
            buf,
            storage: buf.len() as u32,
            end_offs: 0,
            end_window: 0,
            nend_bits: 0,
            nbits_total: CODE_BITS + 1 - ((CODE_BITS - CODE_EXTRA as i32) / SYM_BITS as i32) * SYM_BITS as i32,
            offs: 0,
            rng: 1 << CODE_EXTRA,
            val: 0,
            ext: 0,
            rem: 0,
            error: false,
        };
        d.rem = d.read_byte();
        d.val = d.rng - 1 - (d.rem >> (SYM_BITS - CODE_EXTRA));
        d.normalize();
        d
    }

    #[inline]
    fn read_byte(&mut self) -> u32 {
        if self.offs < self.storage {
            let b = self.buf[self.offs as usize];
            self.offs += 1;
            b as u32
        } else {
            0
        }
    }

    #[inline]
    fn read_byte_from_end(&mut self) -> u32 {
        if self.end_offs < self.storage {
            self.end_offs += 1;
            self.buf[(self.storage - self.end_offs) as usize] as u32
        } else {
            0
        }
    }

    #[inline]
    fn normalize(&mut self) {
        while self.rng <= CODE_BOT {
            self.nbits_total += SYM_BITS as i32;
            self.rng <<= SYM_BITS;
            let mut sym = self.rem;
            self.rem = self.read_byte();
            sym = ((sym << SYM_BITS) | self.rem) >> (SYM_BITS - CODE_EXTRA);
            self.val = ((self.val << SYM_BITS).wrapping_add(SYM_MAX & !sym)) & (CODE_TOP - 1);
        }
    }

    /// The cumulative frequency of the next symbol out of `ft` (4.1.2); `update` must follow.
    #[inline]
    pub fn decode(&mut self, ft: u32) -> u32 {
        self.ext = self.rng / ft;
        let s = self.val / self.ext;
        ft - (s + 1).min(ft)
    }

    #[inline]
    pub fn decode_bin(&mut self, bits: u32) -> u32 {
        self.ext = self.rng >> bits;
        let s = self.val / self.ext;
        (1 << bits) - (s + 1).min(1 << bits)
    }

    #[inline]
    pub fn update(&mut self, fl: u32, fh: u32, ft: u32) {
        let s = self.ext.wrapping_mul(ft - fh);
        self.val = self.val.wrapping_sub(s);
        self.rng = if fl > 0 { self.ext.wrapping_mul(fh - fl) } else { self.rng.wrapping_sub(s) };
        self.normalize();
    }

    /// A bit that is one with probability 1/2^logp (4.1.3.1).
    #[inline]
    pub fn bit_logp(&mut self, logp: u32) -> bool {
        let r = self.rng;
        let d = self.val;
        let s = r >> logp;
        let ret = d < s;
        if !ret {
            self.val = d - s;
        }
        self.rng = if ret { s } else { r - s };
        self.normalize();
        ret
    }

    /// A symbol from an inverse cumulative table in 1/2^ftb units (4.1.3.3).
    #[inline]
    pub fn icdf(&mut self, icdf: &[u8], ftb: u32) -> usize {
        let mut s = self.rng;
        let d = self.val;
        let r = s >> ftb;
        let mut ret = 0usize;
        let mut t;
        loop {
            t = s;
            // a table always ends in 0, so the search stops at its end
            s = r.wrapping_mul(*icdf.get(ret).unwrap_or(&0) as u32);
            if d >= s || ret + 1 >= icdf.len() {
                break;
            }
            ret += 1;
        }
        self.val = d.wrapping_sub(s);
        self.rng = t.wrapping_sub(s);
        self.normalize();
        ret
    }

    /// A uniformly distributed integer in [0, ft) (4.1.5).
    pub fn uint(&mut self, ft: u32) -> u32 {
        debug_assert!(ft > 1);
        let ft1 = ft - 1;
        let mut ftb = ilog(ft1);
        if ftb > 8 {
            ftb -= 8;
            let f = (ft1 >> ftb) + 1;
            let s = self.decode(f);
            self.update(s, s + 1, f);
            let t = (s << ftb) | self.bits(ftb as u32);
            if t <= ft1 {
                return t;
            }
            self.error = true;
            ft1
        } else {
            let s = self.decode(ft);
            self.update(s, s + 1, ft);
            s
        }
    }

    /// Raw bits from the end of the frame (4.1.4).
    pub fn bits(&mut self, bits: u32) -> u32 {
        let mut window = self.end_window;
        let mut available = self.nend_bits;
        if (available as u32) < bits {
            loop {
                window |= self.read_byte_from_end() << available;
                available += SYM_BITS as i32;
                if available > 32 - SYM_BITS as i32 {
                    break;
                }
            }
        }
        let ret = if bits >= 32 { window } else { window & ((1u32 << bits) - 1) };
        window = if bits >= 32 { 0 } else { window >> bits };
        available -= bits as i32;
        self.end_window = window;
        self.nend_bits = available;
        self.nbits_total += bits as i32;
        ret
    }

    /// Whole bits used so far, rounded up (4.1.6.1).
    #[inline]
    pub fn tell(&self) -> i32 {
        self.nbits_total - ilog(self.rng)
    }

    /// Bits used so far in 1/8 bits (4.1.6.2).
    pub fn tell_frac(&self) -> i32 {
        let nbits = (self.nbits_total as u32) << BITRES;
        let mut l = ilog(self.rng);
        let mut r = self.rng >> (l - 16);
        for _ in 0..BITRES {
            r = (r * r) >> 15;
            let b = (r >> 16) as i32;
            l = (l << 1) | b;
            r >>= b;
        }
        nbits.wrapping_sub(l as u32) as i32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_decoder_has_used_one_bit_and_reads_zeros_past_the_end() {
        let mut d = Dec::new(&[]);
        assert_eq!(d.tell(), 1);
        assert_eq!(d.tell_frac(), 8);
        assert_eq!(d.bits(7), 0);
        assert!(!d.bit_logp(1) || d.rng > 0);
        let mut d = Dec::new(&[0xFF, 0x00, 0x80]);
        // the last octet holds the raw bits, least significant first
        assert_eq!(d.bits(8), 0x80);
        assert_eq!(d.tell(), 9);
    }

    #[test]
    fn uint_stays_in_range_on_any_input() {
        for seed in 0u32..200 {
            let data: Vec<u8> = (0..16).map(|i| (seed.wrapping_mul(2654435761).wrapping_add(i * 977) >> 7) as u8).collect();
            let mut d = Dec::new(&data);
            for ft in [2u32, 3, 7, 255, 256, 257, 1000, 65536, 1 << 20] {
                assert!(d.uint(ft) < ft);
            }
            assert!(d.icdf(&[200, 100, 0], 8) < 3);
        }
    }
}
