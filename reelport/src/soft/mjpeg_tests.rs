//! Tests of `mjpeg.rs`: pictures from fixtures/jpeg-* (made by ffmpeg, with its floating point transform's output as the
//! reference) and from the small encoder below, which writes what ffmpeg cannot.

use super::*;

fn fixture(name: &str) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").join(format!("jpeg-{name}"));
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

const FIXTURES: [&str; 7] = ["c420", "c422", "c444", "odd420", "odd422", "std422", "big420"];

/// A repeatable stream of numbers.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// The shown samples of all planes, one after another.
fn shown(f: &Frame) -> Vec<u8> {
    let (cw, ch) = f.chroma_size();
    let mut out = Vec::new();
    for (p, w, h) in [(&f.y, f.width, f.height), (&f.cb, cw, ch), (&f.cr, cw, ch)] {
        for y in 0..h {
            out.extend_from_slice(p.row(y, w));
        }
    }
    out
}

/// The largest difference and the share of samples that differ.
fn compare(a: &[u8], b: &[u8]) -> (u8, f64) {
    assert_eq!(a.len(), b.len(), "sizes differ");
    let differ = a.iter().zip(b).filter(|(a, b)| a != b).count();
    (a.iter().zip(b).map(|(a, b)| a.abs_diff(*b)).max().unwrap_or(0), differ as f64 / a.len().max(1) as f64)
}

fn decode(data: &[u8]) -> Frame {
    let mut f = Frame::default();
    Decoder::new().decode(data, &mut f, 1).expect("decode");
    f
}

// ---------------------------------------------------------------------------------------------------------------
// The encoder.

#[derive(Clone)]
struct Enc {
    width: usize,
    height: usize,
    /// Sampling factors of each component.
    comps: Vec<(usize, usize)>,
    restart: usize,
    separate: bool,
    dht: bool,
    /// 16-bit quantiser tables.
    wide: bool,
    /// How coarse the quantiser is.
    step: u16,
    avi1: Option<u8>,
    seed: u64,
}

/// What the encoder wrote and what a perfect decoder would make of it.
struct Made {
    jpeg: Vec<u8>,
    /// The shown samples, plane after plane, by the textbook inverse transform in floating point.
    exact: Vec<u8>,
}

impl Enc {
    fn new(width: usize, height: usize, comps: &[(usize, usize)]) -> Enc {
        Enc { width, height, comps: comps.to_vec(), restart: 0, separate: false, dht: true, wide: false, step: 3, avi1: None, seed: 1 }
    }
    fn layout(width: usize, height: usize, l: Layout) -> Enc {
        let y = l.ratio();
        match l {
            Layout::Gray => Enc::new(width, height, &[(1, 1)]),
            _ => Enc::new(width, height, &[y, (1, 1), (1, 1)]),
        }
    }

    fn make(&self) -> Made {
        let mut rng = Random(self.seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
        let max_h = self.comps.iter().map(|c| c.0).max().unwrap();
        let max_v = self.comps.iter().map(|c| c.1).max().unwrap();
        let single = self.comps.len() == 1;
        let (mh, mv) = if single { (1, 1) } else { (max_h, max_v) };
        let (mcux, mcuy) = (self.width.div_ceil(8 * mh), self.height.div_ceil(8 * mv));
        let quant: [Vec<u16>; 2] = std::array::from_fn(|t| {
            (0..64)
                .map(|k| {
                    let q = 1 + (self.step as usize * (k + 2 + t * 8)) / 8;
                    if self.wide { (q as u16).saturating_mul(if k > 40 { 40 } else { 1 }) } else { q.min(255) as u16 }
                })
                .collect()
        });
        // the coefficients of every block, and the planes they stand for
        let mut planes = Vec::new();
        for (i, &(h, v)) in self.comps.iter().enumerate() {
            let (h, v) = if single { (1, 1) } else { (h, v) };
            let (w, ht) = ((self.width * h).div_ceil(mh), (self.height * v).div_ceil(mv));
            let (bw, bh) = (mcux * h, mcuy * v);
            let mut samples = vec![0f64; w * ht];
            let (fx, fy) = (1 + rng.below(7), 1 + rng.below(7));
            for (at, s) in samples.iter_mut().enumerate() {
                let (x, y) = (at % w, at / w);
                let wave = ((x * fx) as f64 * 0.07).sin() * 70.0 + ((y * fy) as f64 * 0.11).cos() * 50.0;
                let edge = if (x / 11 + y / 7) % 3 == 0 { 60.0 } else { -10.0 };
                *s = (128.0 + wave + edge + rng.below(25) as f64 - 12.0).clamp(0.0, 255.0).round();
            }
            let q = &quant[usize::from(i != 0)];
            let mut blocks = vec![[0i32; 64]; bw * bh];
            let mut exact = vec![0u8; bw * 8 * bh * 8];
            for by in 0..bh {
                for bx in 0..bw {
                    let mut px = [0f64; 64];
                    for y in 0..8 {
                        for x in 0..8 {
                            px[y * 8 + x] = samples[(by * 8 + y).min(ht - 1) * w + (bx * 8 + x).min(w - 1)] - 128.0;
                        }
                    }
                    let coef = fdct(&px);
                    let block = &mut blocks[by * bw + bx];
                    let mut back = [0f64; 64];
                    for k in 0..64 {
                        let n = ZIGZAG[k] as usize;
                        block[k] = (coef[n] / q[k] as f64).round().clamp(-1023.0, 1023.0) as i32;
                        back[n] = (block[k] * q[k] as i32) as f64;
                    }
                    let out = idct_exact(&back);
                    for y in 0..8 {
                        for x in 0..8 {
                            exact[(by * 8 + y) * bw * 8 + bx * 8 + x] = (out[y * 8 + x] + 128.0).round().clamp(0.0, 255.0) as u8;
                        }
                    }
                }
            }
            planes.push((h, v, w, ht, bw, blocks, exact));
        }

        let mut j = vec![0xff, 0xd8];
        let seg = |j: &mut Vec<u8>, m: u8, body: &[u8]| {
            j.extend_from_slice(&[0xff, m]);
            j.extend_from_slice(&(body.len() as u16 + 2).to_be_bytes());
            j.extend_from_slice(body);
        };
        if let Some(p) = self.avi1 {
            seg(&mut j, 0xe0, &[b'A', b'V', b'I', b'1', p, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        }
        seg(&mut j, 0xfe, b"a comment with \xff\xd9 and \xff\xfe in it");
        for (t, q) in quant.iter().enumerate() {
            let mut body = vec![t as u8 | if self.wide { 16 } else { 0 }];
            for &v in q {
                if self.wide {
                    body.extend_from_slice(&v.to_be_bytes());
                } else {
                    body.push(v as u8);
                }
            }
            seg(&mut j, 0xdb, &body);
        }
        let mut sof = vec![8];
        sof.extend_from_slice(&(self.height as u16).to_be_bytes());
        sof.extend_from_slice(&(self.width as u16).to_be_bytes());
        sof.push(self.comps.len() as u8);
        for (i, &(h, v)) in self.comps.iter().enumerate() {
            sof.extend_from_slice(&[i as u8 + 1, (h * 16 + v) as u8, u8::from(i != 0)]);
        }
        seg(&mut j, if self.wide { 0xc1 } else { 0xc0 }, &sof);
        if self.restart != 0 {
            seg(&mut j, 0xdd, &(self.restart as u16).to_be_bytes());
        }
        if self.dht {
            for (class, id) in [(0u8, 0usize), (0, 1), (1, 0), (1, 1)] {
                let (counts, symbols) = standard(class, id);
                let mut body = vec![class << 4 | id as u8];
                body.extend_from_slice(counts);
                body.extend_from_slice(symbols);
                seg(&mut j, 0xc4, &body);
            }
        }
        let scans: Vec<Vec<usize>> =
            if self.separate { (0..self.comps.len()).map(|i| vec![i]).collect() } else { vec![(0..self.comps.len()).collect()] };
        for scan in &scans {
            let mut sos = vec![scan.len() as u8];
            for &i in scan {
                sos.extend_from_slice(&[i as u8 + 1, if i == 0 { 0 } else { 0x11 }]);
            }
            sos.extend_from_slice(&[0, 63, 0]);
            seg(&mut j, 0xda, &sos);
            // the blocks of each MCU of this scan
            let mcus: Vec<Vec<(usize, usize)>> = if scan.len() == 1 {
                let (_, _, w, ht, bw, ..) = planes[scan[0]];
                (0..ht.div_ceil(8)).flat_map(|y| (0..w.div_ceil(8)).map(move |x| (x, y))).map(|(x, y)| vec![(scan[0], y * bw + x)]).collect()
            } else {
                (0..mcuy)
                    .flat_map(|y| (0..mcux).map(move |x| (x, y)))
                    .map(|(x, y)| {
                        let mut list = Vec::new();
                        for &i in scan {
                            let (h, v, _, _, bw, ..) = planes[i];
                            for dy in 0..v {
                                for dx in 0..h {
                                    list.push((i, (y * v + dy) * bw + x * h + dx));
                                }
                            }
                        }
                        list
                    })
                    .collect()
            };
            let mut w = Writer::default();
            let mut preds = [0i32; 3];
            let mut marker = 0;
            for (n, mcu) in mcus.iter().enumerate() {
                if self.restart != 0 && n != 0 && n % self.restart == 0 {
                    w.flush(&mut j);
                    j.extend_from_slice(&[0xff, 0xd0 + marker]);
                    marker = (marker + 1) % 8;
                    preds = [0; 3];
                }
                for &(i, b) in mcu {
                    let block = &planes[i].5[b];
                    let id = usize::from(i != 0);
                    w.value(&codes(0, id), 0, block[0] - preds[i]);
                    preds[i] = block[0];
                    let ac = codes(1, id);
                    let mut run = 0;
                    for &c in &block[1..] {
                        if c == 0 {
                            run += 1;
                            continue;
                        }
                        while run > 15 {
                            w.put(ac[0xf0]);
                            run -= 16;
                        }
                        w.value(&ac, run, c);
                        run = 0;
                    }
                    if run > 0 {
                        w.put(ac[0]);
                    }
                }
            }
            w.flush(&mut j);
        }
        j.extend_from_slice(&[0xff, 0xd9]);

        let mut exact = Vec::new();
        for (_, _, w, ht, bw, _, plane) in &planes {
            for y in 0..*ht {
                exact.extend_from_slice(&plane[y * bw * 8..][..*w]);
            }
        }
        Made { jpeg: j, exact }
    }
}

/// Code and length of each symbol of a standard table.
fn codes(class: u8, id: usize) -> [(u32, u32); 256] {
    let (counts, symbols) = standard(class, id);
    let mut out = [(0, 0); 256];
    let (mut code, mut at) = (0, 0);
    for len in 1..=16 {
        for _ in 0..counts[len - 1] {
            out[symbols[at] as usize] = (code, len as u32);
            code += 1;
            at += 1;
        }
        code <<= 1;
    }
    out
}

#[derive(Default)]
struct Writer {
    held: u64,
    n: u32,
    bytes: Vec<u8>,
}

impl Writer {
    fn put(&mut self, (code, len): (u32, u32)) {
        assert!(len > 0, "no code for this symbol");
        self.held = self.held << len | code as u64;
        self.n += len;
        while self.n >= 8 {
            let b = (self.held >> (self.n - 8)) as u8;
            self.bytes.push(b);
            if b == 0xff {
                self.bytes.push(0);
            }
            self.n -= 8;
        }
    }
    fn value(&mut self, table: &[(u32, u32); 256], run: usize, v: i32) {
        let size = 32 - v.unsigned_abs().leading_zeros();
        self.put(table[run << 4 | size as usize]);
        if size > 0 {
            let bits = if v < 0 { v + (1 << size) - 1 } else { v };
            self.put((bits as u32, size));
        }
    }
    fn flush(&mut self, out: &mut Vec<u8>) {
        if self.n > 0 {
            let pad = 8 - self.n;
            self.put(((1 << pad) - 1, pad));
        }
        out.append(&mut self.bytes);
    }
}

fn basis(x: usize, u: usize) -> f64 {
    let c = if u == 0 { (0.5f64).sqrt() } else { 1.0 };
    0.5 * c * (((2 * x + 1) * u) as f64 * std::f64::consts::PI / 16.0).cos()
}

/// `[v * 8 + u]` from samples `[y * 8 + x]`.
fn fdct(p: &[f64; 64]) -> [f64; 64] {
    std::array::from_fn(|k| {
        let (v, u) = (k / 8, k % 8);
        (0..64).map(|i| p[i] * basis(i % 8, u) * basis(i / 8, v)).sum()
    })
}

fn idct_exact(c: &[f64; 64]) -> [f64; 64] {
    std::array::from_fn(|i| {
        let (y, x) = (i / 8, i % 8);
        (0..64).map(|k| c[k] * basis(x, k % 8) * basis(y, k / 8)).sum()
    })
}

/// Every chroma layout, also written with unusual sampling factors.
fn shapes() -> Vec<(Layout, Vec<(usize, usize)>)> {
    vec![
        (Layout::Gray, vec![(1, 1)]),
        (Layout::Gray, vec![(2, 2)]),
        (Layout::Yuv420, vec![(2, 2), (1, 1), (1, 1)]),
        (Layout::Yuv422, vec![(2, 1), (1, 1), (1, 1)]),
        (Layout::Yuv444, vec![(1, 1), (1, 1), (1, 1)]),
        (Layout::Yuv444, vec![(1, 2), (1, 2), (1, 2)]),
        (Layout::Yuv422, vec![(2, 2), (1, 2), (1, 2)]),
        (Layout::Yuv440, vec![(1, 2), (1, 1), (1, 1)]),
        (Layout::Yuv411, vec![(4, 1), (1, 1), (1, 1)]),
    ]
}

/// The pictures that differ in more than their size: every shape, with and without restarts and separate scans.
fn corpus() -> Vec<(String, Layout, Enc)> {
    let mut out = Vec::new();
    for (n, (layout, comps)) in shapes().into_iter().enumerate() {
        for (k, (width, height)) in [(64, 48), (75, 53), (17, 9), (1, 1), (130, 34)].into_iter().enumerate() {
            let mut e = Enc::new(width, height, &comps);
            e.seed = (n * 10 + k) as u64 + 3;
            e.restart = [0, 1, 3, 2, 7][(n + k) % 5];
            e.separate = (n + k) % 3 == 0 && comps.len() == 3 && comps.iter().map(|c| c.0 * c.1).sum::<usize>() <= 10;
            e.wide = (n + 2 * k) % 4 == 1;
            e.step = [1, 3, 9, 30][(n + k) % 4];
            out.push((format!("e{n}_{k}"), layout, e));
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------------------------
// Accuracy.

#[test]
fn matches_ffmpeg_fixtures() {
    let (mut worst, mut samples, mut differ) = (0, 0usize, 0.0);
    for name in FIXTURES {
        let f = decode(&fixture(&format!("{name}.jpg")));
        let reference = fixture(&format!("{name}.yuv"));
        let (max, share) = compare(&shown(&f), &reference);
        worst = worst.max(max);
        samples += reference.len();
        differ += share * reference.len() as f64;
        assert!(max <= 1 && share < 0.02, "{name}: {max} {share}");
    }
    println!("fixtures: largest difference {worst}, {:.3} % of {samples} samples differ", 100.0 * differ / samples as f64);
}

#[test]
fn matches_the_textbook_transform_in_every_shape() {
    let (mut samples, mut differ) = (0usize, 0.0);
    for (name, layout, e) in corpus() {
        let made = e.make();
        let f = decode(&made.jpeg);
        assert_eq!((f.width, f.height, f.layout), (e.width, e.height, layout), "{name}");
        let (max, share) = compare(&shown(&f), &made.exact);
        assert!(max <= 1, "{name}: {max} {share}");
        if share > 0.01 {
            println!("{name}: {:.2} % of {} samples differ", 100.0 * share, made.exact.len());
        }
        samples += made.exact.len();
        differ += share * made.exact.len() as f64;
    }
    println!("encoder pictures: {:.3} % of {samples} samples differ by one", 100.0 * differ / samples as f64);
    assert!(differ / (samples as f64) < 0.02, "{}", differ / samples as f64);
}

/// Random blocks of the kind encoders make, and wilder ones.
fn random_block(r: &mut Random, size: usize, range: i32) -> [i16; 64] {
    let mut b = [0i16; 64];
    for (u, column) in b.as_chunks_mut::<8>().0.iter_mut().enumerate() {
        for (v, c) in column.iter_mut().enumerate() {
            if u < size && v < size && r.below(3) != 0 {
                *c = (r.below(2 * range as usize + 1) as i32 - range) as i16;
            }
        }
    }
    b
}

fn plain_block(b: &[i16; 64]) -> [u8; 64] {
    let mut out = [0u8; 64];
    // SAFETY: eight rows of eight in 64 bytes.
    unsafe { idct_plain(b, out.as_mut_ptr(), 8) };
    out
}

#[test]
fn transform_is_accurate() {
    // as IEEE 1180 does it: the coefficients of random samples, against the transform in floating point
    let mut r = Random(77);
    for range in [5i32, 100, 300] {
        let (mut error, mut squares, mut count) = (0i64, 0i64, 0);
        for _ in 0..3000 {
            let px: [f64; 64] = std::array::from_fn(|_| (r.below(2 * range as usize + 1) as i32 - range) as f64);
            let coef = fdct(&px).map(|c| c.round().clamp(-2048.0, 2047.0));
            let turned: [i16; 64] = std::array::from_fn(|i| coef[(i % 8) * 8 + i / 8] as i16);
            let exact = idct_exact(&coef);
            for (got, e) in plain_block(&turned).iter().zip(exact) {
                let d = *got as i64 - (e + 128.0).round().clamp(0.0, 255.0) as i64;
                assert!(d.abs() <= 1, "off by {d}");
                error += d;
                squares += d * d;
                count += 1;
            }
        }
        let (mean, square) = (error as f64 / count as f64, squares as f64 / count as f64);
        println!("range {range}: mean error {mean:.5}, mean square {square:.5}");
        assert!(mean.abs() < 0.0015 && square < 0.02, "{mean} {square}");
    }
}

#[test]
fn flat_blocks_equal_the_full_transform() {
    for dc in -32768..=32767i32 {
        let mut b = [0i16; 64];
        b[0] = dc as i16;
        assert_eq!(plain_block(&b), [flat(dc as i16); 64], "{dc}");
    }
}

#[test]
fn avx2_equals_plain_bit_for_bit() {
    #[cfg(target_arch = "x86_64")]
    {
        if !std::arch::is_x86_feature_detected!("avx2") {
            println!("not tested: no AVX2");
            return;
        }
        let mut r = Random(5);
        for n in 0..60_000 {
            let range = [3, 200, 2000, 32767][n % 4];
            let half = n % 3 == 0;
            let b = random_block(&mut r, if half { 4 } else { 8 }, range);
            let want = plain_block(&b);
            let mut got = [0u8; 64];
            // SAFETY: eight rows of eight in 64 bytes, and AVX2 was found.
            unsafe {
                if half {
                    avx2::idct::<true>(&b, got.as_mut_ptr(), 8);
                } else {
                    avx2::idct::<false>(&b, got.as_mut_ptr(), 8);
                }
            }
            assert_eq!(got, want, "block {n}");
        }
    }
}

#[test]
fn plain_and_fast_decoders_agree() {
    for (name, _, e) in corpus() {
        let jpeg = e.make().jpeg;
        let mut plain = Decoder::new();
        plain.avx = false;
        let mut a = Frame::default();
        plain.decode(&jpeg, &mut a, 1).unwrap();
        assert_eq!(shown(&a), shown(&decode(&jpeg)), "{name}");
    }
}

#[test]
fn threads_give_the_same_picture() {
    for layout in [Layout::Gray, Layout::Yuv420, Layout::Yuv422] {
        for restart in [0, 1, 5, 80, 997] {
            let mut e = Enc::layout(645, 367, layout);
            e.restart = restart;
            let made = e.make();
            let one = decode(&made.jpeg);
            for threads in [2, 3, 8, 1000] {
                let mut f = Frame::default();
                Decoder::new().decode(&made.jpeg, &mut f, threads).unwrap();
                assert_eq!(shown(&f), shown(&one), "{restart} {threads}");
            }
            assert!(compare(&shown(&one), &made.exact).0 <= 1);
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// The stream's variations.

#[test]
fn headers_alone_tell_the_shape() {
    for (layout, comps) in shapes() {
        let jpeg = Enc::new(75, 53, &comps).make().jpeg;
        let i = info(&jpeg).unwrap();
        assert_eq!((i.width, i.height, i.layout, i.bits, i.progressive), (75, 53, layout, 8, false));
    }
}

#[test]
fn standard_tables_are_the_ones_ffmpeg_writes() {
    let j = fixture("std422.jpg");
    let mut found = 0;
    let mut at = 2;
    while let Some((m, next)) = marker(&j, at) {
        if m == 0xda {
            break;
        }
        let (mut s, after) = segment(&j, next).unwrap();
        at = after;
        while m == 0xc4 && !s.is_empty() {
            let (counts, symbols) = standard(s[0] >> 4, (s[0] & 15) as usize);
            assert_eq!(&s[1..17], counts);
            assert_eq!(&s[17..17 + symbols.len()], symbols);
            s = &s[17 + symbols.len()..];
            found += 1;
        }
    }
    assert_eq!(found, 4);
}

#[test]
fn a_picture_without_huffman_tables_uses_the_standard_ones() {
    for (name, _, e) in corpus() {
        let with = e.make().jpeg;
        let mut without = e.clone();
        without.dht = false;
        let without = without.make().jpeg;
        assert!(without.len() + 400 < with.len());
        assert_eq!(shown(&decode(&without)), shown(&decode(&with)), "{name}");
    }
}

/// The picture without its segments of type `m`.
fn without(jpeg: &[u8], m: u8) -> Vec<u8> {
    let mut out = vec![0xff, 0xd8];
    let mut at = 2;
    while let Some((found, next)) = marker(jpeg, at) {
        let (_, after) = segment(jpeg, next).unwrap();
        if found != m {
            out.extend_from_slice(&jpeg[next - 2..after]);
        }
        at = after;
        if found == 0xda {
            break;
        }
    }
    out.extend_from_slice(&jpeg[at..]);
    out
}

#[test]
fn tables_carry_over_from_the_picture_before() {
    let jpeg = fixture("c420.jpg");
    let bare = without(&without(&jpeg, 0xdb), 0xc4);
    assert!(bare.len() < jpeg.len() - 100);
    let mut d = Decoder::new();
    let mut f = Frame::default();
    assert!(d.decode(&bare, &mut f, 1).is_err(), "no quantiser table yet");
    d.decode(&jpeg, &mut f, 1).unwrap();
    let first = shown(&f);
    f.y.data.fill(0);
    d.decode(&bare, &mut f, 1).unwrap();
    assert_eq!(shown(&f), first);
}

#[test]
fn a_broken_huffman_table_does_not_spoil_later_pictures() {
    let good = Enc::layout(32, 32, Layout::Yuv420).make().jpeg;
    let mut bad = good.clone();
    let at = bad.windows(2).position(|w| w == [0xff, 0xc4]).unwrap();
    bad[at + 5] = 3; // three codes of one bit
    let mut d = Decoder::new();
    let mut f = Frame::default();
    assert!(d.decode(&bad, &mut f, 1).is_err());
    let mut bare = Enc::layout(32, 32, Layout::Yuv420);
    bare.dht = false;
    let made = bare.make();
    d.decode(&made.jpeg, &mut f, 1).unwrap();
    assert!(compare(&shown(&f), &made.exact).0 <= 1);
}

#[test]
fn fill_bytes_and_application_segments_are_passed_over() {
    let mut e = Enc::layout(75, 53, Layout::Yuv422);
    e.restart = 2;
    let plain = e.make().jpeg;
    let mut filled = vec![0xff, 0xd8, 0xff, 0xff, 0xff, 0xe2, 0, 6, 0xff, 0xd9, 0xff, 0xda];
    let mut at = 2;
    while at < plain.len() {
        if plain[at] == 0xff && plain[at + 1] != 0 {
            filled.extend_from_slice(&[0xff, 0xff]);
        }
        filled.push(plain[at]);
        at += 1;
    }
    assert_eq!(shown(&decode(&filled)), shown(&decode(&plain)));
}

#[test]
fn two_fields_are_woven() {
    for (layout, polarity) in [(Layout::Yuv422, 1), (Layout::Yuv422, 2), (Layout::Yuv420, 1), (Layout::Gray, 0)] {
        let mut a = Enc::layout(75, 27, layout);
        a.avi1 = Some(polarity);
        let mut b = a.clone();
        b.seed = 9;
        b.avi1 = Some(if polarity == 1 { 2 } else { 1 });
        let (a, b) = (a.make(), b.make());
        let chunk = [&a.jpeg[..], &[0, 0, 0], &b.jpeg].concat();
        let found = fields(&chunk).expect("two fields");
        assert_eq!((found.second, found.top_first), (a.jpeg.len() + 3, polarity != 2));
        assert!(fields(&a.jpeg).is_none());
        let f = decode(&chunk);
        assert!(f.interlaced);
        assert_eq!((f.width, f.height), (75, 54));
        let (one, two) = (decode(&a.jpeg), decode(&b.jpeg));
        let (top, bottom) = if found.top_first { (&one, &two) } else { (&two, &one) };
        for (p, t, u, rows) in [(&f.y, &top.y, &bottom.y, 27), (&f.cb, &top.cb, &bottom.cb, one.chroma_size().1)] {
            for y in 0..rows {
                assert_eq!(p.row(2 * y, p.pitch), t.row(y, t.pitch), "top line {y}");
                assert_eq!(p.row(2 * y + 1, p.pitch), u.row(y, u.pitch), "bottom line {y}");
            }
        }
        // a second field that is cut off leaves the first whole
        let cut = &chunk[..found.second + b.jpeg.len() / 2];
        let mut half = Frame::default();
        Decoder::new().decode(cut, &mut half, 1).unwrap();
        for y in 0..27 {
            let line = y * 2 + usize::from(!found.top_first);
            assert_eq!(half.y.row(line, 75), one.y.row(y, 75));
        }
        // cut before the second field's headers: a frame that was interlaced stays so, the other lines as before
        if polarity != 0 {
            let mut again = f.clone();
            again.y.data.fill(7);
            Decoder::new().decode(&chunk[..found.second], &mut again, 1).unwrap();
            assert_eq!((again.height, again.interlaced), (54, true));
            let line = usize::from(!found.top_first);
            assert_eq!(again.y.row(line, 75), one.y.row(0, 75));
            assert_eq!(again.y.row(1 - line, 75), [7; 75]);
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// NV12.

/// Planes holding numbers that tell where they are.
fn numbered(width: usize, height: usize, layout: Layout, interlaced: bool) -> Frame {
    let mut f = Frame { width, height, layout, interlaced, ..Frame::default() };
    let (cw, ch) = f.chroma_size();
    for (i, (p, w, h)) in [(&mut f.y, width, height), (&mut f.cb, cw, ch), (&mut f.cr, cw, ch)].into_iter().enumerate() {
        p.shape(w.div_ceil(8) * 8, h.div_ceil(8) * 8).unwrap();
        for y in 0..h {
            for x in 0..w {
                p.data[y * p.pitch + x] = (x * 7 + y * 31 + i * 97 + (x * y) % 5) as u8;
            }
        }
    }
    f
}

#[test]
fn nv12_of_every_layout_and_size() {
    let layouts = [Layout::Gray, Layout::Yuv420, Layout::Yuv422, Layout::Yuv444, Layout::Yuv440, Layout::Yuv411];
    for layout in layouts {
        for (w, h) in [(16, 16), (15, 9), (1, 1), (2, 3), (33, 6), (5, 8)] {
            for interlaced in [false, true] {
                let f = numbered(w, h, layout, interlaced);
                let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
                let (yp, cp) = (w + 3, cw * 2 + 5);
                let mut y = vec![9u8; yp * (h - 1) + w];
                let mut uv = vec![9u8; cp * (ch - 1) + cw * 2];
                f.to_nv12(&mut y, yp, &mut uv, cp).unwrap();
                for row in 0..h {
                    assert_eq!(&y[row * yp..][..w], f.y.row(row, w));
                }
                let (sw, sh) = f.chroma_size();
                let (rh, rv) = layout.ratio();
                for row in 0..ch {
                    for x in 0..cw {
                        for (k, p) in [&f.cb, &f.cr].into_iter().enumerate() {
                            let got = uv[row * cp + x * 2 + k];
                            if layout == Layout::Gray {
                                assert_eq!(got, 128);
                                continue;
                            }
                            // the mean of the source samples under the 2 by 2 luma samples of this one
                            let rows = match (rv, interlaced) {
                                (2, _) => [row, row],
                                (_, false) => [2 * row, 2 * row + 1],
                                (_, true) => [row / 2 * 4 + row % 2, row / 2 * 4 + row % 2 + 2],
                            };
                            let a = rows[0].min(sh - 1);
                            let b = if rows[1] < sh { rows[1] } else { a };
                            let cols = match rh {
                                1 => [2 * x, 2 * x + 1],
                                2 => [x, x],
                                _ => [x / 2, x / 2],
                            };
                            let sum: u32 = [a, b].iter().flat_map(|&r| cols.map(|c| p.data[r * p.pitch + c.min(sw - 1)] as u32)).sum();
                            assert_eq!(got as u32, (sum + 2) / 4, "{layout:?} {w}x{h} {interlaced} at {x},{row}");
                        }
                    }
                }
                assert!(f.to_nv12(&mut y[1..], yp, &mut uv, cp).is_err());
                assert!(f.to_nv12(&mut y, yp, &mut uv[1..], cp).is_err());
                assert!(f.to_nv12(&mut y, w - 1, &mut uv, cp).is_err());
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// What is refused, and damage.

#[test]
fn refuses_with_a_sentence() {
    let good = Enc::layout(32, 32, Layout::Yuv420).make().jpeg;
    let sof = good.windows(2).position(|w| w == [0xff, 0xc0]).unwrap();
    let change = |at: usize, to: u8| {
        let mut j = good.clone();
        j[sof + at] = to;
        j
    };
    let refused = |j: &[u8], word: &str| {
        let e = Decoder::new().decode(j, &mut Frame::default(), 1).unwrap_err();
        assert!(e.contains(word), "{e} should say {word}");
    };
    refused(&change(1, 0xc2), "progressive");
    refused(&change(1, 0xc3), "lossless");
    refused(&change(1, 0xc5), "hierarchical");
    refused(&change(1, 0xc9), "arithmetic");
    refused(&change(4, 12), "8-bit");
    refused(&change(5, 0x41), "16384"); // height 16640
    refused(&change(6, 0), "size");
    refused(&change(11, 0x33), "layout");
    refused(b"GIF89a", "not a JPEG");
    refused(&[0xff, 0xd8, 0xff, 0xd9], "no picture");
    let i = info(&change(1, 0xc2)).unwrap();
    assert!(i.progressive && !i.lossless && !i.arithmetic);
    assert_eq!(info(&change(4, 12)).unwrap().bits, 12);
    // a comment about the levels
    let mut j = good.clone();
    j.splice(2..2, [&[0xff, 0xfe, 0, 12][..], b"CS=ITU601\0"].concat());
    assert!(info(&j).unwrap().limited && !info(&good).unwrap().limited);
    // Adobe's marker: transform 0 is RGB, 1 is YCbCr; with halved colours it can't be RGB
    for (layout, transform, rgb) in [(Layout::Yuv444, 0, true), (Layout::Yuv444, 1, false), (Layout::Yuv420, 0, false)] {
        let mut j = Enc::layout(32, 32, layout).make().jpeg;
        j.splice(2..2, [&[0xff, 0xee, 0, 14][..], b"Adobe\0\x64\0\0\0\0", &[transform]].concat());
        assert_eq!(refusal_of(&j).is_some_and(|w| w.contains("RGB")), rgb, "{layout:?} {transform}");
    }
    let mut four = good.clone();
    four.splice(sof..sof + 19, [0xff, 0xc0, 0, 20, 8, 0, 32, 0, 32, 4, 1, 17, 0, 2, 17, 0, 3, 17, 0, 4, 17, 0]);
    refused(&four, "four-component");
    assert_eq!(info(&four).unwrap().components, 4);
}

#[test]
fn every_truncation_keeps_what_it_has() {
    let mut e = Enc::layout(64, 48, Layout::Yuv420);
    for restart in [0, 2] {
        e.restart = restart;
        let jpeg = e.make().jpeg;
        let whole = decode(&jpeg);
        let scan = jpeg.windows(2).position(|w| w == [0xff, 0xda]).unwrap() + 14;
        let mut last = 0;
        for n in 0..jpeg.len() {
            let mut f = Frame::default();
            let r = Decoder::new().decode(&jpeg[..n], &mut f, 1);
            assert_eq!(r.is_ok(), n >= scan, "at {n} of {}", jpeg.len());
            if r.is_err() {
                continue;
            }
            // what is there is right, from the top, and grows with the data
            let matching = f.y.data.iter().zip(&whole.y.data).filter(|(a, b)| a == b).count();
            assert_eq!(&f.y.data[..8], if n > scan + 40 { &whole.y.data[..8] } else { &f.y.data[..8] });
            assert!(matching + 64 >= last, "at {n}");
            last = matching;
        }
        assert!(last + 64 >= whole.y.data.len());
    }
}

/// Where each restart interval's bytes are.
fn intervals(jpeg: &[u8]) -> Vec<(usize, usize)> {
    let scan = jpeg.windows(2).position(|w| w == [0xff, 0xda]).unwrap();
    let mut from = scan + 2 + u16::from_be_bytes([jpeg[scan + 2], jpeg[scan + 3]]) as usize;
    let mut out = Vec::new();
    for at in scan..jpeg.len() - 1 {
        if jpeg[at] == 0xff && matches!(jpeg[at + 1], 0xd0..=0xd7 | 0xd9) && at >= from {
            out.push((from, at));
            from = at + 2;
        }
    }
    out
}

#[test]
fn damage_stays_within_its_restart_interval() {
    // 16 by 8 pixel MCUs, one row of them per interval
    let mut e = Enc::layout(64, 96, Layout::Yuv422);
    e.restart = 4;
    let jpeg = e.make().jpeg;
    let whole = decode(&jpeg);
    let at = intervals(&jpeg);
    assert_eq!(at.len(), 12);
    let check = |broken: &[u8], lost: &[usize], threads: usize| {
        let mut f = whole.clone();
        for p in [&mut f.y, &mut f.cb, &mut f.cr] {
            p.data.fill(7);
        }
        Decoder::new().decode(broken, &mut f, threads).unwrap();
        for row in 0..96 {
            if !lost.contains(&(row / 8)) {
                assert_eq!(f.y.row(row, 64), whole.y.row(row, 64), "row {row}");
                assert_eq!(f.cr.row(row, 32), whole.cr.row(row, 32), "row {row}");
            }
        }
        f
    };
    // bits no code has
    let mut bad = jpeg.clone();
    let (from, to) = at[3];
    for (i, b) in bad[from..to].iter_mut().enumerate() {
        *b = if i % 2 == 0 { 0xff } else { 0 };
    }
    for threads in [1, 4] {
        check(&bad, &[3], threads);
    }
    let f = check(&bad, &[3], 1);
    assert_eq!(f.y.row(24, 64), [7; 64], "nothing written where nothing could be read");
    // intervals gone with the marker before them: the numbers of the markers put the rest where they belong
    for (from, to) in [(2, 3), (5, 9)] {
        let mut bad = jpeg.clone();
        bad.drain(at[from - 1].1..at[to - 1].1);
        let lost: Vec<usize> = (from..to).collect();
        let f = check(&bad, &lost, 1);
        assert_eq!(f.y.row(from * 8, 64), [7; 64]);
    }
}

#[test]
fn a_new_frame_is_grey_where_nothing_was_decoded() {
    let jpeg = Enc::layout(64, 64, Layout::Yuv420).make().jpeg;
    let f = decode(&jpeg[..jpeg.len() / 3]);
    assert_eq!(f.y.row(63, 64), [128; 64]);
    assert_eq!(f.cb.row(31, 32), [128; 32]);
}

fn mutate(r: &mut Random, base: &[u8]) -> Vec<u8> {
    let mut d = base.to_vec();
    for _ in 0..1 + r.below(4) {
        if d.len() < 8 {
            break;
        }
        // half the time in the headers, where most of the branches are
        let head = d.len().min(700);
        let at = if r.below(2) == 0 { r.below(head) } else { r.below(d.len()) };
        match r.below(9) {
            0 => d[at] ^= 1 << r.below(8),
            1 => d[at] = r.next() as u8,
            2 => d[at] = [0, 1, 0xff, 0x7f, 0x80][r.below(5)],
            3 => d.truncate(at),
            4 => {
                let n = 1 + r.below(64);
                d.drain(at..(at + n).min(d.len()));
            }
            5 => {
                let n = 1 + r.below(32);
                let new: Vec<u8> = (0..n).map(|_| r.next() as u8).collect();
                d.splice(at..at, new);
            }
            6 => {
                let m = [0xc0, 0xc4, 0xda, 0xdb, 0xdd, 0xd0, 0xd3, 0xd8, 0xd9][r.below(9)];
                d.splice(at..at, [0xff, m]);
            }
            7 => {
                // a piece of itself again
                let n = (1 + r.below(300)).min(d.len() - at);
                let piece = d[at..at + n].to_vec();
                let to = r.below(d.len());
                d.splice(to..to, piece);
            }
            _ => {
                let end = (at + 1 + r.below(16)).min(d.len());
                d[at..end].fill(if r.below(2) == 0 { 0 } else { 0xff });
            }
        }
    }
    d
}

#[test]
fn damaged_copies_never_panic() {
    let mut bases: Vec<Vec<u8>> = FIXTURES.iter().map(|n| fixture(&format!("{n}.jpg"))).collect();
    for (n, (layout, comps)) in shapes().into_iter().enumerate() {
        let _ = layout;
        let mut e = Enc::new(41, 30, &comps);
        e.restart = [0, 1, 3][n % 3];
        e.separate = n % 4 == 0 && comps.len() == 3;
        e.wide = n % 2 == 0;
        e.dht = n % 5 != 0;
        e.avi1 = (n % 3 == 1).then_some(1);
        let one = e.make().jpeg;
        bases.push(if e.avi1.is_some() { [&one[..], &one].concat() } else { one });
    }
    // one large enough for threads
    let mut big = Enc::layout(656, 368, Layout::Yuv422);
    big.restart = 41;
    let big = big.make().jpeg;

    let mut r = Random(0x1234_5678);
    let (mut decoder, mut plain) = (Decoder::new(), Decoder::new());
    plain.avx = false;
    let mut frame = Frame::default();
    let (mut ran, mut decoded, mut skipped) = (0, 0, 0);
    let mut one = |data: &[u8], threads: usize, d: &mut Decoder| {
        // a damaged size may ask for hundreds of megabytes: rightly, but not thousands of times over
        if info(data).is_ok_and(|i| i.width * i.height > 1 << 20) {
            skipped += 1;
            return;
        }
        ran += 1;
        if d.decode(data, &mut frame, threads).is_ok() {
            decoded += 1;
            let (w, h) = (frame.width, frame.height);
            let mut y = vec![0; w * h];
            let mut uv = vec![0; w.div_ceil(2) * 2 * h.div_ceil(2)];
            frame.to_nv12(&mut y, w, &mut uv, w.div_ceil(2) * 2).unwrap();
        }
    };
    for n in 0..24_000 {
        let data = mutate(&mut r, &bases[n % bases.len()]);
        one(&data, 1 + n % 3, if n % 7 == 0 { &mut plain } else { &mut decoder });
    }
    for n in 0..600 {
        let data = mutate(&mut r, &big);
        one(&data, 4 + n % 3, &mut decoder);
    }
    // pure noise after a start of picture
    for n in 0..2000 {
        let mut data = vec![0xff, 0xd8, 0xff];
        data.extend((0..n % 200).map(|_| r.next() as u8));
        one(&data, 1, &mut decoder);
    }
    println!("{ran} damaged copies decoded or refused without a panic ({decoded} gave a picture), {skipped} too large");
    assert!(ran >= 20_000 && decoded > 5_000, "{ran} {decoded}");
}

/// Writes the encoder's pictures to the folder in MJPEG_DUMP, for ffmpeg to judge.
#[test]
#[ignore = "used by scripts/judge.py"]
fn dump_corpus() {
    let dir = std::path::PathBuf::from(std::env::var("MJPEG_DUMP").expect("MJPEG_DUMP"));
    for (name, layout, e) in corpus() {
        std::fs::write(dir.join(format!("{name}_{layout:?}_r{}_s{}_w{}.jpg", e.restart, u8::from(e.separate), u8::from(e.wide))), e.make().jpeg).unwrap();
    }
}

/// Writes a 1920 by 1080 4:2:2 picture with a restart at every row of MCUs, and one without, for timing.
#[test]
#[ignore = "used by scripts/speed.py"]
fn dump_large() {
    let dir = std::path::PathBuf::from(std::env::var("MJPEG_DUMP").expect("MJPEG_DUMP"));
    for (name, restart) in [("restart", 120), ("norestart", 0)] {
        let mut e = Enc::layout(1920, 1080, Layout::Yuv422);
        e.restart = restart;
        e.step = 6;
        std::fs::write(dir.join(format!("{name}.mjpg")), e.make().jpeg.repeat(20)).unwrap();
    }
}
