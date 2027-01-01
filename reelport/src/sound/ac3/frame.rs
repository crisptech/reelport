//! One AC-3 or E-AC-3 syncframe of one substream: the bit stream information, the audio frame (E-AC-3), the
//! audio blocks and their reconstruction to PCM (ETSI TS 102 366 clauses 4 to 6 and Annex E).
//!
//! `Sub` keeps what a substream carries from block to block and from frame to frame (exponents, bit
//! allocation parameters, coupling and spectral extension state, the transform's overlap). Channel slots:
//! 0 to 4 are the full-bandwidth channels in coding order, `CPL` the coupling channel, `LFE` the
//! low-frequency effects channel.

// the loops follow the standard's syntax tables and their indexes
#![allow(clippy::needless_range_loop)]

use super::imdct::Imdct;
use super::tables::*;
use crate::sound::bits::Msb;

pub const CPL: usize = 5;
pub const LFE: usize = 6;
pub const NFCHANS: [usize; 8] = [2, 1, 2, 3, 3, 4, 4, 5];

type R<T> = std::result::Result<T, &'static str>;

/// Test-only faults (controls that must make an accuracy comparison fail).
pub const FAULT_EXP: u8 = 1;
pub const FAULT_CPL: u8 = 2;

/// Mix levels of Tables 4.4, 4.5 and D.1.2 to D.1.5.
const CMIXLEV: [f32; 4] = [0.707, 0.595, 0.500, 0.595];
const SURMIXLEV: [f32; 4] = [0.707, 0.500, 0.0, 0.500];
const XMIXLEV: [f32; 8] = [1.414, 1.189, 1.000, 0.841, 0.707, 0.595, 0.500, 0.0];

/// What the bit stream information says that the output stage needs.
#[derive(Clone, Copy, Debug, Default)]
pub struct Bsi {
    pub acmod: u8,
    pub lfeon: bool,
    pub dialnorm: u8,
    /// Lo/Ro centre and surround mix levels (Annex D or E mixing metadata when present).
    pub clev: f32,
    pub slev: f32,
    /// E-AC-3 LFE mix level code (E.1.3.1.11), when present.
    pub lfemixlevcod: Option<u8>,
    pub chanmap: Option<u16>,
    pub compre: bool,
}

#[derive(Clone, Copy, Default)]
struct Delta {
    on: bool,
    nseg: usize,
    offst: [u8; 8],
    len: [u8; 8],
    ba: [u8; 8],
}

/// Mantissa groups shared by the exponent sets of one block (clause 6.3.5).
#[derive(Default)]
struct Groups {
    g1: ([f32; 3], usize),
    g2: ([f32; 3], usize),
    g4: ([f32; 2], usize),
}

pub struct Sub {
    pub eac3: bool,
    pub bsi: Bsi,
    nfchans: usize,
    fscod: usize,
    pub blocks: usize,
    strmtyp: u8,
    // exponents and bit allocation
    exp: Box<[[u8; 256]; 7]>,
    bap: Box<[[u8; 256]; 7]>,
    strt: [usize; 7],
    end: [usize; 7],
    sdcycod: usize,
    fdcycod: usize,
    sgaincod: usize,
    dbpbcod: usize,
    floorcod: usize,
    csnroffst: i32,
    fsnroffst: [i32; 7],
    fgaincod: [usize; 7],
    cplfleak: i32,
    cplsleak: i32,
    delta: [Delta; 7],
    chbwcod: [usize; 5],
    // coupling
    cplinu: bool,
    chincpl: [bool; 5],
    phsflginu: bool,
    cplbegf: i32,
    cplendf: i32,
    cplbndstrc: [bool; 18],
    cplco: [[f32; 18]; 5],
    phsflg: [bool; 18],
    ecplinu: bool,
    ecpl_begin: usize,
    ecpl_end: usize,
    ecplbndstrc: [bool; 23],
    ecplamp: [[f32; 23]; 5],
    // spectral extension
    spxinu: bool,
    chinspx: [bool; 5],
    spxstrtf: usize,
    spxbegf: usize,
    spx_begin: usize,
    spx_end: usize,
    spxbndstrc: [bool; 18],
    spxco: [[f32; 18]; 5],
    nblend: [[f32; 18]; 5],
    sblend: [[f32; 18]; 5],
    spxatten: [Option<usize>; 5],
    firstspxcos: [bool; 5],
    firstcplcos: [bool; 5],
    firstcplleak: bool,
    rematflg: [bool; 4],
    blksw: [bool; 5],
    dithflag: [bool; 5],
    /// dynrng (and dynrng2) as gains; the gains of the blocks of the last frame
    dynrng: [f32; 2],
    pub dyn_used: [[f32; 2]; 6],
    // E-AC-3 audio frame
    ahtinu: [bool; 7],
    aht: Vec<[[f32; 256]; 6]>,
    // reconstruction
    coef: Box<[[f32; 256]; 7]>,
    /// bap 0 bins of the coupling channel (dither is per coupled channel, after decoupling)
    cpl_zero: [bool; 256],
    delay: Box<[[f32; 256]; 6]>,
    last: Box<[[f32; 256]; 6]>,
    pub conceal: u32,
    imdct: Imdct,
    rng: u32,
    pub fault: u8,
    pub drc: f32,
    /// Dither of zero-bit mantissas (clause 6.3.4); off only for tests.
    pub dither_on: bool,
    /// Tools: where the dither flags are (when Some).
    pub marks: Option<Marks>,
}

/// Where a syncframe's dither flags are, for a tool that turns dither off in a copy of a stream.
#[derive(Clone, Debug, Default)]
pub struct Marks {
    /// Bit positions of dithflag bits that are 1.
    pub set: Vec<usize>,
    /// E-AC-3 with dithflage 0: the dithflage bit, and per block where its dithflag bits would go.
    pub dithflage_at: Option<usize>,
    pub insert_at: Vec<usize>,
    /// The end of the last block's data.
    pub end: usize,
    /// (position, length) of the fields only an independent substream has (strmtyp 0).
    pub only_independent: Vec<(usize, usize)>,
    pub nfchans: usize,
}

fn pow2(e: i32) -> f32 {
    f32::from_bits(((127 - e).clamp(1, 254) as u32) << 23)
}

impl Default for Sub {
    fn default() -> Sub {
        Sub::new()
    }
}

impl Sub {
    pub fn new() -> Sub {
        Sub {
            eac3: false,
            bsi: Bsi::default(),
            nfchans: 0,
            fscod: 0,
            blocks: 6,
            strmtyp: 0,
            exp: Box::new([[0; 256]; 7]),
            bap: Box::new([[0; 256]; 7]),
            strt: [0; 7],
            end: [0; 7],
            sdcycod: 0,
            fdcycod: 0,
            sgaincod: 0,
            dbpbcod: 0,
            floorcod: 0,
            csnroffst: 0,
            fsnroffst: [0; 7],
            fgaincod: [0; 7],
            cplfleak: 0,
            cplsleak: 0,
            delta: [Delta::default(); 7],
            chbwcod: [0; 5],
            cplinu: false,
            chincpl: [false; 5],
            phsflginu: false,
            cplbegf: 0,
            cplendf: 0,
            cplbndstrc: [false; 18],
            cplco: [[0.0; 18]; 5],
            phsflg: [false; 18],
            ecplinu: false,
            ecpl_begin: 0,
            ecpl_end: 0,
            ecplbndstrc: [false; 23],
            ecplamp: [[0.0; 23]; 5],
            spxinu: false,
            chinspx: [false; 5],
            spxstrtf: 0,
            spxbegf: 0,
            spx_begin: 0,
            spx_end: 0,
            spxbndstrc: [false; 18],
            spxco: [[0.0; 18]; 5],
            nblend: [[0.0; 18]; 5],
            sblend: [[0.0; 18]; 5],
            spxatten: [None; 5],
            firstspxcos: [true; 5],
            firstcplcos: [true; 5],
            firstcplleak: true,
            rematflg: [false; 4],
            blksw: [false; 5],
            dithflag: [false; 5],
            dynrng: [1.0; 2],
            dyn_used: [[1.0; 2]; 6],
            ahtinu: [false; 7],
            aht: vec![[[0.0; 256]; 6]; 7],
            coef: Box::new([[0.0; 256]; 7]),
            cpl_zero: [false; 256],
            delay: Box::new([[0.0; 256]; 6]),
            last: Box::new([[0.0; 256]; 6]),
            conceal: 0,
            imdct: Imdct::new(),
            rng: 0x1234_5678,
            fault: 0,
            drc: 1.0,
            dither_on: true,
            marks: None,
        }
    }

    /// Channels this substream outputs (full-bandwidth channels, then the LFE).
    pub fn channels(&self) -> usize {
        self.nfchans + self.bsi.lfeon as usize
    }

    fn dither(&mut self) -> f32 {
        if !self.dither_on {
            return 0.0;
        }
        dither(&mut self.rng)
    }

    /// Zero-mean, unit-variance noise for spectral extension (E.2.6.4.2.4): uniform over +-sqrt(3).
    fn noise(&mut self) -> f32 {
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 17;
        self.rng ^= self.rng << 5;
        (self.rng as i32 as f32) * (1.732_050_8 / 2_147_483_648.0)
    }

    /// Decodes one syncframe (CRC already checked by the caller) into `pcm`: `blocks` x 256 samples per channel,
    /// channel-major (`pcm[ch][n]`). `drc_override`: dynrng gains from another substream (E.2.8.5).
    pub fn decode(&mut self, d: &[u8], eac3: bool, pcm: &mut [Vec<f32>], drc_override: Option<&[[f32; 2]; 6]>) -> R<()> {
        let mut b = Msb::new(d);
        b.u(16);
        self.eac3 = eac3;
        if eac3 {
            self.eac3_bsi(&mut b)?;
        } else {
            self.ac3_bsi(&mut b)?;
        }
        let mut fr = Frame { first_spx: true, ..Default::default() };
        if eac3 {
            self.audfrm(&mut b, &mut fr)?;
        } else {
            fr.cplstre = [true; 6];
            self.firstcplleak = true;
            self.ahtinu = [false; 7];
            self.spxinu = false;
            self.ecplinu = false;
        }
        let ch_out = self.channels().min(pcm.len());
        for p in pcm.iter_mut().take(ch_out) {
            p.clear();
        }
        for blk in 0..self.blocks {
            self.audblk(&mut b, &mut fr, blk)?;
            if let Some(m) = self.marks.as_mut() {
                m.end = b.pos();
            }
            if b.over() || b.pos() > d.len() * 8 {
                return Err("a block reads past the end of the syncframe");
            }
            if let Some(o) = drc_override {
                self.dynrng = o[blk];
            }
            self.dyn_used[blk] = self.dynrng;
            self.reconstruct(blk);
            for ch in 0..ch_out {
                let slot = if ch < self.nfchans { ch } else { LFE };
                let oc = if ch < self.nfchans { ch } else { 5 };
                let short = ch < self.nfchans && self.blksw[ch];
                let x = &mut self.last[oc];
                *x = self.coef[slot];
                let g = if self.bsi.acmod == 0 && ch == 1 { self.dynrng[1] } else { self.dynrng[0] };
                let g = if self.drc == 1.0 { g } else { g.powf(self.drc) };
                if g != 1.0 {
                    x.iter_mut().for_each(|v| *v *= g);
                }
                let start = pcm[ch].len();
                pcm[ch].resize(start + 256, 0.0);
                let (delay, imdct) = (&mut self.delay[oc], &mut self.imdct);
                imdct.block(&self.last[oc], short, delay, &mut pcm[ch][start..]);
            }
        }
        self.conceal = 0;
        Ok(())
    }

    /// Fills a frame that could not be decoded: the last good block's coefficients again, halved each block
    /// (E.2.2: repeat the last known-good block before the overlap-add), so a run of losses fades out.
    pub fn conceal(&mut self, pcm: &mut [Vec<f32>]) {
        let ch_out = self.channels().min(pcm.len());
        for blk in 0..self.blocks {
            self.conceal += 1;
            let g = 0.5f32.powi(self.conceal.min(40) as i32);
            for ch in 0..ch_out {
                let oc = if ch < self.nfchans { ch } else { 5 };
                let mut x = self.last[oc];
                x.iter_mut().for_each(|v| *v *= g);
                if blk == 0 {
                    pcm[ch].clear();
                }
                let start = pcm[ch].len();
                pcm[ch].resize(start + 256, 0.0);
                let (delay, imdct) = (&mut self.delay[oc], &mut self.imdct);
                imdct.block(&x, false, delay, &mut pcm[ch][start..]);
            }
        }
    }

    /// Sets up the channel count etc. from a syncframe's header without decoding (for concealing a frame that
    /// is the first one seen).
    pub fn shape(&mut self, acmod: u8, lfeon: bool, blocks: usize) {
        self.bsi.acmod = acmod;
        self.bsi.lfeon = lfeon;
        self.nfchans = NFCHANS[acmod as usize];
        self.blocks = blocks;
    }

    fn ac3_bsi(&mut self, b: &mut Msb) -> R<()> {
        b.u(16); // crc1
        let fscod = b.u(2) as usize;
        let _frmsizecod = b.u(6);
        let bsid = b.u(5) as u8;
        if fscod == 3 {
            return Err("reserved sample rate code");
        }
        let _bsmod = b.u(3);
        let acmod = b.u(3) as u8;
        let mut bsi = Bsi { acmod, clev: 0.707, slev: 0.707, ..Default::default() };
        if acmod & 1 != 0 && acmod != 1 {
            bsi.clev = CMIXLEV[b.u(2) as usize];
        }
        if acmod & 4 != 0 {
            bsi.slev = SURMIXLEV[b.u(2) as usize];
        }
        if acmod == 2 {
            b.u(2);
        }
        bsi.lfeon = b.bit();
        bsi.dialnorm = b.u(5) as u8;
        bsi.compre = b.bit();
        if bsi.compre {
            b.u(8);
        }
        if b.bit() {
            b.u(8);
        }
        if b.bit() {
            b.u(7);
        }
        if acmod == 0 {
            b.u(5);
            if b.bit() {
                b.u(8);
            }
            if b.bit() {
                b.u(8);
            }
            if b.bit() {
                b.u(7);
            }
        }
        b.u(2); // copyrightb, origbs
        if bsid == 6 {
            // Annex D: xbsi1e carries the Lo/Ro mix levels
            if b.bit() {
                let _dmixmod = b.u(2);
                let _ltrtc = b.u(3);
                let _ltrts = b.u(3);
                let loroc = b.u(3) as usize;
                let loros = b.u(3) as usize;
                if acmod & 1 != 0 && acmod != 1 {
                    bsi.clev = XMIXLEV[loroc];
                }
                if acmod & 4 != 0 {
                    bsi.slev = if loros < 3 { 0.841 } else { XMIXLEV[loros] };
                }
            }
            if b.bit() {
                b.u(14);
            }
        } else {
            if b.bit() {
                b.u(14);
            }
            if b.bit() {
                b.u(14);
            }
        }
        if b.bit() {
            let l = b.u(6) as u32;
            for _ in 0..=l {
                b.u(8);
            }
        }
        self.bsi = bsi;
        self.nfchans = NFCHANS[acmod as usize];
        self.fscod = fscod;
        self.blocks = 6;
        self.strmtyp = 0;
        Ok(())
    }

    fn eac3_bsi(&mut self, b: &mut Msb) -> R<()> {
        let strmtyp = b.u(2) as u8;
        let _substreamid = b.u(3);
        let _frmsiz = b.u(11);
        let fscod = b.u(2) as usize;
        if fscod == 3 {
            return Err("E-AC-3 at half sample rates (fscod 3) is not supported");
        }
        let numblkscod = b.u(2) as usize;
        let acmod = b.u(3) as u8;
        let lfeon = b.bit();
        let _bsid = b.u(5);
        let mut bsi = Bsi { acmod, lfeon, clev: 0.707, slev: 0.707, ..Default::default() };
        bsi.dialnorm = b.u(5) as u8;
        bsi.compre = b.bit();
        if bsi.compre {
            b.u(8);
        }
        if acmod == 0 {
            b.u(5);
            if b.bit() {
                b.u(8);
            }
        }
        if strmtyp == 1 && b.bit() {
            bsi.chanmap = Some(b.u(16) as u16);
        }
        let blocks = [1, 2, 3, 6][numblkscod];
        if b.bit() {
            // mixing metadata
            if acmod > 2 {
                b.u(2);
            }
            if acmod & 1 != 0 && acmod > 2 {
                let _ltrtc = b.u(3);
                bsi.clev = XMIXLEV[b.u(3) as usize];
            }
            if acmod & 4 != 0 {
                let _ltrts = b.u(3);
                let loros = b.u(3) as usize;
                bsi.slev = if loros < 3 { 0.841 } else { XMIXLEV[loros] };
            }
            if lfeon && b.bit() {
                bsi.lfemixlevcod = Some(b.u(5) as u8);
            }
            if strmtyp == 0 {
                let from = b.pos();
                if b.bit() {
                    b.u(6);
                }
                if acmod == 0 && b.bit() {
                    b.u(6);
                }
                if b.bit() {
                    b.u(6);
                }
                match b.u(2) {
                    1 => {
                        b.u(5);
                    }
                    2 => {
                        b.u(12);
                    }
                    3 => {
                        // mixdeflen and all that follows it: (mixdeflen + 2) octets
                        let at = b.pos();
                        let len = b.u(5) as usize;
                        let to = at + 8 * (len + 2);
                        while b.pos() < to && !b.over() {
                            let n = (to - b.pos()).min(32);
                            b.u(n as u32);
                        }
                    }
                    _ => {}
                }
                if acmod < 2 {
                    if b.bit() {
                        b.u(14);
                    }
                    if acmod == 0 && b.bit() {
                        b.u(14);
                    }
                }
                if b.bit() {
                    if numblkscod == 0 {
                        b.u(5);
                    } else {
                        for _ in 0..blocks {
                            if b.bit() {
                                b.u(5);
                            }
                        }
                    }
                }
                if let Some(m) = self.marks.as_mut() {
                    m.only_independent.push((from, b.pos() - from));
                }
            }
        }
        if b.bit() {
            // informational metadata
            b.u(5); // bsmod, copyrightb, origbs
            if acmod == 2 {
                b.u(4);
            }
            if acmod >= 6 {
                b.u(2);
            }
            if b.bit() {
                b.u(8);
            }
            if acmod == 0 && b.bit() {
                b.u(8);
            }
            if fscod < 3 {
                b.u(1);
            }
        }
        if strmtyp == 0 && numblkscod != 3 {
            if let Some(m) = self.marks.as_mut() {
                m.only_independent.push((b.pos(), 1));
            }
            b.u(1);
        }
        if strmtyp == 2 {
            let blkid = if numblkscod == 3 { true } else { b.bit() };
            if blkid {
                b.u(6);
            }
        }
        if b.bit() {
            let l = b.u(6) as u32;
            for _ in 0..=l {
                b.u(8);
            }
        }
        self.bsi = bsi;
        self.nfchans = NFCHANS[acmod as usize];
        self.fscod = fscod;
        self.blocks = blocks;
        self.strmtyp = strmtyp;
        Ok(())
    }

    fn audfrm(&mut self, b: &mut Msb, fr: &mut Frame) -> R<()> {
        let nb = self.blocks;
        let (expstre, ahte) = if nb == 6 { (b.bit(), b.bit()) } else { (true, false) };
        fr.snroffststr = b.u(2) as u8;
        if fr.snroffststr == 3 {
            return Err("reserved SNR offset strategy");
        }
        fr.transproce = b.bit();
        fr.blkswe = b.bit();
        if let Some(m) = self.marks.as_mut() {
            m.dithflage_at = Some(b.pos());
            m.nfchans = self.nfchans;
        }
        fr.dithflage = b.bit();
        fr.bamode = b.bit();
        fr.frmfgaincode = b.bit();
        fr.dbaflde = b.bit();
        fr.skipflde = b.bit();
        fr.spxattene = b.bit();
        let acmod = self.bsi.acmod;
        let nf = self.nfchans;
        if acmod > 1 {
            fr.cplstre[0] = true;
            fr.cplinu[0] = b.bit();
            for blk in 1..nb {
                fr.cplstre[blk] = b.bit();
                fr.cplinu[blk] = if fr.cplstre[blk] { b.bit() } else { fr.cplinu[blk - 1] };
            }
        }
        if expstre {
            for blk in 0..nb {
                if fr.cplinu[blk] {
                    fr.cplexpstr[blk] = b.u(2) as u8;
                }
                for ch in 0..nf {
                    fr.chexpstr[blk][ch] = b.u(2) as u8;
                }
            }
        } else {
            let ncplblks = fr.cplinu[..nb].iter().filter(|&&c| c).count();
            if acmod > 1 && ncplblks > 0 {
                let s = b.u(5) as usize;
                for blk in 0..6 {
                    fr.cplexpstr[blk] = FRMEXPSTR[s][blk];
                }
            }
            for ch in 0..nf {
                let s = b.u(5) as usize;
                for blk in 0..6 {
                    fr.chexpstr[blk][ch] = FRMEXPSTR[s][blk];
                }
            }
        }
        if self.bsi.lfeon {
            for blk in 0..nb {
                fr.lfeexpstr[blk] = b.bit() as u8;
            }
        }
        if self.strmtyp == 0 {
            let from = b.pos();
            let convexpstre = if nb != 6 { b.bit() } else { true };
            if convexpstre {
                for _ in 0..nf {
                    b.u(5);
                }
            }
            if let Some(m) = self.marks.as_mut() {
                m.only_independent.push((from, b.pos() - from));
            }
        }
        self.ahtinu = [false; 7];
        if ahte {
            let ncplblks = fr.cplinu[..6].iter().filter(|&&c| c).count();
            let ncplregs = (0..6).filter(|&blk| fr.cplinu[blk] && (fr.cplstre[blk] || fr.cplexpstr[blk] != 0)).count();
            if ncplblks == 6 && ncplregs == 1 {
                self.ahtinu[CPL] = b.bit();
            }
            for ch in 0..nf {
                let nchregs = (0..6).filter(|&blk| fr.chexpstr[blk][ch] != 0).count();
                if nchregs == 1 {
                    self.ahtinu[ch] = b.bit();
                }
            }
            if self.bsi.lfeon {
                let nlferegs = (0..6).filter(|&blk| fr.lfeexpstr[blk] != 0).count();
                if nlferegs == 1 {
                    self.ahtinu[LFE] = b.bit();
                }
            }
        }
        fr.aht_read = [false; 7];
        if fr.snroffststr == 0 {
            fr.frmcsnroffst = b.u(6) as i32;
            fr.frmfsnroffst = b.u(4) as i32;
        }
        if fr.transproce {
            // transient pre-noise processing data: read and not applied (an optional enhancement)
            for _ in 0..nf {
                if b.bit() {
                    b.u(18);
                }
            }
        }
        self.spxatten = [None; 5];
        if fr.spxattene {
            for ch in 0..nf {
                if b.bit() {
                    self.spxatten[ch] = Some(b.u(5) as usize);
                }
            }
        }
        if nb > 1 && b.bit() {
            let words = (b_len_words(b)).max(1);
            let bits = (nb - 1) * (4 + ceil_log2(words));
            let mut left = bits;
            while left > 0 {
                let n = left.min(32);
                b.u(n as u32);
                left -= n;
            }
        }
        self.firstspxcos = [true; 5];
        self.firstcplcos = [true; 5];
        self.firstcplleak = true;
        Ok(())
    }

    fn audblk(&mut self, b: &mut Msb, fr: &mut Frame, blk: usize) -> R<()> {
        let nf = self.nfchans;
        let acmod = self.bsi.acmod;
        let eac3 = self.eac3;
        if !eac3 || fr.blkswe {
            for ch in 0..nf {
                self.blksw[ch] = b.bit();
            }
        } else {
            self.blksw = [false; 5];
        }
        if !eac3 || fr.dithflage {
            for ch in 0..nf {
                let at = b.pos();
                self.dithflag[ch] = b.bit();
                if let (Some(m), true) = (self.marks.as_mut(), self.dithflag[ch]) {
                    m.set.push(at);
                }
            }
        } else {
            if let Some(m) = self.marks.as_mut() {
                m.insert_at.push(b.pos());
            }
            self.dithflag = [true; 5];
        }
        let dr = |v: u64| -> f32 {
            let x = ((v as i32) << 24 >> 29) + 1;
            let y = (32 + (v & 31)) as f32 / 64.0;
            y * (x as f32).exp2()
        };
        if b.bit() {
            self.dynrng[0] = dr(b.u(8));
        } else if blk == 0 {
            self.dynrng[0] = 1.0;
        }
        if acmod == 0 {
            if b.bit() {
                self.dynrng[1] = dr(b.u(8));
            } else if blk == 0 {
                self.dynrng[1] = 1.0;
            }
        }
        // spectral extension strategy and coordinates (E-AC-3)
        if eac3 {
            let spxstre = if blk == 0 { true } else { b.bit() };
            if spxstre {
                self.spxinu = b.bit();
                if self.spxinu {
                    if acmod == 1 {
                        self.chinspx[0] = true;
                    } else {
                        for ch in 0..nf {
                            self.chinspx[ch] = b.bit();
                        }
                    }
                    self.spxstrtf = b.u(2) as usize;
                    let spxbegf = b.u(3) as usize;
                    let spxendf = b.u(3) as usize;
                    self.spxbegf = spxbegf;
                    self.spx_begin = if spxbegf < 6 { spxbegf + 2 } else { spxbegf * 2 - 3 };
                    self.spx_end = if spxendf < 3 { spxendf + 5 } else { spxendf * 2 + 3 };
                    if self.spx_begin >= self.spx_end || self.spxstrtf >= self.spx_begin {
                        return Err("spectral extension band limits out of order");
                    }
                    if b.bit() {
                        for bnd in self.spx_begin + 1..self.spx_end {
                            self.spxbndstrc[bnd] = b.bit();
                        }
                    } else if fr.first_spx {
                        self.spxbndstrc = DEFSPXBNDSTRC;
                    }
                    fr.first_spx = false;
                } else {
                    self.chinspx = [false; 5];
                    self.firstspxcos = [true; 5];
                }
            }
            if self.spxinu {
                let nbnds = self.spx_bands().0;
                for ch in 0..nf {
                    if !self.chinspx[ch] {
                        self.firstspxcos[ch] = true;
                        continue;
                    }
                    let coe = if self.firstspxcos[ch] {
                        self.firstspxcos[ch] = false;
                        true
                    } else {
                        b.bit()
                    };
                    if coe {
                        let spxblnd = b.u(5) as f32 / 32.0;
                        let mstr = b.u(2) as i32;
                        let (_, sizes) = self.spx_bands();
                        let mut spxmant = 25 + 12 * self.spx_begin;
                        let end_bin = (25 + 12 * self.spx_end) as f32;
                        for bnd in 0..nbnds {
                            let e = b.u(4) as i32;
                            let m = b.u(2) as f32;
                            let t = if e == 15 { m / 4.0 } else { (m + 4.0) / 8.0 };
                            self.spxco[ch][bnd] = t * pow2(e + 3 * mstr);
                            let size = sizes[bnd];
                            let nratio = (((spxmant as f32 + 0.5 * size as f32) / end_bin) - spxblnd).clamp(0.0, 1.0);
                            self.nblend[ch][bnd] = nratio.sqrt();
                            self.sblend[ch][bnd] = (1.0 - nratio).sqrt();
                            spxmant += size;
                        }
                    }
                }
            }
        }
        // coupling strategy
        let cplstre = if eac3 { fr.cplstre[blk] } else { b.bit() };
        let was_cplinu = self.cplinu;
        if cplstre {
            let cplinu = if eac3 { fr.cplinu[blk] } else { b.bit() };
            self.cplinu = cplinu;
            if cplinu {
                self.ecplinu = if eac3 { b.bit() } else { false };
                if eac3 && acmod == 2 {
                    self.chincpl[0] = true;
                    self.chincpl[1] = true;
                } else {
                    for ch in 0..nf {
                        self.chincpl[ch] = b.bit();
                    }
                }
                if self.chincpl[..nf].iter().filter(|&&c| c).count() < 2 && !eac3 {
                    return Err("coupling with fewer than two channels");
                }
                if !self.ecplinu {
                    self.phsflginu = acmod == 2 && b.bit();
                    self.cplbegf = b.u(4) as i32;
                    self.cplendf = if !eac3 || !self.spxinu {
                        b.u(4) as i32
                    } else if self.spxbegf < 6 {
                        self.spxbegf as i32 - 2
                    } else {
                        self.spxbegf as i32 * 2 - 7
                    };
                    let ncplsubnd = 3 + self.cplendf - self.cplbegf;
                    if ncplsubnd < 1 {
                        return Err("coupling ends before it begins");
                    }
                    let explicit = if eac3 { b.bit() } else { true };
                    if explicit {
                        for bnd in 1..ncplsubnd as usize {
                            self.cplbndstrc[self.cplbegf as usize + bnd] = b.bit();
                        }
                    } else if !fr.cpl_seen {
                        for bnd in 1..ncplsubnd as usize {
                            let s = self.cplbegf as usize + bnd;
                            self.cplbndstrc[s] = DEFCPLBNDSTRC[s];
                        }
                    }
                    self.cplbndstrc[self.cplbegf as usize] = false;
                } else {
                    let ecplbegf = b.u(4) as usize;
                    self.ecpl_begin = if ecplbegf < 3 {
                        ecplbegf * 2
                    } else if ecplbegf < 13 {
                        ecplbegf + 2
                    } else {
                        ecplbegf * 2 - 10
                    };
                    self.ecpl_end = if !self.spxinu {
                        b.u(4) as usize + 7
                    } else if self.spxbegf < 6 {
                        self.spxbegf + 5
                    } else {
                        self.spxbegf * 2
                    };
                    if self.ecpl_end > 22 || self.ecpl_begin >= self.ecpl_end {
                        return Err("enhanced coupling band limits out of order");
                    }
                    if b.bit() {
                        for sbnd in (self.ecpl_begin + 1).max(9)..self.ecpl_end {
                            self.ecplbndstrc[sbnd] = b.bit();
                        }
                    } else if !fr.ecpl_seen {
                        self.ecplbndstrc = DEFECPLBNDSTRC;
                    }
                    for s in 0..=self.ecpl_begin.max(8) {
                        self.ecplbndstrc[s] = false;
                    }
                    fr.ecpl_seen = true;
                }
                fr.cpl_seen = true;
            } else {
                self.chincpl = [false; 5];
                self.firstcplcos = [true; 5];
                self.firstcplleak = true;
                self.phsflginu = false;
                self.ecplinu = false;
            }
        }
        // coupling coordinates
        if self.cplinu {
            if !self.ecplinu {
                let (nbnd, band_of) = self.cpl_bands();
                let mut any = [false; 2];
                for ch in 0..nf {
                    if !self.chincpl[ch] {
                        self.firstcplcos[ch] = true;
                        continue;
                    }
                    let coe = if eac3 && self.firstcplcos[ch] {
                        self.firstcplcos[ch] = false;
                        true
                    } else {
                        b.bit()
                    };
                    if ch < 2 {
                        any[ch] = coe;
                    }
                    if coe {
                        let mstr = b.u(2) as i32;
                        let mut co = [0f32; 18];
                        for c in co.iter_mut().take(nbnd) {
                            let e = b.u(4) as i32;
                            let m = b.u(4) as f32;
                            let t = if self.fault == FAULT_CPL {
                                0.5
                            } else if e == 15 {
                                m / 16.0
                            } else {
                                (m + 16.0) / 32.0
                            };
                            *c = t * pow2(e + 3 * mstr);
                        }
                        for s in self.cplbegf as usize..(3 + self.cplendf) as usize {
                            self.cplco[ch][s] = co[band_of[s]];
                        }
                    } else if !eac3 && (blk == 0 || !was_cplinu) {
                        return Err("coupling coordinates missing where they must be sent");
                    }
                }
                if acmod == 2 && self.phsflginu && (any[0] || any[1]) {
                    let mut f = [false; 18];
                    for v in f.iter_mut().take(nbnd) {
                        *v = b.bit();
                    }
                    for s in self.cplbegf as usize..(3 + self.cplendf) as usize {
                        self.phsflg[s] = f[band_of[s]];
                    }
                } else if !self.phsflginu {
                    self.phsflg = [false; 18];
                }
            } else {
                let mut firstchincpl = None;
                b.u(1); // reserved
                let (nbnd, band_of) = self.ecpl_bands();
                for ch in 0..nf {
                    if !self.chincpl[ch] {
                        self.firstcplcos[ch] = true;
                        continue;
                    }
                    let first = *firstchincpl.get_or_insert(ch);
                    let (param1e, rsvd) = if self.firstcplcos[ch] {
                        self.firstcplcos[ch] = false;
                        (true, ch > first)
                    } else {
                        let p = b.bit();
                        (p, if ch > first { b.bit() } else { false })
                    };
                    if param1e {
                        let mut amp = [0f32; 23];
                        for a in amp.iter_mut().take(nbnd) {
                            let v = b.u(5) as usize;
                            let (e, m) = ECPLAMP[v];
                            *a = if v == 31 { 0.0 } else { m as f32 / 32.0 * pow2(e as i32) };
                        }
                        for s in self.ecpl_begin..self.ecpl_end {
                            self.ecplamp[ch][s] = amp[band_of[s]];
                        }
                    }
                    if rsvd {
                        let mut left = 9 * nbnd.saturating_sub(1);
                        while left > 0 {
                            let n = left.min(32);
                            b.u(n as u32);
                            left -= n;
                        }
                    }
                    if ch > first {
                        b.u(1);
                    }
                }
            }
        }
        // rematrixing
        if acmod == 2 {
            let rematstr = if eac3 && blk == 0 { true } else { b.bit() };
            if rematstr {
                let n = self.nrematbd();
                for f in self.rematflg.iter_mut().take(n) {
                    *f = b.bit();
                }
            } else if !eac3 && blk == 0 {
                return Err("rematrixing strategy missing in block 0");
            }
        }
        // exponent strategies
        let mut chexpstr = [0u8; 5];
        let (cplexpstr, lfeexpstr);
        if eac3 {
            chexpstr[..nf].copy_from_slice(&fr.chexpstr[blk][..nf]);
            cplexpstr = if self.cplinu { fr.cplexpstr[blk] } else { 0 };
            lfeexpstr = if self.bsi.lfeon { fr.lfeexpstr[blk] } else { 0 };
        } else {
            cplexpstr = if self.cplinu { b.u(2) as u8 } else { 0 };
            for s in chexpstr.iter_mut().take(nf) {
                *s = b.u(2) as u8;
            }
            lfeexpstr = if self.bsi.lfeon { b.u(1) as u8 } else { 0 };
        }
        if blk == 0 && !eac3 && (chexpstr[..nf].contains(&0) || (self.bsi.lfeon && lfeexpstr == 0)) {
            return Err("exponents reused in block 0");
        }
        if self.cplinu && cplexpstr == 0 && (!was_cplinu || blk == 0) && !eac3 {
            return Err("coupling exponents reused where coupling starts");
        }
        for ch in 0..nf {
            if chexpstr[ch] != 0 && !self.chincpl[ch] && !(self.spxinu && self.chinspx[ch]) {
                self.chbwcod[ch] = b.u(6) as usize;
                if self.chbwcod[ch] > 60 {
                    return Err("channel bandwidth code above 60");
                }
            }
        }
        // the coupling channel's range and the channels' ends
        let (cplstrt, cplend) = if self.ecplinu {
            (ECPLSUBBNDTAB[self.ecpl_begin], ECPLSUBBNDTAB[self.ecpl_end])
        } else {
            ((37 + 12 * self.cplbegf).max(0) as usize, (37 + 12 * (self.cplendf + 3)).max(0) as usize)
        };
        let mut new_exp = [false; 7];
        for ch in 0..nf {
            let end = if self.cplinu && self.chincpl[ch] {
                cplstrt
            } else if self.spxinu && self.chinspx[ch] {
                25 + 12 * self.spx_begin
            } else {
                (self.chbwcod[ch] + 12) * 3 + 37
            };
            if end != self.end[ch] && chexpstr[ch] == 0 {
                return Err("exponents reused while the channel's bandwidth changed");
            }
            self.strt[ch] = 0;
            self.end[ch] = end;
        }
        // exponents
        if self.cplinu {
            if (cplstrt, cplend) != (self.strt[CPL], self.end[CPL]) && cplexpstr == 0 {
                return Err("coupling exponents reused while its range changed");
            }
            self.strt[CPL] = cplstrt;
            self.end[CPL] = cplend;
            if cplexpstr != 0 {
                let absexp = (b.u(4) as i32) << 1;
                let ngrps = (cplend - cplstrt) / (3 << (cplexpstr - 1));
                self.exponents(b, CPL, cplexpstr, absexp, ngrps, cplstrt, true)?;
                new_exp[CPL] = true;
            }
        }
        for ch in 0..nf {
            if chexpstr[ch] != 0 {
                let absexp = b.u(4) as i32;
                let end = self.end[ch];
                let ngrps = match chexpstr[ch] {
                    1 => (end - 1) / 3,
                    2 => (end - 1 + 3) / 6,
                    _ => (end - 1 + 9) / 12,
                };
                self.exponents(b, ch, chexpstr[ch], absexp, ngrps, 0, false)?;
                b.u(2); // gainrng
                new_exp[ch] = true;
            }
        }
        if self.bsi.lfeon {
            self.strt[LFE] = 0;
            self.end[LFE] = 7;
            if lfeexpstr != 0 {
                let absexp = b.u(4) as i32;
                self.exponents(b, LFE, 1, absexp, 2, 0, false)?;
                new_exp[LFE] = true;
            }
        }
        // bit allocation parameters
        let mut realloc = new_exp;
        let baie = if !eac3 || fr.bamode { b.bit() } else { false };
        if baie {
            self.sdcycod = b.u(2) as usize;
            self.fdcycod = b.u(2) as usize;
            self.sgaincod = b.u(2) as usize;
            self.dbpbcod = b.u(2) as usize;
            self.floorcod = b.u(3) as usize;
            realloc = [true; 7];
        } else if eac3 && !fr.bamode {
            (self.sdcycod, self.fdcycod, self.sgaincod, self.dbpbcod, self.floorcod) = (2, 1, 1, 2, 7);
            if blk == 0 {
                realloc = [true; 7];
            }
        } else if blk == 0 {
            return Err("bit allocation parameters missing in block 0");
        }
        if !eac3 {
            if b.bit() {
                self.csnroffst = b.u(6) as i32;
                if self.cplinu {
                    self.fsnroffst[CPL] = b.u(4) as i32;
                    self.fgaincod[CPL] = b.u(3) as usize;
                }
                for ch in 0..nf {
                    self.fsnroffst[ch] = b.u(4) as i32;
                    self.fgaincod[ch] = b.u(3) as usize;
                }
                if self.bsi.lfeon {
                    self.fsnroffst[LFE] = b.u(4) as i32;
                    self.fgaincod[LFE] = b.u(3) as usize;
                }
                realloc = [true; 7];
            } else if blk == 0 {
                return Err("SNR offsets missing in block 0");
            }
        } else {
            if fr.snroffststr == 0 {
                self.csnroffst = fr.frmcsnroffst;
                self.fsnroffst = [fr.frmfsnroffst; 7];
                if blk == 0 {
                    realloc = [true; 7];
                }
            } else {
                let snroffste = if blk == 0 { true } else { b.bit() };
                if snroffste {
                    self.csnroffst = b.u(6) as i32;
                    if fr.snroffststr == 1 {
                        self.fsnroffst = [b.u(4) as i32; 7];
                    } else {
                        if self.cplinu {
                            self.fsnroffst[CPL] = b.u(4) as i32;
                        }
                        for ch in 0..nf {
                            self.fsnroffst[ch] = b.u(4) as i32;
                        }
                        if self.bsi.lfeon {
                            self.fsnroffst[LFE] = b.u(4) as i32;
                        }
                    }
                    realloc = [true; 7];
                }
            }
            let fgaincode = fr.frmfgaincode && b.bit();
            let before = self.fgaincod;
            if fgaincode {
                if self.cplinu {
                    self.fgaincod[CPL] = b.u(3) as usize;
                }
                for ch in 0..nf {
                    self.fgaincod[ch] = b.u(3) as usize;
                }
                if self.bsi.lfeon {
                    self.fgaincod[LFE] = b.u(3) as usize;
                }
            } else {
                self.fgaincod = [4; 7];
            }
            if before != self.fgaincod {
                realloc = [true; 7];
            }
            if self.strmtyp == 0 {
                let from = b.pos();
                if b.bit() {
                    b.u(10);
                }
                if let Some(m) = self.marks.as_mut() {
                    m.only_independent.push((from, b.pos() - from));
                }
            }
        }
        if self.cplinu {
            let cplleake = if eac3 && self.firstcplleak {
                self.firstcplleak = false;
                true
            } else {
                b.bit()
            };
            if cplleake {
                self.cplfleak = b.u(3) as i32;
                self.cplsleak = b.u(3) as i32;
                realloc[CPL] = true;
            } else if !eac3 && (blk == 0 || !was_cplinu) {
                return Err("coupling leak values missing where coupling starts");
            }
        }
        // delta bit allocation
        if !eac3 || fr.dbaflde {
            if b.bit() {
                let mut mode = [2u8; 7];
                if self.cplinu {
                    mode[CPL] = b.u(2) as u8;
                }
                for m in mode.iter_mut().take(nf) {
                    *m = b.u(2) as u8;
                }
                let slots: Vec<usize> = if self.cplinu { std::iter::once(CPL).chain(0..nf).collect() } else { (0..nf).collect() };
                for &s in &slots {
                    match mode[s] {
                        1 => {
                            let nseg = b.u(3) as usize + 1;
                            let mut d = Delta { on: true, nseg, ..Default::default() };
                            for k in 0..nseg {
                                d.offst[k] = b.u(5) as u8;
                                d.len[k] = b.u(4) as u8;
                                d.ba[k] = b.u(3) as u8;
                            }
                            self.delta[s] = d;
                        }
                        2 => self.delta[s].on = false,
                        3 => return Err("reserved delta bit allocation code"),
                        _ => {}
                    }
                }
                realloc = [true; 7];
            } else if blk == 0 {
                self.delta = [Delta::default(); 7];
            }
        } else if blk == 0 {
            self.delta = [Delta::default(); 7];
        }
        if (!eac3 || fr.skipflde) && b.bit() {
            let l = b.u(9) as usize;
            for _ in 0..l {
                b.u(8);
            }
        }
        // bit allocation
        let all_zero = self.csnroffst == 0 && {
            let mut z = (0..nf).all(|ch| self.fsnroffst[ch] == 0);
            if self.cplinu {
                z &= self.fsnroffst[CPL] == 0;
            }
            if self.bsi.lfeon {
                z &= self.fsnroffst[LFE] == 0;
            }
            z
        };
        let mut slots = [false; 7];
        slots[..nf].iter_mut().for_each(|s| *s = true);
        slots[CPL] = self.cplinu;
        slots[LFE] = self.bsi.lfeon;
        for s in 0..7 {
            if !slots[s] || !realloc[s] {
                continue;
            }
            if self.ahtinu[s] && fr.aht_read[s] {
                continue;
            }
            if all_zero {
                self.bap[s] = [0; 256];
            } else {
                self.bit_allocation(s);
            }
        }
        // mantissas
        let mut g = Groups::default();
        let mut got_cpl = false;
        self.coef.iter_mut().for_each(|c| c.fill(0.0));
        for ch in 0..nf {
            self.mantissas(b, ch, &mut g, fr, blk)?;
            if self.cplinu && self.chincpl[ch] && !got_cpl {
                self.mantissas(b, CPL, &mut g, fr, blk)?;
                got_cpl = true;
            }
        }
        if self.bsi.lfeon {
            self.mantissas(b, LFE, &mut g, fr, blk)?;
        }
        Ok(())
    }

    /// Coupling bands: their count and the band of each sub-band (4.4.3.13).
    fn cpl_bands(&self) -> (usize, [usize; 18]) {
        let mut band_of = [0usize; 18];
        let mut n = 0usize;
        for s in self.cplbegf.max(0) as usize..(3 + self.cplendf).clamp(0, 18) as usize {
            if s > self.cplbegf as usize && !self.cplbndstrc[s] {
                n += 1;
            }
            band_of[s] = n;
        }
        (n + 1, band_of)
    }

    /// Enhanced coupling bands (E.1.3.3.19): their count and the band of each sub-band.
    fn ecpl_bands(&self) -> (usize, [usize; 23]) {
        let mut band_of = [0usize; 23];
        let mut n = 0usize;
        for s in self.ecpl_begin..self.ecpl_end {
            if s > self.ecpl_begin && !self.ecplbndstrc[s] {
                n += 1;
            }
            band_of[s] = n;
        }
        (n + 1, band_of)
    }

    /// Spectral extension bands (E.2.6.2): their count and sizes in bins.
    fn spx_bands(&self) -> (usize, [usize; 18]) {
        let mut sizes = [0usize; 18];
        let mut n = 1usize;
        sizes[0] = 12;
        for bnd in self.spx_begin + 1..self.spx_end {
            if !self.spxbndstrc[bnd] {
                sizes[n] = 12;
                n += 1;
            } else {
                sizes[n - 1] += 12;
            }
        }
        (n, sizes)
    }

    fn nrematbd(&self) -> usize {
        if self.cplinu {
            if self.ecplinu {
                // E.2.3.2 by ecplbegf, from the begin sub-band it gave
                let b = self.ecpl_begin;
                let ecplbegf = if b < 6 { b / 2 } else if b < 15 { b - 2 } else { (b + 10) / 2 };
                match ecplbegf {
                    0 => 0,
                    1 => 1,
                    2 => 2,
                    3 | 4 => 3,
                    _ => 4,
                }
            } else if self.cplbegf == 0 {
                2
            } else if self.cplbegf < 3 {
                3
            } else {
                4
            }
        } else if self.spxinu && self.eac3 {
            if self.spxbegf < 2 {
                3
            } else {
                4
            }
        } else {
            4
        }
    }

    /// Decodes a set of grouped exponents (clause 6.1.3) into `exp[s]`, from bin `first` on (the coupling
    /// channel's absolute exponent is only a reference).
    #[allow(clippy::too_many_arguments)]
    fn exponents(&mut self, b: &mut Msb, s: usize, strategy: u8, absexp: i32, ngrps: usize, first: usize, cpl: bool) -> R<()> {
        let grpsize = 1usize << (strategy - 1);
        let mut prev = absexp;
        let mut at = first;
        let exp = &mut self.exp[s];
        if !cpl {
            exp[at] = absexp as u8;
            at += 1;
        }
        for _ in 0..ngrps {
            let gexp = b.u(7) as i32;
            if gexp > 124 {
                return Err("grouped exponent above 124");
            }
            let mut d = [gexp / 25 - 2, (gexp % 25) / 5 - 2, gexp % 5 - 2];
            if self.fault == FAULT_EXP {
                d[2] = 0;
            }
            for dd in d {
                prev += dd;
                if !(0..=24).contains(&prev) {
                    return Err("exponent out of range");
                }
                for _ in 0..grpsize {
                    if at < 256 {
                        exp[at] = prev as u8;
                    }
                    at += 1;
                }
            }
        }
        Ok(())
    }

    /// The parametric bit allocation of clause 6.2.2 (with the high-efficiency table for AHT channels,
    /// E.2.4.3) for one channel slot.
    fn bit_allocation(&mut self, s: usize) {
        let (start, end) = (self.strt[s], self.end[s]);
        if end <= start || end > 256 {
            return;
        }
        let exp = &self.exp[s];
        let sdecay = SLOWDEC[self.sdcycod] as i32;
        let fdecay = FASTDEC[self.fdcycod] as i32;
        let sgain = SLOWGAIN[self.sgaincod] as i32;
        let dbknee = DBPBTAB[self.dbpbcod] as i32;
        let floor = FLOORTAB[self.floorcod] as i32;
        let fgain = FASTGAIN[self.fgaincod[s]] as i32;
        let snroffset = (((self.csnroffst - 15) << 4) + self.fsnroffst[s]) << 2;
        let mut psd = [0i32; 256];
        for bin in start..end {
            psd[bin] = 3072 - ((exp[bin] as i32) << 7);
        }
        let logadd = |a: i32, b: i32| -> i32 {
            let c = a - b;
            let addr = ((c.abs() >> 1) as usize).min(255);
            if c >= 0 {
                a + LATAB[addr] as i32
            } else {
                b + LATAB[addr] as i32
            }
        };
        let mut bndpsd = [0i32; 50];
        let mut j = start;
        let mut k = MASKTAB[start] as usize;
        loop {
            let lastbin = (BNDTAB[k] as usize + BNDSZ[k] as usize).min(end);
            bndpsd[k] = psd[j];
            j += 1;
            while j < lastbin {
                bndpsd[k] = logadd(bndpsd[k], psd[j]);
                j += 1;
            }
            k += 1;
            if end <= lastbin || k >= 50 {
                break;
            }
        }
        let bndstrt = MASKTAB[start] as usize;
        let bndend = MASKTAB[end - 1] as usize + 1;
        let mut excite = [0i32; 50];
        let calc_lowcomp = |a: i32, b0: i32, b1: i32, bin: usize| -> i32 {
            if bin < 7 {
                if b0 + 256 == b1 {
                    384
                } else if b0 > b1 {
                    (a - 64).max(0)
                } else {
                    a
                }
            } else if bin < 20 {
                if b0 + 256 == b1 {
                    320
                } else if b0 > b1 {
                    (a - 64).max(0)
                } else {
                    a
                }
            } else {
                (a - 128).max(0)
            }
        };
        let (mut fastleak, mut slowleak);
        let begin;
        if bndstrt == 0 {
            let mut lowcomp = 0;
            lowcomp = calc_lowcomp(lowcomp, bndpsd[0], bndpsd[1], 0);
            excite[0] = bndpsd[0] - fgain - lowcomp;
            lowcomp = calc_lowcomp(lowcomp, bndpsd[1], bndpsd[2], 1);
            excite[1] = bndpsd[1] - fgain - lowcomp;
            let mut b0 = 7;
            fastleak = 0;
            slowleak = 0;
            for bin in 2..7 {
                let not_lfe_last = bndend != 7 || bin != 6;
                if not_lfe_last {
                    lowcomp = calc_lowcomp(lowcomp, bndpsd[bin], bndpsd[bin + 1], bin);
                }
                fastleak = bndpsd[bin] - fgain;
                slowleak = bndpsd[bin] - sgain;
                excite[bin] = fastleak - lowcomp;
                if not_lfe_last && bndpsd[bin] <= bndpsd[bin + 1] {
                    b0 = bin + 1;
                    break;
                }
            }
            for bin in b0..bndend.min(22) {
                if bndend != 7 || bin != 6 {
                    lowcomp = calc_lowcomp(lowcomp, bndpsd[bin], bndpsd[bin + 1], bin);
                }
                fastleak -= fdecay;
                fastleak = fastleak.max(bndpsd[bin] - fgain);
                slowleak -= sdecay;
                slowleak = slowleak.max(bndpsd[bin] - sgain);
                excite[bin] = (fastleak - lowcomp).max(slowleak);
            }
            begin = 22;
        } else {
            fastleak = (self.cplfleak << 8) + 768;
            slowleak = (self.cplsleak << 8) + 768;
            begin = bndstrt;
        }
        for bin in begin..bndend {
            fastleak -= fdecay;
            fastleak = fastleak.max(bndpsd[bin] - fgain);
            slowleak -= sdecay;
            slowleak = slowleak.max(bndpsd[bin] - sgain);
            excite[bin] = fastleak.max(slowleak);
        }
        let mut mask = [0i32; 50];
        for bin in bndstrt..bndend {
            if bndpsd[bin] < dbknee {
                excite[bin] += (dbknee - bndpsd[bin]) >> 2;
            }
            mask[bin] = excite[bin].max(HTH[self.fscod][bin] as i32);
        }
        let dl = self.delta[s];
        if dl.on && s != LFE {
            let mut band = 0usize;
            for seg in 0..dl.nseg {
                band += dl.offst[seg] as usize;
                let delta = if dl.ba[seg] >= 4 { (dl.ba[seg] as i32 - 3) << 7 } else { (dl.ba[seg] as i32 - 4) << 7 };
                for _ in 0..dl.len[seg] {
                    if band < 50 {
                        mask[band] += delta;
                    }
                    band += 1;
                }
            }
        }
        let table: &[u8; 64] = if self.ahtinu[s] { &HEBAPTAB } else { &BAPTAB };
        let bap = &mut self.bap[s];
        let mut i = start;
        let mut j = MASKTAB[start] as usize;
        loop {
            let lastbin = (BNDTAB[j] as usize + BNDSZ[j] as usize).min(end);
            let mut m = mask[j] - snroffset - floor;
            if m < 0 {
                m = 0;
            }
            m &= 0x1fe0;
            m += floor;
            while i < lastbin {
                let addr = ((psd[i] - m) >> 5).clamp(0, 63) as usize;
                bap[i] = table[addr];
                i += 1;
            }
            j += 1;
            if end <= lastbin || j >= 50 {
                break;
            }
        }
    }

    /// Reads the mantissas of one channel slot for this block and dequantizes them into `coef[s]`.
    fn mantissas(&mut self, b: &mut Msb, s: usize, g: &mut Groups, fr: &mut Frame, blk: usize) -> R<()> {
        let (start, end) = (self.strt[s], self.end[s]);
        if self.ahtinu[s] {
            if !fr.aht_read[s] {
                self.aht_mantissas(b, s)?;
                fr.aht_read[s] = true;
            }
            for bin in start..end {
                self.coef[s][bin] = self.aht[s][blk][bin] * pow2(self.exp[s][bin] as i32);
            }
            if s == CPL {
                for bin in start..end {
                    self.cpl_zero[bin] = false;
                }
            }
            return Ok(());
        }
        if start >= end {
            return Ok(());
        }
        let mut bits = Cache::new(b);
        let dithered = s < 5 && self.dithflag[s] && self.dither_on;
        let mut rng = self.rng;
        let (bap, exp, coef) = (&self.bap[s][start..end], &self.exp[s][start..end], &mut self.coef[s][start..end]);
        let n = bap.len();
        let (exp, coef) = (&exp[..n], &mut coef[..n]);
        // a bad code leaves the dither sequence where it got to, for the frames after this one
        let read = 'bins: {
            for i in 0..n {
                let bap = bap[i];
                let v: f32 = match bap {
                    0 => {
                        if s == CPL {
                            self.cpl_zero[start + i] = true;
                            0.0
                        } else if dithered {
                            dither(&mut rng)
                        } else {
                            0.0
                        }
                    }
                    1 => {
                        if g.g1.1 == 0 {
                            let c = bits.u(5) as usize;
                            if c > 26 {
                                break 'bins Err("3-level mantissa group above 26");
                            }
                            g.g1.0 = GROUP3[c];
                            g.g1.1 = 3;
                        }
                        g.g1.1 -= 1;
                        g.g1.0[2 - g.g1.1]
                    }
                    2 => {
                        if g.g2.1 == 0 {
                            let c = bits.u(7) as usize;
                            if c > 124 {
                                break 'bins Err("5-level mantissa group above 124");
                            }
                            g.g2.0 = GROUP5[c];
                            g.g2.1 = 3;
                        }
                        g.g2.1 -= 1;
                        g.g2.0[2 - g.g2.1]
                    }
                    3 => {
                        let c = bits.u(3) as usize;
                        if c == 7 {
                            break 'bins Err("7-level mantissa code 7");
                        }
                        LEVEL7[c]
                    }
                    4 => {
                        if g.g4.1 == 0 {
                            let c = bits.u(7) as usize;
                            if c > 120 {
                                break 'bins Err("11-level mantissa group above 120");
                            }
                            g.g4.0 = GROUP11[c];
                            g.g4.1 = 2;
                        }
                        g.g4.1 -= 1;
                        g.g4.0[1 - g.g4.1]
                    }
                    5 => {
                        let c = bits.u(4) as usize;
                        if c == 15 {
                            break 'bins Err("15-level mantissa code 15");
                        }
                        LEVEL15[c]
                    }
                    _ => {
                        let w = QNTZTAB[bap as usize];
                        bits.s(w) as f32 * pow2(w as i32 - 1)
                    }
                };
                if s == CPL && bap != 0 {
                    self.cpl_zero[start + i] = false;
                }
                coef[i] = v * pow2(exp[i] as i32);
            }
            Ok(())
        };
        bits.end();
        self.rng = rng;
        read
    }

    /// Reads all six blocks' mantissas of an AHT channel (E.1.2.4, E.2.4) and inverts the DCT (E.2.4.5):
    /// `aht[s][block][bin]` (before the exponents).
    fn aht_mantissas(&mut self, b: &mut Msb, s: usize) -> R<()> {
        let (start, end) = (self.strt[s], self.end[s]);
        let gaqmod = b.u(2) as u8;
        let endbap = if gaqmod < 2 { 12 } else { 17 };
        let hebap = self.bap[s];
        let mut gaqbin = [0i8; 256];
        let mut active = 0usize;
        for bin in start..end {
            let h = hebap[bin];
            gaqbin[bin] = if h > 7 && h < endbap {
                active += 1;
                1
            } else if h >= endbap {
                -1
            } else {
                0
            };
        }
        let mut gains = Vec::with_capacity(active);
        match gaqmod {
            1 | 2 => {
                let big = if gaqmod == 1 { 2u8 } else { 4 };
                for _ in 0..active {
                    gains.push(if b.bit() { big } else { 1 });
                }
            }
            3 => {
                for _ in 0..active.div_ceil(3) {
                    let c = b.u(5) as usize;
                    if c > 26 {
                        return Err("GAQ gain group above 26");
                    }
                    for m in [c / 9, (c % 9) / 3, c % 3] {
                        gains.push([1u8, 2, 4][m]);
                    }
                }
            }
            _ => gains.resize(active, 1),
        }
        let mut gi = 0usize;
        let mut x = [[0f32; 6]; 256];
        for bin in start..end {
            let h = hebap[bin] as usize;
            if h == 0 {
                continue;
            }
            if gaqbin[bin] == 0 {
                let bits = [0u32, 2, 3, 4, 5, 7, 8, 9][h];
                let idx = b.u(bits) as usize;
                let row: &[i16; 6] = match h {
                    1 => &VQ1[idx],
                    2 => &VQ2[idx],
                    3 => &VQ3[idx],
                    4 => &VQ4[idx],
                    5 => &VQ5[idx],
                    6 => &VQ6[idx],
                    _ => &VQ7[idx],
                };
                for j in 0..6 {
                    x[bin][j] = row[j] as f32 / 32768.0;
                }
                continue;
            }
            let gk = if gaqbin[bin] == 1 {
                gi += 1;
                gains[gi - 1]
            } else {
                1
            };
            let m = [3u32, 4, 5, 6, 7, 8, 9, 10, 11, 12, 14, 16][h - 8];
            let remap = &GAQ_REMAP[h - 8];
            for j in 0..6 {
                let frac = |v: i64, bits: u32| v as f32 * pow2(bits as i32 - 1);
                let large = |b: &mut Msb, bits: u32, col: usize| -> f32 {
                    let c = b.s(bits);
                    let xv = frac(c, bits);
                    let r = &remap[(c < 0) as usize];
                    xv + r[col] as f32 / 32768.0 * xv + r[col + 1] as f32 / 32768.0
                };
                x[bin][j] = match gk {
                    1 => large(b, m, 0),
                    2 => {
                        let c = b.s(m - 1);
                        if c == -(1i64 << (m - 2)) {
                            large(b, m - 1, 2)
                        } else {
                            frac(c, m - 1) / 2.0
                        }
                    }
                    _ => {
                        let c = b.s(m - 2);
                        if c == -(1i64 << (m - 3)) {
                            large(b, m, 4)
                        } else {
                            frac(c, m - 2) / 4.0
                        }
                    }
                };
            }
        }
        // C(k, m) = sqrt(2) sum_j R_j X(k, j) cos(j (2m + 1) pi / 12)
        let mut cs = [[0f32; 6]; 6];
        for (m, row) in cs.iter_mut().enumerate() {
            for (j, c) in row.iter_mut().enumerate() {
                let r = if j == 0 { std::f64::consts::FRAC_1_SQRT_2 } else { 1.0 };
                *c = (std::f64::consts::SQRT_2 * r * (j as f64 * (2 * m + 1) as f64 * std::f64::consts::PI / 12.0).cos()) as f32;
            }
        }
        for bin in start..end {
            for (m, row) in cs.iter().enumerate() {
                let mut v = 0f32;
                for j in 0..6 {
                    v += row[j] * x[bin][j];
                }
                self.aht[s][m][bin] = v;
            }
        }
        Ok(())
    }

    /// Decoupling, rematrixing and spectral extension of the block's coefficients (clauses 6.4, 6.5, E.2.5,
    /// E.2.6).
    fn reconstruct(&mut self, _blk: usize) {
        let nf = self.nfchans;
        if self.cplinu {
            let (cs, ce) = (self.strt[CPL], self.end[CPL]);
            for ch in 0..nf {
                if !self.chincpl[ch] {
                    continue;
                }
                for bin in cs..ce {
                    let base = if self.cpl_zero[bin] {
                        if self.dithflag[ch] {
                            self.dither() * pow2(self.exp[CPL][bin] as i32)
                        } else {
                            0.0
                        }
                    } else {
                        self.coef[CPL][bin]
                    };
                    let v = if self.ecplinu {
                        let sb = ECPLSUBBNDTAB.partition_point(|&t| t <= bin) - 1;
                        base * self.ecplamp[ch][sb]
                    } else {
                        let sb = (bin - 37) / 12;
                        let mut v = base * self.cplco[ch][sb] * 8.0;
                        if ch == 1 && self.bsi.acmod == 2 && self.phsflg[sb] {
                            v = -v;
                        }
                        v
                    };
                    self.coef[ch][bin] = v;
                }
            }
        }
        if self.bsi.acmod == 2 {
            let end = self.end[0].min(self.end[1]);
            let edges = [13usize, 25, 37, 61, 253];
            for bnd in 0..self.nrematbd() {
                if !self.rematflg[bnd] {
                    continue;
                }
                for bin in edges[bnd]..edges[bnd + 1].min(end) {
                    let (l, r) = (self.coef[0][bin], self.coef[1][bin]);
                    self.coef[0][bin] = l + r;
                    self.coef[1][bin] = l - r;
                }
            }
        }
        if self.eac3 && self.spxinu {
            for ch in 0..nf {
                if self.chinspx[ch] {
                    self.spectral_extension(ch);
                }
            }
        }
    }

    fn spectral_extension(&mut self, ch: usize) {
        let (nbnds, sizes) = self.spx_bands();
        let copystart = 25 + 12 * self.spxstrtf;
        let copyend = 25 + 12 * self.spx_begin;
        let mut copy = copystart;
        let mut insert = copyend;
        let mut wrap = [false; 18];
        let tc = &mut self.coef[ch];
        for bnd in 0..nbnds {
            let size = sizes[bnd];
            if copy + size > copyend {
                copy = copystart;
                wrap[bnd] = true;
            }
            for _ in 0..size {
                if copy == copyend {
                    copy = copystart;
                }
                if insert < 256 {
                    tc[insert] = tc[copy];
                }
                insert += 1;
                copy += 1;
            }
        }
        // banded RMS of the translated coefficients
        let mut rms = [0f32; 18];
        let mut at = copyend;
        for bnd in 0..nbnds {
            let mut acc = 0f32;
            for _ in 0..sizes[bnd] {
                let v = tc.get(at).copied().unwrap_or(0.0);
                acc += v * v;
                at += 1;
            }
            rms[bnd] = (acc / sizes[bnd] as f32).sqrt();
        }
        // notch filter at the border and at wrap points
        if let Some(code) = self.spxatten[ch] {
            let att = SPXATTENTAB[code];
            let notch = |tc: &mut [f32; 256], centre: usize| {
                for (k, a) in [att[0], att[1], att[2], att[1], att[0]].iter().enumerate() {
                    let i = centre + k;
                    if (2..258).contains(&i) {
                        tc[i - 2] *= a;
                    }
                }
            };
            notch(tc, copyend);
            let mut start = copyend + sizes[0];
            for bnd in 1..nbnds {
                if wrap[bnd] {
                    notch(tc, start);
                }
                start += sizes[bnd];
            }
        }
        // blend with noise and scale
        let mut at = copyend;
        for bnd in 0..nbnds {
            let nscale = rms[bnd] * self.nblend[ch][bnd];
            let sscale = self.sblend[ch][bnd];
            let co = self.spxco[ch][bnd] * 32.0;
            for _ in 0..sizes[bnd] {
                let n = self.noise();
                if at < 256 {
                    let t = &mut self.coef[ch][at];
                    *t = (*t * sscale + n * nscale) * co;
                }
                at += 1;
            }
        }
    }
}

/// E-AC-3 audio frame state (E.1.2.3) used by the blocks.
#[derive(Default)]
struct Frame {
    snroffststr: u8,
    transproce: bool,
    blkswe: bool,
    dithflage: bool,
    bamode: bool,
    frmfgaincode: bool,
    dbaflde: bool,
    skipflde: bool,
    spxattene: bool,
    cplstre: [bool; 6],
    cplinu: [bool; 6],
    cplexpstr: [u8; 6],
    chexpstr: [[u8; 5]; 6],
    lfeexpstr: [u8; 6],
    frmcsnroffst: i32,
    frmfsnroffst: i32,
    aht_read: [bool; 7],
    first_spx: bool,
    cpl_seen: bool,
    ecpl_seen: bool,
}

/// Uniform in [-0.707, 0.707] (clause 6.3.4).
#[inline(always)]
fn dither(rng: &mut u32) -> f32 {
    *rng ^= *rng << 13;
    *rng ^= *rng >> 17;
    *rng ^= *rng << 5;
    (*rng as i32 as f32) * (0.707 / 2_147_483_648.0)
}

/// The next bits of a reader held here, so that a mantissa costs a shift and not a load: up to 56 bits are
/// looked at together and the reader is moved on when they run out, or at the `end`.
struct Cache<'r, 'd> {
    b: &'r mut Msb<'d>,
    /// The bits not yet read, from the top.
    v: u64,
    left: u32,
    used: u32,
}

impl<'r, 'd> Cache<'r, 'd> {
    fn new(b: &'r mut Msb<'d>) -> Cache<'r, 'd> {
        let v = b.look(56) << 8;
        Cache { b, v, left: 56, used: 0 }
    }

    /// `n` bits (1 to 16).
    #[inline(always)]
    fn u(&mut self, n: u32) -> u32 {
        if n > self.left {
            self.b.skip(self.used);
            self.v = self.b.look(56) << 8;
            (self.left, self.used) = (56, 0);
        }
        let out = (self.v >> (64 - n)) as u32;
        self.v <<= n;
        self.left -= n;
        self.used += n;
        out
    }

    /// `n` bits (1 to 16) as a two's complement number.
    #[inline(always)]
    fn s(&mut self, n: u32) -> i32 {
        ((self.u(n) << (32 - n)) as i32) >> (32 - n)
    }

    /// Moves the reader past what was read.
    fn end(self) {
        self.b.skip(self.used);
    }
}

/// The values of the symmetric quantizers (Tables 6.19 to 6.23), and of their grouped codes (clause 6.3.5).
const LEVEL7: [f32; 7] = {
    let mut t = [0.0; 7];
    let mut c = 0;
    while c < 7 {
        t[c] = (2 * c as i32 - 6) as f32 / 7.0;
        c += 1;
    }
    t
};
const LEVEL15: [f32; 15] = {
    let mut t = [0.0; 15];
    let mut c = 0;
    while c < 15 {
        t[c] = (2 * c as i32 - 14) as f32 / 15.0;
        c += 1;
    }
    t
};
const GROUP3: [[f32; 3]; 27] = {
    let mut t = [[0.0; 3]; 27];
    let mut c = 0;
    while c < 27 {
        let m = c as i32;
        t[c] = [(m / 9 - 1) as f32 * (2.0 / 3.0), ((m % 9) / 3 - 1) as f32 * (2.0 / 3.0), (m % 3 - 1) as f32 * (2.0 / 3.0)];
        c += 1;
    }
    t
};
const GROUP5: [[f32; 3]; 125] = {
    let mut t = [[0.0; 3]; 125];
    let mut c = 0;
    while c < 125 {
        let m = c as i32;
        t[c] = [(2 * (m / 25) - 4) as f32 / 5.0, (2 * ((m % 25) / 5) - 4) as f32 / 5.0, (2 * (m % 5) - 4) as f32 / 5.0];
        c += 1;
    }
    t
};
const GROUP11: [[f32; 2]; 121] = {
    let mut t = [[0.0; 2]; 121];
    let mut c = 0;
    while c < 121 {
        let m = c as i32;
        t[c] = [(2 * (m / 11) - 10) as f32 / 11.0, (2 * (m % 11) - 10) as f32 / 11.0];
        c += 1;
    }
    t
};

const QNTZTAB: [u32; 16] = [0, 0, 0, 0, 0, 0, 5, 6, 7, 8, 9, 10, 11, 12, 14, 16];

/// Table E.1.9 (frame exponent strategies): per frmcplexpstr/frmchexpstr, the strategy of each block
/// (0 reuse, 1 D15, 2 D25, 3 D45).
const FRMEXPSTR: [[u8; 6]; 32] = [
    [1, 0, 0, 0, 0, 0],
    [1, 0, 0, 0, 0, 3],
    [1, 0, 0, 0, 2, 0],
    [1, 0, 0, 0, 3, 3],
    [2, 0, 0, 2, 0, 0],
    [2, 0, 0, 2, 0, 3],
    [2, 0, 0, 3, 2, 0],
    [2, 0, 0, 3, 3, 3],
    [2, 0, 1, 0, 0, 0],
    [2, 0, 2, 0, 0, 3],
    [2, 0, 2, 0, 2, 0],
    [2, 0, 2, 0, 3, 3],
    [2, 0, 3, 2, 0, 0],
    [2, 0, 3, 2, 0, 3],
    [2, 0, 3, 3, 2, 0],
    [2, 0, 3, 3, 3, 3],
    [3, 1, 0, 0, 0, 0],
    [3, 1, 0, 0, 0, 3],
    [3, 2, 0, 0, 2, 0],
    [3, 2, 0, 0, 3, 3],
    [3, 2, 0, 2, 0, 0],
    [3, 2, 0, 2, 0, 3],
    [3, 2, 0, 3, 2, 0],
    [3, 2, 0, 3, 3, 3],
    [3, 3, 1, 0, 0, 0],
    [3, 3, 2, 0, 0, 3],
    [3, 3, 2, 0, 2, 0],
    [3, 3, 2, 0, 3, 3],
    [3, 3, 3, 2, 0, 0],
    [3, 3, 3, 2, 0, 3],
    [3, 3, 3, 3, 2, 0],
    [3, 3, 3, 3, 3, 3],
];

/// Table E.1.10 and E.1.12/E.1.13: default banding structures.
const DEFSPXBNDSTRC: [bool; 18] = [false, false, false, false, false, false, false, false, true, false, true, false, true, false, true, false, true, false];
const DEFCPLBNDSTRC: [bool; 18] = [false, false, false, false, false, false, false, false, true, false, true, true, false, true, true, true, true, true];
const DEFECPLBNDSTRC: [bool; 23] = [false, false, false, false, false, false, false, false, false, true, false, true, false, true, false, true, true, true, false, true, true, true, false];
/// Table E.2.9.
const ECPLSUBBNDTAB: [usize; 23] = [13, 19, 25, 31, 37, 49, 61, 73, 85, 97, 109, 121, 133, 145, 157, 169, 181, 193, 205, 217, 229, 241, 253];

fn ceil_log2(n: usize) -> usize {
    (usize::BITS - (n.max(1) - 1).leading_zeros()) as usize
}

/// words_per_syncframe for blkstrtinfo: from frmsiz in the header the reader has already passed (octets 2-3).
fn b_len_words(b: &Msb) -> usize {
    b.data().get(2..4).map_or(1, |h| (((h[0] as usize & 7) << 8) | h[1] as usize) + 1)
}
