//! The CABAC arithmetic decoding engine (9.3.1.2, 9.3.3.2): context initialisation from (m, n) and
//! SliceQPY, DecodeDecision, DecodeBypass and DecodeTerminate. The results are those of the
//! specification's bit-serial description; the engine keeps codIOffset together with up to 47 bits read
//! ahead in one 64-bit register, so renormalisation is a subtraction of a bit count, and a decision
//! takes no data-dependent branch.

use super::tables::{init_table, CTX_COUNT, RANGE_LPS, TRANS_LPS};
use super::Result;

/// Context variables are kept in a power-of-two array so an index needs no bounds check.
pub const CTX_SLOTS: usize = 512;

/// The state after a decision, by ((pStateIdx << 1) | valMPS) * 2 + (1 when the bin was the least
/// probable symbol).
const NEXT: [u8; 512] = {
    let mut t = [0u8; 512];
    let mut s = 0;
    while s < 128 {
        let p = s >> 1;
        let np = if p < 62 { p + 1 } else { p };
        t[s * 2] = ((np << 1) | (s & 1)) as u8;
        let mps = if p == 0 { (s & 1) ^ 1 } else { s & 1 };
        t[s * 2 + 1] = (TRANS_LPS[p] << 1) | mps as u8;
        s += 1;
    }
    t
};

/// rangeTabLPS by pStateIdx * 4 + qCodIRangeIdx.
const LPS: [u8; 512] = {
    let mut t = [0u8; 512];
    let mut p = 0;
    while p < 64 {
        let mut q = 0;
        while q < 4 {
            t[p * 4 + q] = RANGE_LPS[p][q];
            q += 1;
        }
        p += 1;
    }
    t
};

/// The arithmetic decoder's registers. Kept apart from the data and the contexts so a decoding loop can
/// hold them in local variables.
#[derive(Clone, Copy)]
pub struct Engine {
    /// codIOffset << avail, plus the `avail` bits read ahead.
    value: u64,
    avail: i32,
    range: u32,
    /// Next byte to load.
    pos: usize,
}

impl Engine {
    #[inline(always)]
    fn refill(&mut self, d: &[u8]) {
        let v = match d.get(self.pos..self.pos.wrapping_add(4)) {
            Some(b) => u32::from_be_bytes([b[0], b[1], b[2], b[3]]),
            None => {
                // past the end: zero bits (the caller notices through `overrun`)
                let mut b = [0u8; 4];
                for (k, slot) in b.iter_mut().enumerate() {
                    *slot = d.get(self.pos.saturating_add(k)).copied().unwrap_or(0);
                }
                u32::from_be_bytes(b)
            }
        };
        self.pos = self.pos.saturating_add(4);
        self.value = (self.value << 32) | v as u64;
        self.avail += 32;
    }

    #[inline(always)]
    pub fn decision(&mut self, d: &[u8], ctx: &mut [u8; CTX_SLOTS], i: usize) -> u32 {
        if self.avail < 16 {
            self.refill(d);
        }
        let i = i & (CTX_SLOTS - 1);
        let s = ctx[i] as usize;
        let lps_range = LPS[((s >> 1) * 4 + ((self.range >> 6) & 3) as usize) & 511] as u32;
        let rmps = self.range - lps_range;
        let scaled = (rmps as u64) << self.avail;
        let lps = (self.value >= scaled) as usize;
        self.value -= scaled & (lps as u64).wrapping_neg();
        let r = if lps != 0 { lps_range } else { rmps };
        // renormalisation: 0 or 1 bits after the most probable symbol, up to 7 after the other
        let sh = r.leading_zeros().wrapping_sub(23) & 7;
        self.range = r << sh;
        self.avail -= sh as i32;
        ctx[i] = NEXT[(s * 2 + lps) & 511];
        (s & 1) as u32 ^ lps as u32
    }

    #[inline(always)]
    pub fn bypass(&mut self, d: &[u8]) -> u32 {
        if self.avail < 16 {
            self.refill(d);
        }
        self.avail -= 1;
        let scaled = (self.range as u64) << self.avail;
        let b = (self.value >= scaled) as u64;
        self.value -= scaled & b.wrapping_neg();
        b as u32
    }

    #[inline(always)]
    pub fn terminate(&mut self, d: &[u8]) -> u32 {
        if self.avail < 16 {
            self.refill(d);
        }
        let r = self.range - 2;
        let scaled = (r as u64) << self.avail;
        if self.value >= scaled {
            1
        } else {
            let sh = (r < 256) as u32;
            self.range = r << sh;
            self.avail -= sh as i32;
            0
        }
    }

    /// k-th order Exp-Golomb suffix in bypass bins (9.3.2.3).
    #[inline(always)]
    pub fn exp_golomb_bypass(&mut self, d: &[u8], mut k: u32) -> u32 {
        let mut v: u32 = 0;
        while self.bypass(d) == 1 {
            v = v.saturating_add(1 << k);
            k += 1;
            if k >= 24 {
                return v;
            }
        }
        while k > 0 {
            k -= 1;
            v = v.saturating_add(self.bypass(d) << k);
        }
        v
    }
}

pub struct Cabac<'a> {
    pub d: &'a [u8],
    pub e: Engine,
    /// (pStateIdx << 1) | valMPS per context.
    pub ctx: [u8; CTX_SLOTS],
}

impl<'a> Cabac<'a> {
    /// Starts at byte `byte` of the slice data (after cabac_alignment_one_bit) with contexts initialised for
    /// the slice type (`col` 0 for I, 1 + cabac_init_idc otherwise) and SliceQPY.
    pub fn new(d: &'a [u8], byte: usize, col: usize, qp: i32) -> Result<Cabac<'a>> {
        const _: () = assert!(CTX_COUNT <= CTX_SLOTS);
        let mut c = Cabac { d, e: Engine { value: 0, avail: -9, range: 510, pos: byte }, ctx: [0; CTX_SLOTS] };
        let t = &init_table()[col.min(3)];
        let qp = qp.clamp(0, 51);
        for (s, &(m, n)) in c.ctx.iter_mut().zip(t.iter()) {
            let pre = (((m as i32 * qp) >> 4) + n as i32).clamp(1, 126);
            *s = if pre <= 63 { ((63 - pre) << 1) as u8 } else { (((pre - 64) << 1) | 1) as u8 };
        }
        c.start()?;
        Ok(c)
    }

    /// An engine over no data (CAVLC slices keep one so the decoder needs no Option).
    pub fn empty() -> Cabac<'static> {
        Cabac { d: &[], e: Engine { value: 0, avail: 23, range: 510, pos: 0 }, ctx: [0; CTX_SLOTS] }
    }

    /// 9.3.1.2: codIRange = 510, codIOffset = read_bits(9).
    fn start(&mut self) -> Result<()> {
        self.e.range = 510;
        self.e.value = 0;
        self.e.avail = -9;
        self.e.refill(self.d);
        if (self.e.value >> self.e.avail) >= 510 {
            return Err("damaged slice: CABAC offset out of range".into());
        }
        Ok(())
    }

    /// Bits consumed from the slice data so far (the bitstream pointer of the specification's decoder).
    pub fn bit_pos(&self) -> usize {
        (self.e.pos.saturating_mul(8)).saturating_sub(self.e.avail.max(0) as usize)
    }

    /// The decoder has read well past the end of the data (a damaged slice).
    pub fn overrun(&self) -> bool {
        self.e.pos > self.d.len() + 8
    }

    #[inline(always)]
    pub fn decision(&mut self, ctx: usize) -> u32 {
        self.e.decision(self.d, &mut self.ctx, ctx)
    }

    #[inline(always)]
    pub fn bypass(&mut self) -> u32 {
        self.e.bypass(self.d)
    }

    /// DecodeTerminate: 1 ends the slice (or comes before I_PCM samples).
    #[inline]
    pub fn terminate(&mut self) -> u32 {
        self.e.terminate(self.d)
    }

    /// After I_PCM samples: the engine starts again at byte `byte`.
    pub fn restart_at(&mut self, byte: usize) -> Result<()> {
        self.e.pos = byte;
        self.start()
    }

    pub fn data(&self) -> &'a [u8] {
        self.d
    }

    pub fn exp_golomb_bypass(&mut self, k: u32) -> u32 {
        self.e.exp_golomb_bypass(self.d, k)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The specification's decoder, one bit at a time (9.3.3.2), as the reference for the engine above.
    struct Serial<'a> {
        d: &'a [u8],
        bit: usize,
        range: u32,
        offset: u32,
        ctx: [u8; CTX_SLOTS],
    }

    impl Serial<'_> {
        fn read(&mut self) -> u32 {
            let b = self.d.get(self.bit >> 3).copied().unwrap_or(0);
            let v = (b >> (7 - (self.bit & 7))) & 1;
            self.bit += 1;
            v as u32
        }
        fn decision(&mut self, ctx: usize) -> u32 {
            let s = self.ctx[ctx];
            let (p, mps) = ((s >> 1) as usize, (s & 1) as u32);
            let lps = RANGE_LPS[p][((self.range >> 6) & 3) as usize] as u32;
            self.range -= lps;
            let bin;
            if self.offset >= self.range {
                bin = 1 - mps;
                self.offset -= self.range;
                self.range = lps;
                let flip = (p == 0) as u8;
                self.ctx[ctx] = (TRANS_LPS[p] << 1) | (mps as u8 ^ flip);
            } else {
                bin = mps;
                let np = if p < 62 { p + 1 } else { p };
                self.ctx[ctx] = ((np as u8) << 1) | mps as u8;
            }
            while self.range < 256 {
                self.range <<= 1;
                self.offset = (self.offset << 1) | self.read();
            }
            bin
        }
        fn bypass(&mut self) -> u32 {
            self.offset = (self.offset << 1) | self.read();
            if self.offset >= self.range {
                self.offset -= self.range;
                1
            } else {
                0
            }
        }
        fn terminate(&mut self) -> u32 {
            self.range -= 2;
            if self.offset >= self.range {
                return 1;
            }
            while self.range < 256 {
                self.range <<= 1;
                self.offset = (self.offset << 1) | self.read();
            }
            0
        }
    }

    #[test]
    fn context_initialisation_follows_9_3_1_1() {
        let c = Cabac::new(&[0, 0, 0, 0], 0, 0, 26).unwrap();
        // ctx 0 in I slices: m 20, n -15: (20 * 26) >> 4 = 32, -15 -> 17 <= 63: pStateIdx 46, valMPS 0
        assert_eq!(c.ctx[0], 46 << 1);
        // ctx 7: (-23, 104): (-23 * 26) >> 4 = -38 (floor), +104 = 66 -> pStateIdx 2, valMPS 1
        assert_eq!(c.ctx[7], (2 << 1) | 1);
        // all-ones data: offset 0x1ff >= 510 is refused (the specification forbids 510 and 511)
        assert!(Cabac::new(&[0xff; 8], 0, 0, 26).is_err());
    }

    #[test]
    fn engine_matches_the_bit_serial_decoder() {
        // pseudo-random data and a pseudo-random mix of decisions, bypass bins and terminate bins
        let mut seed = 0x2545_f491u32;
        let mut next = move || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        let mut steps = 0;
        for round in 0..40usize {
            let mut d: Vec<u8> = (0..400).map(|_| next() as u8).collect();
            d[0] &= 0x7f; // keep the first 9 bits below 510
            let mut fast = Cabac::new(&d, 0, round % 4, 20 + round as i32 % 20).unwrap();
            let mut slow = Serial { d: &d, bit: 0, range: 510, offset: 0, ctx: fast.ctx };
            for _ in 0..9 {
                slow.offset = (slow.offset << 1) | slow.read();
            }
            for step in 0..2500 {
                let r = next();
                match r % 64 {
                    0..=47 => {
                        let ctx = (r >> 8) as usize % CTX_COUNT;
                        assert_eq!(fast.decision(ctx), slow.decision(ctx), "decision, round {round} step {step}");
                        assert_eq!(fast.ctx[ctx], slow.ctx[ctx]);
                    }
                    48..=62 => assert_eq!(fast.bypass(), slow.bypass(), "bypass, round {round} step {step}"),
                    _ => {
                        let (a, b) = (fast.terminate(), slow.terminate());
                        assert_eq!(a, b, "terminate, round {round} step {step}");
                        if a == 1 {
                            break;
                        }
                    }
                }
                assert_eq!(fast.bit_pos(), slow.bit, "bit position, round {round} step {step}");
                steps += 1;
            }
        }
        assert!(steps > 2000, "the comparison ran only {steps} steps");
    }
}
