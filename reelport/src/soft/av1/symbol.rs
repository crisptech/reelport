//! The symbol decoder (8.2): init_symbol, read_symbol with the CDF update, read_bool, read_literal, NS( n ).
//!
//! SymbolValue is kept in the top 16 bits of a 64-bit window whose lower bits hold the next bits of the tile, already
//! inverted (8.2.6 step 6 shifts in the complement of the new bits: ((SymbolValue + 1) << bits) - 1 XOR newData).
//! Past the end of the tile the padding zeros of the spec come in as ones. The window is refilled a byte at a time.

pub struct Symbols<'a> {
    data: &'a [u8],
    pos: usize,
    /// SymbolValue in bits 63..48, the lookahead (inverted tile bits) below it.
    dif: u64,
    /// Valid lookahead bits below bit 48.
    cnt: i32,
    rng: u32,
    /// disable_cdf_update == 0: read_symbol adapts the CDFs.
    pub adapt: bool,
}

impl<'a> Symbols<'a> {
    /// init_symbol( sz ) over the tile's bytes.
    pub fn new(data: &'a [u8], disable_cdf_update: bool) -> Symbols<'a> {
        let mut s = Symbols { data, pos: 0, dif: 0, cnt: -15, rng: 1 << 15, adapt: !disable_cdf_update };
        s.refill();
        s
    }

    #[inline(always)]
    fn refill(&mut self) {
        while self.cnt <= 40 {
            let b = match self.data.get(self.pos) {
                Some(&b) => {
                    self.pos += 1;
                    !b
                }
                None => 0xff,
            };
            // the next byte goes just below the bits already in the window: SymbolValue's 15 bits start at bit 62
            self.dif |= (b as u64) << (40 - self.cnt);
            self.cnt += 8;
        }
    }

    /// read_symbol( cdf ) for a symbol of `n` values (cdf has n + 1 entries: the last is the adaptation count).
    #[inline(always)]
    pub fn symbol(&mut self, cdf: &mut [u16], n: usize) -> usize {
        debug_assert!(cdf.len() > n && n >= 2);
        let value = (self.dif >> 48) as u32;
        let r8 = self.rng >> 8;
        let mut cur = self.rng;
        let mut prev;
        let mut symbol = 0usize;
        loop {
            prev = cur;
            let f = (1u32 << 15) - cdf[symbol] as u32;
            cur = ((r8 * (f >> 6)) >> 1) + 4 * (n - symbol - 1) as u32;
            if value >= cur {
                break;
            }
            symbol += 1;
        }
        self.rng = prev - cur;
        self.dif -= (cur as u64) << 48;
        self.renorm();
        if self.adapt {
            let count = cdf[n];
            let rate = 3 + (count > 15) as u32 + (count > 31) as u32 + (31 - (n as u32).leading_zeros()).min(2);
            for (i, c) in cdf.iter_mut().enumerate().take(n - 1) {
                if i < symbol {
                    // tmp = 0: cdf[i] moves down
                    *c -= *c >> rate;
                } else {
                    *c += (((1u32 << 15) - *c as u32) >> rate) as u16;
                }
            }
            cdf[n] += (count < 32) as u16;
        }
        symbol
    }

    #[inline(always)]
    fn renorm(&mut self) {
        let bits = self.rng.leading_zeros() as i32 - 16; // 15 - FloorLog2( SymbolRange )
        self.rng <<= bits;
        self.dif <<= bits;
        self.cnt -= bits;
        if self.cnt < 16 {
            self.refill();
        }
    }

    /// read_bool( ): a symbol with the fixed CDF { 1 << 14, 1 << 15, 0 }, not adapted.
    #[inline(always)]
    pub fn bool(&mut self) -> bool {
        let value = (self.dif >> 48) as u32;
        // symbol 0: f = 1 << 14; cur = ((rng >> 8) * (f >> 6)) >> 1 + 4
        let cur = (((self.rng >> 8) * (1 << 8)) >> 1) + 4;
        let one = value < cur;
        if one {
            // symbol 1 (value below cur): range = cur - 0
            self.rng = cur;
        } else {
            self.rng -= cur;
            self.dif -= (cur as u64) << 48;
        }
        self.renorm();
        one
    }

    /// read_literal( n ).
    #[inline]
    pub fn literal(&mut self, n: u32) -> u32 {
        let mut x = 0;
        for _ in 0..n {
            x = 2 * x + self.bool() as u32;
        }
        x
    }

    /// NS( n ) (4.10.10).
    pub fn ns(&mut self, n: u32) -> u32 {
        if n <= 1 {
            return 0;
        }
        let w = 32 - n.leading_zeros(); // FloorLog2( n ) + 1
        let m = (1 << w) - n;
        let v = self.literal(w - 1);
        if v < m {
            return v;
        }
        let extra = self.literal(1);
        (v << 1) - m + extra
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The spec's process (8.2.2, 8.2.6) bit by bit, as a reference for the windowed decoder.
    struct Reference<'a> {
        d: &'a [u8],
        bitpos: usize,
        max_bits: i64,
        value: u32,
        range: u32,
    }

    impl<'a> Reference<'a> {
        fn f(&mut self, n: u32) -> u32 {
            let mut x = 0;
            for _ in 0..n {
                let bit = self.d.get(self.bitpos / 8).map_or(0, |b| (b >> (7 - self.bitpos % 8)) & 1);
                x = 2 * x + bit as u32;
                self.bitpos += 1;
            }
            x
        }
        fn new(d: &'a [u8]) -> Self {
            let mut r = Reference { d, bitpos: 0, max_bits: 0, value: 0, range: 1 << 15 };
            let num = (d.len() * 8).min(15) as u32;
            let buf = r.f(num);
            let padded = buf << (15 - num);
            r.value = ((1 << 15) - 1) ^ padded;
            r.max_bits = 8 * d.len() as i64 - 15;
            r
        }
        fn symbol(&mut self, cdf: &mut [u16], n: usize, adapt: bool) -> usize {
            let mut cur = self.range;
            let mut symbol: i64 = -1;
            let mut prev;
            loop {
                symbol += 1;
                prev = cur;
                let f = (1u32 << 15) - cdf[symbol as usize] as u32;
                cur = ((self.range >> 8) * (f >> 6)) >> 1;
                cur += 4 * (n as u32 - symbol as u32 - 1);
                if self.value >= cur {
                    break;
                }
            }
            self.range = prev - cur;
            self.value -= cur;
            let bits = 15 - (31 - self.range.leading_zeros());
            self.range <<= bits;
            let num = (bits as i64).min(self.max_bits.max(0)) as u32;
            let new = self.f(num);
            let padded = new << (bits - num);
            self.value = padded ^ (((self.value + 1) << bits) - 1);
            self.max_bits -= bits as i64;
            if adapt {
                let rate = 3 + (cdf[n] > 15) as u32 + (cdf[n] > 31) as u32 + (31 - (n as u32).leading_zeros()).min(2);
                let mut tmp = 0u32;
                for i in 0..n - 1 {
                    if i as i64 == symbol {
                        tmp = 1 << 15;
                    }
                    let c = cdf[i] as u32;
                    cdf[i] = if tmp < c { c - ((c - tmp) >> rate) } else { c + ((tmp - c) >> rate) } as u16;
                }
                cdf[n] += (cdf[n] < 32) as u16;
            }
            symbol as usize
        }
    }

    #[test]
    fn windowed_symbols_match_the_spec_bit_by_bit() {
        let mut seed = 12345u32;
        let mut rnd = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed >> 8
        };
        for len in [1usize, 2, 3, 7, 40, 300] {
            let data: Vec<u8> = (0..len).map(|_| rnd() as u8).collect();
            let mut a = Symbols::new(&data, false);
            let mut b = Reference::new(&data);
            let mut cdf_a = [4000u16, 9000, 20000, 26000, 32768, 0];
            let mut cdf_b = cdf_a;
            for k in 0..2000 {
                if k % 3 == 0 {
                    let mut c = [1u16 << 14, 1 << 15, 0];
                    assert_eq!(a.bool() as usize, b.symbol(&mut c, 2, false), "bool {k} len {len}");
                } else {
                    assert_eq!(a.symbol(&mut cdf_a, 5), b.symbol(&mut cdf_b, 5, true), "symbol {k} len {len}");
                    assert_eq!(cdf_a, cdf_b);
                }
            }
        }
    }
}
