//! Bit readers: most significant bit first (FLAC) and least significant bit first (Vorbis).

/// Reads a slice most significant bit first. Reading past the end gives zero bits and sets `over`, which the
/// caller checks once per unit (a subframe, a frame): no per-read bounds error.
pub struct Msb<'a> {
    d: &'a [u8],
    pos: usize,
    end: usize,
}

impl<'a> Msb<'a> {
    pub fn new(d: &'a [u8]) -> Msb<'a> {
        Msb { d, pos: 0, end: d.len() * 8 }
    }

    /// The data being read.
    pub fn data(&self) -> &'a [u8] {
        self.d
    }

    /// Bits read so far.
    pub fn pos(&self) -> usize {
        self.pos
    }

    /// True once a read went past the end of the data.
    pub fn over(&self) -> bool {
        self.pos > self.end
    }

    /// The next 64 bits (zeros past the end); at least 57 of them are meaningful.
    #[inline(always)]
    fn peek(&self) -> u64 {
        let b = self.pos >> 3;
        let v = match self.d.get(b..b + 8) {
            Some(s) => u64::from_be_bytes(s.try_into().unwrap()),
            None => {
                let mut t = [0u8; 8];
                for (i, x) in t.iter_mut().enumerate() {
                    *x = self.d.get(b + i).copied().unwrap_or(0);
                }
                u64::from_be_bytes(t)
            }
        };
        v << (self.pos & 7)
    }

    /// `n` bits (0 to 56) as an unsigned number.
    #[inline(always)]
    pub fn u(&mut self, n: u32) -> u64 {
        if n == 0 {
            return 0;
        }
        let v = self.peek() >> (64 - n);
        self.pos += n as usize;
        v
    }

    /// `n` bits (1 to 56) as a two's complement number.
    #[inline(always)]
    pub fn s(&mut self, n: u32) -> i64 {
        if n == 0 {
            return 0;
        }
        let v = self.u(n);
        ((v << (64 - n)) as i64) >> (64 - n)
    }

    pub fn bit(&mut self) -> bool {
        self.u(1) != 0
    }

    /// The next `n` bits (1 to 56) without reading them.
    #[inline(always)]
    pub fn look(&self, n: u32) -> u64 {
        self.peek() >> (64 - n)
    }

    #[inline(always)]
    pub fn skip(&mut self, n: u32) {
        self.pos += n as usize;
    }

    /// A unary number: the count of 0 bits before the next 1 bit. Stops (with `over` set) past the end.
    #[inline(always)]
    pub fn unary(&mut self) -> u64 {
        let mut total = 0u64;
        loop {
            let z = self.peek().leading_zeros();
            if z < 57 {
                self.pos += z as usize + 1;
                return total + z as u64;
            }
            total += 56;
            self.pos += 56;
            if self.pos > self.end {
                return total;
            }
        }
    }

    /// Skips to the next byte boundary.
    pub fn align(&mut self) {
        self.pos = (self.pos + 7) & !7;
    }
}

/// Reads a packet least significant bit first (Vorbis I section 2). Reading past the end sets the
/// end-of-packet condition, which stays set; the value read is then 0.
pub struct Lsb<'a> {
    d: &'a [u8],
    pos: usize,
    pub eop: bool,
}

impl<'a> Lsb<'a> {
    pub fn new(d: &'a [u8]) -> Lsb<'a> {
        Lsb { d, pos: 0, eop: false }
    }

    #[inline(always)]
    fn peek(&self) -> u64 {
        let b = self.pos >> 3;
        let v = match self.d.get(b..b + 8) {
            Some(s) => u64::from_le_bytes(s.try_into().unwrap()),
            None => {
                let mut t = [0u8; 8];
                for (i, x) in t.iter_mut().enumerate() {
                    *x = self.d.get(b + i).copied().unwrap_or(0);
                }
                u64::from_le_bytes(t)
            }
        };
        v >> (self.pos & 7)
    }

    /// The next 32 bits without moving (zeros past the end).
    #[inline(always)]
    pub fn look(&self) -> u32 {
        self.peek() as u32
    }

    /// Moves `n` bits on; sets end-of-packet when that passes the end.
    #[inline(always)]
    pub fn skip(&mut self, n: u32) {
        self.pos += n as usize;
        if self.pos > self.d.len() * 8 {
            self.eop = true;
        }
    }

    /// `n` bits (0 to 32) as an unsigned number; 0 once end-of-packet is set.
    #[inline(always)]
    pub fn u(&mut self, n: u32) -> u32 {
        if n == 0 || self.eop {
            return 0;
        }
        let v = (self.peek() & ((1u64 << n) - 1)) as u32;
        self.skip(n);
        if self.eop {
            0
        } else {
            v
        }
    }

    pub fn bit(&mut self) -> bool {
        self.u(1) != 0
    }

    /// Bits left before the end of the packet.
    pub fn left(&self) -> usize {
        (self.d.len() * 8).saturating_sub(self.pos)
    }
}

/// ilog (Vorbis I 9.2.1): the position of the highest set bit, 0 for 0 and negative numbers.
pub fn ilog(x: i64) -> u32 {
    if x <= 0 {
        0
    } else {
        64 - (x as u64).leading_zeros()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn msb_reads_numbers_unary_and_past_the_end() {
        let d = [0b1010_0000, 0b0001_1111, 0xFF];
        let mut b = Msb::new(&d);
        assert_eq!(b.u(3), 0b101);
        assert_eq!(b.unary(), 8);
        assert_eq!(b.s(4), -1);
        assert!(!b.over());
        b.u(20);
        assert!(b.over());
        let z = [0u8; 20];
        let mut b = Msb::new(&z);
        assert!(b.unary() >= 160);
        assert!(b.over());
    }

    #[test]
    fn lsb_reads_numbers_and_sets_end_of_packet() {
        let d = [0b1100_0101, 0x01];
        let mut b = Lsb::new(&d);
        assert_eq!(b.u(3), 0b101);
        assert_eq!(b.u(5), 0b11000);
        assert_eq!(b.u(0), 0);
        assert_eq!(b.u(8), 1);
        assert!(!b.eop);
        assert_eq!(b.u(1), 0);
        assert!(b.eop);
        assert_eq!((ilog(0), ilog(1), ilog(3), ilog(4), ilog(7), ilog(-2)), (0, 1, 2, 3, 3, 0));
    }
}
