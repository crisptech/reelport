//! Sample reconstruction (scalar reference versions): intra prediction (8.3), inverse transforms (8.5.12,
//! 8.5.13), fractional sample interpolation (8.4.2.2), weighted sample prediction (8.4.2.3) and the
//! deblocking filters (8.7.2). The SIMD versions in `simd` are checked against these.

#[inline]
pub fn clip(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

// ---- intra ---------------------------------------------------------------------------------------------------------
/// Neighbouring samples of an NxN block: `top[0]` is p[-1,-1] and `top[1 + x]` p[x,-1] for x in 0..2N;
/// `left[0]` is p[-1,-1] and `left[1 + y]` p[-1,y] for y in 0..N. Unavailable samples hold 128 (they are only
/// read by modes a conforming stream would not choose).
pub struct Edges {
    pub top: [i32; 17],
    pub left: [i32; 17],
    pub has_top: bool,
    pub has_left: bool,
    pub has_top_left: bool,
}

impl Edges {
    pub fn new() -> Edges {
        Edges { top: [128; 17], left: [128; 17], has_top: false, has_left: false, has_top_left: false }
    }
}

impl Default for Edges {
    fn default() -> Self {
        Edges::new()
    }
}

/// Intra_4x4 and Intra_8x8 prediction for an n x n block (n = 4 or 8; for 8 the edges must already be
/// filtered by `filter_8x8_edges`), written to `out` (stride `stride`).
pub fn pred_nxn(n: usize, mode: u8, e: &Edges, out: &mut [u8], stride: usize) {
    let t = |x: isize| e.top[(x + 1) as usize];
    let l = |y: isize| e.left[(y + 1) as usize];
    let ni = n as isize;
    let mut put = |x: usize, y: usize, v: i32| out[y * stride + x] = v as u8;
    match mode {
        0 => {
            for y in 0..n {
                for x in 0..n {
                    put(x, y, t(x as isize));
                }
            }
        }
        1 => {
            for y in 0..n {
                for x in 0..n {
                    put(x, y, l(y as isize));
                }
            }
        }
        2 => {
            let st: i32 = (0..ni).map(t).sum();
            let sl: i32 = (0..ni).map(l).sum();
            let sh = if n == 4 { 2 } else { 3 };
            let v = match (e.has_top, e.has_left) {
                (true, true) => (st + sl + n as i32) >> (sh + 1),
                (false, true) => (sl + (n as i32 >> 1)) >> sh,
                (true, false) => (st + (n as i32 >> 1)) >> sh,
                _ => 128,
            };
            for y in 0..n {
                for x in 0..n {
                    put(x, y, v);
                }
            }
        }
        3 => {
            for y in 0..ni {
                for x in 0..ni {
                    let v = if x == ni - 1 && y == ni - 1 {
                        (t(2 * ni - 2) + 3 * t(2 * ni - 1) + 2) >> 2
                    } else {
                        (t(x + y) + 2 * t(x + y + 1) + t(x + y + 2) + 2) >> 2
                    };
                    put(x as usize, y as usize, v);
                }
            }
        }
        4 => {
            for y in 0..ni {
                for x in 0..ni {
                    let v = if x > y {
                        (t(x - y - 2) + 2 * t(x - y - 1) + t(x - y) + 2) >> 2
                    } else if x < y {
                        (l(y - x - 2) + 2 * l(y - x - 1) + l(y - x) + 2) >> 2
                    } else {
                        (t(0) + 2 * t(-1) + l(0) + 2) >> 2
                    };
                    put(x as usize, y as usize, v);
                }
            }
        }
        5 => {
            for y in 0..ni {
                for x in 0..ni {
                    let z = 2 * x - y;
                    let v = if z >= 0 && z % 2 == 0 {
                        (t(x - (y >> 1) - 1) + t(x - (y >> 1)) + 1) >> 1
                    } else if z >= 0 {
                        (t(x - (y >> 1) - 2) + 2 * t(x - (y >> 1) - 1) + t(x - (y >> 1)) + 2) >> 2
                    } else if z == -1 {
                        (l(0) + 2 * l(-1) + t(0) + 2) >> 2
                    } else {
                        (l(y - 2 * x - 1) + 2 * l(y - 2 * x - 2) + l(y - 2 * x - 3) + 2) >> 2
                    };
                    put(x as usize, y as usize, v);
                }
            }
        }
        6 => {
            for y in 0..ni {
                for x in 0..ni {
                    let z = 2 * y - x;
                    let v = if z >= 0 && z % 2 == 0 {
                        (l(y - (x >> 1) - 1) + l(y - (x >> 1)) + 1) >> 1
                    } else if z >= 0 {
                        (l(y - (x >> 1) - 2) + 2 * l(y - (x >> 1) - 1) + l(y - (x >> 1)) + 2) >> 2
                    } else if z == -1 {
                        (l(0) + 2 * l(-1) + t(0) + 2) >> 2
                    } else {
                        (t(x - 2 * y - 1) + 2 * t(x - 2 * y - 2) + t(x - 2 * y - 3) + 2) >> 2
                    };
                    put(x as usize, y as usize, v);
                }
            }
        }
        7 => {
            for y in 0..ni {
                for x in 0..ni {
                    let v = if y % 2 == 0 {
                        (t(x + (y >> 1)) + t(x + (y >> 1) + 1) + 1) >> 1
                    } else {
                        (t(x + (y >> 1)) + 2 * t(x + (y >> 1) + 1) + t(x + (y >> 1) + 2) + 2) >> 2
                    };
                    put(x as usize, y as usize, v);
                }
            }
        }
        _ => {
            let lim = 2 * ni - 3;
            for y in 0..ni {
                for x in 0..ni {
                    let z = x + 2 * y;
                    let v = if z < lim && z % 2 == 0 {
                        (l(y + (x >> 1)) + l(y + (x >> 1) + 1) + 1) >> 1
                    } else if z < lim {
                        (l(y + (x >> 1)) + 2 * l(y + (x >> 1) + 1) + l(y + (x >> 1) + 2) + 2) >> 2
                    } else if z == lim {
                        (l(ni - 2) + 3 * l(ni - 1) + 2) >> 2
                    } else {
                        l(ni - 1)
                    };
                    put(x as usize, y as usize, v);
                }
            }
        }
    }
}

/// 8.3.2.2.1: reference sample filtering for Intra_8x8 (in place). Expects top[1..=16] already completed
/// with the top-right substitution when p[8..15,-1] are not available.
pub fn filter_8x8_edges(e: &mut Edges) {
    let p = e.top;
    let q = e.left;
    if e.has_top {
        e.top[1] = if e.has_top_left { (p[0] + 2 * p[1] + p[2] + 2) >> 2 } else { (3 * p[1] + p[2] + 2) >> 2 };
        for x in 2..16 {
            e.top[x] = (p[x - 1] + 2 * p[x] + p[x + 1] + 2) >> 2;
        }
        e.top[16] = (p[15] + 3 * p[16] + 2) >> 2;
    }
    if e.has_top_left {
        let v = match (e.has_top, e.has_left) {
            (true, true) => (p[1] + 2 * p[0] + q[1] + 2) >> 2,
            (true, false) => (3 * p[0] + p[1] + 2) >> 2,
            (false, true) => (3 * p[0] + q[1] + 2) >> 2,
            _ => p[0],
        };
        e.top[0] = v;
        e.left[0] = v;
    }
    if e.has_left {
        e.left[1] = if e.has_top_left { (p[0] + 2 * q[1] + q[2] + 2) >> 2 } else { (3 * q[1] + q[2] + 2) >> 2 };
        for y in 2..8 {
            e.left[y] = (q[y - 1] + 2 * q[y] + q[y + 1] + 2) >> 2;
        }
        e.left[8] = (q[7] + 3 * q[8] + 2) >> 2;
    }
}

/// Intra_16x16 (8.3.3) and chroma (8.3.4, 4:2:0) prediction: `n` is 16 or 8. `mode` uses the Intra_16x16
/// numbering (0 vertical, 1 horizontal, 2 DC, 3 plane); chroma callers map their numbering first. For
/// chroma DC use `pred_chroma_dc`.
pub fn pred_large(n: usize, mode: u8, e: &Edges, out: &mut [u8], stride: usize) {
    let t = |x: usize| e.top[x + 1];
    let l = |y: usize| e.left[y + 1];
    match mode {
        0 => {
            for y in 0..n {
                for x in 0..n {
                    out[y * stride + x] = t(x) as u8;
                }
            }
        }
        1 => {
            for y in 0..n {
                let v = l(y) as u8;
                out[y * stride..y * stride + n].fill(v);
            }
        }
        2 => {
            let st: i32 = (0..n).map(t).sum();
            let sl: i32 = (0..n).map(l).sum();
            let sh = if n == 16 { 4 } else { 3 };
            let v = match (e.has_top, e.has_left) {
                (true, true) => (st + sl + n as i32) >> (sh + 1),
                (false, true) => (sl + (n as i32 >> 1)) >> sh,
                (true, false) => (st + (n as i32 >> 1)) >> sh,
                _ => 128,
            };
            for y in 0..n {
                out[y * stride..y * stride + n].fill(v as u8);
            }
        }
        _ => {
            let half = n / 2;
            let tt = |x: isize| e.top[(x + 1) as usize];
            let ll = |y: isize| e.left[(y + 1) as usize];
            let mut hh = 0;
            let mut vv = 0;
            for k in 0..half as isize {
                hh += (k + 1) as i32 * (tt(half as isize + k) - tt(half as isize - 2 - k));
                vv += (k + 1) as i32 * (ll(half as isize + k) - ll(half as isize - 2 - k));
            }
            let a = 16 * (l(n - 1) + t(n - 1));
            let (b, c) = if n == 16 { ((5 * hh + 32) >> 6, (5 * vv + 32) >> 6) } else { ((34 * hh + 32) >> 6, (34 * vv + 32) >> 6) };
            let mid = half as i32 - 1;
            for y in 0..n {
                for x in 0..n {
                    out[y * stride + x] = clip((a + b * (x as i32 - mid) + c * (y as i32 - mid) + 16) >> 5);
                }
            }
        }
    }
}

/// Chroma DC prediction (8.3.4.1-3) for the 8x8 block of one 4:2:0 chroma component: each 4x4 block has its
/// own rule for which neighbours it averages.
pub fn pred_chroma_dc(e: &Edges, out: &mut [u8], stride: usize) {
    for blk in 0..4 {
        let (xo, yo) = ((blk & 1) * 4, (blk >> 1) * 4);
        let st: i32 = (0..4).map(|x| e.top[xo + x + 1]).sum();
        let sl: i32 = (0..4).map(|y| e.left[yo + y + 1]).sum();
        let v = if (xo == 0 && yo == 0) || (xo > 0 && yo > 0) {
            match (e.has_top, e.has_left) {
                (true, true) => (st + sl + 4) >> 3,
                (false, true) => (sl + 2) >> 2,
                (true, false) => (st + 2) >> 2,
                _ => 128,
            }
        } else if xo > 0 {
            if e.has_top {
                (st + 2) >> 2
            } else if e.has_left {
                (sl + 2) >> 2
            } else {
                128
            }
        } else if e.has_left {
            (sl + 2) >> 2
        } else if e.has_top {
            (st + 2) >> 2
        } else {
            128
        };
        for y in 0..4 {
            let row = (yo + y) * stride + xo;
            out[row..row + 4].fill(v as u8);
        }
    }
}

// ---- inverse transforms ----------------------------------------------------------------------------------------------
/// 8.5.12.2: 4x4 inverse transform of scaled coefficients `d` (raster), added to the samples at `out`
/// (stride `stride`) with clipping. `d` is zeroed.
pub fn idct4_add(d: &mut [i16; 16], out: &mut [u8], stride: usize) {
    let mut f = [0i32; 16];
    for i in 0..4 {
        let r = [d[i * 4] as i32, d[i * 4 + 1] as i32, d[i * 4 + 2] as i32, d[i * 4 + 3] as i32];
        let e = r[0] + r[2];
        let ff = r[0] - r[2];
        let g = (r[1] >> 1) - r[3];
        let h = r[1] + (r[3] >> 1);
        f[i * 4] = e + h;
        f[i * 4 + 1] = ff + g;
        f[i * 4 + 2] = ff - g;
        f[i * 4 + 3] = e - h;
    }
    for j in 0..4 {
        let e = f[j] + f[8 + j];
        let ff = f[j] - f[8 + j];
        let g = (f[4 + j] >> 1) - f[12 + j];
        let h = f[4 + j] + (f[12 + j] >> 1);
        let col = [e + h, ff + g, ff - g, e - h];
        for (i, v) in col.iter().enumerate() {
            let p = &mut out[i * stride + j];
            *p = clip(*p as i32 + ((v + 32) >> 6));
        }
    }
    *d = [0; 16];
}

/// A block whose only coefficient is the DC: every sample gets (dc + 32) >> 6.
pub fn dc_add(dc: i32, n: usize, out: &mut [u8], stride: usize) {
    let v = (dc + 32) >> 6;
    for y in 0..n {
        for p in &mut out[y * stride..y * stride + n] {
            *p = clip(*p as i32 + v);
        }
    }
}

/// 8.5.13.2: 8x8 inverse transform, as idct4_add.
pub fn idct8_add(d: &mut [i16; 64], out: &mut [u8], stride: usize) {
    fn one(s: [i32; 8]) -> [i32; 8] {
        let e0 = s[0] + s[4];
        let e1 = -s[3] + s[5] - s[7] - (s[7] >> 1);
        let e2 = s[0] - s[4];
        let e3 = s[1] + s[7] - s[3] - (s[3] >> 1);
        let e4 = (s[2] >> 1) - s[6];
        let e5 = -s[1] + s[7] + s[5] + (s[5] >> 1);
        let e6 = s[2] + (s[6] >> 1);
        let e7 = s[3] + s[5] + s[1] + (s[1] >> 1);
        let f0 = e0 + e6;
        let f1 = e1 + (e7 >> 2);
        let f2 = e2 + e4;
        let f3 = e3 + (e5 >> 2);
        let f4 = e2 - e4;
        let f5 = (e3 >> 2) - e5;
        let f6 = e0 - e6;
        let f7 = e7 - (e1 >> 2);
        [f0 + f7, f2 + f5, f4 + f3, f6 + f1, f6 - f1, f4 - f3, f2 - f5, f0 - f7]
    }
    let mut g = [0i32; 64];
    for i in 0..8 {
        let mut s = [0i32; 8];
        for (k, v) in s.iter_mut().enumerate() {
            *v = d[i * 8 + k] as i32;
        }
        g[i * 8..i * 8 + 8].copy_from_slice(&one(s));
    }
    for j in 0..8 {
        let s = [g[j], g[8 + j], g[16 + j], g[24 + j], g[32 + j], g[40 + j], g[48 + j], g[56 + j]];
        let c = one(s);
        for (i, v) in c.iter().enumerate() {
            let p = &mut out[i * stride + j];
            *p = clip(*p as i32 + ((v + 32) >> 6));
        }
    }
    *d = [0; 64];
}

// ---- motion compensation ----------------------------------------------------------------------------------------------
#[inline]
fn tap(a: i32, b: i32, c: i32, d: i32, e: i32, f: i32) -> i32 {
    a - 5 * b + 20 * c + 20 * d - 5 * e + f
}

/// 8.4.2.2.1: luma sample interpolation for a w x h block. `src[2 * ss + 2]` is the integer sample at the
/// block's top-left full-sample position (so `src` starts two rows and two columns before it); rows
/// 0..h+5 and columns 0..w+5 must be readable when a fraction is not zero. `fx`, `fy` are the
/// quarter-sample fractions.
#[allow(clippy::too_many_arguments)]
pub fn luma_mc(src: &[u8], ss: usize, fx: u32, fy: u32, w: usize, h: usize, dst: &mut [u8], ds: usize) {
    let at = |x: usize, y: usize| src[(y + 2) * ss + x + 2] as i32;
    // unrounded half samples: b1 between (x, y) and (x + 1, y); h1 between (x, y) and (x, y + 1).
    // b1 is also needed on rows -2..h+3 for the centre sample j: `yy` is y + 2.
    let b1 = |x: usize, yy: usize| {
        let r = yy * ss + x;
        tap(src[r] as i32, src[r + 1] as i32, src[r + 2] as i32, src[r + 3] as i32, src[r + 4] as i32, src[r + 5] as i32)
    };
    let h1 = |x: usize, y: usize| {
        let c = x + 2;
        tap(
            src[y * ss + c] as i32,
            src[(y + 1) * ss + c] as i32,
            src[(y + 2) * ss + c] as i32,
            src[(y + 3) * ss + c] as i32,
            src[(y + 4) * ss + c] as i32,
            src[(y + 5) * ss + c] as i32,
        )
    };
    let b = |x: usize, y: usize| clip((b1(x, y + 2) + 16) >> 5) as i32;
    let hh = |x: usize, y: usize| clip((h1(x, y) + 16) >> 5) as i32;
    let j = |x: usize, y: usize| {
        let v = tap(b1(x, y), b1(x, y + 1), b1(x, y + 2), b1(x, y + 3), b1(x, y + 4), b1(x, y + 5));
        clip((v + 512) >> 10) as i32
    };
    let avg = |a: i32, c: i32| (a + c + 1) >> 1;
    for y in 0..h {
        for x in 0..w {
            let v = match (fx, fy) {
                (0, 0) => at(x, y),
                (1, 0) => avg(at(x, y), b(x, y)),
                (2, 0) => b(x, y),
                (3, 0) => avg(at(x + 1, y), b(x, y)),
                (0, 1) => avg(at(x, y), hh(x, y)),
                (0, 2) => hh(x, y),
                (0, 3) => avg(at(x, y + 1), hh(x, y)),
                (1, 1) => avg(b(x, y), hh(x, y)),
                (3, 1) => avg(b(x, y), hh(x + 1, y)),
                (1, 3) => avg(hh(x, y), b(x, y + 1)),
                (3, 3) => avg(hh(x + 1, y), b(x, y + 1)),
                (2, 1) => avg(b(x, y), j(x, y)),
                (2, 3) => avg(j(x, y), b(x, y + 1)),
                (1, 2) => avg(hh(x, y), j(x, y)),
                (3, 2) => avg(j(x, y), hh(x + 1, y)),
                _ => j(x, y),
            };
            dst[y * ds + x] = v as u8;
        }
    }
}

/// 8.4.2.2.2: chroma sample interpolation (eighth-sample fractions); rows and columns 0..h+1 / 0..w+1 from
/// `src[0]` must be readable when a fraction is not zero.
#[allow(clippy::too_many_arguments)]
pub fn chroma_mc(src: &[u8], ss: usize, fx: u32, fy: u32, w: usize, h: usize, dst: &mut [u8], ds: usize) {
    let (fx, fy) = (fx as i32, fy as i32);
    if fx == 0 && fy == 0 {
        for y in 0..h {
            dst[y * ds..y * ds + w].copy_from_slice(&src[y * ss..y * ss + w]);
        }
        return;
    }
    let (wa, wb, wc, wd) = ((8 - fx) * (8 - fy), fx * (8 - fy), (8 - fx) * fy, fx * fy);
    // a zero fraction must not read the extra column or row (it may lie outside the buffer)
    let (dx, dy) = ((fx != 0) as usize, if fy != 0 { ss } else { 0 });
    for y in 0..h {
        let r0 = y * ss;
        let r1 = r0 + dy;
        for x in 0..w {
            let v = wa * src[r0 + x] as i32 + wb * src[r0 + x + dx] as i32 + wc * src[r1 + x] as i32 + wd * src[r1 + x + dx] as i32;
            dst[y * ds + x] = ((v + 32) >> 6) as u8;
        }
    }
}

// ---- weighted prediction ----------------------------------------------------------------------------------------------
/// Default bi-prediction average (8-273): `dst` (holding the first prediction) becomes the mean with `b`.
pub fn avg(dst: &mut [u8], ds: usize, b: &[u8], bs: usize, w: usize, h: usize) {
    for y in 0..h {
        for (d, s) in dst[y * ds..y * ds + w].iter_mut().zip(&b[y * bs..y * bs + w]) {
            *d = ((*d as u32 + *s as u32 + 1) >> 1) as u8;
        }
    }
}

/// Explicit weighting of one prediction in place (8-270, 8-271).
pub fn weight1(dst: &mut [u8], ds: usize, w: usize, h: usize, wt: i32, o: i32, log_wd: u32) {
    for y in 0..h {
        for d in &mut dst[y * ds..y * ds + w] {
            let p = *d as i32;
            let v = if log_wd >= 1 { ((p * wt + (1 << (log_wd - 1))) >> log_wd) + o } else { p * wt + o };
            *d = clip(v);
        }
    }
}

/// Weighted bi-prediction (8-272): `dst` holds the first prediction, `b` the second.
#[allow(clippy::too_many_arguments)]
pub fn weight2(dst: &mut [u8], ds: usize, b: &[u8], bs: usize, w: usize, h: usize, w0: i32, w1: i32, o: i32, log_wd: u32) {
    for y in 0..h {
        for (d, s) in dst[y * ds..y * ds + w].iter_mut().zip(&b[y * bs..y * bs + w]) {
            let v = ((*d as i32 * w0 + *s as i32 * w1 + (1 << log_wd)) >> (log_wd + 1)) + o;
            *d = clip(v);
        }
    }
}

// ---- deblocking (8.7.2.3, 8.7.2.4) -----------------------------------------------------------------------------------
/// Filters one line of luma samples across an edge: `s[i]` is q0, `s[i - step]` p0. `bs` 1..=4.
#[inline]
pub fn deblock_luma_line(s: &mut [u8], i: usize, step: usize, bs: u8, alpha: i32, beta: i32, tc0: i32) {
    let p0 = s[i - step] as i32;
    let q0 = s[i] as i32;
    if (p0 - q0).abs() >= alpha {
        return;
    }
    let p1 = s[i - 2 * step] as i32;
    let q1 = s[i + step] as i32;
    if (p1 - p0).abs() >= beta || (q1 - q0).abs() >= beta {
        return;
    }
    let p2 = s[i - 3 * step] as i32;
    let q2 = s[i + 2 * step] as i32;
    let ap = (p2 - p0).abs();
    let aq = (q2 - q0).abs();
    if bs < 4 {
        let tc = tc0 + (ap < beta) as i32 + (aq < beta) as i32;
        let delta = ((((q0 - p0) << 2) + (p1 - q1) + 4) >> 3).clamp(-tc, tc);
        s[i - step] = (p0 + delta).clamp(0, 255) as u8;
        s[i] = (q0 - delta).clamp(0, 255) as u8;
        if ap < beta {
            s[i - 2 * step] = (p1 + ((p2 + ((p0 + q0 + 1) >> 1) - (p1 << 1)) >> 1).clamp(-tc0, tc0)) as u8;
        }
        if aq < beta {
            s[i + step] = (q1 + ((q2 + ((p0 + q0 + 1) >> 1) - (q1 << 1)) >> 1).clamp(-tc0, tc0)) as u8;
        }
    } else {
        let p3 = s[i - 4 * step] as i32;
        let q3 = s[i + 3 * step] as i32;
        let strong = (p0 - q0).abs() < ((alpha >> 2) + 2);
        if ap < beta && strong {
            s[i - step] = ((p2 + 2 * p1 + 2 * p0 + 2 * q0 + q1 + 4) >> 3) as u8;
            s[i - 2 * step] = ((p2 + p1 + p0 + q0 + 2) >> 2) as u8;
            s[i - 3 * step] = ((2 * p3 + 3 * p2 + p1 + p0 + q0 + 4) >> 3) as u8;
        } else {
            s[i - step] = ((2 * p1 + p0 + q1 + 2) >> 2) as u8;
        }
        if aq < beta && strong {
            s[i] = ((p1 + 2 * p0 + 2 * q0 + 2 * q1 + q2 + 4) >> 3) as u8;
            s[i + step] = ((p0 + q0 + q1 + q2 + 2) >> 2) as u8;
            s[i + 2 * step] = ((2 * q3 + 3 * q2 + q1 + q0 + p0 + 4) >> 3) as u8;
        } else {
            s[i] = ((2 * q1 + q0 + p1 + 2) >> 2) as u8;
        }
    }
}

#[inline]
pub fn deblock_chroma_line(s: &mut [u8], i: usize, step: usize, bs: u8, alpha: i32, beta: i32, tc0: i32) {
    let p0 = s[i - step] as i32;
    let q0 = s[i] as i32;
    let p1 = s[i - 2 * step] as i32;
    let q1 = s[i + step] as i32;
    if (p0 - q0).abs() >= alpha || (p1 - p0).abs() >= beta || (q1 - q0).abs() >= beta {
        return;
    }
    if bs < 4 {
        let tc = tc0 + 1;
        let delta = ((((q0 - p0) << 2) + (p1 - q1) + 4) >> 3).clamp(-tc, tc);
        s[i - step] = (p0 + delta).clamp(0, 255) as u8;
        s[i] = (q0 - delta).clamp(0, 255) as u8;
    } else {
        s[i - step] = ((2 * p1 + p0 + q1 + 2) >> 2) as u8;
        s[i] = ((2 * q1 + q0 + p1 + 2) >> 2) as u8;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idct4_of_a_dc_only_block() {
        // a DC of 64 * k gives k everywhere: (64k + 32) >> 6 after both passes (no scaling here)
        let mut d = [0i16; 16];
        d[0] = 64 * 5;
        let mut out = [100u8; 16];
        idct4_add(&mut d, &mut out, 4);
        assert!(out.iter().all(|&v| v == 105));
        assert_eq!(d, [0; 16]);
        let mut out2 = [100u8; 16];
        dc_add(64 * 5, 4, &mut out2, 4);
        assert_eq!(out, out2);
        // one AC coefficient (0,1) = 64: rows get [e+h, f+g, f-g, e-h] with d01 = 64 -> h = 64, g = 32
        let mut d = [0i16; 16];
        d[1] = 64;
        let mut out = [128u8; 16];
        idct4_add(&mut d, &mut out, 4);
        // after the row pass: row 0 = [64, 32, -32, -64]; the column pass copies row 0 down every column:
        // (v + 32) >> 6 -> 1, 1, 0, -1
        assert_eq!(&out[..4], &[129, 129, 128, 127]);
        assert_eq!(&out[12..16], &[129, 129, 128, 127]);
    }

    #[test]
    fn idct8_dc_and_symmetry() {
        let mut d = [0i16; 64];
        d[0] = 64 * 3;
        let mut out = [10u8; 64];
        idct8_add(&mut d, &mut out, 8);
        assert!(out.iter().all(|&v| v == 13));
        let mut out2 = [10u8; 64];
        dc_add(64 * 3, 8, &mut out2, 8);
        assert_eq!(out, out2);
    }

    #[test]
    fn luma_half_sample_of_a_ramp() {
        // a horizontal ramp of 5 per sample: the half sample between x and x+1 is their mean (the 6-tap
        // filter is exact on linear data)
        let w = 32;
        let src: Vec<u8> = (0..w * 16).map(|i| ((i % w) * 5) as u8).collect();
        // the block's top-left sample is (4, 4): the window starts at (2, 2)
        let win = &src[2 * w + 2..];
        let mut dst = [0u8; 16];
        luma_mc(win, w, 2, 0, 4, 4, &mut dst, 4);
        // x = 4 -> samples 20 and 25: half 22.5 -> 23
        assert_eq!(dst[0], 23);
        // quarter (1,0): (20 + 23 + 1) >> 1 = 22
        luma_mc(win, w, 1, 0, 4, 4, &mut dst, 4);
        assert_eq!(dst[0], 22);
        // vertical half of a horizontal ramp leaves it unchanged
        luma_mc(win, w, 0, 2, 4, 4, &mut dst, 4);
        assert_eq!(dst[0], 20);
        // centre j: still 23
        luma_mc(win, w, 2, 2, 4, 4, &mut dst, 4);
        assert_eq!(dst[0], 23);
        luma_mc(win, w, 0, 0, 4, 4, &mut dst, 4);
        assert_eq!(&dst[..4], &[20, 25, 30, 35]);
    }

    #[test]
    fn chroma_eighth_samples() {
        let src = [0u8, 64, 0, 0, 128, 192, 0, 0];
        let mut dst = [0u8; 1];
        // (8-4)(8-4)*0 + 4*4*64 + 4*4*128 + 4*4*192 = 16*384 = 6144; (6144 + 32) >> 6 = 96
        chroma_mc(&src, 4, 4, 4, 1, 1, &mut dst, 1);
        assert_eq!(dst[0], 96);
        // a zero fraction copies, and reads nothing beyond the block
        chroma_mc(&src[5..6], 4, 0, 0, 1, 1, &mut dst, 1);
        assert_eq!(dst[0], 192);
    }

    #[test]
    fn intra_dc_and_plane() {
        let mut e = Edges::new();
        e.has_top = true;
        e.has_left = true;
        for i in 1..17 {
            e.top[i] = 100;
            e.left[i] = 50;
        }
        let mut out = [0u8; 256];
        pred_large(16, 2, &e, &mut out, 16);
        assert!(out.iter().all(|&v| v == 75));
        // plane over edges that are flat including the corner: H = V = 0, a = 16 * (80 + 80) -> (2560 + 16) >> 5 = 80
        let mut flat = Edges::new();
        flat.has_top = true;
        flat.has_left = true;
        flat.has_top_left = true;
        flat.top = [80; 17];
        flat.left = [80; 17];
        pred_large(16, 3, &flat, &mut out, 16);
        assert!(out.iter().all(|&v| v == 80));
        // a horizontal ramp of 2 per sample on the top row (corner included): H = 2 * (1*2 + 2*4 + .. + 8*16) = 816,
        // b = (5 * 816 + 32) >> 6 = 64, so the prediction rises by 64 / 32 = 2 per sample
        for (i, v) in flat.top.iter_mut().enumerate() {
            *v = 60 + 2 * i as i32;
        }
        flat.left = [60; 17];
        pred_large(16, 3, &flat, &mut out, 16);
        assert_eq!(out[1] as i32 - out[0] as i32, 2);
        assert_eq!(out[15] as i32 - out[0] as i32, 30);
        // 4x4 diagonal down left on a constant top row stays constant
        let mut o4 = [0u8; 16];
        pred_nxn(4, 3, &e, &mut o4, 4);
        assert!(o4.iter().all(|&v| v == 100));
        pred_nxn(4, 8, &e, &mut o4, 4);
        assert!(o4.iter().all(|&v| v == 50));
    }

    #[test]
    fn weights() {
        let b = [50u8; 4];
        let mut d = [100u8; 4];
        avg(&mut d, 2, &b, 2, 2, 2);
        assert_eq!(d[0], 75);
        // weight 3/2 (logWD 1), offset -10: ((100 * 3 + 1) >> 1) - 10 = 140
        let mut d = [100u8; 4];
        weight1(&mut d, 2, 2, 2, 3, -10, 1);
        assert_eq!(d[0], 140);
        // implicit 32/32 with logWD 5: ((100*32 + 50*32 + 32) >> 6) = 75
        let mut d = [100u8; 4];
        weight2(&mut d, 2, &b, 2, 2, 2, 32, 32, 0, 5);
        assert_eq!(d[0], 75);
    }

    #[test]
    fn deblock_normal_filter_on_a_step() {
        // p3..p0 = 60, q0..q3 = 70: |p0 - q0| = 10 < alpha; bS 2, tc0 2 -> tC = 2 + 1 + 1 = 4
        // delta = clip(-4, 4, ((10 << 2) + 0 + 4) >> 3 = 5) = 4: p0 64, q0 66; p1: (60 + 65 - 120) >> 1 = 2 -> 62
        let mut s = [60u8, 60, 60, 60, 70, 70, 70, 70];
        deblock_luma_line(&mut s, 4, 1, 2, 15, 6, 2);
        assert_eq!(s, [60, 60, 62, 64, 66, 68, 70, 70]);
        // a step bigger than alpha is an edge in the picture: untouched
        let mut s = [60u8, 60, 60, 60, 90, 90, 90, 90];
        deblock_luma_line(&mut s, 4, 1, 2, 15, 6, 2);
        assert_eq!(s, [60, 60, 60, 60, 90, 90, 90, 90]);
    }

    #[test]
    fn deblock_strong_filter_on_a_step() {
        // bS 4, alpha 40: |p0-q0| = 10 < (40 >> 2) + 2 = 12 and ap = aq = 0 < beta: the strong filter
        let mut s = [60u8, 60, 60, 60, 70, 70, 70, 70];
        deblock_luma_line(&mut s, 4, 1, 4, 40, 6, 0);
        assert_eq!(&s[1..7], &[61, 63, 64, 66, 68, 69]);
        let mut c = [60u8, 60, 70, 70];
        deblock_chroma_line(&mut c, 2, 1, 4, 40, 6, 0);
        // p0 = (120 + 60 + 70 + 2) >> 2 = 63; q0 = (140 + 70 + 60 + 2) >> 2 = 68
        assert_eq!(c, [60, 63, 68, 70]);
    }
}
