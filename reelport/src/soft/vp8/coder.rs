//! The boolean entropy decoder (RFC 6386 section 7). The arithmetic is the RFC's exactly; the octets come into a
//! 64-bit window seven at a time instead of one, and the shift that brings the range back to 128 or more is taken
//! from a table in one step instead of a bit at a time. Past the end of its data a partition reads zeros (as the
//! reference decoder does), so damaged frames decode to something instead of failing.

/// How far `range` must move left to be 128 or more again (0 for 128..=255).
static NORM: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut i = 1;
    while i < 256 {
        let mut s = 0;
        while (i << s) < 128 {
            s += 1;
        }
        t[i] = s as u8;
        i += 1;
    }
    t
};

#[derive(Clone)]
pub struct BoolDecoder<'a> {
    data: &'a [u8],
    pos: usize,
    /// The coded value less the interval's left end, from bit 63 down: its top 8 bits are compared with the split,
    /// and `count` more bits below them are already loaded.
    value: u64,
    count: i32,
    range: u32,
}

/// Where a decoder is in its octets: to go on from there later (on another thread) over the same octets.
#[derive(Clone, Copy, Debug, Default)]
pub struct Saved {
    pos: usize,
    value: u64,
    count: i32,
    range: u32,
}

impl<'a> BoolDecoder<'a> {
    pub fn new(data: &'a [u8]) -> BoolDecoder<'a> {
        let mut d = BoolDecoder { data, pos: 0, value: 0, count: -8, range: 255 };
        d.fill();
        d
    }

    pub fn save(&self) -> Saved {
        Saved { pos: self.pos, value: self.value, count: self.count, range: self.range }
    }

    /// A decoder going on from `s` (saved from one over the same `data`).
    pub fn restore(data: &'a [u8], s: Saved) -> BoolDecoder<'a> {
        BoolDecoder { data, pos: s.pos, value: s.value, count: s.count, range: s.range }
    }

    /// Loads octets below the bits in use (count < 0 here, so at least one fits).
    #[inline(never)]
    fn fill(&mut self) {
        let shift = 48 - self.count;
        if let Some(c) = self.data.get(self.pos..self.pos + 8) {
            let w = u64::from_be_bytes([c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]]);
            // octets whose top bit lands at shift, shift - 8, ... down to 0 or more
            let n = (shift >> 3) + 1;
            self.value |= (w >> (64 - 8 * n)) << (shift - 8 * (n - 1));
            self.pos += n as usize;
            self.count += 8 * n;
            return;
        }
        let mut s = shift;
        while s >= 0 {
            if let Some(&b) = self.data.get(self.pos) {
                self.value |= (b as u64) << s;
                self.pos += 1;
            }
            self.count += 8;
            s -= 8;
        }
    }

    /// One bool whose probability of being 0 is `prob` / 256.
    #[inline(always)]
    pub fn read(&mut self, prob: u8) -> bool {
        let split = 1 + (((self.range - 1) * prob as u32) >> 8);
        let big = (split as u64) << 56;
        let bit = self.value >= big;
        if bit {
            self.range -= split;
            self.value -= big;
        } else {
            self.range = split;
        }
        let shift = NORM[self.range as usize & 255];
        self.range <<= shift;
        self.value <<= shift;
        self.count -= shift as i32;
        if self.count < 0 {
            self.fill();
        }
        bit
    }

    #[inline(always)]
    pub fn bit(&mut self) -> bool {
        self.read(128)
    }

    /// An n-bit unsigned literal, high bit first (L(n)).
    pub fn literal(&mut self, n: u32) -> u32 {
        let mut v = 0;
        for _ in 0..n {
            v = (v << 1) | self.bit() as u32;
        }
        v
    }

    /// A flag, then (when set) an n-bit magnitude and a sign bit; 0 when the flag is clear.
    pub fn maybe_signed(&mut self, n: u32) -> i32 {
        if !self.bit() {
            return 0;
        }
        let v = self.literal(n) as i32;
        if self.bit() {
            -v
        } else {
            v
        }
    }

    /// A value coded with a tree (RFC 6386 section 8.1): positive entries lead to the pair of nodes there, the others
    /// are leaves holding the value negated.
    #[inline]
    pub fn tree(&mut self, tree: &[i8], probs: &[u8]) -> u8 {
        let mut i = 0usize;
        loop {
            let bit = self.read(probs.get(i >> 1).copied().unwrap_or(128)) as usize;
            let next = tree.get(i + bit).copied().unwrap_or(0);
            if next <= 0 {
                return (-next) as u8;
            }
            i = next as usize;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The RFC's encoder (section 7.3), to make streams for the tests.
    pub struct Encoder {
        out: Vec<u8>,
        range: u32,
        bottom: u32,
        bit_count: i32,
    }

    impl Encoder {
        pub fn new() -> Encoder {
            Encoder { out: Vec::new(), range: 255, bottom: 0, bit_count: 24 }
        }
        fn add_one(&mut self) {
            let mut i = self.out.len();
            while i > 0 {
                i -= 1;
                if self.out[i] == 255 {
                    self.out[i] = 0;
                } else {
                    self.out[i] += 1;
                    return;
                }
            }
        }
        pub fn put(&mut self, prob: u8, bit: bool) {
            let split = 1 + (((self.range - 1) * prob as u32) >> 8);
            if bit {
                self.bottom = self.bottom.wrapping_add(split);
                self.range -= split;
            } else {
                self.range = split;
            }
            while self.range < 128 {
                self.range <<= 1;
                if self.bottom & (1 << 31) != 0 {
                    self.add_one();
                }
                self.bottom <<= 1;
                self.bit_count -= 1;
                if self.bit_count == 0 {
                    self.out.push((self.bottom >> 24) as u8);
                    self.bottom &= (1 << 24) - 1;
                    self.bit_count = 8;
                }
            }
        }
        pub fn finish(mut self) -> Vec<u8> {
            let mut c = self.bit_count;
            let mut v = self.bottom;
            if v & (1 << (32 - c)) != 0 {
                self.add_one();
            }
            v <<= c & 7;
            c >>= 3;
            while c > 0 {
                v <<= 8;
                c -= 1;
            }
            for _ in 0..4 {
                self.out.push((v >> 24) as u8);
                v <<= 8;
            }
            self.out
        }
    }

    /// The reference decoder's bool_get, a bit at a time (RFC 6386 section 20.2).
    struct Reference<'a> {
        input: &'a [u8],
        range: u32,
        value: u32,
        bit_count: i32,
    }

    impl Reference<'_> {
        fn new(d: &[u8]) -> Reference<'_> {
            let (value, input) = if d.len() >= 2 { (((d[0] as u32) << 8) | d[1] as u32, &d[2..]) } else { (0, &d[..0]) };
            Reference { input, range: 255, value, bit_count: 0 }
        }
        fn get(&mut self, prob: u8) -> bool {
            let split = 1 + (((self.range - 1) * prob as u32) >> 8);
            let big = split << 8;
            let r = if self.value >= big {
                self.range -= split;
                self.value -= big;
                true
            } else {
                self.range = split;
                false
            };
            while self.range < 128 {
                self.value <<= 1;
                self.range <<= 1;
                self.bit_count += 1;
                if self.bit_count == 8 {
                    self.bit_count = 0;
                    if let Some((&b, rest)) = self.input.split_first() {
                        self.value |= b as u32;
                        self.input = rest;
                    }
                }
            }
            r
        }
    }

    fn rng(seed: &mut u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed
    }

    #[test]
    fn bools_written_by_the_rfc_encoder_read_back_and_match_the_reference_decoder() {
        let mut seed = 0x9e3779b97f4a7c15u64;
        for round in 0..40 {
            let n = 1 + (rng(&mut seed) % 5000) as usize;
            let mut e = Encoder::new();
            let mut want = Vec::with_capacity(n);
            for _ in 0..n {
                let p = (1 + rng(&mut seed) % 255) as u8;
                // skewed bits, the way a coder sees them
                let bit = (rng(&mut seed) % 256) as u8 >= p;
                e.put(p, bit);
                want.push((p, bit));
            }
            let data = e.finish();
            let mut fast = BoolDecoder::new(&data);
            let mut slow = Reference::new(&data);
            for (i, &(p, bit)) in want.iter().enumerate() {
                let a = fast.read(p);
                let b = slow.get(p);
                assert_eq!(a, bit, "round {round}, bool {i} of {n}");
                assert_eq!(b, bit, "reference: round {round}, bool {i}");
            }
            // past the end both read zeros the same way
            for _ in 0..200 {
                let p = (1 + rng(&mut seed) % 255) as u8;
                assert_eq!(fast.read(p), slow.get(p));
            }
        }
    }

    #[test]
    fn literals_and_trees_read_as_written() {
        let mut e = Encoder::new();
        // L(7) = 101, then the signed form of -13 in 4 bits, then a tree value
        for i in (0..7).rev() {
            e.put(128, (101 >> i) & 1 == 1);
        }
        e.put(128, true);
        for i in (0..4).rev() {
            e.put(128, (13 >> i) & 1 == 1);
        }
        e.put(128, true);
        // the uv mode tree, value 3 (TM_PRED): bits 1, 1, 1
        let probs = [142u8, 114, 183];
        e.put(probs[0], true);
        e.put(probs[1], true);
        e.put(probs[2], true);
        let data = e.finish();
        let mut d = BoolDecoder::new(&data);
        assert_eq!(d.literal(7), 101);
        assert_eq!(d.maybe_signed(4), -13);
        let uv_tree: [i8; 6] = [0, 2, -1, 4, -2, -3];
        assert_eq!(d.tree(&uv_tree, &probs), 3);
    }

    #[test]
    fn empty_and_short_partitions_read_zeros_without_panicking() {
        // ff ff starts past the interval (0xffff >= 255 << 8), which no encoder writes: no panic is all that counts
        for data in [&[][..], &[0x80][..], &[0xff, 0xff][..]] {
            let mut fast = BoolDecoder::new(data);
            for p in 1..=255u8 {
                fast.read(p);
            }
        }
        for data in [&[0xfe, 0xff][..], &[0x12, 0x34, 0x56][..]] {
            let mut fast = BoolDecoder::new(data);
            let mut slow = Reference::new(data);
            for p in 1..=255u8 {
                assert_eq!(fast.read(p), slow.get(p), "{data:?} at {p}");
            }
        }
    }
}
