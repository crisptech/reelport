//! Apple ProRes decoded on the processor, written from SMPTE RDD 36:2022 ("Apple ProRes Bitstream Syntax and Decoding
//! Process"): 422 and 4444 of every quality, progressive and interlaced. Every picture stands alone and its slices are
//! independent, so rows of macroblocks go to as many threads as are given.
//!
//! The player shows 4:2:0 in 10 bits, so the colours are halved here, on the way out of each row of macroblocks: between
//! two lines (their mean), and for 4444 across too (1 2 1 around each even column, which leaves the colour on the left
//! pixel). Interlaced pictures go to the deinterlacer's frames instead: 4:2:2 in 8 bits, the two bits less spread over
//! four pixels. The alpha channel is passed over: nothing here shows it.

use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

/// What decodes ProRes, when a test says: REELPORT_TEST_PRORES=ffmpeg leaves it to FFmpeg.
pub fn forced() -> Option<&'static str> {
    matches!(std::env::var("REELPORT_TEST_PRORES").as_deref(), Ok("ffmpeg")).then_some("ffmpeg")
}

/// Why a ProRes track goes to FFmpeg with the test switch REELPORT_TEST_PRORES=ffmpeg.
pub const FFMPEG_ONLY: &str = "ProRes is decoded by FFmpeg (test switch REELPORT_TEST_PRORES=ffmpeg)";

/// The largest width or height taken.
const MAX_SIDE: usize = 16384;
/// Pictures smaller than this are not worth starting threads for.
const THREAD_PIXELS: usize = 640 * 360;
/// The levels a sample may have in 10 bits: the rest are the timing signals of ITU-R BT.601 and BT.709.
const LOWEST: u16 = 4;
const HIGHEST: u16 = 1019;

/// Where the coefficient of column u, row v stands in the scan (figures 4 and 5), row by row.
#[rustfmt::skip]
const PROGRESSIVE: [u8; 64] = [
     0,  1,  4,  5, 16, 17, 21, 22,
     2,  3,  6,  7, 18, 20, 23, 28,
     8,  9, 12, 13, 19, 24, 27, 29,
    10, 11, 14, 15, 25, 26, 30, 31,
    32, 33, 37, 38, 45, 46, 53, 54,
    34, 36, 39, 44, 47, 52, 55, 60,
    35, 40, 43, 48, 51, 56, 59, 61,
    41, 42, 49, 50, 57, 58, 62, 63,
];
#[rustfmt::skip]
const INTERLACED: [u8; 64] = [
     0,  2,  8, 10, 32, 34, 35, 41,
     1,  3,  9, 11, 33, 36, 40, 42,
     4,  6, 12, 14, 37, 39, 43, 49,
     5,  7, 13, 15, 38, 44, 48, 50,
    16, 18, 19, 25, 45, 47, 51, 57,
    17, 20, 24, 26, 46, 52, 56, 58,
    21, 23, 27, 30, 53, 55, 59, 62,
    22, 28, 29, 31, 54, 60, 61, 63,
];

/// Where the coefficient at each place of the scan belongs, `u * 8 + v`: the block is kept turned over, so that the
/// transform turns it only once.
const fn places(scan: &[u8; 64]) -> [u8; 64] {
    let mut t = [0u8; 64];
    let mut i = 0;
    while i < 64 {
        t[scan[i] as usize] = ((i % 8) * 8 + i / 8) as u8;
        i += 1;
    }
    t
}
const PLACE: [[u8; 64]; 2] = [places(&PROGRESSIVE), places(&INTERLACED)];

/// A code of 7.1.1.1: `rice` levels of a Golomb-Rice code of order `k`, then an exponential-Golomb code of order `exp`.
#[derive(Clone, Copy)]
struct Code {
    rice: u32,
    k: u32,
    exp: u32,
}
const fn combo(last_q: u32, k: u32, exp: u32) -> Code {
    Code { rice: last_q + 1, k, exp }
}
const fn golomb(exp: u32) -> Code {
    Code { rice: 0, k: 0, exp }
}
/// Table 9: by the size of the difference before.
const DC: [Code; 4] = [golomb(0), golomb(1), combo(1, 2, 3), golomb(3)];
/// Table 10: by the run before.
#[rustfmt::skip]
const RUN: [Code; 16] = [
    combo(2, 0, 1), combo(2, 0, 1), combo(1, 0, 1), combo(1, 0, 1), golomb(0), combo(1, 1, 2), combo(1, 1, 2), combo(1, 1, 2),
    combo(1, 1, 2), golomb(1), golomb(1), golomb(1), golomb(1), golomb(1), golomb(1), golomb(2),
];
/// Table 11: by the level before.
#[rustfmt::skip]
const LEVEL: [Code; 9] = [
    combo(2, 0, 2), combo(1, 0, 1), combo(2, 0, 1), golomb(0), golomb(1), golomb(1), golomb(1), golomb(1), golomb(2),
];

/// The bits a look into the data gives for certain.
const SEEN: u32 = 57;

impl Code {
    /// The symbol whose codeword begins at the top of `v`, and the codeword's length; one longer than SEEN is damage.
    #[inline(always)]
    const fn read(self, v: u64) -> Option<(u32, u32)> {
        let q = v.leading_zeros();
        if q < self.rice {
            let len = q + 1 + self.k;
            return Some(((q << self.k) | ((v >> (64 - len)) as u32 & ((1 << self.k) - 1)), len));
        }
        let len = self.rice + 2 * (q - self.rice) + self.exp + 1;
        if len > SEEN {
            return None;
        }
        Some((((v >> (64 - len)) as u32).wrapping_sub(1 << self.exp).wrapping_add(self.rice << self.k), len))
    }
}

/// Bits looked up at once.
const LOOK: u32 = 9;

/// What the next `LOOK` bits hold, for each of the codes a run or a level (`table`) can be written in: the symbol, the
/// length of its codeword << 8 (0: longer than was looked at) and the code of the next one << 16.
const fn looks<const N: usize>(table: &[Code; N], kinds: &[u8; N], firsts: [u8; 6]) -> [[u32; 1 << LOOK]; 6] {
    let mut t = [[0u32; 1 << LOOK]; 6];
    let mut kind = 0;
    while kind < 6 {
        let mut bits = 0;
        while bits < 1 << LOOK {
            if let Some((n, len)) = table[firsts[kind] as usize].read((bits as u64) << (64 - LOOK)) {
                if len <= LOOK {
                    let next = kinds[if (n as usize) < N { n as usize } else { N - 1 }];
                    t[kind][bits] = n | len << 8 | (next as u32) << 16;
                }
            }
            bits += 1;
        }
        kind += 1;
    }
    t
}
/// Which of the six codes each entry of tables 10 and 11 is, and an entry that has each.
const RUN_KINDS: [u8; 16] = [0, 0, 1, 1, 2, 3, 3, 3, 3, 4, 4, 4, 4, 4, 4, 5];
const RUN_FIRST: [u8; 6] = [0, 2, 4, 5, 9, 15];
const LEVEL_KINDS: [u8; 9] = [0, 1, 2, 3, 4, 4, 4, 4, 5];
const LEVEL_FIRST: [u8; 6] = [0, 1, 2, 3, 4, 8];
static RUNS: [[u32; 1 << LOOK]; 6] = looks(&RUN, &RUN_KINDS, RUN_FIRST);
static LEVELS: [[u32; 1 << LOOK]; 6] = looks(&LEVEL, &LEVEL_KINDS, LEVEL_FIRST);

/// A run or a level (from its own tables), its codeword's length and the code of the next one.
#[inline(always)]
fn symbol<const N: usize>(v: u64, kind: usize, looks: &[[u32; 1 << LOOK]; 6], table: &[Code; N], kinds: &[u8; N], firsts: [u8; 6]) -> Option<(u32, u32, usize)> {
    let e = looks[kind][(v >> (64 - LOOK)) as usize];
    if e != 0 {
        return Some((e & 0xff, e >> 8 & 0xff, (e >> 16) as usize));
    }
    let (n, len) = table[firsts[kind] as usize].read(v)?;
    Some((n, len, kinds[(n as usize).min(N - 1)] as usize))
}

/// S(n) turned back (7.1.1.2).
#[inline(always)]
fn signed(s: u32) -> i32 {
    ((s >> 1) as i32) ^ -((s & 1) as i32)
}

// ---------------------------------------------------------------------------------------------------------------
// What a picture is.

/// What the frame header says.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Info {
    pub width: usize,
    pub height: usize,
    /// 4:4:4 (ProRes 4444), else 4:2:2.
    pub c444: bool,
    /// 0 progressive, 1 two fields with the top one first, 2 with the bottom one first.
    pub interlace: u8,
    /// 0 no alpha channel, 1 one of 8 bits, 2 one of 16.
    pub alpha: u8,
    /// Colour as ITU-T H.273 numbers it (0 and 2: not said).
    pub primaries: u8,
    pub transfer: u8,
    pub matrix: u8,
}

struct Head {
    info: Info,
    /// The quantiser matrices, row by row.
    luma: [u8; 64],
    chroma: [u8; 64],
    /// Where the first picture begins.
    pictures: usize,
}

fn be16(d: &[u8], at: usize) -> usize {
    u16::from_be_bytes([d[at], d[at + 1]]) as usize
}

fn head(data: &[u8]) -> Result<Head, String> {
    // (Matroska leaves out the size and the name that begin a frame)
    let named = data.get(4..8) == Some(b"icpf".as_slice());
    let base = if named { 8 } else { 0 };
    let h = &data[base..];
    if h.len() < 20 {
        return Err("the ProRes picture's header is cut short".into());
    }
    let size = be16(h, 0);
    let version = h[3];
    if !named && (h[0] != 0 || h[2] != 0 || h[13 + 4] >> 4 != 0) {
        return Err("this is not a ProRes picture".into());
    }
    if version > 1 {
        return Err(format!("ProRes bitstream version {version} is not known"));
    }
    let info = Info {
        width: be16(h, 8),
        height: be16(h, 10),
        c444: h[12] >> 6 == 3,
        interlace: h[12] >> 2 & 3,
        alpha: h[17] & 15,
        primaries: h[14],
        transfer: h[15],
        matrix: h[16],
    };
    if h[12] >> 6 < 2 || info.interlace == 3 || info.alpha > 2 {
        return Err("the ProRes picture's header has values the format doesn't define".into());
    }
    if info.width == 0 || info.height == 0 || info.width > MAX_SIDE || info.height > MAX_SIDE {
        return Err(format!("a ProRes picture of {} x {} is not taken", info.width, info.height));
    }
    let mut at = 20;
    let mut matrix = |given: bool, else_: [u8; 64]| -> Result<[u8; 64], String> {
        if !given {
            return Ok(else_);
        }
        let m = h.get(at..at + 64).ok_or("the ProRes picture's header is cut short")?;
        at += 64;
        Ok(m.try_into().unwrap())
    };
    let luma = matrix(h[19] & 2 != 0, [4; 64])?;
    let chroma = matrix(h[19] & 1 != 0, luma)?;
    if size < at {
        return Err("the ProRes picture's header is too short".into());
    }
    Ok(Head { info, luma, chroma, pictures: base + size })
}

/// The quantiser a slice's index stands for (7.3: steps of one to 128, of four above it).
fn qscale(index: u32) -> u32 {
    if index > 128 { 128 + 4 * (index - 128) } else { index }
}

/// The octets `info` reads at most.
pub const HEADER: usize = 8 + 20 + 128;

/// What a picture is, from its first octets.
pub fn info(data: &[u8]) -> Result<Info, String> {
    head(data).map(|h| h.info)
}

/// One picture of a frame: where its slices are.
struct Picture {
    /// Macroblocks across and down, and the lines shown.
    mbw: usize,
    mbh: usize,
    lines: usize,
    /// The macroblocks of each slice of a row.
    sizes: Vec<u8>,
    /// Where each slice begins in the data, and the end of the last.
    starts: Vec<u32>,
    /// Where the picture ends, as it says itself.
    end: usize,
}

fn picture(data: &[u8], at: usize, info: &Info, lines: usize) -> Result<Picture, String> {
    let short = || "the ProRes picture is cut short".to_string();
    let h = data.get(at..at + 8).ok_or_else(short)?;
    let size = u32::from_be_bytes([h[1], h[2], h[3], h[4]]) as usize;
    let head = (h[0] >> 3) as usize;
    if head < 8 || size < head {
        return Err("the ProRes picture's own header is damaged".into());
    }
    let (mbw, mbh) = (info.width.div_ceil(16), lines.div_ceil(16));
    let (mut sizes, mut left, mut one) = (Vec::new(), mbw, 1usize << (h[7] >> 4 & 3));
    while left > 0 {
        while left >= one {
            sizes.push(one as u8);
            left -= one;
        }
        one /= 2;
    }
    let n = sizes.len() * mbh;
    let table = data.get(at + head..at + head + 2 * n).ok_or_else(short)?;
    let mut starts = Vec::with_capacity(n + 1);
    let mut p = at + head + 2 * n;
    for s in table.as_chunks::<2>().0 {
        starts.push(p.min(data.len()) as u32);
        p += be16(s, 0);
    }
    starts.push(p.min(data.len()) as u32);
    Ok(Picture { mbw, mbh, lines, sizes, starts, end: at + size })
}

// ---------------------------------------------------------------------------------------------------------------
// The inverse transform, in single precision (24 bits: far more than Annex A asks for), eight columns at once: Arai, Agui
// and Nakajima's factoring, whose weights are part of the dequantisation.

const SQRT2: f32 = std::f32::consts::SQRT_2;
/// 2 cos(pi / 8), 2 (cos(pi / 8) - cos(3 pi / 8)) and 2 (cos(pi / 8) + cos(3 pi / 8)).
const A: f32 = 1.847_759;
const B: f32 = 1.082_392_2;
const C: f32 = 2.613_126;

/// What each coefficient is multiplied by besides its quantiser, row by row, so that the samples come out in 10 bits.
fn weights() -> [f32; 64] {
    let s = |k: usize| if k == 0 { 1.0 } else { std::f64::consts::SQRT_2 * (k as f64 * std::f64::consts::PI / 16.0).cos() };
    // 1/8 the transform's, 1/8 the quantisation's (7.3), 2 from 9 bits to 10
    std::array::from_fn(|i| (s(i / 8) * s(i % 8) / 32.0) as f32)
}

macro_rules! pass {
    ($x:ident, $add:ident, $sub:ident, $mul:ident) => {{
        let (a, b, c) = ($add($x[0], $x[4]), $sub($x[0], $x[4]), $add($x[2], $x[6]));
        let d = $sub($mul($sub($x[2], $x[6]), SQRT2), c);
        let (e0, e3, e1, e2) = ($add(a, c), $sub(a, c), $add(b, d), $sub(b, d));
        let (p, q, r, s) = ($add($x[5], $x[3]), $sub($x[5], $x[3]), $add($x[1], $x[7]), $sub($x[1], $x[7]));
        let o0 = $add(r, p);
        let z = $mul($add(q, s), A);
        let o1 = $sub($sub(z, $mul(q, C)), o0);
        let o2 = $sub($mul($sub(r, p), SQRT2), o1);
        let o3 = $sub($sub(z, $mul(s, B)), o2);
        [$add(e0, o0), $add(e1, o1), $add(e2, o2), $add(e3, o3), $sub(e3, o3), $sub(e2, o2), $sub(e1, o1), $sub(e0, o0)]
    }};
}

/// The block's samples, 10 bits each, to eight rows from `to`, `stride` octets apart.
/// # Safety
/// `to` has room for them.
unsafe fn block_plain(coefs: &[f32; 64], to: *mut u8, stride: usize) {
    type V = [f32; 8];
    fn add(a: V, b: V) -> V {
        std::array::from_fn(|i| a[i] + b[i])
    }
    fn sub(a: V, b: V) -> V {
        std::array::from_fn(|i| a[i] - b[i])
    }
    fn mul(a: V, k: f32) -> V {
        a.map(|x| x * k)
    }
    let x: [V; 8] = std::array::from_fn(|i| std::array::from_fn(|j| coefs[i * 8 + j]));
    let y = pass!(x, add, sub, mul);
    let x: [V; 8] = std::array::from_fn(|i| std::array::from_fn(|j| y[j][i]));
    let y = pass!(x, add, sub, mul);
    for (i, row) in y.iter().enumerate() {
        for (j, &s) in row.iter().enumerate() {
            let s = (s + 512.0).clamp(LOWEST as f32, HIGHEST as f32).round_ties_even() as u16;
            // SAFETY: the caller's word
            unsafe { to.add(i * stride + 2 * j).cast::<u16>().write_unaligned(s) };
        }
    }
}

/// `block_plain` with AVX2, the same sums in the same order: the same samples.
/// # Safety
/// The processor has AVX2, and `to` has room for eight rows.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn block_avx(coefs: &[f32; 64], to: *mut u8, stride: usize) {
    use std::arch::x86_64::*;
    #[target_feature(enable = "avx2")]
    fn add(a: __m256, b: __m256) -> __m256 {
        _mm256_add_ps(a, b)
    }
    #[target_feature(enable = "avx2")]
    fn sub(a: __m256, b: __m256) -> __m256 {
        _mm256_sub_ps(a, b)
    }
    #[target_feature(enable = "avx2")]
    fn mul(a: __m256, k: f32) -> __m256 {
        _mm256_mul_ps(a, _mm256_set1_ps(k))
    }
    // SAFETY: 64 floats are read, and the caller vouches for what is written
    unsafe {
        let p = coefs.as_ptr();
        let l = |i: usize| _mm256_loadu_ps(p.add(8 * i));
        let x = [l(0), l(1), l(2), l(3), l(4), l(5), l(6), l(7)];
        let y = pass!(x, add, sub, mul);
        // turned over: pairs, fours, halves
        let (a0, a1) = (_mm256_unpacklo_ps(y[0], y[1]), _mm256_unpackhi_ps(y[0], y[1]));
        let (a2, a3) = (_mm256_unpacklo_ps(y[2], y[3]), _mm256_unpackhi_ps(y[2], y[3]));
        let (a4, a5) = (_mm256_unpacklo_ps(y[4], y[5]), _mm256_unpackhi_ps(y[4], y[5]));
        let (a6, a7) = (_mm256_unpacklo_ps(y[6], y[7]), _mm256_unpackhi_ps(y[6], y[7]));
        let (b0, b1) = (_mm256_shuffle_ps::<0x44>(a0, a2), _mm256_shuffle_ps::<0xee>(a0, a2));
        let (b2, b3) = (_mm256_shuffle_ps::<0x44>(a1, a3), _mm256_shuffle_ps::<0xee>(a1, a3));
        let (b4, b5) = (_mm256_shuffle_ps::<0x44>(a4, a6), _mm256_shuffle_ps::<0xee>(a4, a6));
        let (b6, b7) = (_mm256_shuffle_ps::<0x44>(a5, a7), _mm256_shuffle_ps::<0xee>(a5, a7));
        let x = [
            _mm256_permute2f128_ps::<0x20>(b0, b4),
            _mm256_permute2f128_ps::<0x20>(b1, b5),
            _mm256_permute2f128_ps::<0x20>(b2, b6),
            _mm256_permute2f128_ps::<0x20>(b3, b7),
            _mm256_permute2f128_ps::<0x31>(b0, b4),
            _mm256_permute2f128_ps::<0x31>(b1, b5),
            _mm256_permute2f128_ps::<0x31>(b2, b6),
            _mm256_permute2f128_ps::<0x31>(b3, b7),
        ];
        let y = pass!(x, add, sub, mul);
        let (mid, low, high) = (_mm256_set1_ps(512.0), _mm256_set1_ps(LOWEST as f32), _mm256_set1_ps(HIGHEST as f32));
        for (i, row) in y.into_iter().enumerate() {
            let s = _mm256_cvtps_epi32(_mm256_min_ps(_mm256_max_ps(_mm256_add_ps(row, mid), low), high));
            let s = _mm_packus_epi32(_mm256_castsi256_si128(s), _mm256_extracti128_si256::<1>(s));
            _mm_storeu_si128(to.add(i * stride).cast(), s);
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Slices.

/// The coefficients of one component of a slice, `count` blocks one after another (a power of two), from data[at..end].
/// Each is multiplied by its place's `factor`. False: the data are damaged; what was read stands.
#[inline(always)]
fn coefficients(data: &[u8], at: usize, end: usize, blocks: &mut [[f32; 64]], factor: &[f32; 64], place: &[u8; 64]) -> bool {
    let count = blocks.len();
    let shift = count.trailing_zeros();
    let (mut bit, stop) = (at * 8, end * 8);
    let look = |bit: usize| -> u64 {
        let b = bit >> 3;
        let v = match data.get(b..b + 8) {
            Some(d) => u64::from_be_bytes(d.try_into().unwrap()),
            None => {
                let mut d = [0u8; 8];
                let rest = data.get(b..).unwrap_or_default();
                d[..rest.len()].copy_from_slice(rest);
                u64::from_be_bytes(d)
            }
        };
        v << (bit & 7)
    };
    // the first coefficients: each the difference to the one before (7.1.1.3)
    let Some((s, len)) = golomb(5).read(look(bit)) else { return false };
    bit += len as usize;
    let mut dc = signed(s);
    blocks[0][0] = dc as f32 * factor[0];
    let mut diff = 3i32;
    for b in &mut blocks[1..] {
        let Some((s, len)) = DC[diff.unsigned_abs().min(3) as usize].read(look(bit)) else { return false };
        bit += len as usize;
        diff = if diff < 0 { signed(s).wrapping_neg() } else { signed(s) };
        dc = dc.wrapping_add(diff);
        b[0] = dc as f32 * factor[0];
    }
    if bit > stop {
        return false;
    }
    // the rest: runs of zeros and levels (7.1.1.4), the blocks taking turns
    let (mut run, mut level) = (RUN_KINDS[4] as usize, LEVEL_KINDS[1] as usize);
    let (mut n, total) = (count - 1, count * 64);
    loop {
        let v = look(bit);
        let left = stop - bit;
        if left < 32 && (left == 0 || v >> (64 - left) == 0) {
            return true; // only the zeros that fill the last octets (up to three whole ones, 6.3.2)
        }
        let Some((r, l1, next)) = symbol(v, run, &RUNS, &RUN, &RUN_KINDS, RUN_FIRST) else { return false };
        run = next;
        let Some((l, l2, next)) = symbol(v << l1, level, &LEVELS, &LEVEL, &LEVEL_KINDS, LEVEL_FIRST) else { return false };
        level = next;
        let len = l1 + l2 + 1;
        bit += len as usize;
        n = n.saturating_add(r as usize + 1);
        if len > SEEN || n >= total || bit > stop {
            return false;
        }
        let k = n >> shift;
        // (the sign bit is the codeword's last)
        let negative = ((v >> (64 - len)) as u32 & 1) << 31;
        blocks[n & (count - 1)][place[k] as usize] = f32::from_bits(((l + 1) as f32 * factor[k]).to_bits() ^ negative);
    }
}

/// What a thread needs while it decodes.
struct Room {
    blocks: Box<[[f32; 64]; 32]>,
    /// A row of macroblocks: each component's samples, 16 lines of them in 10 bits.
    rows: [Vec<u16>; 3],
}

impl Default for Room {
    fn default() -> Room {
        Room { blocks: Box::new([[0.0; 64]; 32]), rows: Default::default() }
    }
}

/// Where the lines of the picture go.
#[derive(Clone, Copy)]
struct Plane {
    at: *mut u8,
    /// Octets from one line to the next.
    stride: usize,
}
// SAFETY: every thread writes the lines of its own rows of macroblocks only.
unsafe impl Sync for Plane {}

/// A picture on its way to its planes.
struct Work<'a> {
    data: &'a [u8],
    pic: &'a Picture,
    info: Info,
    luma: [f32; 64],
    chroma: [f32; 64],
    place: &'static [u8; 64],
    planes: [Plane; 3],
    /// 4:2:0 in 10 bits, else 4:2:2 in 8.
    deep: bool,
    next: AtomicUsize,
    damaged: AtomicU32,
}

impl Work<'_> {
    /// Slice `i`, `mbs` macroblocks: its samples to `to` (octets `strides` apart from line to line). False: damaged.
    /// # Safety
    /// `to` has room for the slice, and `AVX` only where the processor has it.
    #[inline(always)]
    unsafe fn slice<const AVX: bool>(&self, i: usize, mbs: usize, blocks: &mut [[f32; 64]; 32], to: [*mut u8; 3], strides: [usize; 3]) -> bool {
        let (start, end) = (self.pic.starts[i] as usize, self.pic.starts[i + 1] as usize);
        let s = &self.data[start..end];
        let head = s.first().map_or(0, |h| (h >> 3) as usize);
        let whole = head >= if self.info.alpha != 0 { 8 } else { 6 } && s.len() >= head;
        let (mut at, mut sizes, mut q) = (end, [0; 3], 0.0);
        if whole {
            let index = s[1] as u32;
            q = qscale(index) as f32;
            at = start + head;
            sizes = [be16(s, 2), be16(s, 4), 0];
            sizes[2] = if self.info.alpha != 0 { be16(s, 6) } else { (end - at).saturating_sub(sizes[0] + sizes[1]) };
        }
        let mut good = whole;
        for c in 0..3 {
            let count = mbs * if c == 0 || self.info.c444 { 4 } else { 2 };
            let blocks = &mut blocks[..count];
            blocks.as_flattened_mut().fill(0.0);
            let stop = at + sizes[c];
            let base = if c == 0 { &self.luma } else { &self.chroma };
            let factor: [f32; 64] = std::array::from_fn(|k| base[k] * q);
            // (a component that isn't there, or lies outside the slice, is left grey)
            good &= sizes[c] > 0 && stop <= end && coefficients(self.data, at, stop, blocks, &factor, self.place);
            at = stop.min(end);
            for (n, b) in blocks.iter().enumerate() {
                let (x, y) = match (c, self.info.c444) {
                    (0, _) => (n / 4 * 2 + n % 2, n / 2 % 2),
                    (_, true) => (n / 2, n % 2), // (figure 8: down first)
                    _ => (n / 2, n % 2),
                };
                // SAFETY: the caller's word
                unsafe {
                    let to = to[c].add(x * 16 + y * 8 * strides[c]);
                    #[cfg(target_arch = "x86_64")]
                    if AVX {
                        block_avx(b, to, strides[c]);
                        continue;
                    }
                    block_plain(b, to, strides[c]);
                }
            }
        }
        good
    }

    /// Row `row` of the macroblocks, decoded and put into the planes.
    /// # Safety
    /// The planes have room for the picture, and `AVX` only where the processor has it.
    #[inline(always)]
    unsafe fn row<const AVX: bool>(&self, row: usize, room: &mut Room) {
        let p = self.pic;
        let (w, lines) = (self.info.width, (p.lines - row * 16).min(16));
        let across = if self.info.c444 { 16 } else { 8 };
        let widths = [p.mbw * 16, p.mbw * across, p.mbw * across];
        // luma that needs nothing done to it goes straight to its plane
        let direct = self.deep && lines == 16 && w == widths[0];
        for c in direct as usize..3 {
            room.rows[c].resize(widths[c] * 16, 0);
        }
        let mut to = [0, 1, 2].map(|c: usize| room.rows[c].as_mut_ptr().cast::<u8>());
        let mut strides = widths.map(|w| w * 2);
        let line = |c: usize, y: usize| {
            // SAFETY: the plane has the line
            unsafe { self.planes[c].at.add(y * self.planes[c].stride) }
        };
        if direct {
            (to[0], strides[0]) = (line(0, row * 16), self.planes[0].stride);
        }
        let first = row * p.sizes.len();
        let mut x = 0;
        for (j, &mbs) in p.sizes.iter().enumerate() {
            // SAFETY: the slice lies within the row's samples, which `to` has room for
            let good = unsafe {
                let to = [to[0].add(x * 32), to[1].add(x * across * 2), to[2].add(x * across * 2)];
                self.slice::<AVX>(first + j, mbs as usize, &mut room.blocks, to, strides)
            };
            if !good {
                self.damaged.fetch_add(1, Ordering::Relaxed);
            }
            x += mbs as usize;
        }
        let cw = w.div_ceil(2);
        let from = |c: usize, y: usize| &room.rows[c][y * widths[c]..][..if c == 0 { w } else { w.min(widths[c]) }];
        // SAFETY (all below): the lines are the plane's own, of this row of macroblocks only, and as long as said
        if self.deep {
            if !direct {
                for y in 0..lines {
                    unsafe { std::ptr::copy_nonoverlapping(from(0, y).as_ptr().cast::<u8>(), line(0, row * 16 + y), w * 2) };
                }
            }
            for c in 1..3 {
                for y in 0..lines.div_ceil(2) {
                    let (a, b) = (from(c, 2 * y), from(c, (2 * y + 1).min(lines - 1)));
                    let out = unsafe { std::slice::from_raw_parts_mut(line(c, row * 8 + y).cast::<[u8; 2]>(), cw) };
                    if self.info.c444 {
                        across_444(out, a, b);
                    } else {
                        for ((o, &a), &b) in out.iter_mut().zip(a).zip(b) {
                            *o = ((a + b + 1) >> 1).to_le_bytes();
                        }
                    }
                }
            }
            return;
        }
        for c in 0..3 {
            let n = if c == 0 { w } else { cw };
            for y in 0..lines {
                let a = from(c, y);
                let out = unsafe { std::slice::from_raw_parts_mut(line(c, row * 16 + y), n) };
                // four steps between two levels of 8 bits, spread over two lines (of this field) of two pixels
                let d = [[0u16, 2], [3, 1]][y % 2];
                let narrow = |v: u16, x: usize| ((v + d[x % 2]) >> 2) as u8;
                if c > 0 && self.info.c444 {
                    for (x, o) in out.iter_mut().enumerate() {
                        let (l, r) = ((2 * x).saturating_sub(1), (2 * x + 1).min(a.len() - 1));
                        *o = narrow((a[l] + 2 * a[2 * x] + a[r] + 2) >> 2, x);
                    }
                } else {
                    for (x, (o, &v)) in out.iter_mut().zip(a).enumerate() {
                        *o = narrow(v, x);
                    }
                }
            }
        }
    }

    /// Rows until none is left.
    /// # Safety
    /// As `row`.
    #[inline(always)]
    unsafe fn rows<const AVX: bool>(&self, room: &mut Room) {
        loop {
            let row = self.next.fetch_add(1, Ordering::Relaxed);
            if row >= self.pic.mbh {
                return;
            }
            // SAFETY: the caller's word
            unsafe { self.row::<AVX>(row, room) };
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2,bmi1,bmi2,lzcnt")]
    unsafe fn rows_avx(&self, room: &mut Room) {
        // SAFETY: the caller's word
        unsafe { self.rows::<true>(room) }
    }

    /// # Safety
    /// The planes have room for the picture, and `avx` only where the processor has it.
    unsafe fn run(&self, room: &mut Room, avx: bool) {
        // SAFETY: the caller's word
        unsafe {
            #[cfg(target_arch = "x86_64")]
            if avx {
                return self.rows_avx(room);
            }
            let _ = avx;
            self.rows::<false>(room)
        }
    }
}

/// One line of 4:2:0 from two of 4:4:4: 1 2 1 around each even column, and the two lines' mean.
#[inline(always)]
fn across_444(out: &mut [[u8; 2]], a: &[u16], b: &[u16]) {
    let last = a.len() - 1;
    for (x, o) in out.iter_mut().enumerate() {
        let (l, m, r) = ((2 * x).saturating_sub(1), 2 * x, (2 * x + 1).min(last));
        *o = ((a[l] + b[l] + 2 * (a[m] + b[m]) + a[r] + b[r] + 4) >> 3).to_le_bytes();
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The decoder.

/// Keeps its buffers from picture to picture.
pub struct Decoder {
    rooms: Vec<Room>,
    weights: [f32; 64],
    avx: bool,
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

/// The octets of a picture as `Decoder::decode` leaves it: planar 4:2:0, two octets a sample.
pub fn size(width: usize, height: usize) -> usize {
    2 * (width * height + 2 * width.div_ceil(2) * height.div_ceil(2))
}

impl Decoder {
    pub fn new() -> Decoder {
        #[cfg(target_arch = "x86_64")]
        let avx = std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("bmi1") && std::arch::is_x86_feature_detected!("bmi2") && std::arch::is_x86_feature_detected!("lzcnt");
        #[cfg(not(target_arch = "x86_64"))]
        let avx = false;
        Decoder { rooms: Vec::new(), weights: weights(), avx }
    }

    /// A progressive picture as planar 4:2:0 in 10 bits (each sample in two octets, the low one first), on up to
    /// `threads` threads. Returns how many of its slices were damaged: what could not be read of them is left out (grey
    /// where nothing could).
    pub fn decode(&mut self, data: &[u8], out: &mut Vec<u8>, threads: usize) -> Result<u32, String> {
        let head = head(data)?;
        let (w, h) = (head.info.width, head.info.height);
        if head.info.interlace != 0 {
            return Err("this ProRes picture is two fields".into());
        }
        let pic = picture(data, head.pictures, &head.info, h)?;
        let n = size(w, h);
        if out.len() != n {
            out.clear();
            out.try_reserve_exact(n).map_err(|_| "not enough memory for the picture")?;
            out.resize(n, 0);
        }
        let (y, c) = out.split_at_mut(2 * w * h);
        let (cb, cr) = c.split_at_mut(c.len() / 2);
        let half = 2 * w.div_ceil(2);
        let planes = [Plane { at: y.as_mut_ptr(), stride: 2 * w }, Plane { at: cb.as_mut_ptr(), stride: half }, Plane { at: cr.as_mut_ptr(), stride: half }];
        // SAFETY: the planes were made for this size
        Ok(unsafe { self.play(data, &head, &pic, planes, true, threads) })
    }

    /// An interlaced picture's two fields into the lines of 4:2:2 planes in 8 bits, each its samples and its octets from
    /// line to line. Returns as `decode` does.
    pub fn decode_fields(&mut self, data: &[u8], planes: [(&mut [u8], usize); 3], threads: usize) -> Result<u32, String> {
        let head = head(data)?;
        let (w, h) = (head.info.width, head.info.height);
        if head.info.interlace == 0 {
            return Err("this ProRes picture is not two fields".into());
        }
        let fits = planes.iter().enumerate().all(|(c, (p, stride))| {
            let n = if c == 0 { w } else { w.div_ceil(2) };
            *stride >= n && p.len() >= stride * (h - 1) + n
        });
        if !fits {
            return Err("the planes are too small for the picture".into());
        }
        let planes = planes.map(|(p, stride)| (p.as_mut_ptr(), stride));
        let mut at = head.pictures;
        let mut damaged = 0;
        for k in 0..2 {
            // the first picture is the top field, or the bottom one (table 2)
            let bottom = (k == 1) == (head.info.interlace == 1);
            let lines = if bottom { h / 2 } else { h.div_ceil(2) };
            if lines == 0 {
                break;
            }
            let pic = picture(data, at, &head.info, lines)?;
            at = pic.end;
            // SAFETY: line 1 is there when the bottom field has lines
            let planes = planes.map(|(p, stride)| Plane { at: unsafe { p.add(if bottom { stride } else { 0 }) }, stride: 2 * stride });
            // SAFETY: looked at above
            damaged += unsafe { self.play(data, &head, &pic, planes, false, threads) };
        }
        Ok(damaged)
    }

    /// # Safety
    /// The planes have room for the picture's lines.
    unsafe fn play(&mut self, data: &[u8], head: &Head, pic: &Picture, planes: [Plane; 3], deep: bool, threads: usize) -> u32 {
        let place = &PLACE[(head.info.interlace != 0) as usize];
        let factors = |m: &[u8; 64]| -> [f32; 64] {
            std::array::from_fn(|k| {
                let i = place[k] as usize / 8 + place[k] as usize % 8 * 8;
                m[i] as f32 * self.weights[i]
            })
        };
        let work = Work { data, pic, info: head.info, luma: factors(&head.luma), chroma: factors(&head.chroma), place, planes, deep, next: AtomicUsize::new(0), damaged: AtomicU32::new(0) };
        let threads = if head.info.width * pic.lines < THREAD_PIXELS { 1 } else { threads.clamp(1, pic.mbh) };
        self.rooms.resize_with(threads.max(self.rooms.len()), Room::default);
        let avx = self.avx;
        let (first, rest) = self.rooms[..threads].split_first_mut().unwrap();
        std::thread::scope(|scope| {
            for room in rest {
                let work = &work;
                // SAFETY: the caller's word, and `avx` was detected
                scope.spawn(move || unsafe { work.run(room, avx) });
            }
            // SAFETY: as above
            unsafe { work.run(first, avx) };
        });
        work.damaged.into_inner()
    }
}

#[cfg(test)]
#[path = "prores_tests.rs"]
mod tests;
