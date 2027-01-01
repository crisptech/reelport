//! The samples of MPEG-2 and MPEG-1 video: the inverse transform (H.262 Annex A) and the motion-compensated
//! prediction (7.6). The transform is worked out in 32-bit floats, a row of eight at a time: exact to about a
//! thousandth of a level, and the same on every processor (only additions and multiplications, in a fixed order).

type Row = [f32; 8];

#[inline(always)]
fn add(a: Row, b: Row) -> Row {
    std::array::from_fn(|i| a[i] + b[i])
}
#[inline(always)]
fn sub(a: Row, b: Row) -> Row {
    std::array::from_fn(|i| a[i] - b[i])
}
#[inline(always)]
fn mul(a: Row, k: f32) -> Row {
    std::array::from_fn(|i| a[i] * k)
}

/// cos(k pi / 16) / 2.
const C: [f32; 8] = [0.5, 0.490_392_64, 0.461_939_77, 0.415_734_8, 0.353_553_39, 0.277_785_12, 0.191_341_72, 0.097_545_16];

/// Eight inverse transforms of eight at once: `x[u]` holds coefficient u of each, the result sample n of each.
#[inline(always)]
fn pass(x: &[Row; 8]) -> [Row; 8] {
    // even coefficients: a transform of four
    let (a, b) = (mul(add(x[0], x[4]), C[4]), mul(sub(x[0], x[4]), C[4]));
    let (c, d) = (add(mul(x[2], C[2]), mul(x[6], C[6])), sub(mul(x[2], C[6]), mul(x[6], C[2])));
    let even = [add(a, c), add(b, d), sub(b, d), sub(a, c)];
    // odd ones: straight from the definition
    let odd = |k: [f32; 4]| add(add(mul(x[1], k[0]), mul(x[3], k[1])), add(mul(x[5], k[2]), mul(x[7], k[3])));
    let odd = [odd([C[1], C[3], C[5], C[7]]), odd([C[3], -C[7], -C[1], -C[5]]), odd([C[5], -C[1], C[7], C[3]]), odd([C[7], -C[5], C[3], -C[1]])];
    std::array::from_fn(|n| if n < 4 { add(even[n], odd[n]) } else { sub(even[7 - n], odd[7 - n]) })
}

/// The inverse transform of a block, `f[u * 8 + v]` (column frequency first), each sample rounded to the nearest whole
/// number: `[y * 8 + x]`.
#[inline(always)]
fn idct_with(f: &[i16; 64]) -> [i16; 64] {
    let x: [Row; 8] = std::array::from_fn(|u| std::array::from_fn(|v| f[u * 8 + v] as f32));
    let t = pass(&x);
    let t: [Row; 8] = std::array::from_fn(|v| std::array::from_fn(|n| t[n][v]));
    let t = pass(&t);
    let mut out = [0i16; 64];
    for (o, r) in out.as_chunks_mut::<8>().0.iter_mut().zip(&t) {
        for (o, &v) in o.iter_mut().zip(r) {
            // the sum's lowest bits are the rounded number
            *o = (v + 12_582_912.0).to_bits() as i16;
        }
    }
    out
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
fn idct_avx2(f: &[i16; 64]) -> [i16; 64] {
    idct_with(f)
}

#[inline]
pub fn idct(f: &[i16; 64]) -> [i16; 64] {
    #[cfg(target_arch = "x86_64")]
    if super::super::simd::current() == 3 {
        // SAFETY: the processor has AVX2 (level 3 is only given where it was found)
        return unsafe { idct_avx2(f) };
    }
    idct_with(f)
}

/// Eight octets at `p`.
///
/// # Safety
/// `p` points at eight octets nothing else writes or refers to meanwhile.
#[inline(always)]
unsafe fn eight<'a>(p: *mut u8) -> &'a mut [u8; 8] {
    // SAFETY: as the function's
    unsafe { &mut *(p as *mut [u8; 8]) }
}

/// An intra block's samples, put in place.
///
/// # Safety
/// Eight rows of eight octets, `stride` apart from `p`, that only this call uses.
#[inline(always)]
pub unsafe fn put(p: *mut u8, stride: usize, s: &[i16; 64]) {
    for (y, r) in s.as_chunks::<8>().0.iter().enumerate() {
        // SAFETY: as the function's
        let d = unsafe { eight(p.add(y * stride)) };
        for x in 0..8 {
            d[x] = r[x].clamp(0, 255) as u8;
        }
    }
}

/// A block's differences, added to the prediction in place.
///
/// # Safety
/// As `put`.
#[inline(always)]
pub unsafe fn add_to(p: *mut u8, stride: usize, s: &[i16; 64]) {
    for (y, r) in s.as_chunks::<8>().0.iter().enumerate() {
        // SAFETY: as the function's
        let d = unsafe { eight(p.add(y * stride)) };
        for x in 0..8 {
            d[x] = (d[x] as i16).saturating_add(r[x]).clamp(0, 255) as u8;
        }
    }
}

/// The same difference added to every sample (a block with a DC coefficient only).
///
/// # Safety
/// As `put`.
#[inline(always)]
pub unsafe fn add_all(p: *mut u8, stride: usize, v: i16) {
    let (up, down) = (v.clamp(0, 255) as u8, (-v).clamp(0, 255) as u8);
    for y in 0..8 {
        // SAFETY: as the function's
        let d = unsafe { eight(p.add(y * stride)) };
        for x in d {
            *x = x.saturating_add(up).saturating_sub(down);
        }
    }
}

/// One rectangle of a reference picture (or one field of it): the plane, its first line's place and the distance
/// between lines, and its size in samples.
#[derive(Clone, Copy)]
pub struct Plane {
    pub p: *const u8,
    pub stride: usize,
    pub w: usize,
    pub h: usize,
}

/// `N` samples of a prediction's row, from the two rows `a` and `b` (the same one when the vector is whole
/// vertically), half a sample to the right when `right`, averaged with what is there when `mix`.
#[inline(always)]
fn row<const N: usize>(d: &mut [u8; N], a: &[u8], b: &[u8], right: bool, down: bool, mix: bool) {
    let out: [u8; N] = match (right, down) {
        (false, false) => {
            let a: &[u8; N] = a[..N].try_into().expect("N samples");
            *a
        }
        (true, false) => {
            let (l, r): (&[u8; N], &[u8; N]) = (a[..N].try_into().expect("N samples"), a[1..=N].try_into().expect("N samples"));
            std::array::from_fn(|x| ((l[x] as u16 + r[x] as u16 + 1) >> 1) as u8)
        }
        (false, true) => {
            let (l, r): (&[u8; N], &[u8; N]) = (a[..N].try_into().expect("N samples"), b[..N].try_into().expect("N samples"));
            std::array::from_fn(|x| ((l[x] as u16 + r[x] as u16 + 1) >> 1) as u8)
        }
        (true, true) => {
            let (l, r): (&[u8; N], &[u8; N]) = (a[..N].try_into().expect("N samples"), a[1..=N].try_into().expect("N samples"));
            let (m, s): (&[u8; N], &[u8; N]) = (b[..N].try_into().expect("N samples"), b[1..=N].try_into().expect("N samples"));
            std::array::from_fn(|x| ((l[x] as u16 + r[x] as u16 + m[x] as u16 + s[x] as u16 + 2) >> 2) as u8)
        }
    };
    if mix {
        for (d, o) in d.iter_mut().zip(out) {
            *d = ((*d as u16 + o as u16 + 1) >> 1) as u8;
        }
    } else {
        *d = out;
    }
}

/// A prediction of `N` by `h` samples at (x, y), in half samples, of `from`, put at `to` or averaged with what is
/// there (`mix`: the second of two predictions, 7.6.7). A vector that leaves the picture (a damaged stream; the
/// standard forbids it) reads its nearest edge samples.
///
/// # Safety
/// `from` describes octets nothing writes meanwhile in the rows read; `to` is `h` rows of `N` octets, `stride` apart,
/// that only this call uses, none of them in a row that is read.
#[inline(always)]
pub unsafe fn predict<const N: usize>(from: &Plane, x: i32, y: i32, to: *mut u8, stride: usize, h: usize, mix: bool) {
    let (right, down) = (x & 1 != 0, y & 1 != 0);
    let (x, y) = (x >> 1, y >> 1);
    let mut near = [0u8; 17 * 17];
    let inside = x >= 0 && y >= 0 && x as usize + N + right as usize <= from.w && y as usize + h + down as usize <= from.h;
    let (src, step) = if inside {
        // SAFETY: the block lies inside the plane
        (unsafe { from.p.add(y as usize * from.stride + x as usize) }, from.stride)
    } else {
        for (r, line) in near.as_chunks_mut::<17>().0.iter_mut().take(h + 1).enumerate() {
            let at = (y as i64 + r as i64).clamp(0, from.h as i64 - 1) as usize * from.stride;
            for (c, s) in line.iter_mut().take(N + 1).enumerate() {
                let cx = (x as i64 + c as i64).clamp(0, from.w as i64 - 1) as usize;
                // SAFETY: both places are clamped into the plane
                *s = unsafe { *from.p.add(at + cx) };
            }
        }
        (near.as_ptr(), 17)
    };
    for r in 0..h {
        // SAFETY: rows of the block as checked above (one sample and one row more only for half samples), and a row of
        // the caller's own
        unsafe {
            let a = std::slice::from_raw_parts(src.add(r * step), N + right as usize);
            let b = std::slice::from_raw_parts(src.add((r + down as usize) * step), N + right as usize);
            row::<N>(&mut *(to.add(r * stride) as *mut [u8; N]), a, b, right, down, mix);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The transform as Annex A defines it.
    fn exact(f: &[i16; 64]) -> [f64; 64] {
        let c = |k: usize| if k == 0 { std::f64::consts::FRAC_1_SQRT_2 } else { 1.0 };
        let cos = |n: usize, k: usize| ((2 * n + 1) as f64 * k as f64 * std::f64::consts::PI / 16.0).cos();
        std::array::from_fn(|i| {
            let (y, x) = (i / 8, i % 8);
            (0..64).map(|k| (k / 8, k % 8)).map(|(u, v)| c(u) * c(v) * f[u * 8 + v] as f64 * cos(x, u) * cos(y, v)).sum::<f64>() / 4.0
        })
    }

    #[test]
    fn the_transform_rounds_as_the_exact_one_does() {
        let mut seed = 7u32;
        let mut rnd = |n: u32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 8) % n
        };
        let mut far = 0.0f64;
        for round in 0..3000 {
            let mut f = [0i16; 64];
            for _ in 0..1 + rnd(if round % 3 == 0 { 63 } else { 6 }) {
                let most = [40, 300, 2047][round % 3];
                f[rnd(64) as usize] = rnd(2 * most + 1) as i16 - most as i16;
            }
            for (got, want) in idct(&f).iter().zip(exact(&f)) {
                far = far.max((*got as f64 - want).abs());
            }
            assert_eq!(idct(&f), idct_with(&f), "both processors' versions");
        }
        assert!(far <= 0.5005, "{far}");
    }
}
