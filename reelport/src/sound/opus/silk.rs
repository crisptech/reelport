//! The SILK layer of Opus (RFC 6716 section 4.2, with the RFC 8251 fixes): header bits, LBRR flags, stereo
//! prediction, the frame parameters (gains, NLSFs to LPC, pitch lags, LTP filters), the excitation (shell
//! coding), LTP and LPC synthesis, stereo unmixing, the loss concealment and comfort noise of the decoder,
//! and the up-sampler to 48 kHz. The arithmetic is the integer arithmetic the RFC defines, step for step.

use super::range::Dec as Ec;
use super::tables::*;

// ---- fixed-point helpers (the RFC's Q-format operations; wrap-around where the reference allows it) ----

#[inline]
fn smulwb(a: i32, b: i32) -> i32 {
    // the floor of a b / 2^16 in one product, which gives the bits of the reference's two halves added
    ((a as i64 * b as i16 as i64) >> 16) as i32
}
#[inline]
fn smlawb(a: i32, b: i32, c: i32) -> i32 {
    a.wrapping_add(smulwb(b, c))
}
#[inline]
fn rshift_round(a: i32, s: u32) -> i32 {
    if s == 1 {
        (a >> 1) + (a & 1)
    } else {
        ((a >> (s - 1)).wrapping_add(1)) >> 1
    }
}
#[inline]
fn rshift_round64(a: i64, s: u32) -> i64 {
    if s == 1 {
        (a >> 1) + (a & 1)
    } else {
        ((a >> (s - 1)) + 1) >> 1
    }
}
#[inline]
fn smulww(a: i32, b: i32) -> i32 {
    smulwb(a, b).wrapping_add(a.wrapping_mul(rshift_round(b, 16)))
}
#[inline]
fn smlaww(a: i32, b: i32, c: i32) -> i32 {
    smlawb(a, b, c).wrapping_add(b.wrapping_mul(rshift_round(c, 16)))
}
#[inline]
fn smulbb(a: i32, b: i32) -> i32 {
    (a as i16 as i32) * (b as i16 as i32)
}
#[inline]
fn smlabb(a: i32, b: i32, c: i32) -> i32 {
    a.wrapping_add(smulbb(b, c))
}
#[inline]
fn smmul(a: i32, b: i32) -> i32 {
    ((a as i64 * b as i64) >> 32) as i32
}
#[inline]
fn sat16(a: i32) -> i32 {
    a.clamp(-32768, 32767)
}
#[inline]
fn limit(a: i32, l1: i32, l2: i32) -> i32 {
    if l1 > l2 {
        a.clamp(l2, l1)
    } else {
        a.clamp(l1, l2)
    }
}
#[inline]
fn clz32(x: i32) -> i32 {
    (x as u32).leading_zeros() as i32
}
#[inline]
fn rand(seed: i32) -> i32 {
    907633515i32.wrapping_add(seed.wrapping_mul(196314165))
}
#[inline]
fn div32_16(a: i32, b: i32) -> i32 {
    if b == 0 {
        0
    } else {
        a.wrapping_div(b)
    }
}
#[inline]
fn lshift_sat32(a: i32, shift: u32) -> i32 {
    limit(a, i32::MIN >> shift, i32::MAX >> shift) << shift
}

fn ror32(a: i32, rot: i32) -> i32 {
    let x = a as u32;
    if rot == 0 {
        a
    } else if rot < 0 {
        x.rotate_left((-rot) as u32) as i32
    } else {
        x.rotate_right(rot as u32) as i32
    }
}

fn clz_frac(x: i32) -> (i32, i32) {
    let lz = clz32(x);
    (lz, ror32(x, 24 - lz) & 0x7f)
}

fn sqrt_approx(x: i32) -> i32 {
    if x <= 0 {
        return 0;
    }
    let (lz, frac) = clz_frac(x);
    let mut y = if lz & 1 != 0 { 32768 } else { 46214 };
    y >>= lz >> 1;
    smlawb(y, y, smulbb(213, frac))
}

/// About (a << q) / b.
fn div32_varq(a: i32, b: i32, q: i32) -> i32 {
    if b == 0 {
        return 0;
    }
    let a_head = clz32(a.wrapping_abs()) - 1;
    let a_nrm = a.wrapping_shl(a_head as u32);
    let b_head = clz32(b.wrapping_abs()) - 1;
    let b_nrm = b.wrapping_shl(b_head as u32);
    let b_inv = div32_16(i32::MAX >> 2, b_nrm >> 16);
    let mut result = smulwb(a_nrm, b_inv);
    let a_nrm = a_nrm.wrapping_sub(smmul(b_nrm, result).wrapping_shl(3));
    result = smlawb(result, a_nrm, b_inv);
    let lshift = 29 + a_head - b_head - q;
    if lshift < 0 {
        lshift_sat32(result, (-lshift) as u32)
    } else if lshift < 32 {
        result >> lshift
    } else {
        0
    }
}

/// About (1 << q) / b.
fn inverse32_varq(b: i32, q: i32) -> i32 {
    if b == 0 {
        return i32::MAX;
    }
    let b_head = clz32(b.wrapping_abs()) - 1;
    let b_nrm = b.wrapping_shl(b_head as u32);
    let b_inv = div32_16(i32::MAX >> 2, b_nrm >> 16);
    let mut result = b_inv.wrapping_shl(16);
    let err = ((1 << 29) - smulwb(b_nrm, b_inv)).wrapping_shl(3);
    result = smlaww(result, err, b_inv);
    let lshift = 61 - b_head - q;
    if lshift <= 0 {
        lshift_sat32(result, (-lshift) as u32)
    } else if lshift < 32 {
        result >> lshift
    } else {
        0
    }
}

fn log2lin(in_q7: i32) -> i32 {
    if in_q7 < 0 {
        return 0;
    }
    if in_q7 >= 31 << 7 {
        return i32::MAX;
    }
    let mut out = 1i32 << (in_q7 >> 7);
    let frac = in_q7 & 0x7F;
    let t = smlawb(frac, smulbb(frac, 128 - frac), -174);
    if in_q7 < 2048 {
        out = out.wrapping_add((out.wrapping_mul(t)) >> 7);
    } else {
        out = out.wrapping_add((out >> 7).wrapping_mul(t));
    }
    out
}

fn sum_sqr_shift(x: &[i16]) -> (i32, i32) {
    let len = x.len() as isize - 1;
    let mut nrg: i32 = 0;
    let mut shft: u32 = 0;
    let mut i: isize = 0;
    while i < len {
        nrg = nrg.wrapping_add(smulbb(x[i as usize] as i32, x[i as usize] as i32));
        nrg = nrg.wrapping_add(smulbb(x[i as usize + 1] as i32, x[i as usize + 1] as i32));
        if nrg < 0 {
            nrg = ((nrg as u32) >> 2) as i32;
            shft = 2;
            i += 2;
            break;
        }
        i += 2;
    }
    while i < len {
        let t = smulbb(x[i as usize] as i32, x[i as usize] as i32).wrapping_add(smulbb(x[i as usize + 1] as i32, x[i as usize + 1] as i32));
        nrg = (nrg as u32).wrapping_add((t as u32) >> shft) as i32;
        if nrg < 0 {
            nrg = ((nrg as u32) >> 2) as i32;
            shft += 2;
        }
        i += 2;
    }
    if i == len {
        let t = smulbb(x[i as usize] as i32, x[i as usize] as i32);
        nrg = (nrg as u32).wrapping_add((t as u32) >> shft) as i32;
    }
    if nrg as u32 & 0xC000_0000 != 0 {
        nrg = ((nrg as u32) >> 2) as i32;
        shft += 2;
    }
    (nrg, shft as i32)
}

// ---- constants ----

const MAX_LPC_ORDER: usize = 16;
const LTP_ORDER: usize = 5;
const MAX_FRAME: usize = 320;
const MAX_SUBFR: usize = 80;
const TYPE_NO_VOICE: i32 = 0;
const TYPE_VOICED: i32 = 2;
const CODE_INDEPENDENTLY: i32 = 0;
const CODE_INDEPENDENTLY_NO_LTP_SCALING: i32 = 1;
const CODE_CONDITIONALLY: i32 = 2;
const BWE_AFTER_LOSS_Q16: i32 = 63570;

/// Decoding a frame normally, concealing a lost one, or decoding its in-band redundancy (LBRR).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Loss {
    Normal,
    Lost,
    Fec,
}

struct NlsfCb {
    n_vectors: usize,
    order: usize,
    step_q16: i32,
    cb1: &'static [u8],
    cb1_icdf: &'static [u8],
    pred: &'static [u8],
    sel: &'static [u8],
    icdf: &'static [u8],
    delta_min: &'static [i32],
}

static NLSF_NB_MB: NlsfCb = NlsfCb {
    n_vectors: 32,
    order: 10,
    step_q16: 11796,
    cb1: &NLSF_CB1_NB_MB_Q8,
    cb1_icdf: &NLSF_CB1_ICDF_NB_MB,
    pred: &NLSF_PRED_NB_MB_Q8,
    sel: &NLSF_CB2_SELECT_NB_MB,
    icdf: &NLSF_CB2_ICDF_NB_MB,
    delta_min: &NLSF_DELTA_MIN_NB_MB_Q15,
};

static NLSF_WB: NlsfCb = NlsfCb {
    n_vectors: 32,
    order: 16,
    step_q16: 9830,
    cb1: &NLSF_CB1_WB_Q8,
    cb1_icdf: &NLSF_CB1_ICDF_WB,
    pred: &NLSF_PRED_WB_Q8,
    sel: &NLSF_CB2_SELECT_WB,
    icdf: &NLSF_CB2_ICDF_WB,
    delta_min: &NLSF_DELTA_MIN_WB_Q15,
};

// ---- the up-sampler to 48 kHz (section 4.2.9's resampler; RFC 8251 section 5's buffer fix) ----

#[derive(Clone)]
pub struct Resampler {
    iir: [i32; 6],
    fir: [i16; 8],
    delay: [i16; 48],
    fs_in_khz: usize,
    fs_out_khz: usize,
    input_delay: usize,
    inv_ratio_q16: i32,
    buf: Vec<i16>,
}

impl Default for Resampler {
    fn default() -> Resampler {
        Resampler { iir: [0; 6], fir: [0; 8], delay: [0; 48], fs_in_khz: 0, fs_out_khz: 0, input_delay: 0, inv_ratio_q16: 0, buf: Vec::new() }
    }
}

impl Resampler {
    /// From 8, 12 or 16 kHz to 48 kHz: 2x all-pass up-sampling, then the 12-phase interpolating FIR.
    fn new(fs_in: usize) -> Resampler {
        let input_delay = match fs_in {
            8 => 0,
            12 => 4,
            _ => 7,
        };
        let (fin, fout) = (fs_in as i32 * 1000, 48000i32);
        let mut inv = ((fin << 15) / fout) << 2;
        while smulww(inv, fout) < (fin << 1) {
            inv += 1;
        }
        Resampler { fs_in_khz: fs_in, fs_out_khz: 48, input_delay, inv_ratio_q16: inv, ..Resampler::default() }
    }

    fn up2_hq(s: &mut [i32; 6], out: &mut [i16], input: &[i16]) {
        let (a0, a1) = (&RESAMPLER_UP2_HQ_0, &RESAMPLER_UP2_HQ_1);
        for (k, &x) in input.iter().enumerate() {
            let in32 = (x as i32) << 10;
            let y = in32.wrapping_sub(s[0]);
            let xx = smulwb(y, a0[0]);
            let o1 = s[0].wrapping_add(xx);
            s[0] = in32.wrapping_add(xx);
            let y = o1.wrapping_sub(s[1]);
            let xx = smulwb(y, a0[1]);
            let o2 = s[1].wrapping_add(xx);
            s[1] = o1.wrapping_add(xx);
            let y = o2.wrapping_sub(s[2]);
            let xx = smlawb(y, y, a0[2]);
            let o1 = s[2].wrapping_add(xx);
            s[2] = o2.wrapping_add(xx);
            out[2 * k] = sat16(rshift_round(o1, 10)) as i16;
            let y = in32.wrapping_sub(s[3]);
            let xx = smulwb(y, a1[0]);
            let o1 = s[3].wrapping_add(xx);
            s[3] = in32.wrapping_add(xx);
            let y = o1.wrapping_sub(s[4]);
            let xx = smulwb(y, a1[1]);
            let o2 = s[4].wrapping_add(xx);
            s[4] = o1.wrapping_add(xx);
            let y = o2.wrapping_sub(s[5]);
            let xx = smlawb(y, y, a1[2]);
            let o1 = s[5].wrapping_add(xx);
            s[5] = o2.wrapping_add(xx);
            out[2 * k + 1] = sat16(rshift_round(o1, 10)) as i16;
        }
    }

    fn iir_fir(&mut self, out: &mut Vec<i16>, mut input: &[i16]) {
        const ORDER: usize = 8;
        let batch = self.fs_in_khz * 10;
        let mut buf = std::mem::take(&mut self.buf);
        buf.clear();
        buf.resize(2 * batch + ORDER, 0);
        buf[..ORDER].copy_from_slice(&self.fir);
        let inc = self.inv_ratio_q16;
        let mut n;
        loop {
            n = input.len().min(batch);
            Self::up2_hq(&mut self.iir, &mut buf[ORDER..ORDER + 2 * n], &input[..n]);
            // the output positions, in steps of `inc`, that fall inside the 2 n values
            let count = (((n as i32) << 17) + inc - 1) / inc;
            out.extend((0..count).map(|k| {
                let index = k * inc;
                let t = smulwb(index & 0xFFFF, 12) as usize;
                let p = (index >> 16) as usize;
                let b: &[i16; 8] = (&buf[p..p + 8]).try_into().unwrap();
                sat16(rshift_round(fir8(b, &FIR[t]), 15)) as i16
            }));
            input = &input[n..];
            if !input.is_empty() {
                buf.copy_within(2 * n..2 * n + ORDER, 0);
            } else {
                break;
            }
        }
        self.fir.copy_from_slice(&buf[2 * n..2 * n + ORDER]);
        self.buf = buf;
    }

    /// Appends `input.len() * 48 / fs_in` samples to `out`.
    fn run(&mut self, out: &mut Vec<i16>, input: &[i16]) {
        let fs_in = self.fs_in_khz;
        let n = fs_in - self.input_delay;
        let d = self.input_delay;
        let mut first = [0i16; 48];
        first[..d].copy_from_slice(&self.delay[..d]);
        first[d..fs_in].copy_from_slice(&input[..n]);
        self.iir_fir(out, &first[..fs_in]);
        self.iir_fir(out, &input[n..input.len() - d]);
        self.delay[..d].copy_from_slice(&input[input.len() - d..]);
        let _ = self.fs_out_khz;
    }
}

/// The twelve phases' eight taps: phase t's four and, backwards, the four of phase 11 - t.
const FIR: [[i16; 8]; 12] = {
    let mut out = [[0i16; 8]; 12];
    let mut t = 0;
    while t < 12 {
        let mut k = 0;
        while k < 4 {
            out[t][k] = RESAMPLER_FRAC_FIR_12[t][k] as i16;
            out[t][7 - k] = RESAMPLER_FRAC_FIR_12[11 - t][k] as i16;
            k += 1;
        }
        t += 1;
    }
    out
};

/// The sum of eight products, wrapping.
#[inline]
#[cfg_attr(target_arch = "x86_64", allow(dead_code))]
fn fir8_plain(b: &[i16; 8], c: &[i16; 8]) -> i32 {
    b.iter().zip(c).fold(0i32, |r, (&b, &c)| r.wrapping_add(b as i32 * c as i32))
}

#[inline]
fn fir8(b: &[i16; 8], c: &[i16; 8]) -> i32 {
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::*;
        // SAFETY: SSE2 is part of x86-64; each load is the 16 octets of an array of eight i16
        unsafe {
            let m = _mm_madd_epi16(_mm_loadu_si128(b.as_ptr() as *const __m128i), _mm_loadu_si128(c.as_ptr() as *const __m128i));
            let m = _mm_add_epi32(m, _mm_shuffle_epi32(m, 0b01_00_11_10));
            _mm_cvtsi128_si32(_mm_add_epi32(m, _mm_shuffle_epi32(m, 0b10_11_00_01)))
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        fir8_plain(b, c)
    }
}

// ---- per-channel decoder state ----

#[derive(Clone, Copy, Default)]
struct Indices {
    gains: [i32; 4],
    ltp: [i32; 4],
    nlsf: [i32; MAX_LPC_ORDER + 1],
    lag_index: i32,
    contour: i32,
    signal_type: i32,
    quant_offset_type: i32,
    nlsf_interp_q2: i32,
    per_index: i32,
    ltp_scale_index: i32,
    seed: i32,
}

#[derive(Clone, Copy, Default)]
struct Ctrl {
    pitch_l: [i32; 4],
    gains_q16: [i32; 4],
    pred_q12: [[i32; MAX_LPC_ORDER]; 2],
    ltp_q14: [i32; LTP_ORDER * 4],
    ltp_scale_q14: i32,
}

#[derive(Clone)]
struct Plc {
    pitch_l_q8: i32,
    ltp_q14: [i32; LTP_ORDER],
    prev_lpc_q12: [i32; MAX_LPC_ORDER],
    last_frame_lost: bool,
    rand_seed: i32,
    rand_scale_q14: i32,
    conc_energy: i32,
    conc_energy_shift: i32,
    prev_ltp_scale_q14: i32,
    prev_gain_q16: [i32; 2],
    fs_khz: usize,
    nb_subfr: usize,
    subfr_length: usize,
}

#[derive(Clone)]
struct Cng {
    exc_buf_q14: [i32; MAX_FRAME],
    smth_nlsf_q15: [i32; MAX_LPC_ORDER],
    synth_state: [i32; MAX_LPC_ORDER],
    smth_gain_q16: i32,
    rand_seed: i32,
    fs_khz: usize,
}

#[derive(Clone)]
struct Chan {
    prev_gain_q16: i32,
    exc_q14: [i32; MAX_FRAME],
    slpc_q14_buf: [i32; MAX_LPC_ORDER],
    out_buf: [i16; MAX_FRAME + 2 * MAX_SUBFR],
    lag_prev: i32,
    last_gain_index: i32,
    fs_khz: usize,
    nb_subfr: usize,
    frame_length: usize,
    subfr_length: usize,
    ltp_mem_length: usize,
    lpc_order: usize,
    prev_nlsf_q15: [i32; MAX_LPC_ORDER],
    first_frame_after_reset: bool,
    pitch_lag_low_bits: &'static [u8],
    pitch_contour: &'static [u8],
    n_frames_decoded: usize,
    n_frames_per_packet: usize,
    ec_prev_signal_type: i32,
    ec_prev_lag_index: i32,
    vad_flags: [bool; 3],
    lbrr_flag: bool,
    lbrr_flags: [bool; 3],
    resampler: Resampler,
    cb: &'static NlsfCb,
    indices: Indices,
    cng: Cng,
    loss_cnt: i32,
    prev_signal_type: i32,
    plc: Plc,
}

impl Chan {
    fn new() -> Chan {
        let mut c = Chan {
            prev_gain_q16: 65536,
            exc_q14: [0; MAX_FRAME],
            slpc_q14_buf: [0; MAX_LPC_ORDER],
            out_buf: [0; MAX_FRAME + 2 * MAX_SUBFR],
            lag_prev: 0,
            last_gain_index: 0,
            fs_khz: 0,
            nb_subfr: 0,
            frame_length: 0,
            subfr_length: 0,
            ltp_mem_length: 0,
            lpc_order: 0,
            prev_nlsf_q15: [0; MAX_LPC_ORDER],
            first_frame_after_reset: true,
            pitch_lag_low_bits: &UNIFORM8_ICDF,
            pitch_contour: &PITCH_CONTOUR_ICDF,
            n_frames_decoded: 0,
            n_frames_per_packet: 0,
            ec_prev_signal_type: 0,
            ec_prev_lag_index: 0,
            vad_flags: [false; 3],
            lbrr_flag: false,
            lbrr_flags: [false; 3],
            resampler: Resampler::default(),
            cb: &NLSF_NB_MB,
            indices: Indices::default(),
            cng: Cng { exc_buf_q14: [0; MAX_FRAME], smth_nlsf_q15: [0; MAX_LPC_ORDER], synth_state: [0; MAX_LPC_ORDER], smth_gain_q16: 0, rand_seed: 0, fs_khz: 0 },
            loss_cnt: 0,
            prev_signal_type: 0,
            plc: Plc {
                pitch_l_q8: 0,
                ltp_q14: [0; LTP_ORDER],
                prev_lpc_q12: [0; MAX_LPC_ORDER],
                last_frame_lost: false,
                rand_seed: 0,
                rand_scale_q14: 0,
                conc_energy: 0,
                conc_energy_shift: 0,
                prev_ltp_scale_q14: 0,
                prev_gain_q16: [0; 2],
                fs_khz: 0,
                nb_subfr: 0,
                subfr_length: 0,
            },
        };
        c.cng_reset();
        c.plc_reset();
        c
    }

    fn cng_reset(&mut self) {
        let step = div32_16(i16::MAX as i32, self.lpc_order as i32 + 1);
        let mut acc = 0;
        for i in 0..self.lpc_order {
            acc += step;
            self.cng.smth_nlsf_q15[i] = acc;
        }
        self.cng.smth_gain_q16 = 0;
        self.cng.rand_seed = 3176576;
    }

    fn plc_reset(&mut self) {
        self.plc.pitch_l_q8 = (self.frame_length as i32) << 7;
        self.plc.prev_gain_q16 = [65536, 65536];
        self.plc.subfr_length = 20;
        self.plc.nb_subfr = 2;
    }

    fn set_fs(&mut self, fs_khz: usize) {
        self.subfr_length = 5 * fs_khz;
        let frame_length = self.nb_subfr * self.subfr_length;
        if self.fs_khz != fs_khz {
            self.resampler = Resampler::new(fs_khz);
        }
        if self.fs_khz != fs_khz || frame_length != self.frame_length {
            self.pitch_contour = match (fs_khz == 8, self.nb_subfr == 4) {
                (true, true) => &PITCH_CONTOUR_NB_ICDF,
                (true, false) => &PITCH_CONTOUR_10MS_NB_ICDF,
                (false, true) => &PITCH_CONTOUR_ICDF,
                (false, false) => &PITCH_CONTOUR_10MS_ICDF,
            };
            if self.fs_khz != fs_khz {
                self.ltp_mem_length = 20 * fs_khz;
                if fs_khz == 16 {
                    self.lpc_order = 16;
                    self.cb = &NLSF_WB;
                } else {
                    self.lpc_order = 10;
                    self.cb = &NLSF_NB_MB;
                }
                self.pitch_lag_low_bits = match fs_khz {
                    16 => &UNIFORM8_ICDF,
                    12 => &UNIFORM6_ICDF,
                    _ => &UNIFORM4_ICDF,
                };
                self.first_frame_after_reset = true;
                self.lag_prev = 100;
                self.last_gain_index = 10;
                self.prev_signal_type = TYPE_NO_VOICE;
                self.out_buf = [0; MAX_FRAME + 2 * MAX_SUBFR];
                self.slpc_q14_buf = [0; MAX_LPC_ORDER];
            }
            self.fs_khz = fs_khz;
            self.frame_length = frame_length;
        }
    }

    // ---- 4.2.7: the frame's parameters ----

    fn decode_indices(&mut self, ec: &mut Ec, frame_index: usize, lbrr: bool, cond: i32) {
        let ix = if lbrr || self.vad_flags[frame_index] { ec.icdf(&TYPE_OFFSET_VAD_ICDF, 8) as i32 + 2 } else { ec.icdf(&TYPE_OFFSET_NO_VAD_ICDF, 8) as i32 };
        let ind = &mut self.indices;
        ind.signal_type = ix >> 1;
        ind.quant_offset_type = ix & 1;
        if cond == CODE_CONDITIONALLY {
            ind.gains[0] = ec.icdf(&DELTA_GAIN_ICDF, 8) as i32;
        } else {
            ind.gains[0] = (ec.icdf(&GAIN_ICDF[ind.signal_type as usize], 8) as i32) << 3;
            ind.gains[0] += ec.icdf(&UNIFORM8_ICDF, 8) as i32;
        }
        for i in 1..self.nb_subfr {
            ind.gains[i] = ec.icdf(&DELTA_GAIN_ICDF, 8) as i32;
        }
        let cb = self.cb;
        let s = (ind.signal_type >> 1) as usize * cb.n_vectors;
        ind.nlsf[0] = ec.icdf(&cb.cb1_icdf[s..], 8) as i32;
        let (ec_ix, _) = nlsf_unpack(cb, ind.nlsf[0] as usize);
        for i in 0..cb.order {
            let mut ix = ec.icdf(&cb.icdf[ec_ix[i]..], 8) as i32;
            if ix == 0 {
                ix -= ec.icdf(&NLSF_EXT_ICDF, 8) as i32;
            } else if ix == 8 {
                ix += ec.icdf(&NLSF_EXT_ICDF, 8) as i32;
            }
            ind.nlsf[i + 1] = ix - 4;
        }
        ind.nlsf_interp_q2 = if self.nb_subfr == 4 { ec.icdf(&NLSF_INTERP_FACTOR_ICDF, 8) as i32 } else { 4 };
        if ind.signal_type == TYPE_VOICED {
            let mut absolute = true;
            if cond == CODE_CONDITIONALLY && self.ec_prev_signal_type == TYPE_VOICED {
                let delta = ec.icdf(&PITCH_DELTA_ICDF, 8) as i32;
                if delta > 0 {
                    ind.lag_index = self.ec_prev_lag_index + delta - 9;
                    absolute = false;
                }
            }
            if absolute {
                ind.lag_index = ec.icdf(&PITCH_LAG_ICDF, 8) as i32 * (self.fs_khz as i32 >> 1);
                ind.lag_index += ec.icdf(self.pitch_lag_low_bits, 8) as i32;
            }
            self.ec_prev_lag_index = ind.lag_index;
            ind.contour = ec.icdf(self.pitch_contour, 8) as i32;
            ind.per_index = ec.icdf(&LTP_PER_INDEX_ICDF, 8) as i32;
            let tab: &[u8] = match ind.per_index {
                0 => &LTP_GAIN_ICDF_0,
                1 => &LTP_GAIN_ICDF_1,
                _ => &LTP_GAIN_ICDF_2,
            };
            for k in 0..self.nb_subfr {
                ind.ltp[k] = ec.icdf(tab, 8) as i32;
            }
            ind.ltp_scale_index = if cond == CODE_INDEPENDENTLY { ec.icdf(&LTP_SCALE_ICDF, 8) as i32 } else { 0 };
        }
        self.ec_prev_signal_type = ind.signal_type;
        ind.seed = ec.icdf(&UNIFORM4_ICDF, 8) as i32;
    }

    fn decode_parameters(&mut self, ctrl: &mut Ctrl, cond: i32) {
        gains_dequant(&mut ctrl.gains_q16, &self.indices.gains, &mut self.last_gain_index, cond == CODE_CONDITIONALLY, self.nb_subfr);
        let order = self.lpc_order;
        let mut nlsf = [0i32; MAX_LPC_ORDER];
        nlsf_decode(&mut nlsf, &self.indices.nlsf, self.cb);
        nlsf2a(&mut ctrl.pred_q12[1], &nlsf[..order], order);
        if self.first_frame_after_reset {
            self.indices.nlsf_interp_q2 = 4;
        }
        if self.indices.nlsf_interp_q2 < 4 {
            let mut nlsf0 = [0i32; MAX_LPC_ORDER];
            for i in 0..order {
                nlsf0[i] = self.prev_nlsf_q15[i] + ((self.indices.nlsf_interp_q2 * (nlsf[i] - self.prev_nlsf_q15[i])) >> 2);
            }
            nlsf2a(&mut ctrl.pred_q12[0], &nlsf0[..order], order);
        } else {
            ctrl.pred_q12[0] = ctrl.pred_q12[1];
        }
        self.prev_nlsf_q15[..order].copy_from_slice(&nlsf[..order]);
        if self.loss_cnt != 0 {
            bwexpander(&mut ctrl.pred_q12[0][..order], BWE_AFTER_LOSS_Q16);
            bwexpander(&mut ctrl.pred_q12[1][..order], BWE_AFTER_LOSS_Q16);
        }
        if self.indices.signal_type == TYPE_VOICED {
            decode_pitch(self.indices.lag_index, self.indices.contour, &mut ctrl.pitch_l, self.fs_khz, self.nb_subfr);
            for k in 0..self.nb_subfr {
                let ix = self.indices.ltp[k] as usize;
                let row: &[i8; 5] = match self.indices.per_index {
                    0 => &LTP_GAIN_VQ_0[ix.min(7)],
                    1 => &LTP_GAIN_VQ_1[ix.min(15)],
                    _ => &LTP_GAIN_VQ_2[ix.min(31)],
                };
                for i in 0..LTP_ORDER {
                    ctrl.ltp_q14[k * LTP_ORDER + i] = (row[i] as i32) << 7;
                }
            }
            ctrl.ltp_scale_q14 = LTP_SCALES_Q14[self.indices.ltp_scale_index as usize];
        } else {
            ctrl.pitch_l = [0; 4];
            ctrl.ltp_q14 = [0; LTP_ORDER * 4];
            self.indices.per_index = 0;
            ctrl.ltp_scale_q14 = 0;
        }
    }

    // ---- 4.2.7.8: excitation, LTP and LPC synthesis ----

    fn decode_core(&mut self, ctrl: &mut Ctrl, xq: &mut [i16], pulses: &[i32]) {
        let offset_q10 = QUANT_OFFSETS_Q10[(self.indices.signal_type >> 1) as usize][self.indices.quant_offset_type as usize];
        let interp = self.indices.nlsf_interp_q2 < 4;
        let mut seed = self.indices.seed;
        for i in 0..self.frame_length {
            seed = rand(seed);
            let mut e = pulses[i] << 14;
            if e > 0 {
                e -= 80 << 4;
            } else if e < 0 {
                e += 80 << 4;
            }
            e += offset_q10 << 4;
            if seed < 0 {
                e = -e;
            }
            self.exc_q14[i] = e;
            seed = seed.wrapping_add(pulses[i]);
        }
        let mut slpc = [0i32; MAX_SUBFR + MAX_LPC_ORDER];
        slpc[..MAX_LPC_ORDER].copy_from_slice(&self.slpc_q14_buf);
        let mut s_ltp = [0i16; MAX_FRAME];
        let mut s_ltp_q15 = [0i32; 2 * MAX_FRAME];
        let mut res = [0i32; MAX_SUBFR];
        let mut buf_idx = self.ltp_mem_length;
        let order = self.lpc_order;
        let sub = self.subfr_length;
        let mut lag = 0usize;
        for k in 0..self.nb_subfr {
            let a = ctrl.pred_q12[k >> 1];
            let mut b = [0i32; LTP_ORDER];
            b.copy_from_slice(&ctrl.ltp_q14[k * LTP_ORDER..k * LTP_ORDER + LTP_ORDER]);
            let mut signal_type = self.indices.signal_type;
            let gain_q10 = ctrl.gains_q16[k] >> 6;
            let mut inv_gain_q31 = inverse32_varq(ctrl.gains_q16[k], 47);
            let gain_adj_q16;
            if ctrl.gains_q16[k] != self.prev_gain_q16 {
                gain_adj_q16 = div32_varq(self.prev_gain_q16, ctrl.gains_q16[k], 16);
                for v in slpc[..MAX_LPC_ORDER].iter_mut() {
                    *v = smulww(gain_adj_q16, *v);
                }
            } else {
                gain_adj_q16 = 1 << 16;
            }
            self.prev_gain_q16 = ctrl.gains_q16[k];
            if self.loss_cnt != 0 && self.prev_signal_type == TYPE_VOICED && self.indices.signal_type != TYPE_VOICED && k < 2 {
                b = [0; LTP_ORDER];
                b[LTP_ORDER / 2] = 4096; // 0.25 in Q14
                signal_type = TYPE_VOICED;
                ctrl.pitch_l[k] = self.lag_prev;
            }
            if signal_type == TYPE_VOICED {
                lag = ctrl.pitch_l[k].max(0) as usize;
                if k == 0 || (k == 2 && interp) {
                    let start = self.ltp_mem_length.saturating_sub(lag + order + LTP_ORDER / 2).max(1);
                    if k == 2 {
                        self.out_buf[self.ltp_mem_length..self.ltp_mem_length + 2 * sub].copy_from_slice(&xq[..2 * sub]);
                    }
                    let len = self.ltp_mem_length - start;
                    let from = start + k * sub;
                    lpc_analysis_filter(&mut s_ltp[start..self.ltp_mem_length], &self.out_buf[from..from + len], &a[..order]);
                    if k == 0 {
                        inv_gain_q31 = smulwb(inv_gain_q31, ctrl.ltp_scale_q14).wrapping_shl(2);
                    }
                    for i in 0..(lag + LTP_ORDER / 2).min(buf_idx).min(self.ltp_mem_length) {
                        s_ltp_q15[buf_idx - i - 1] = smulwb(inv_gain_q31, s_ltp[self.ltp_mem_length - i - 1] as i32);
                    }
                } else if gain_adj_q16 != 1 << 16 {
                    for i in 0..(lag + LTP_ORDER / 2).min(buf_idx) {
                        s_ltp_q15[buf_idx - i - 1] = smulww(gain_adj_q16, s_ltp_q15[buf_idx - i - 1]);
                    }
                }
            }
            let pres: &[i32] = if signal_type == TYPE_VOICED {
                let exc = &self.exc_q14[k * sub..(k + 1) * sub];
                for i in 0..sub {
                    // pred_lag_ptr = &sLTP_Q15[buf_idx - lag + 2], read at [0], [-1] .. [-4]
                    let p = (buf_idx + LTP_ORDER / 2).saturating_sub(lag);
                    let at = |j: usize| s_ltp_q15[p.saturating_sub(j)];
                    let mut pred = 2i32;
                    pred = smlawb(pred, at(0), b[0]);
                    pred = smlawb(pred, at(1), b[1]);
                    pred = smlawb(pred, at(2), b[2]);
                    pred = smlawb(pred, at(3), b[3]);
                    pred = smlawb(pred, at(4), b[4]);
                    res[i] = exc[i].wrapping_add(pred.wrapping_shl(1));
                    s_ltp_q15[buf_idx] = res[i].wrapping_shl(1);
                    buf_idx += 1;
                }
                &res[..sub]
            } else {
                &self.exc_q14[k * sub..(k + 1) * sub]
            };
            let xq = &mut xq[k * sub..(k + 1) * sub];
            if order == 10 {
                lpc_synthesis::<10>(&mut slpc, pres, &a, gain_q10, xq);
            } else {
                lpc_synthesis::<16>(&mut slpc, pres, &a, gain_q10, xq);
            }
            slpc.copy_within(sub..sub + MAX_LPC_ORDER, 0);
        }
        self.slpc_q14_buf.copy_from_slice(&slpc[..MAX_LPC_ORDER]);
        let _ = lag;
    }

    // ---- loss concealment (the decoder side of 4.4; its state is updated on every good frame) ----

    fn plc(&mut self, ctrl: &mut Ctrl, frame: &mut [i16], lost: bool) {
        if self.fs_khz != self.plc.fs_khz {
            self.plc_reset();
            self.plc.fs_khz = self.fs_khz;
        }
        if lost {
            self.plc_conceal(ctrl, frame);
            self.loss_cnt += 1;
        } else {
            self.plc_update(ctrl);
        }
    }

    fn plc_update(&mut self, ctrl: &Ctrl) {
        self.prev_signal_type = self.indices.signal_type;
        let mut ltp_gain = 0i32;
        let nb = self.nb_subfr;
        let p = &mut self.plc;
        if self.indices.signal_type == TYPE_VOICED {
            let mut j = 0;
            while (j * self.subfr_length) < ctrl.pitch_l[nb - 1].max(0) as usize {
                if j == nb {
                    break;
                }
                let s = (nb - 1 - j) * LTP_ORDER;
                let t: i32 = ctrl.ltp_q14[s..s + LTP_ORDER].iter().sum();
                if t > ltp_gain {
                    ltp_gain = t;
                    p.ltp_q14.copy_from_slice(&ctrl.ltp_q14[s..s + LTP_ORDER]);
                    p.pitch_l_q8 = ctrl.pitch_l[nb - 1 - j] << 8;
                }
                j += 1;
            }
            p.ltp_q14 = [0; LTP_ORDER];
            p.ltp_q14[LTP_ORDER / 2] = ltp_gain;
            const MIN_Q14: i32 = 11469;
            const MAX_Q14: i32 = 15565;
            if ltp_gain < MIN_Q14 {
                let scale = (MIN_Q14 << 10) / ltp_gain.max(1);
                for v in p.ltp_q14.iter_mut() {
                    *v = smulbb(*v, scale) >> 10;
                }
            } else if ltp_gain > MAX_Q14 {
                let scale = (MAX_Q14 << 14) / ltp_gain.max(1);
                for v in p.ltp_q14.iter_mut() {
                    *v = smulbb(*v, scale) >> 14;
                }
            }
        } else {
            p.pitch_l_q8 = smulbb(self.fs_khz as i32, 18) << 8;
            p.ltp_q14 = [0; LTP_ORDER];
        }
        p.prev_lpc_q12[..self.lpc_order].copy_from_slice(&ctrl.pred_q12[1][..self.lpc_order]);
        p.prev_ltp_scale_q14 = ctrl.ltp_scale_q14;
        p.prev_gain_q16.copy_from_slice(&ctrl.gains_q16[nb - 2..nb]);
        p.subfr_length = self.subfr_length;
        p.nb_subfr = nb;
    }

    fn plc_conceal(&mut self, ctrl: &mut Ctrl, frame: &mut [i16]) {
        const HARM_ATT_Q15: [i32; 2] = [32440, 31130];
        const RAND_ATT_V_Q15: [i32; 2] = [31130, 26214];
        const RAND_ATT_UV_Q15: [i32; 2] = [32440, 29491];
        let order = self.lpc_order;
        let prev_gain_q10 = [self.plc.prev_gain_q16[0] >> 6, self.plc.prev_gain_q16[1] >> 6];
        if self.first_frame_after_reset {
            self.plc.prev_lpc_q12 = [0; MAX_LPC_ORDER];
        }
        let psub = self.plc.subfr_length;
        let pnb = self.plc.nb_subfr;
        let mut exc_buf = [0i16; 2 * MAX_SUBFR];
        for k in 0..2 {
            for i in 0..psub {
                let at = (i + (k + pnb - 2) * psub).min(MAX_FRAME - 1);
                exc_buf[k * psub + i] = sat16(smulww(self.exc_q14[at], prev_gain_q10[k]) >> 8) as i16;
            }
        }
        let (e1, s1) = sum_sqr_shift(&exc_buf[..psub]);
        let (e2, s2) = sum_sqr_shift(&exc_buf[psub..2 * psub]);
        let rand_start = if (e1 >> s2) < (e2 >> s1) { ((pnb - 1) * psub).saturating_sub(128) } else { (pnb * psub).saturating_sub(128) };
        let mut b = self.plc.ltp_q14;
        let mut rand_scale = self.plc.rand_scale_q14;
        let lc = (self.loss_cnt.max(0) as usize).min(1);
        let harm_gain = HARM_ATT_Q15[lc];
        let mut rand_gain = if self.prev_signal_type == TYPE_VOICED { RAND_ATT_V_Q15[lc] } else { RAND_ATT_UV_Q15[lc] };
        bwexpander(&mut self.plc.prev_lpc_q12[..order], 64881); // 0.99 in Q16
        let a = self.plc.prev_lpc_q12;
        if self.loss_cnt == 0 {
            rand_scale = 1 << 14;
            if self.prev_signal_type == TYPE_VOICED {
                for v in b.iter() {
                    rand_scale -= *v;
                }
                rand_scale = rand_scale.max(3277);
                rand_scale = (smulbb(rand_scale, self.plc.prev_ltp_scale_q14) >> 14) as i16 as i32;
            } else {
                let inv_gain = lpc_inverse_pred_gain(&self.plc.prev_lpc_q12[..order]);
                let mut down = ((1 << 30) >> 3).min(inv_gain);
                down = ((1 << 30) >> 8).max(down);
                down <<= 3;
                rand_gain = smulwb(down, rand_gain) >> 14;
            }
        }
        let mut seed = self.plc.rand_seed;
        let mut lag = rshift_round(self.plc.pitch_l_q8, 8).max(0) as usize;
        let mut buf_idx = self.ltp_mem_length;
        let idx = self.ltp_mem_length.saturating_sub(lag + order + LTP_ORDER / 2).max(1);
        let mut s_ltp = [0i16; MAX_FRAME];
        let mut s_ltp_q14 = [0i32; 2 * MAX_FRAME];
        let len = self.ltp_mem_length - idx;
        lpc_analysis_filter(&mut s_ltp[idx..self.ltp_mem_length], &self.out_buf[idx..idx + len], &a[..order]);
        let mut inv_gain_q30 = inverse32_varq(self.plc.prev_gain_q16[1], 46);
        inv_gain_q30 = inv_gain_q30.min(i32::MAX >> 1);
        for i in (idx + order)..self.ltp_mem_length {
            s_ltp_q14[i] = smulwb(inv_gain_q30, s_ltp[i] as i32);
        }
        for _ in 0..self.nb_subfr {
            for _ in 0..self.subfr_length {
                let p = (buf_idx + LTP_ORDER / 2).saturating_sub(lag);
                let at = |j: usize| s_ltp_q14[p.saturating_sub(j)];
                let mut pred = 2i32;
                for (j, &bj) in b.iter().enumerate() {
                    pred = smlawb(pred, at(j), bj);
                }
                seed = rand(seed);
                let ri = ((seed >> 25) & 127) as usize;
                let r = self.exc_q14[(rand_start + ri).min(MAX_FRAME - 1)];
                s_ltp_q14[buf_idx] = smlawb(pred, r, rand_scale).wrapping_shl(2);
                buf_idx += 1;
            }
            for v in b.iter_mut() {
                *v = smulbb(harm_gain, *v) >> 15;
            }
            rand_scale = smulbb(rand_scale, rand_gain) >> 15;
            self.plc.pitch_l_q8 = smlawb(self.plc.pitch_l_q8, self.plc.pitch_l_q8, 655);
            self.plc.pitch_l_q8 = self.plc.pitch_l_q8.min(smulbb(18, self.fs_khz as i32) << 8);
            lag = rshift_round(self.plc.pitch_l_q8, 8).max(0) as usize;
        }
        let base = self.ltp_mem_length - MAX_LPC_ORDER;
        s_ltp_q14[base..base + MAX_LPC_ORDER].copy_from_slice(&self.slpc_q14_buf);
        for i in 0..self.frame_length {
            let mut pred = (order >> 1) as i32;
            for j in 0..order {
                pred = smlawb(pred, s_ltp_q14[base + MAX_LPC_ORDER + i - j - 1], a[j]);
            }
            let v = &mut s_ltp_q14[base + MAX_LPC_ORDER + i];
            *v = v.wrapping_add(pred.wrapping_shl(4));
            frame[i] = sat16(rshift_round(smulww(*v, prev_gain_q10[1]), 8)) as i16;
        }
        let end = base + self.frame_length;
        self.slpc_q14_buf.copy_from_slice(&s_ltp_q14[end..end + MAX_LPC_ORDER]);
        self.plc.rand_seed = seed;
        self.plc.rand_scale_q14 = rand_scale;
        // the attenuated LTP taps carry over to the next lost frame
        self.plc.ltp_q14 = b;
        ctrl.pitch_l = [lag as i32; 4];
    }

    fn plc_glue_frames(&mut self, frame: &mut [i16]) {
        let p = &mut self.plc;
        if self.loss_cnt != 0 {
            let (e, s) = sum_sqr_shift(frame);
            p.conc_energy = e;
            p.conc_energy_shift = s;
            p.last_frame_lost = true;
        } else {
            if p.last_frame_lost {
                let (mut energy, shift) = sum_sqr_shift(frame);
                if shift > p.conc_energy_shift {
                    p.conc_energy >>= shift - p.conc_energy_shift;
                } else if shift < p.conc_energy_shift {
                    energy >>= p.conc_energy_shift - shift;
                }
                if energy > p.conc_energy {
                    let lz = clz32(p.conc_energy) - 1;
                    p.conc_energy = p.conc_energy.wrapping_shl(lz.max(0) as u32);
                    energy >>= (24 - lz).max(0);
                    let frac_q24 = p.conc_energy / energy.max(1);
                    let mut gain_q16 = sqrt_approx(frac_q24) << 4;
                    let mut slope = div32_16((1 << 16) - gain_q16, frame.len() as i32);
                    slope <<= 2;
                    for v in frame.iter_mut() {
                        *v = smulwb(gain_q16, *v as i32) as i16;
                        gain_q16 += slope;
                        if gain_q16 > 1 << 16 {
                            break;
                        }
                    }
                }
            }
            p.last_frame_lost = false;
        }
    }

    fn cng(&mut self, ctrl: &Ctrl, frame: &mut [i16]) {
        if self.fs_khz != self.cng.fs_khz {
            self.cng_reset();
            self.cng.fs_khz = self.fs_khz;
        }
        let order = self.lpc_order;
        if self.loss_cnt == 0 && self.prev_signal_type == TYPE_NO_VOICE {
            for i in 0..order {
                let c = &mut self.cng.smth_nlsf_q15[i];
                *c += smulwb(self.prev_nlsf_q15[i] - *c, 16348);
            }
            let mut max_gain = 0;
            let mut subfr = 0;
            for i in 0..self.nb_subfr {
                if ctrl.gains_q16[i] > max_gain {
                    max_gain = ctrl.gains_q16[i];
                    subfr = i;
                }
            }
            let sub = self.subfr_length;
            self.cng.exc_buf_q14.copy_within(0..(self.nb_subfr - 1) * sub, sub);
            self.cng.exc_buf_q14[..sub].copy_from_slice(&self.exc_q14[subfr * sub..(subfr + 1) * sub]);
            for i in 0..self.nb_subfr {
                self.cng.smth_gain_q16 += smulwb(ctrl.gains_q16[i] - self.cng.smth_gain_q16, 4634);
            }
        }
        if self.loss_cnt != 0 {
            let len = frame.len();
            let mut sig = [0i32; MAX_FRAME + MAX_LPC_ORDER];
            // excitation: random picks from the buffer of recent excitation
            let mut mask = 255usize;
            while mask > len {
                mask >>= 1;
            }
            let mut seed = self.cng.rand_seed;
            for i in 0..len {
                seed = rand(seed);
                let idx = ((seed >> 24) as usize) & mask;
                sig[MAX_LPC_ORDER + i] = sat16(smulww(self.cng.exc_buf_q14[idx], self.cng.smth_gain_q16 >> 4)) as i16 as i32;
            }
            self.cng.rand_seed = seed;
            let mut a = [0i32; MAX_LPC_ORDER];
            let nlsf = self.cng.smth_nlsf_q15;
            nlsf2a(&mut a, &nlsf[..order], order);
            sig[..MAX_LPC_ORDER].copy_from_slice(&self.cng.synth_state);
            for i in 0..len {
                let mut sum = (order >> 1) as i32;
                for j in 0..order {
                    sum = smlawb(sum, sig[MAX_LPC_ORDER + i - 1 - j], a[j]);
                }
                sig[MAX_LPC_ORDER + i] = sig[MAX_LPC_ORDER + i].wrapping_add(sum.wrapping_shl(4));
                frame[i] = sat16(frame[i] as i32 + rshift_round(sum, 6)) as i16;
            }
            self.cng.synth_state.copy_from_slice(&sig[len..len + MAX_LPC_ORDER]);
        } else {
            self.cng.synth_state[..order].fill(0);
        }
    }

    /// One SILK frame (10 or 20 ms) into `out` (frame_length samples).
    fn decode_frame(&mut self, ec: &mut Ec, out: &mut [i16], loss: Loss, cond: i32, broken: bool) -> usize {
        let mut ctrl = Ctrl::default();
        let mut l = self.frame_length;
        if loss == Loss::Normal || (loss == Loss::Fec && self.lbrr_flags[self.n_frames_decoded.min(2)]) {
            let mut pulses = [0i32; MAX_FRAME + 16];
            self.decode_indices(ec, self.n_frames_decoded.min(2), loss != Loss::Normal, cond);
            decode_pulses(ec, &mut pulses, self.indices.signal_type, self.indices.quant_offset_type, self.frame_length);
            if broken {
                // test-only control: one step deliberately wrong (the pulses' signs are dropped)
                for p in pulses.iter_mut() {
                    *p = p.abs();
                }
            }
            self.decode_parameters(&mut ctrl, cond);
            l = self.frame_length;
            self.decode_core(&mut ctrl, &mut out[..l], &pulses);
            self.plc(&mut ctrl, &mut out[..l], false);
            self.loss_cnt = 0;
            self.prev_signal_type = self.indices.signal_type;
            self.first_frame_after_reset = false;
        } else {
            self.plc(&mut ctrl, &mut out[..l], true);
        }
        let mv = self.ltp_mem_length - self.frame_length;
        self.out_buf.copy_within(self.frame_length..self.frame_length + mv, 0);
        self.out_buf[mv..mv + self.frame_length].copy_from_slice(&out[..self.frame_length]);
        self.plc_glue_frames(&mut out[..l]);
        self.cng(&ctrl, &mut out[..l]);
        self.lag_prev = ctrl.pitch_l[self.nb_subfr - 1];
        l
    }
}

// ---- parameter decoding helpers ----

fn gains_dequant(gain_q16: &mut [i32; 4], ind: &[i32; 4], prev: &mut i32, conditional: bool, nb_subfr: usize) {
    for k in 0..nb_subfr {
        if k == 0 && !conditional {
            *prev = ind[k].max(*prev - 16);
        } else {
            let t = ind[k] - 4;
            let thr = 2 * 36 - 64 + *prev;
            if t > thr {
                *prev += (t << 1) - thr;
            } else {
                *prev += t;
            }
        }
        *prev = (*prev).clamp(0, 63);
        // OFFSET = 2*128/6 + 16*128 = 2090; INV_SCALE_Q16 = 65536 * (86*128/6) / 63 = 1907825
        gain_q16[k] = log2lin((smulwb(1907825, *prev) + 2090).min(3967));
    }
}

fn nlsf_unpack(cb: &NlsfCb, cb1: usize) -> ([usize; MAX_LPC_ORDER], [i32; MAX_LPC_ORDER]) {
    let mut ec_ix = [0usize; MAX_LPC_ORDER];
    let mut pred = [0i32; MAX_LPC_ORDER];
    let sel = &cb.sel[cb1 * cb.order / 2..];
    let mut i = 0;
    while i < cb.order {
        let e = sel[i / 2] as usize;
        ec_ix[i] = ((e >> 1) & 7) * 9;
        pred[i] = cb.pred[i + (e & 1) * (cb.order - 1)] as i32;
        ec_ix[i + 1] = ((e >> 5) & 7) * 9;
        pred[i + 1] = cb.pred[i + ((e >> 4) & 1) * (cb.order - 1) + 1] as i32;
        i += 2;
    }
    (ec_ix, pred)
}

fn nlsf_decode(nlsf: &mut [i32; MAX_LPC_ORDER], ind: &[i32; MAX_LPC_ORDER + 1], cb: &NlsfCb) {
    let order = cb.order;
    let base = ind[0] as usize * order;
    for i in 0..order {
        nlsf[i] = (cb.cb1[base + i] as i32) << 7;
    }
    let (_, pred) = nlsf_unpack(cb, ind[0] as usize);
    // residual dequantisation, backwards
    let mut res = [0i32; MAX_LPC_ORDER];
    let mut out_q10 = 0i32;
    for i in (0..order).rev() {
        let pred_q10 = smulbb(out_q10, pred[i]) >> 8;
        out_q10 = ind[i + 1] << 10;
        if out_q10 > 0 {
            out_q10 -= 102; // NLSF_QUANT_LEVEL_ADJ 0.1 in Q10
        } else if out_q10 < 0 {
            out_q10 += 102;
        }
        out_q10 = smlawb(pred_q10, out_q10, cb.step_q16);
        res[i] = out_q10 as i16 as i32;
    }
    // Laroia weights of the stage-one vector
    let mut w = [0i32; MAX_LPC_ORDER];
    let inv = |d: i32| div32_16(1 << 17, d.max(1));
    let mut t2 = inv(nlsf[1] - nlsf[0]);
    w[0] = (inv(nlsf[0]) + t2).min(i16::MAX as i32);
    let mut k = 1;
    while k < order - 1 {
        let t1 = inv(nlsf[k + 1] - nlsf[k]);
        w[k] = (t1 + t2).min(i16::MAX as i32);
        t2 = inv(nlsf[k + 2] - nlsf[k + 1]);
        w[k + 1] = (t1 + t2).min(i16::MAX as i32);
        k += 2;
    }
    let t1 = inv((1 << 15) - nlsf[order - 1]);
    w[order - 1] = (t1 + t2).min(i16::MAX as i32);
    for i in 0..order {
        let wq9 = sqrt_approx(w[i] << 16);
        let v = nlsf[i] + div32_16(res[i] << 14, wq9);
        nlsf[i] = v.clamp(0, 32767);
    }
    nlsf_stabilize(&mut nlsf[..order], cb.delta_min);
}

fn nlsf_stabilize(nlsf: &mut [i32], dmin: &[i32]) {
    let l = nlsf.len();
    for _ in 0..20 {
        let mut min_diff = nlsf[0] - dmin[0];
        let mut im = 0;
        for i in 1..l {
            let d = nlsf[i] - (nlsf[i - 1] + dmin[i]);
            if d < min_diff {
                min_diff = d;
                im = i;
            }
        }
        let d = (1 << 15) - (nlsf[l - 1] + dmin[l]);
        if d < min_diff {
            min_diff = d;
            im = l;
        }
        if min_diff >= 0 {
            return;
        }
        if im == 0 {
            nlsf[0] = dmin[0];
        } else if im == l {
            nlsf[l - 1] = (1 << 15) - dmin[l];
        } else {
            let mut min_center: i32 = dmin[..im].iter().sum();
            min_center += dmin[im] >> 1;
            let mut max_center = 1 << 15;
            for k in (im + 1..=l).rev() {
                max_center -= dmin[k];
            }
            max_center -= dmin[im] >> 1;
            let center = limit(rshift_round(nlsf[im - 1] + nlsf[im], 1), min_center, max_center) as i16 as i32;
            nlsf[im - 1] = center - (dmin[im] >> 1);
            nlsf[im] = nlsf[im - 1] + dmin[im];
        }
    }
    // fall back: sort, then push apart (RFC 8251 section 7: saturating add)
    nlsf.sort_unstable();
    nlsf[0] = nlsf[0].max(dmin[0]);
    for i in 1..l {
        nlsf[i] = nlsf[i].max(sat16(nlsf[i - 1] + dmin[i]));
    }
    nlsf[l - 1] = nlsf[l - 1].min((1 << 15) - dmin[l]);
    for i in (0..l - 1).rev() {
        nlsf[i] = nlsf[i].min(nlsf[i + 1] - dmin[i + 1]);
    }
}

fn bwexpander(ar: &mut [i32], mut chirp: i32) {
    let d = ar.len();
    let minus_one = chirp - 65536;
    for v in ar[..d - 1].iter_mut() {
        *v = rshift_round(chirp.wrapping_mul(*v), 16) as i16 as i32;
        chirp += rshift_round(chirp.wrapping_mul(minus_one), 16);
    }
    ar[d - 1] = rshift_round(chirp.wrapping_mul(ar[d - 1]), 16) as i16 as i32;
}

fn bwexpander_32(ar: &mut [i32], mut chirp: i32) {
    let d = ar.len();
    let minus_one = chirp - 65536;
    for v in ar[..d - 1].iter_mut() {
        *v = smulww(chirp, *v);
        chirp += rshift_round(chirp.wrapping_mul(minus_one), 16);
    }
    ar[d - 1] = smulww(chirp, ar[d - 1]);
}

/// Inverse prediction gain in Q30 (0 when the filter is unstable); RFC 8251 section 6's overflow check.
fn lpc_inverse_pred_gain(a_q12: &[i32]) -> i32 {
    const QA: u32 = 24;
    const A_LIMIT: i32 = 16773022; // 0.99975 in Q24
    let order = a_q12.len();
    let mut a = [[0i32; MAX_LPC_ORDER]; 2];
    let mut dc = 0;
    let mut cur = order & 1;
    for k in 0..order {
        dc += a_q12[k];
        a[cur][k] = a_q12[k] << (QA - 12);
    }
    if dc >= 4096 {
        return 0;
    }
    let mul_frac = |x: i32, y: i32, q: u32| rshift_round64(x as i64 * y as i64, q) as i32;
    let mut inv_gain: i32 = 1 << 30;
    for k in (1..order).rev() {
        let anew = a[cur];
        if anew[k] > A_LIMIT || anew[k] < -A_LIMIT {
            return 0;
        }
        let rc_q31 = -(anew[k] << (31 - QA));
        let rc_mult1 = (1 << 30) - smmul(rc_q31, rc_q31);
        let mult2q = 32 - clz32(rc_mult1.abs());
        let rc_mult2 = inverse32_varq(rc_mult1, mult2q + 30);
        inv_gain = smmul(inv_gain, rc_mult1) << 2;
        let old = anew;
        cur = k & 1;
        for n in 0..k {
            let tmp = old[n].saturating_sub(mul_frac(old[k - n - 1], rc_q31, 31));
            let t64 = rshift_round64(tmp as i64 * rc_mult2 as i64, mult2q as u32);
            if t64 > i32::MAX as i64 || t64 < i32::MIN as i64 {
                return 0;
            }
            a[cur][n] = t64 as i32;
        }
    }
    let anew = a[cur];
    if anew[0] > A_LIMIT || anew[0] < -A_LIMIT {
        return 0;
    }
    let rc_q31 = -(anew[0] << (31 - QA));
    let rc_mult1 = (1 << 30) - smmul(rc_q31, rc_q31);
    smmul(inv_gain, rc_mult1) << 2
}

/// NLSFs (Q15) to LPC coefficients (Q12), with the range limiting and stability checks of 4.2.7.5.6-7.
fn nlsf2a(a_q12: &mut [i32; MAX_LPC_ORDER], nlsf: &[i32], d: usize) {
    const ORD16: [usize; 16] = [0, 15, 8, 7, 4, 11, 12, 3, 2, 13, 10, 5, 6, 9, 14, 1];
    const ORD10: [usize; 10] = [0, 9, 6, 3, 4, 5, 8, 1, 2, 7];
    const QA: u32 = 16;
    let ordering: &[usize] = if d == 16 { &ORD16 } else { &ORD10 };
    let mut cos_lsf = [0i32; MAX_LPC_ORDER];
    for k in 0..d {
        let f_int = (nlsf[k] >> 8) as usize;
        let f_frac = nlsf[k] - ((f_int as i32) << 8);
        let f_int = f_int.min(127);
        let c = LSF_COS_TAB_Q12[f_int];
        let delta = LSF_COS_TAB_Q12[f_int + 1] - c;
        cos_lsf[ordering[k]] = rshift_round((c << 8) + delta * f_frac, 20 - QA);
    }
    let dd = d / 2;
    let find_poly = |out: &mut [i32; 9], c: &[i32]| {
        out[0] = 1 << QA;
        out[1] = -c[0];
        for k in 1..dd {
            let f = c[2 * k];
            out[k + 1] = (out[k - 1] << 1).wrapping_sub(rshift_round64(f as i64 * out[k] as i64, QA) as i32);
            for n in (2..=k).rev() {
                out[n] = out[n].wrapping_add(out[n - 2].wrapping_sub(rshift_round64(f as i64 * out[n - 1] as i64, QA) as i32));
            }
            out[1] = out[1].wrapping_sub(f);
        }
    };
    let mut p = [0i32; 9];
    let mut q = [0i32; 9];
    let even: Vec<i32> = (0..d).map(|i| cos_lsf[i]).collect();
    find_poly(&mut p, &even);
    find_poly(&mut q, &even[1..]);
    let mut a32 = [0i32; MAX_LPC_ORDER];
    for k in 0..dd {
        let pt = p[k + 1].wrapping_add(p[k]);
        let qt = q[k + 1].wrapping_sub(q[k]);
        a32[k] = (-qt).wrapping_sub(pt);
        a32[d - k - 1] = qt.wrapping_sub(pt);
    }
    let mut i = 0;
    while i < 10 {
        let mut maxabs = 0;
        let mut idx = 0;
        for (k, &v) in a32[..d].iter().enumerate() {
            let a = v.wrapping_abs();
            if a > maxabs {
                maxabs = a;
                idx = k;
            }
        }
        maxabs = rshift_round(maxabs, QA + 1 - 12);
        if maxabs > i16::MAX as i32 {
            maxabs = maxabs.min(163838);
            let sc = 65470 - div32_16((maxabs - i16::MAX as i32) << 14, (maxabs * (idx as i32 + 1)) >> 2);
            bwexpander_32(&mut a32[..d], sc);
        } else {
            break;
        }
        i += 1;
    }
    if i == 10 {
        for k in 0..d {
            a_q12[k] = sat16(rshift_round(a32[k], QA + 1 - 12));
            a32[k] = a_q12[k] << (QA + 1 - 12);
        }
    } else {
        for k in 0..d {
            a_q12[k] = rshift_round(a32[k], QA + 1 - 12) as i16 as i32;
        }
    }
    for i in 0..16 {
        if lpc_inverse_pred_gain(&a_q12[..d]) < 107374 {
            // 1/1e4 in Q30
            bwexpander_32(&mut a32[..d], 65536 - (2 << i));
            for k in 0..d {
                a_q12[k] = rshift_round(a32[k], QA + 1 - 12) as i16 as i32;
            }
        } else {
            break;
        }
    }
}

fn decode_pitch(lag_index: i32, contour: i32, lags: &mut [i32; 4], fs_khz: usize, nb_subfr: usize) {
    let min_lag = 2 * fs_khz as i32;
    let max_lag = 18 * fs_khz as i32;
    let lag = min_lag + lag_index;
    let c = contour.max(0) as usize;
    for k in 0..nb_subfr {
        let off = if fs_khz == 8 {
            if nb_subfr == 4 {
                CB_LAGS_STAGE2[k][c.min(10)]
            } else {
                CB_LAGS_STAGE2_10MS[k][c.min(2)]
            }
        } else if nb_subfr == 4 {
            CB_LAGS_STAGE3[k][c.min(33)]
        } else {
            CB_LAGS_STAGE3_10MS[k][c.min(11)]
        };
        lags[k] = limit(lag + off, min_lag, max_lag);
    }
}

/// The LPC synthesis of one subframe: `slpc` holds MAX_LPC_ORDER values of the past, then the new ones.
fn lpc_synthesis<const ORDER: usize>(slpc: &mut [i32; MAX_SUBFR + MAX_LPC_ORDER], pres: &[i32], a: &[i32; MAX_LPC_ORDER], gain_q10: i32, xq: &mut [i16]) {
    for (i, (&p, x)) in pres.iter().zip(xq).enumerate() {
        let past: &[i32; ORDER] = (&slpc[MAX_LPC_ORDER + i - ORDER..MAX_LPC_ORDER + i]).try_into().unwrap();
        let mut pred = (ORDER >> 1) as i32;
        for j in 0..ORDER {
            pred = smlawb(pred, past[ORDER - 1 - j], a[j]);
        }
        let v = p.wrapping_add(pred.wrapping_shl(4));
        slpc[MAX_LPC_ORDER + i] = v;
        *x = sat16(rshift_round(smulww(v, gain_q10), 8)) as i16;
    }
}

fn lpc_analysis_filter(out: &mut [i16], input: &[i16], b: &[i32]) {
    let d = b.len();
    let len = out.len();
    for ix in d..len {
        let mut acc = 0i32;
        for (j, &bj) in b.iter().enumerate() {
            acc = acc.wrapping_add(smulbb(input[ix - 1 - j] as i32, bj));
        }
        let o = ((input[ix] as i32) << 12).wrapping_sub(acc);
        out[ix] = sat16(rshift_round(o, 12)) as i16;
    }
    out[..d.min(len)].fill(0);
}

fn shell_split(ec: &mut Ec, p: i32, table: &[u8]) -> (i32, i32) {
    if p > 0 {
        let a = ec.icdf(&table[SHELL_CODE_TABLE_OFFSETS[p.min(16) as usize]..], 8) as i32;
        (a, p - a)
    } else {
        (0, 0)
    }
}

fn shell_decoder(out: &mut [i32], ec: &mut Ec, p4: i32) {
    let (t0, t1, t2, t3) = (&SHELL_CODE_TABLE0[..], &SHELL_CODE_TABLE1[..], &SHELL_CODE_TABLE2[..], &SHELL_CODE_TABLE3[..]);
    let mut p3 = [0i32; 2];
    let mut p2 = [0i32; 4];
    let mut p1 = [0i32; 8];
    (p3[0], p3[1]) = shell_split(ec, p4, t3);
    (p2[0], p2[1]) = shell_split(ec, p3[0], t2);
    (p1[0], p1[1]) = shell_split(ec, p2[0], t1);
    (out[0], out[1]) = shell_split(ec, p1[0], t0);
    (out[2], out[3]) = shell_split(ec, p1[1], t0);
    (p1[2], p1[3]) = shell_split(ec, p2[1], t1);
    (out[4], out[5]) = shell_split(ec, p1[2], t0);
    (out[6], out[7]) = shell_split(ec, p1[3], t0);
    (p2[2], p2[3]) = shell_split(ec, p3[1], t2);
    (p1[4], p1[5]) = shell_split(ec, p2[2], t1);
    (out[8], out[9]) = shell_split(ec, p1[4], t0);
    (out[10], out[11]) = shell_split(ec, p1[5], t0);
    (p1[6], p1[7]) = shell_split(ec, p2[3], t1);
    (out[12], out[13]) = shell_split(ec, p1[6], t0);
    (out[14], out[15]) = shell_split(ec, p1[7], t0);
}

/// The excitation pulses (4.2.7.8): rate level, pulse counts, shell coding, LSBs, signs.
fn decode_pulses(ec: &mut Ec, pulses: &mut [i32], signal_type: i32, quant_offset_type: i32, frame_length: usize) {
    let rate_level = ec.icdf(&RATE_LEVELS_ICDF[(signal_type >> 1) as usize], 8);
    let mut iter = frame_length >> 4;
    if iter * 16 < frame_length {
        iter += 1;
    }
    let mut sum = [0i32; 21];
    let mut nls = [0i32; 21];
    for i in 0..iter {
        sum[i] = ec.icdf(&PULSES_PER_BLOCK_ICDF[rate_level], 8) as i32;
        while sum[i] == 17 {
            nls[i] += 1;
            let off = if nls[i] == 10 { 1 } else { 0 };
            sum[i] = ec.icdf(&PULSES_PER_BLOCK_ICDF[9][off..], 8) as i32;
            if nls[i] > 10 {
                break; // a damaged stream: more shifts than any frame can use
            }
        }
    }
    for i in 0..iter {
        let b = &mut pulses[i * 16..i * 16 + 16];
        if sum[i] > 0 {
            shell_decoder(b, ec, sum[i]);
        } else {
            b.fill(0);
        }
    }
    for i in 0..iter {
        if nls[i] > 0 {
            for p in pulses[i * 16..i * 16 + 16].iter_mut() {
                let mut q = *p;
                for _ in 0..nls[i] {
                    q = (q << 1) + ec.icdf(&LSB_ICDF, 8) as i32;
                }
                *p = q;
            }
            sum[i] |= nls[i] << 5;
        }
    }
    // signs
    let base = 7 * (quant_offset_type + (signal_type << 1)) as usize;
    let blocks = (frame_length + 8) >> 4;
    for i in 0..blocks {
        let p = sum[i];
        if p > 0 {
            let icdf = [SIGN_ICDF[base + (p & 0x1F).min(6) as usize], 0];
            for q in pulses[i * 16..i * 16 + 16].iter_mut() {
                if *q > 0 {
                    *q *= (ec.icdf(&icdf, 8) as i32) * 2 - 1;
                }
            }
        }
    }
}

// ---- the stereo predictor (4.2.7.1) and unmixing (4.2.8) ----

fn stereo_decode_pred(ec: &mut Ec) -> [i32; 2] {
    let n = ec.icdf(&STEREO_PRED_JOINT_ICDF, 8) as i32;
    let mut ix = [[0i32; 3]; 2];
    ix[0][2] = n / 5;
    ix[1][2] = n - 5 * ix[0][2];
    for r in ix.iter_mut() {
        r[0] = ec.icdf(&UNIFORM3_ICDF, 8) as i32;
        r[1] = ec.icdf(&UNIFORM5_ICDF, 8) as i32;
    }
    let mut pred = [0i32; 2];
    for n in 0..2 {
        ix[n][0] += 3 * ix[n][2];
        let i0 = (ix[n][0] as usize).min(14);
        let low = STEREO_PRED_QUANT_Q13[i0];
        let step = smulwb(STEREO_PRED_QUANT_Q13[i0 + 1] - low, 6554); // 0.5/5 in Q16
        pred[n] = smlabb(low, step, 2 * ix[n][1] + 1);
    }
    pred[0] -= pred[1];
    pred
}

#[derive(Clone, Copy, Default)]
struct Stereo {
    pred_prev_q13: [i32; 2],
    s_mid: [i16; 2],
    s_side: [i16; 2],
}

fn stereo_ms_to_lr(st: &mut Stereo, x1: &mut [i16], x2: &mut [i16], pred: [i32; 2], fs_khz: usize, len: usize) {
    x1[..2].copy_from_slice(&st.s_mid);
    x2[..2].copy_from_slice(&st.s_side);
    st.s_mid.copy_from_slice(&x1[len..len + 2]);
    st.s_side.copy_from_slice(&x2[len..len + 2]);
    let mut p0 = st.pred_prev_q13[0];
    let mut p1 = st.pred_prev_q13[1];
    let interp = 8 * fs_khz;
    let denom = div32_16(1 << 16, interp as i32);
    let d0 = rshift_round(smulbb(pred[0] - st.pred_prev_q13[0], denom), 16);
    let d1 = rshift_round(smulbb(pred[1] - st.pred_prev_q13[1], denom), 16);
    for n in 0..len {
        if n < interp {
            p0 += d0;
            p1 += d1;
        } else if n == interp {
            p0 = pred[0];
            p1 = pred[1];
        }
        let mut sum = ((x1[n] as i32 + x1[n + 2] as i32) + ((x1[n + 1] as i32) << 1)) << 9;
        sum = smlawb((x2[n + 1] as i32) << 8, sum, p0);
        sum = smlawb(sum, (x1[n + 1] as i32) << 11, p1);
        x2[n + 1] = sat16(rshift_round(sum, 8)) as i16;
    }
    st.pred_prev_q13 = pred;
    for n in 0..len {
        let s = x1[n + 1] as i32 + x2[n + 1] as i32;
        let d = x1[n + 1] as i32 - x2[n + 1] as i32;
        x1[n + 1] = sat16(s) as i16;
        x2[n + 1] = sat16(d) as i16;
    }
}

// ---- the SILK decoder of one Opus stream (1 or 2 channels) ----

pub struct Silk {
    ch: [Chan; 2],
    stereo: Stereo,
    n_channels_api: usize,
    n_channels_internal: usize,
    prev_decode_only_middle: bool,
    out1: [Vec<i16>; 2],
    rs_out: Vec<i16>,
    /// The internal rate of the last frame (kHz), for the transition logic.
    pub prev_pitch_lag: i32,
    /// Test-only: drop the excitation signs (a control that must fail the comparison).
    pub broken: bool,
}

impl Default for Silk {
    fn default() -> Silk {
        Silk::new()
    }
}

impl Silk {
    pub fn new() -> Silk {
        Silk {
            ch: [Chan::new(), Chan::new()],
            stereo: Stereo::default(),
            n_channels_api: 0,
            n_channels_internal: 0,
            prev_decode_only_middle: false,
            out1: [vec![0; MAX_FRAME + 2], vec![0; MAX_FRAME + 2]],
            rs_out: Vec::with_capacity(960),
            prev_pitch_lag: 0,
            broken: false,
        }
    }

    /// Resets both channels and (RFC 8251 section 3) the stereo state.
    pub fn reset(&mut self) {
        let broken = self.broken;
        self.ch = [Chan::new(), Chan::new()];
        self.stereo = Stereo::default();
        self.prev_decode_only_middle = false;
        self.broken = broken;
    }

    /// Decodes one SILK frame of the packet (10 or 20 ms) at 48 kHz into `out` (interleaved for `api_ch`
    /// channels). `first` marks the first call for a packet; `internal_khz`, `payload_ms` and
    /// `internal_ch` come from the TOC. Returns the number of samples per channel, or Err for an invalid
    /// configuration.
    #[allow(clippy::too_many_arguments, clippy::result_unit_err)]
    pub fn decode(&mut self, ec: &mut Ec, api_ch: usize, internal_ch: usize, internal_khz: usize, payload_ms: usize, loss: Loss, first: bool, out: &mut Vec<i16>) -> Result<usize, ()> {
        if first {
            for c in self.ch[..internal_ch].iter_mut() {
                c.n_frames_decoded = 0;
            }
        }
        if internal_ch > self.n_channels_internal {
            self.ch[1] = Chan::new();
        }
        let stereo_to_mono = internal_ch == 1 && self.n_channels_internal == 2 && internal_khz == self.ch[0].fs_khz;
        if self.ch[0].n_frames_decoded == 0 {
            for c in self.ch[..internal_ch].iter_mut() {
                let (frames, subfr) = match payload_ms {
                    0 | 10 => (1, 2),
                    20 => (1, 4),
                    40 => (2, 4),
                    60 => (3, 4),
                    _ => return Err(()),
                };
                c.n_frames_per_packet = frames;
                c.nb_subfr = subfr;
                if !matches!(internal_khz, 8 | 12 | 16) {
                    return Err(());
                }
                c.set_fs(internal_khz);
            }
        }
        if api_ch == 2 && internal_ch == 2 && (self.n_channels_api == 1 || self.n_channels_internal == 1) {
            self.stereo.pred_prev_q13 = [0; 2];
            self.stereo.s_side = [0; 2];
            self.ch[1].resampler = self.ch[0].resampler.clone();
        }
        self.n_channels_api = api_ch;
        self.n_channels_internal = internal_ch;
        let mut ms_pred = [0i32; 2];
        let mut decode_only_middle = false;
        if loss != Loss::Lost && self.ch[0].n_frames_decoded == 0 {
            for c in self.ch[..internal_ch].iter_mut() {
                for i in 0..c.n_frames_per_packet {
                    c.vad_flags[i] = ec.bit_logp(1);
                }
                c.lbrr_flag = ec.bit_logp(1);
            }
            for c in self.ch[..internal_ch].iter_mut() {
                c.lbrr_flags = [false; 3];
                if c.lbrr_flag {
                    if c.n_frames_per_packet == 1 {
                        c.lbrr_flags[0] = true;
                    } else {
                        let tab: &[u8] = if c.n_frames_per_packet == 2 { &LBRR_FLAGS_2_ICDF } else { &LBRR_FLAGS_3_ICDF };
                        let sym = ec.icdf(tab, 8) + 1;
                        for i in 0..c.n_frames_per_packet {
                            c.lbrr_flags[i] = (sym >> i) & 1 != 0;
                        }
                    }
                }
            }
            if loss == Loss::Normal {
                // skip over the LBRR frames
                for i in 0..self.ch[0].n_frames_per_packet {
                    for n in 0..internal_ch {
                        if self.ch[n].lbrr_flags[i] {
                            if internal_ch == 2 && n == 0 {
                                stereo_decode_pred(ec);
                                if !self.ch[1].lbrr_flags[i] {
                                    ec.icdf(&STEREO_ONLY_CODE_MID_ICDF, 8);
                                }
                            }
                            let cond = if i > 0 && self.ch[n].lbrr_flags[i - 1] { CODE_CONDITIONALLY } else { CODE_INDEPENDENTLY };
                            let c = &mut self.ch[n];
                            c.decode_indices(ec, i, true, cond);
                            let mut pulses = [0i32; MAX_FRAME + 16];
                            decode_pulses(ec, &mut pulses, c.indices.signal_type, c.indices.quant_offset_type, c.frame_length);
                        }
                    }
                }
            }
        }
        if internal_ch == 2 {
            let fd = self.ch[0].n_frames_decoded.min(2);
            if loss == Loss::Normal || (loss == Loss::Fec && self.ch[0].lbrr_flags[fd]) {
                ms_pred = stereo_decode_pred(ec);
                if (loss == Loss::Normal && !self.ch[1].vad_flags[fd]) || (loss == Loss::Fec && !self.ch[1].lbrr_flags[fd]) {
                    decode_only_middle = ec.icdf(&STEREO_ONLY_CODE_MID_ICDF, 8) != 0;
                } else {
                    decode_only_middle = false;
                }
            } else {
                ms_pred = self.stereo.pred_prev_q13;
            }
        }
        if internal_ch == 2 && !decode_only_middle && self.prev_decode_only_middle {
            let c = &mut self.ch[1];
            c.out_buf = [0; MAX_FRAME + 2 * MAX_SUBFR];
            c.slpc_q14_buf = [0; MAX_LPC_ORDER];
            c.lag_prev = 100;
            c.last_gain_index = 10;
            c.prev_signal_type = TYPE_NO_VOICE;
            c.first_frame_after_reset = true;
        }
        let has_side = if loss == Loss::Normal {
            !decode_only_middle
        } else {
            !self.prev_decode_only_middle || (internal_ch == 2 && loss == Loss::Fec && self.ch[1].lbrr_flags[self.ch[1].n_frames_decoded.min(2)])
        };
        let mut n_out = 0;
        for n in 0..internal_ch {
            if n == 0 || has_side {
                let frame_index = self.ch[0].n_frames_decoded as isize - n as isize;
                let cond = if frame_index <= 0 {
                    CODE_INDEPENDENTLY
                } else if loss == Loss::Fec {
                    if self.ch[n].lbrr_flags[(frame_index - 1) as usize] {
                        CODE_CONDITIONALLY
                    } else {
                        CODE_INDEPENDENTLY
                    }
                } else if n > 0 && self.prev_decode_only_middle {
                    CODE_INDEPENDENTLY_NO_LTP_SCALING
                } else {
                    CODE_CONDITIONALLY
                };
                let broken = self.broken;
                let (out1, c) = (&mut self.out1[n], &mut self.ch[n]);
                n_out = c.decode_frame(ec, &mut out1[2..], loss, cond, broken);
            } else {
                self.out1[n][2..2 + n_out].fill(0);
            }
            self.ch[n].n_frames_decoded += 1;
        }
        let fs_khz = self.ch[0].fs_khz;
        if api_ch == 2 && internal_ch == 2 {
            let (a, b) = self.out1.split_at_mut(1);
            stereo_ms_to_lr(&mut self.stereo, &mut a[0], &mut b[0], ms_pred, fs_khz, n_out);
        } else {
            let o = &mut self.out1[0];
            o[..2].copy_from_slice(&self.stereo.s_mid);
            self.stereo.s_mid.copy_from_slice(&o[n_out..n_out + 2]);
        }
        let n48 = n_out * 48 / fs_khz;
        let base = out.len();
        out.resize(base + n48 * api_ch, 0);
        for n in 0..api_ch.min(internal_ch) {
            self.rs_out.clear();
            let (rs, input) = (&mut self.ch[n].resampler, &self.out1[n][1..1 + n_out]);
            rs.run(&mut self.rs_out, input);
            for (i, &v) in self.rs_out.iter().take(n48).enumerate() {
                out[base + i * api_ch + n] = v;
            }
        }
        if api_ch == 2 && internal_ch == 1 {
            if stereo_to_mono {
                self.rs_out.clear();
                let (rs, input) = (&mut self.ch[1].resampler, &self.out1[0][1..1 + n_out]);
                rs.run(&mut self.rs_out, input);
                for (i, &v) in self.rs_out.iter().take(n48).enumerate() {
                    out[base + i * 2 + 1] = v;
                }
            } else {
                for i in 0..n48 {
                    out[base + i * 2 + 1] = out[base + i * 2];
                }
            }
        }
        self.prev_pitch_lag = if self.ch[0].prev_signal_type == TYPE_VOICED { self.ch[0].lag_prev * [6, 4, 3][(fs_khz - 8) >> 2] } else { 0 };
        if loss == Loss::Lost {
            for c in self.ch[..self.n_channels_internal].iter_mut() {
                c.last_gain_index = 10;
            }
        } else {
            self.prev_decode_only_middle = decode_only_middle;
        }
        Ok(n48)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn random(seed: &mut u32) -> i32 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 17;
        *seed ^= *seed << 5;
        match *seed % 8 {
            0 => i32::MIN,
            1 => i32::MAX,
            2 => -32768,
            _ => *seed as i32,
        }
    }

    #[test]
    fn one_product_gives_the_two_halves_added() {
        let mut seed = 1u32;
        for _ in 0..200_000 {
            let (a, b) = (random(&mut seed), random(&mut seed));
            let c = b as i16 as i32;
            let halves = ((a >> 16).wrapping_mul(c)).wrapping_add(((a & 0xFFFF).wrapping_mul(c)) >> 16);
            assert_eq!(smulwb(a, b), halves, "{a} {b}");
        }
    }

    /// The eight taps in SSE2 (or plain) against the phase table read as the RFC reads it.
    #[test]
    fn the_resampler_taps_give_their_sum() {
        let mut seed = 3u32;
        for round in 0..50_000 {
            let t = round % 12;
            let b: [i16; 8] = std::array::from_fn(|_| if round < 12 { -32768 } else { random(&mut seed) as i16 });
            let f = &RESAMPLER_FRAC_FIR_12;
            let taps = [f[t][0], f[t][1], f[t][2], f[t][3], f[11 - t][3], f[11 - t][2], f[11 - t][1], f[11 - t][0]];
            let sum = b.iter().zip(taps).fold(0i32, |r, (&b, c)| smlabb(r, b as i32, c));
            assert_eq!(fir8(&b, &FIR[t]), sum, "phase {t}");
            assert_eq!(fir8_plain(&b, &FIR[t]), sum, "phase {t}");
            let c: [i16; 8] = std::array::from_fn(|_| random(&mut seed) as i16);
            assert_eq!(fir8(&b, &c), fir8_plain(&b, &c));
            assert_eq!(fir8(&[-32768; 8], &[-32768; 8]), fir8_plain(&[-32768; 8], &[-32768; 8]));
        }
    }

    fn lpc_against_the_plain_sum<const ORDER: usize>() {
        let mut seed = 5u32;
        for _ in 0..200 {
            let mut slpc: [i32; MAX_SUBFR + MAX_LPC_ORDER] = std::array::from_fn(|_| random(&mut seed) >> 8);
            let mut plain = slpc;
            let a: [i32; MAX_LPC_ORDER] = std::array::from_fn(|_| random(&mut seed) as i16 as i32);
            let pres: [i32; MAX_SUBFR] = std::array::from_fn(|_| random(&mut seed) >> 8);
            let gain = random(&mut seed) >> 12;
            let (mut x, mut y) = ([0i16; MAX_SUBFR], [0i16; MAX_SUBFR]);
            lpc_synthesis::<ORDER>(&mut slpc, &pres, &a, gain, &mut x);
            for i in 0..MAX_SUBFR {
                let mut pred = (ORDER >> 1) as i32;
                for j in 0..ORDER {
                    pred = smlawb(pred, plain[MAX_LPC_ORDER + i - 1 - j], a[j]);
                }
                plain[MAX_LPC_ORDER + i] = pres[i].wrapping_add(pred.wrapping_shl(4));
                y[i] = sat16(rshift_round(smulww(plain[MAX_LPC_ORDER + i], gain), 8)) as i16;
            }
            assert_eq!(x, y);
            assert_eq!(slpc, plain);
        }
    }

    #[test]
    fn lpc_synthesis_gives_the_plain_sum() {
        lpc_against_the_plain_sum::<10>();
        lpc_against_the_plain_sum::<16>();
    }

    #[test]
    fn fixed_point_helpers_match_their_definitions() {
        assert_eq!(smulwb(1 << 16, 3), 3);
        assert_eq!(smulwb(-(1 << 16), 3), -3);
        assert_eq!(rshift_round(5, 1), 3);
        assert_eq!(rshift_round(-5, 2), -1);
        // the approximation lands one under 2^16 (as the reference's arithmetic does, worked by hand)
        assert_eq!(inverse32_varq(1 << 16, 32), (1 << 16) - 1);
        assert!((div32_varq(3 << 16, 2 << 16, 16) - (3 << 15)).abs() <= 1);
        assert_eq!(log2lin(7 << 7), 128);
        assert_eq!(sqrt_approx(1 << 16), 256);
        assert_eq!(clz_frac(1 << 20), (11, 0));
    }

    #[test]
    fn nlsf_to_lpc_gives_a_stable_filter() {
        // evenly spaced NLSFs: a flat spectrum, coefficients near zero
        let nlsf: Vec<i32> = (1..=16).map(|i| i * 32768 / 17).collect();
        let mut a = [0i32; 16];
        nlsf2a(&mut a, &nlsf, 16);
        assert!(a.iter().all(|&v| v.abs() < 300), "{a:?}");
        assert!(lpc_inverse_pred_gain(&a) > 1 << 29);
    }

    #[test]
    fn the_resampler_makes_six_times_the_input_at_8_khz() {
        for khz in [8usize, 12, 16] {
            let mut r = Resampler::new(khz);
            let mut out = Vec::new();
            let input: Vec<i16> = (0..khz * 20).map(|i| ((i as f32 * 0.3).sin() * 8000.0) as i16).collect();
            r.run(&mut out, &input);
            assert_eq!(out.len(), 960, "{khz} kHz");
        }
    }
}
