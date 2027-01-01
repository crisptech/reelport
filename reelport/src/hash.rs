//! Hashes, AES and random octets where Windows' own (bcrypt.dll) aren't: MD5 (RFC 1321) and SHA-256 (FIPS 180-4) for a
//! camera's password question, AES-128 in CBC mode (FIPS 197, SP 800-38A) for HLS segments, and the system's random
//! octets. On Windows only the tests build this, against bcrypt.

/// MD5's shifts, by round.
const SHIFT: [[u32; 4]; 4] = [[7, 12, 17, 22], [5, 9, 14, 20], [4, 11, 16, 23], [6, 10, 15, 21]];

/// `data` with a 1 bit, zeros and its length in bits after it, a whole number of 64-octet blocks.
fn padded(data: &[u8], big: bool) -> Vec<u8> {
    let mut v = data.to_vec();
    v.push(0x80);
    v.resize(v.len().next_multiple_of(64) + if v.len() % 64 > 56 || v.len().is_multiple_of(64) { 64 } else { 0 } - 8, 0);
    let bits = (data.len() as u64).wrapping_mul(8);
    v.extend_from_slice(&if big { bits.to_be_bytes() } else { bits.to_le_bytes() });
    v
}

pub fn md5(data: &[u8]) -> [u8; 16] {
    let k: [u32; 64] = std::array::from_fn(|i| (((i + 1) as f64).sin().abs() * 4_294_967_296.0) as u32);
    let mut s = [0x6745_2301u32, 0xefcd_ab89, 0x98ba_dcfe, 0x1032_5476];
    for block in padded(data, false).as_chunks::<64>().0 {
        let w: [u32; 16] = std::array::from_fn(|i| u32::from_le_bytes([block[4 * i], block[4 * i + 1], block[4 * i + 2], block[4 * i + 3]]));
        let [mut a, mut b, mut c, mut d] = s;
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | (!b & d), i),
                1 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), 7 * i % 16),
            };
            let t = a.wrapping_add(f).wrapping_add(k[i]).wrapping_add(w[g]);
            (a, d, c, b) = (d, c, b, b.wrapping_add(t.rotate_left(SHIFT[i / 16][i % 4])));
        }
        for (x, y) in s.iter_mut().zip([a, b, c, d]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0; 16];
    for (o, x) in out.as_chunks_mut::<4>().0.iter_mut().zip(s) {
        *o = x.to_le_bytes();
    }
    out
}

/// The first 32 bits of the fractions of the cube roots (`cube`) or square roots of the first N primes, found with whole
/// numbers: the largest r with r^3 <= p * 2^96 (r^2 <= p * 2^64), less its whole part.
fn roots<const N: usize>(cube: bool) -> [u32; N] {
    let mut out = [0; N];
    let primes = (2u128..).filter(|p| (2..*p).take_while(|d| d * d <= *p).all(|d| p % d != 0));
    for (o, p) in out.iter_mut().zip(primes) {
        let (mut lo, mut hi) = (0u128, 1u128 << 37);
        while hi - lo > 1 {
            let r = (lo + hi) / 2;
            let fits = if cube { r * r * r <= p << 96 } else { r * r <= p << 64 };
            if fits {
                lo = r;
            } else {
                hi = r;
            }
        }
        *o = lo as u32;
    }
    out
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    let (mut s, k) = (roots::<8>(false), roots::<64>(true));
    for block in padded(data, true).as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (x, b) in w.iter_mut().zip(block.as_chunks::<4>().0) {
            *x = u32::from_be_bytes(*b);
        }
        for i in 16..64 {
            let (a, b) = (w[i - 15], w[i - 2]);
            let (a, b) = (a.rotate_right(7) ^ a.rotate_right(18) ^ (a >> 3), b.rotate_right(17) ^ b.rotate_right(19) ^ (b >> 10));
            w[i] = w[i - 16].wrapping_add(a).wrapping_add(w[i - 7]).wrapping_add(b);
        }
        let mut v = s;
        for i in 0..64 {
            let [a, b, c, _, e, f, g, h] = v;
            let t1 = h
                .wrapping_add(e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25))
                .wrapping_add((e & f) ^ (!e & g))
                .wrapping_add(k[i])
                .wrapping_add(w[i]);
            let t2 = (a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22)).wrapping_add((a & b) ^ (a & c) ^ (b & c));
            v.rotate_right(1);
            v[4] = v[4].wrapping_add(t1);
            v[0] = t1.wrapping_add(t2);
        }
        for (x, y) in s.iter_mut().zip(v) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0; 32];
    for (o, x) in out.as_chunks_mut::<4>().0.iter_mut().zip(s) {
        *o = x.to_be_bytes();
    }
    out
}

/// Fills `buf` with the system's random octets.
#[cfg(not(windows))]
pub fn random(buf: &mut [u8]) {
    use std::io::Read;
    std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(buf)).expect("the system's random octets (/dev/urandom)");
}

// ---- AES-128 ------------------------------------------------------------------------------------------------------------
/// Times x in AES's field.
fn double(a: u8) -> u8 {
    (a << 1) ^ if a & 0x80 != 0 { 0x1b } else { 0 }
}

fn times(mut a: u8, mut b: u8) -> u8 {
    let mut r = 0;
    while b != 0 {
        if b & 1 != 0 {
            r ^= a;
        }
        a = double(a);
        b >>= 1;
    }
    r
}

struct Tables {
    sbox: [u8; 256],
    inverse: [u8; 256],
    /// Four octets of a column through the inverse S-box and the inverse MixColumns at once.
    back: [[u32; 256]; 4],
}

fn tables() -> &'static Tables {
    static T: std::sync::OnceLock<Tables> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        let mut t = Tables { sbox: [0; 256], inverse: [0; 256], back: [[0; 256]; 4] };
        for a in 0..=255u8 {
            let i = (0..=255u8).find(|&b| times(a, b) == 1).unwrap_or(0);
            let s = i ^ i.rotate_left(1) ^ i.rotate_left(2) ^ i.rotate_left(3) ^ i.rotate_left(4) ^ 0x63;
            t.sbox[a as usize] = s;
            t.inverse[s as usize] = a;
        }
        for x in 0..256 {
            let a = t.inverse[x];
            let w = u32::from_be_bytes([times(a, 14), times(a, 9), times(a, 13), times(a, 11)]);
            for (r, row) in t.back.iter_mut().enumerate() {
                row[x] = w.rotate_right(8 * r as u32);
            }
        }
        t
    })
}

/// The 11 round keys, four words each.
fn round_keys(key: &[u8; 16]) -> [[u32; 4]; 11] {
    let t = tables();
    let mut k = [[0u32; 4]; 11];
    k[0] = std::array::from_fn(|i| u32::from_be_bytes([key[4 * i], key[4 * i + 1], key[4 * i + 2], key[4 * i + 3]]));
    let mut constant = 1u8;
    for r in 1..11 {
        let last = k[r - 1][3].rotate_left(8).to_be_bytes().map(|b| t.sbox[b as usize]);
        let mut x = u32::from_be_bytes(last) ^ ((constant as u32) << 24);
        k[r] = k[r - 1].map(|before| {
            x ^= before;
            x
        });
        constant = double(constant);
    }
    k
}

/// `data` (whole 16-octet blocks) decrypted with AES-128-CBC; with `padded`, its PKCS #7 padding is taken off (None: the
/// padding is wrong).
pub fn aes_cbc_decrypt(key: &[u8; 16], iv: &[u8; 16], data: &[u8], padded: bool) -> Option<Vec<u8>> {
    let t = tables();
    let mut k = round_keys(key);
    // the equivalent inverse cipher (FIPS 197 5.3.5): the middle round keys through the inverse MixColumns
    for w in k[1..10].iter_mut().flatten() {
        let b = w.to_be_bytes();
        *w = (0..4).fold(0, |x, i| x ^ t.back[i][t.sbox[b[i] as usize] as usize]);
    }
    let mut out = Vec::with_capacity(data.len());
    let mut before = u128::from_be_bytes(*iv);
    for block in data.as_chunks::<16>().0 {
        let c = u128::from_be_bytes(*block);
        let mut s: [u32; 4] = std::array::from_fn(|i| (c >> (96 - 32 * i)) as u32 ^ k[10][i]);
        for r in (1..10).rev() {
            s = std::array::from_fn(|i| {
                let at = |n: usize| (s[(i + 4 - n) % 4] >> (24 - 8 * n)) as usize & 255;
                t.back[0][at(0)] ^ t.back[1][at(1)] ^ t.back[2][at(2)] ^ t.back[3][at(3)] ^ k[r][i]
            });
        }
        let last: [u32; 4] = std::array::from_fn(|i| {
            u32::from_be_bytes(std::array::from_fn(|n| t.inverse[(s[(i + 4 - n) % 4] >> (24 - 8 * n)) as usize & 255])) ^ k[0][i]
        });
        let plain = last.iter().fold(0u128, |x, &w| (x << 32) | w as u128) ^ before;
        out.extend_from_slice(&plain.to_be_bytes());
        before = c;
    }
    if padded {
        let n = *out.last()? as usize;
        if n == 0 || n > 16 || out[out.len() - n..].iter().any(|&b| b as usize != n) {
            return None;
        }
        out.truncate(out.len() - n);
    }
    Some(out)
}

/// Test aid: `data` encrypted (with PKCS #7 padding when `padded`).
#[cfg(test)]
pub fn aes_cbc_encrypt(key: &[u8; 16], iv: &[u8; 16], data: &[u8], padded: bool) -> Vec<u8> {
    let (t, k) = (tables(), round_keys(key));
    let mut data = data.to_vec();
    if padded {
        let n = 16 - data.len() % 16;
        data.resize(data.len() + n, n as u8);
    }
    let mut before = *iv;
    for block in data.as_chunks_mut::<16>().0 {
        let add = |s: &mut [u8; 16], k: &[u32; 4]| s.iter_mut().zip(k.iter().flat_map(|w| w.to_be_bytes())).for_each(|(a, b)| *a ^= b);
        let mut s: [u8; 16] = std::array::from_fn(|i| block[i] ^ before[i]);
        add(&mut s, &k[0]);
        for (r, key) in k.iter().enumerate().skip(1) {
            let b: [u8; 16] = std::array::from_fn(|i| t.sbox[s[(i + 4 * (i % 4)) % 16] as usize]);
            s = if r == 10 {
                b
            } else {
                std::array::from_fn(|i| {
                    let at = |n: usize| b[i / 4 * 4 + (i + n) % 4];
                    double(at(0)) ^ double(at(1)) ^ at(1) ^ at(2) ^ at(3)
                })
            };
            add(&mut s, key);
        }
        *block = s;
        before = s;
    }
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    /// Octets that repeat every run.
    fn some(n: usize, mut x: u64) -> Vec<u8> {
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    }

    #[test]
    fn the_standards_own_examples() {
        assert_eq!(hex(&md5(b"")), "d41d8cd98f00b204e9800998ecf8427e"); // RFC 1321 A.5
        assert_eq!(hex(&md5(b"abc")), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(hex(&sha256(b"abc")), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"); // FIPS 180-4
        let key: [u8; 16] = std::array::from_fn(|i| i as u8); // FIPS 197 C.1
        let plain: [u8; 16] = std::array::from_fn(|i| (i * 17) as u8);
        let c = aes_cbc_encrypt(&key, &[0; 16], &plain, false);
        assert_eq!(hex(&c), "69c4e0d86a7b0430d8cdb78070b4c55a");
        assert_eq!(aes_cbc_decrypt(&key, &[0; 16], &c, false).unwrap(), plain);
    }

    /// Every length around the block sizes, against Windows' own.
    #[cfg(windows)]
    #[test]
    fn the_same_as_windows_own() {
        for n in (0..200).chain([1000, 65_537]) {
            let d = some(n, n as u64 + 1);
            assert_eq!(hex(&md5(&d)), crate::rtsp::hash_hex("MD5", &d).unwrap(), "MD5 of {n}");
            assert_eq!(hex(&sha256(&d)), crate::rtsp::hash_hex("SHA256", &d).unwrap(), "SHA-256 of {n}");
            let (key, iv) = (some(16, n as u64 + 7).try_into().unwrap(), some(16, n as u64 + 9).try_into().unwrap());
            let c = crate::hls::aes::encrypt(&key, &iv, &d, true);
            assert_eq!(aes_cbc_encrypt(&key, &iv, &d, true), c, "AES of {n}");
            assert_eq!(aes_cbc_decrypt(&key, &iv, &c, true).as_deref(), Some(&d[..]), "AES back of {n}");
            let mut wrong = c.clone();
            let at = wrong.len() - 1;
            wrong[at] ^= 1;
            assert_eq!(aes_cbc_decrypt(&key, &iv, &wrong, true), crate::hls::aes::decrypt_cbc(&key, &iv, &wrong).ok(), "wrong padding of {n}");
        }
    }
}
