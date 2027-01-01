//! The variable length codes of MPEG-2 and MPEG-1 video (H.262 Annex B), each table written as the standard prints it
//! (codes as text, a trailing sign bit left out) and turned into tables looked up by the next bits.

use std::sync::OnceLock;

/// A run that ends the block, one that is an escape, and one no code has.
pub const END: u8 = 64;
pub const ESCAPE: u8 = 65;
pub const NONE: u8 = 255;

/// A DCT coefficient: zeros before it, its size, and the code's length without the sign bit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Coef {
    pub run: u8,
    pub level: u8,
    pub len: u8,
}

/// One of tables B.14 and B.15: by the next 10 bits, and by all 16 where the first 7 are zero.
pub struct Coefs {
    short: [Coef; 1024],
    long: [Coef; 512],
}

impl Coefs {
    /// The code at the top of `next` (its first 16 bits).
    #[inline(always)]
    pub fn at(&self, next: u32) -> Coef {
        let top = (next >> 16) as usize;
        if top >= 512 {
            self.short[top >> 6]
        } else {
            self.long[top]
        }
    }
}

/// A small code: its value and length (0: no such code).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Code {
    pub value: u8,
    pub len: u8,
}

pub struct Tables {
    /// Table B.14 (intra_vlc_format 0, and every non-intra block).
    pub zero: Coefs,
    /// Table B.15 (intra blocks with intra_vlc_format 1).
    pub one: Coefs,
    /// macroblock_address_increment (B.1), by 11 bits: 1 to 33, 34 the escape, 35 MPEG-1's stuffing.
    pub address: [Code; 2048],
    /// coded_block_pattern (B.9), by 9 bits.
    pub pattern: [Code; 512],
    /// motion_code's size (B.10), by 10 bits, the sign bit left out.
    pub motion: [Code; 1024],
    /// dct_dc_size of luminance (B.12) and chrominance (B.13), by 10 bits.
    pub dc: [[Code; 1024]; 2],
    /// macroblock_type (B.2 to B.4) of I, P and B pictures, by 6 bits: the flags below.
    pub kind: [[Code; 64]; 3],
}

pub const ADDRESS_ESCAPE: u8 = 34;
pub const ADDRESS_STUFFING: u8 = 35;

pub const QUANT: u8 = 1;
pub const FORWARD: u8 = 2;
pub const BACKWARD: u8 = 4;
pub const PATTERN: u8 = 8;
pub const INTRA: u8 = 16;

fn parse(code: &str) -> (usize, usize) {
    code.bytes().filter(|&b| b != b' ').fold((0, 0), |(v, n), b| (v * 2 + (b == b'1') as usize, n + 1))
}

/// The entries of a table looked up by `bits` bits that begin with `code`.
fn range(code: &str, bits: usize) -> (std::ops::Range<usize>, usize) {
    let (v, n) = parse(code);
    (v << (bits - n)..(v + 1) << (bits - n), n)
}

fn small<const N: usize>(bits: usize, codes: impl Iterator<Item = (u8, &'static str)>) -> [Code; N] {
    let mut t = [Code::default(); N];
    for (value, code) in codes {
        let (at, n) = range(code, bits);
        t[at].fill(Code { value, len: n as u8 });
    }
    t
}

/// (run, level, code) of table B.14; the codes both tables have are in BOTH.
const ZERO: &[(u8, u8, &str)] = &[
    (END, 0, "10"), (0, 1, "11"), (1, 1, "011"), (0, 2, "0100"), (2, 1, "0101"), (0, 3, "0010 1"), (3, 1, "0011 1"), (4, 1, "0011 0"),
    (1, 2, "0001 10"), (5, 1, "0001 11"), (6, 1, "0001 01"), (7, 1, "0001 00"), (0, 4, "0000 110"), (2, 2, "0000 100"), (8, 1, "0000 111"),
    (9, 1, "0000 101"), (0, 5, "0010 0110"), (0, 6, "0010 0001"), (1, 3, "0010 0101"), (3, 2, "0010 0100"),
    (10, 1, "0010 0111"), (11, 1, "0010 0011"), (12, 1, "0010 0010"), (13, 1, "0010 0000"), (0, 7, "0000 0010 10"), (1, 4, "0000 0011 00"),
    (2, 3, "0000 0010 11"), (4, 2, "0000 0011 11"), (5, 2, "0000 0010 01"), (14, 1, "0000 0011 10"), (15, 1, "0000 0011 01"), (16, 1, "0000 0010 00"),
    (0, 8, "0000 0001 1101"), (0, 9, "0000 0001 1000"), (0, 10, "0000 0001 0011"), (0, 11, "0000 0001 0000"), (1, 5, "0000 0001 1011"),
    (2, 4, "0000 0001 0100"), (0, 12, "0000 0000 1101 0"), (0, 13, "0000 0000 1100 1"), (0, 14, "0000 0000 1100 0"), (0, 15, "0000 0000 1011 1"),
];

/// (run, level, code) of table B.15.
const ONE: &[(u8, u8, &str)] = &[
    (END, 0, "0110"), (0, 1, "10"), (1, 1, "010"), (0, 2, "110"), (2, 1, "0010 1"), (0, 3, "0111"), (3, 1, "0011 1"), (4, 1, "0001 10"),
    (1, 2, "0011 0"), (5, 1, "0001 11"), (6, 1, "0000 110"), (7, 1, "0000 100"), (0, 4, "1110 0"), (2, 2, "0000 111"), (8, 1, "0000 101"),
    (9, 1, "1111 000"), (0, 5, "1110 1"), (0, 6, "0001 01"), (1, 3, "1111 001"), (3, 2, "0010 0110"), (10, 1, "1111 010"),
    (11, 1, "0010 0001"), (12, 1, "0010 0101"), (13, 1, "0010 0100"), (0, 7, "0001 00"), (1, 4, "0010 0111"), (2, 3, "1111 1100"), (4, 2, "1111 1101"),
    (5, 2, "0000 0010 0"), (14, 1, "0000 0010 1"), (15, 1, "0000 0011 1"), (16, 1, "0000 0011 01"), (0, 8, "1111 011"), (0, 9, "1111 100"),
    (0, 10, "0010 0011"), (0, 11, "0010 0010"), (1, 5, "0010 0000"), (2, 4, "0000 0011 00"), (0, 12, "1111 1010"), (0, 13, "1111 1011"),
    (0, 14, "1111 1110"), (0, 15, "1111 1111"),
];

/// The codes B.14 and B.15 share.
const BOTH: &[(u8, u8, &str)] = &[
    (ESCAPE, 0, "0000 01"), (3, 3, "0000 0001 1100"), (4, 3, "0000 0001 0010"), (6, 2, "0000 0001 1110"), (7, 2, "0000 0001 0101"), (8, 2, "0000 0001 0001"),
    (17, 1, "0000 0001 1111"), (18, 1, "0000 0001 1010"), (19, 1, "0000 0001 1001"), (20, 1, "0000 0001 0111"), (21, 1, "0000 0001 0110"),
    (1, 6, "0000 0000 1011 0"), (1, 7, "0000 0000 1010 1"), (2, 5, "0000 0000 1010 0"), (3, 4, "0000 0000 1001 1"), (5, 3, "0000 0000 1001 0"),
    (9, 2, "0000 0000 1000 1"), (10, 2, "0000 0000 1000 0"), (22, 1, "0000 0000 1111 1"), (23, 1, "0000 0000 1111 0"), (24, 1, "0000 0000 1110 1"),
    (25, 1, "0000 0000 1110 0"), (26, 1, "0000 0000 1101 1"), (6, 3, "0000 0000 0001 0100"), (11, 2, "0000 0000 0001 1010"),
    (12, 2, "0000 0000 0001 1001"), (13, 2, "0000 0000 0001 1000"), (14, 2, "0000 0000 0001 0111"), (15, 2, "0000 0000 0001 0110"), (16, 2, "0000 0000 0001 0101"),
    (27, 1, "0000 0000 0001 1111"), (28, 1, "0000 0000 0001 1110"), (29, 1, "0000 0000 0001 1101"), (30, 1, "0000 0000 0001 1100"), (31, 1, "0000 0000 0001 1011"),
];

/// macroblock_address_increment 1 to 33, the escape and MPEG-1's macroblock_stuffing.
const ADDRESS: [&str; 35] = [
    "1", "011", "010", "0011", "0010", "0001 1", "0001 0", "0000 111", "0000 110", "0000 1011", "0000 1010", "0000 1001", "0000 1000", "0000 0111",
    "0000 0110", "0000 0101 11", "0000 0101 10", "0000 0101 01", "0000 0101 00", "0000 0100 11", "0000 0100 10", "0000 0100 011", "0000 0100 010",
    "0000 0100 001", "0000 0100 000", "0000 0011 111", "0000 0011 110", "0000 0011 101", "0000 0011 100", "0000 0011 011", "0000 0011 010",
    "0000 0011 001", "0000 0011 000", "0000 0001 000", "0000 0001 111",
];

/// coded_block_pattern, in the order of table B.9.
const PATTERNS: [(u8, &str); 64] = [
    (60, "111"), (4, "1101"), (8, "1100"), (16, "1011"), (32, "1010"), (12, "1001 1"), (48, "1001 0"), (20, "1000 1"), (40, "1000 0"),
    (28, "0111 1"), (44, "0111 0"), (52, "0110 1"), (56, "0110 0"), (1, "0101 1"), (61, "0101 0"), (2, "0100 1"), (62, "0100 0"),
    (24, "0011 11"), (36, "0011 10"), (3, "0011 01"), (63, "0011 00"), (5, "0010 111"), (9, "0010 110"), (17, "0010 101"), (33, "0010 100"),
    (6, "0010 011"), (10, "0010 010"), (18, "0010 001"), (34, "0010 000"), (7, "0001 1111"), (11, "0001 1110"), (19, "0001 1101"), (35, "0001 1100"),
    (13, "0001 1011"), (49, "0001 1010"), (21, "0001 1001"), (41, "0001 1000"), (14, "0001 0111"), (50, "0001 0110"), (22, "0001 0101"), (42, "0001 0100"),
    (15, "0001 0011"), (51, "0001 0010"), (23, "0001 0001"), (43, "0001 0000"), (25, "0000 1111"), (37, "0000 1110"), (26, "0000 1101"), (38, "0000 1100"),
    (29, "0000 1011"), (45, "0000 1010"), (53, "0000 1001"), (57, "0000 1000"), (30, "0000 0111"), (46, "0000 0110"), (54, "0000 0101"), (58, "0000 0100"),
    (31, "0000 0011 1"), (47, "0000 0011 0"), (55, "0000 0010 1"), (59, "0000 0010 0"), (27, "0000 0001 1"), (39, "0000 0001 0"), (0, "0000 0000 1"),
];

/// The size of motion_code, 0 to 16, without its sign.
const MOTION: [&str; 17] = [
    "1", "01", "001", "0001", "0000 11", "0000 101", "0000 100", "0000 011", "0000 0101 1", "0000 0101 0", "0000 0100 1", "0000 0100 01", "0000 0100 00",
    "0000 0011 11", "0000 0011 10", "0000 0011 01", "0000 0011 00",
];

const DC_LUMA: [&str; 12] = ["100", "00", "01", "101", "110", "1110", "1111 0", "1111 10", "1111 110", "1111 1110", "1111 1111 0", "1111 1111 1"];
const DC_CHROMA: [&str; 12] = ["00", "01", "10", "110", "1110", "1111 0", "1111 10", "1111 110", "1111 1110", "1111 1111 0", "1111 1111 10", "1111 1111 11"];

const KIND_I: &[(u8, &str)] = &[(INTRA, "1"), (INTRA | QUANT, "01")];
const KIND_P: &[(u8, &str)] = &[
    (FORWARD | PATTERN, "1"), (PATTERN, "01"), (FORWARD, "001"), (INTRA, "0001 1"), (FORWARD | PATTERN | QUANT, "0001 0"), (PATTERN | QUANT, "0000 1"), (INTRA | QUANT, "0000 01"),
];
const KIND_B: &[(u8, &str)] = &[
    (FORWARD | BACKWARD, "10"), (FORWARD | BACKWARD | PATTERN, "11"), (BACKWARD, "010"), (BACKWARD | PATTERN, "011"), (FORWARD, "0010"), (FORWARD | PATTERN, "0011"),
    (INTRA, "0001 1"), (FORWARD | BACKWARD | PATTERN | QUANT, "0001 0"), (FORWARD | PATTERN | QUANT, "0000 11"), (BACKWARD | PATTERN | QUANT, "0000 10"), (INTRA | QUANT, "0000 01"),
];

/// Every code of B.14 (`one` false) or B.15.
fn coefficients(one: bool) -> Vec<(u8, u8, String)> {
    let mut all: Vec<(u8, u8, String)> = if one { ONE } else { ZERO }.iter().chain(BOTH).map(|&(r, l, c)| (r, l, c.to_string())).collect();
    // the long codes with a regular shape: run 0 from level 16 (14 bits) and from 32 (15 bits), run 1 from level 8
    all.extend((0..16u8).map(|i| (0, 16 + i, format!("0000 0000 01{:04b}", 15 - i))));
    all.extend((0..9u8).map(|i| (0, 32 + i, format!("0000 0000 001{:04b}", 8 - i))));
    all.extend((0..7u8).map(|i| (1, 8 + i, format!("0000 0000 0011 {:03b}", 7 - i))));
    all.extend((0..4u8).map(|i| (1, 15 + i, format!("0000 0000 0001 00{:02b}", 3 - i))));
    all
}

fn coefs(one: bool) -> Coefs {
    let none = Coef { run: NONE, level: 0, len: 0 };
    let mut t = Coefs { short: [none; 1024], long: [none; 512] };
    for (run, level, code) in coefficients(one) {
        let (at, n) = range(&code, 16);
        let c = Coef { run, level, len: n as u8 };
        if at.start >= 512 {
            t.short[at.start >> 6..at.end >> 6].fill(c);
        } else {
            t.long[at].fill(c);
        }
    }
    t
}

pub fn tables() -> &'static Tables {
    static T: OnceLock<Box<Tables>> = OnceLock::new();
    T.get_or_init(|| {
        let numbered = |codes: &'static [&'static str], from: u8| codes.iter().enumerate().map(move |(i, &c)| (i as u8 + from, c));
        Box::new(Tables {
            zero: coefs(false),
            one: coefs(true),
            address: small(11, numbered(&ADDRESS, 1)),
            pattern: small(9, PATTERNS.iter().copied()),
            motion: small(10, numbered(&MOTION, 0)),
            dc: [small(10, numbered(&DC_LUMA, 0)), small(10, numbered(&DC_CHROMA, 0))],
            kind: [small(6, KIND_I.iter().copied()), small(6, KIND_P.iter().copied()), small(6, KIND_B.iter().copied())],
        })
    })
}

/// The bits of one slice, most significant first; past the end come zeros.
#[derive(Clone)]
pub struct Reader<'a> {
    d: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    pub fn new(d: &'a [u8], pos: usize) -> Reader<'a> {
        Reader { d, pos }
    }
    /// Whether more bits were read than there are.
    pub fn over(&self) -> bool {
        self.pos > self.d.len() * 8
    }
    /// The next 32 bits.
    #[inline(always)]
    pub fn next(&self) -> u32 {
        let at = self.pos >> 3;
        let w = match self.d.get(at..at + 8) {
            Some(b) => u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
            None => self.tail(at),
        };
        ((w << (self.pos & 7)) >> 32) as u32
    }
    #[cold]
    fn tail(&self, at: usize) -> u64 {
        (0..8).fold(0, |v, i| (v << 8) | self.d.get(at + i).copied().unwrap_or(0) as u64)
    }
    #[inline(always)]
    pub fn skip(&mut self, n: u32) {
        self.pos += n as usize;
    }
    /// The next `n` bits (1 to 32).
    #[inline(always)]
    pub fn u(&mut self, n: u32) -> u32 {
        let v = self.next() >> (32 - n);
        self.skip(n);
        v
    }
    /// The code at the front of a table looked up by `bits` bits; None when there is none.
    #[inline(always)]
    pub fn code(&mut self, t: &[Code], bits: u32) -> Option<u8> {
        let c = t[(self.next() >> (32 - bits)) as usize];
        self.skip(c.len as u32);
        (c.len > 0).then_some(c.value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The share of all bit strings a table's codes take, in 2^-17, `signed` ones with their sign bit counted; panics
    /// when one code begins another.
    fn share(codes: &[(String, bool)]) -> u32 {
        let v: Vec<(usize, usize)> = codes.iter().map(|c| parse(&c.0)).collect();
        for (i, a) in v.iter().enumerate() {
            for b in &v[i + 1..] {
                let n = a.1.min(b.1);
                assert_ne!(a.0 >> (a.1 - n), b.0 >> (b.1 - n), "{a:?} {b:?}");
            }
        }
        v.iter().map(|c| 1 << (17 - c.1)).sum()
    }

    #[test]
    fn no_code_begins_another_and_the_gaps_are_the_standards() {
        for one in [false, true] {
            let all = coefficients(one);
            assert_eq!(all.len(), 113, "111 run and level pairs, the end and the escape");
            let mut pairs: Vec<(u8, u8)> = all.iter().map(|c| (c.0, c.1)).collect();
            pairs.sort_unstable();
            pairs.dedup();
            assert_eq!(pairs.len(), 113);
            // everything but 0000 0000 0000 xxxx (start codes begin so) and, in B.15, the nine codes of B.14 whose pairs
            // have shorter ones there (seven of 11 bits and a sign, two of 12)
            let s = share(&all.iter().map(|c| (c.2.clone(), true)).collect::<Vec<_>>());
            assert_eq!(s, (1 << 17) - (1 << 5) - if one { 7 * (1 << 5) + 2 * (1 << 4) } else { 0 }, "table {one}");
        }
        let of = |c: &[&str]| share(&c.iter().map(|c| (c.to_string(), false)).collect::<Vec<_>>());
        assert_eq!(of(&DC_LUMA), 1 << 17);
        assert_eq!(of(&DC_CHROMA), 1 << 17);
        assert_eq!(of(&PATTERNS.map(|p| p.1)), (1 << 17) - (1 << 8));
        assert_eq!(of(&MOTION), (1 << 17) - 12 * (1 << 7));
        // 0000 0001 xxx has only the escape and the stuffing, 0000 0000 xxx and 0000 0010 xxx nothing
        assert_eq!(of(&ADDRESS), (1 << 17) - 22 * (1 << 6));
        for (k, left) in [(KIND_I, 1 << 15), (KIND_P, 1 << 11), (KIND_B, 1 << 11)] {
            assert_eq!(of(&k.iter().map(|c| c.1).collect::<Vec<_>>()), (1 << 17) - left);
        }
    }

    #[test]
    fn a_reader_gives_zeros_past_the_end_and_says_so() {
        let mut r = Reader::new(&[0xA5, 0xFF], 4);
        assert_eq!(r.next(), 0x5FF0_0000);
        assert_eq!((r.u(4), r.u(8), r.over(), r.u(1), r.over()), (5, 255, false, 0, true));
    }
}
