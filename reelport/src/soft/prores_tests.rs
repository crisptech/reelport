//! Tests of the ProRes decoder. The fixtures p64-*.mov were made with FFmpeg's encoder (150 x 70 422 HQ, 162 x 50 proxy
//! with slices of two macroblocks, 98 x 50 4444 with 16-bit alpha, 64 x 34 4444 XQ with 8-bit alpha, 96 x 70 interlaced
//! both ways); each .yuv is the first picture as FFmpeg 9.0.1 decodes it (4:2:2 in 10 bits, 4:4:4 in 12). FFmpeg's
//! transform is one of whole numbers, so a sample may differ by one level.

use super::*;

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").join(name)).unwrap()
}

/// The pictures of a fixture.
fn pictures(name: &str) -> Vec<Vec<u8>> {
    let mut r = std::io::Cursor::new(fixture(name));
    let (mut dm, video) = crate::demux::Demuxer::open(&mut r).unwrap();
    assert_eq!(video.codec, crate::demux::Codec::Prores);
    let mut out = Vec::new();
    let mut buf = Vec::new();
    while dm.next(&mut r, &mut buf).unwrap().is_some() {
        out.push(std::mem::take(&mut buf));
    }
    out
}

/// FFmpeg's planes: samples, and how many a line of each has.
fn planes(name: &str, w: usize, h: usize, c444: bool) -> [(Vec<u16>, usize); 3] {
    let d: Vec<u16> = fixture(name).as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b)).collect();
    let cw = if c444 { w } else { w.div_ceil(2) };
    assert_eq!(d.len(), (w + 2 * cw) * h);
    [(d[..w * h].to_vec(), w), (d[w * h..][..cw * h].to_vec(), cw), (d[(w + cw) * h..].to_vec(), cw)]
}

/// The colours halved across (1 2 1 around the even columns) as numbers yet to be divided by four.
fn halved((p, w): &(Vec<u16>, usize)) -> (Vec<u32>, usize) {
    let at = |r: &[u16], x: isize| r[x.clamp(0, r.len() as isize - 1) as usize] as u32;
    let v = p.chunks_exact(*w).flat_map(|r| (0..w.div_ceil(2) as isize).map(|x| at(r, 2 * x - 1) + 2 * at(r, 2 * x) + at(r, 2 * x + 1)).collect::<Vec<_>>());
    (v.collect(), w.div_ceil(2))
}

/// The largest difference and the mean one.
fn apart(a: &[f64], b: &[f64]) -> (f64, f64) {
    assert_eq!(a.len(), b.len());
    let d: Vec<f64> = a.iter().zip(b).map(|(a, b)| (a - b).abs()).collect();
    (d.iter().copied().fold(0.0, f64::max), d.iter().sum::<f64>() / d.len() as f64)
}

/// What FFmpeg's picture gives in 4:2:0, 10 bits (not rounded).
fn expected(name: &str, w: usize, h: usize, c444: bool) -> Vec<f64> {
    let p = planes(name, w, h, c444);
    let down = if c444 { 4.0 } else { 1.0 };
    let mut out: Vec<f64> = p[0].0.iter().map(|&v| v as f64 / down).collect();
    for c in &p[1..] {
        let (v, cw, k) = if c444 {
            let (v, cw) = halved(c);
            (v, cw, 4.0)
        } else {
            (c.0.iter().map(|&v| v as u32).collect(), c.1, 1.0)
        };
        for y in 0..h.div_ceil(2) {
            let (a, b) = (2 * y * cw, (2 * y + 1).min(h - 1) * cw);
            out.extend((0..cw).map(|x| (v[a + x] + v[b + x]) as f64 / (2.0 * k * down)));
        }
    }
    out
}

fn samples(d: &[u8]) -> Vec<f64> {
    d.as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b) as f64).collect()
}

const WHOLE: [(&str, usize, usize, bool, u8); 4] = [("p64-422", 150, 70, false, 0), ("p64-proxy", 162, 50, false, 0), ("p64-4444", 98, 50, true, 2), ("p64-a8", 64, 34, true, 1)];

#[test]
fn pictures_are_as_ffmpeg_decodes_them() {
    for (name, w, h, c444, alpha) in WHOLE {
        let d = &pictures(&format!("{name}.mov"))[0];
        let i = info(d).unwrap();
        assert_eq!((i.width, i.height, i.c444, i.interlace, i.alpha), (w, h, c444, 0, alpha), "{name}");
        let want = expected(&format!("{name}.yuv"), w, h, c444);
        for (avx, threads) in [(true, 1), (true, 3), (false, 1)] {
            let mut dec = Decoder::new();
            dec.avx &= avx;
            let mut out = Vec::new();
            assert_eq!(dec.decode(d, &mut out, threads), Ok(0), "{name}");
            assert_eq!(out.len(), size(w, h));
            let got = samples(&out);
            // (a colour of 4444 is made of six samples, each rounded once here and held to 4 to 1019; FFmpeg lets 12 bits reach 1023)
            let (luma, colour) = (apart(&got[..w * h], &want[..w * h]), apart(&got[w * h..], &want[w * h..]));
            println!("{name} avx {avx} threads {threads}: luma {luma:.3?} colour {colour:.3?}");
            assert!(luma.0 <= 1.0 && luma.1 < 0.3 && colour.0 <= if c444 { 2.5 } else { 1.5 } && colour.1 < 0.3, "{name}: {luma:?} {colour:?}");
        }
    }
}

#[test]
fn threads_and_vectors_give_the_same_picture() {
    // a picture large enough for threads: the small one's slices, over and over
    let one = &pictures("p64-422.mov")[0];
    let big = tiled(one, 60, 40);
    let mut plain = Decoder::new();
    plain.avx = false;
    let (mut a, mut b, mut c) = (Vec::new(), Vec::new(), Vec::new());
    assert_eq!(plain.decode(&big, &mut a, 1), Ok(0));
    assert_eq!(Decoder::new().decode(&big, &mut b, 1), Ok(0));
    assert_eq!(Decoder::new().decode(&big, &mut c, 7), Ok(0));
    assert!(a == b, "the vector instructions give other samples");
    assert!(b == c, "threads give other samples");
    // not one colour all over: the check could fail
    assert!(a.iter().collect::<std::collections::HashSet<_>>().len() > 100);
}

/// A picture of `across` by `down` slices of eight macroblocks, each the first slice of `one`.
fn tiled(one: &[u8], across: usize, down: usize) -> Vec<u8> {
    let h = head(one).unwrap();
    let p = picture(one, h.pictures, &h.info, h.info.height).unwrap();
    let slice = &one[p.starts[0] as usize..p.starts[1] as usize];
    assert_eq!(p.sizes[0], 8);
    let mut d = one[..h.pictures].to_vec();
    d[16..18].copy_from_slice(&((across * 128) as u16).to_be_bytes());
    d[18..20].copy_from_slice(&((down * 16) as u16).to_be_bytes());
    let n = across * down;
    d.push(8 << 3);
    d.extend(((8 + n * (2 + slice.len())) as u32).to_be_bytes());
    d.extend([0, 0, 3 << 4]);
    (0..n).for_each(|_| d.extend((slice.len() as u16).to_be_bytes()));
    (0..n).for_each(|_| d.extend(slice));
    d
}

#[test]
fn fields_go_to_their_lines() {
    for (name, interlace) in [("p64-tff", 1), ("p64-bff", 2)] {
        let d = &pictures(&format!("{name}.mov"))[0];
        assert_eq!(info(d).unwrap().interlace, interlace);
        let (w, h) = (96, 70);
        let want = planes(&format!("{name}.yuv"), w, h, false);
        // longer lines than the picture's: what is beside it stays
        let mut p = [vec![7u8; 112 * h], vec![7u8; 56 * h], vec![7u8; 56 * h]];
        let [y, u, v] = &mut p;
        assert_eq!(Decoder::new().decode_fields(d, [(y, 112), (u, 56), (v, 56)], 2), Ok(0));
        for (c, (p, (want, n))) in p.iter().zip(&want).enumerate() {
            let stride = if c == 0 { 112 } else { 56 };
            let got: Vec<f64> = p.chunks_exact(stride).flat_map(|r| r[..*n].iter().map(|&v| v as f64 * 4.0)).collect();
            let want: Vec<f64> = want.iter().map(|&v| v as f64).collect();
            let (most, mean) = apart(&got, &want);
            println!("{name} plane {c}: most {most} mean {mean:.3}");
            assert!(most <= 4.0 && mean < 1.6, "{name} plane {c}: {most} {mean}");
            // the two bits less don't darken or brighten the picture
            let sum = |v: &[f64]| v.iter().sum::<f64>() / v.len() as f64;
            assert!((sum(&got) - sum(&want)).abs() < 0.15, "{name} plane {c}");
            assert!(p.chunks_exact(stride).all(|r| r[*n..].iter().all(|&v| v == 7)));
        }
        // the two kinds are not mistaken for each other
        assert!(Decoder::new().decode(d, &mut Vec::new(), 1).is_err());
    }
    let d = &pictures("p64-422.mov")[0];
    let mut p = vec![0u8; 150 * 70];
    let (a, b) = (&mut vec![0u8; 75 * 70], &mut vec![0u8; 75 * 70]);
    assert!(Decoder::new().decode_fields(d, [(&mut p, 150), (a, 75), (b, 75)], 1).is_err());
    let d = &pictures("p64-tff.mov")[0];
    assert!(Decoder::new().decode_fields(d, [(&mut p, 96), (a, 48), (&mut b[..48 * 69], 48)], 1).is_err(), "a plane too small");
}

#[test]
fn matroska_leaves_out_the_first_eight_octets() {
    let (a, b) = (pictures("p64-422.mov"), pictures("p64.mkv"));
    assert_eq!((a.len(), b.len()), (2, 2));
    for (a, b) in a.iter().zip(&b) {
        assert_eq!(&a[4..8], b"icpf");
        assert_ne!(&b[4..8], b"icpf");
        assert_eq!(info(a), info(b));
        let (mut x, mut y) = (Vec::new(), Vec::new());
        assert_eq!((Decoder::new().decode(a, &mut x, 1), Decoder::new().decode(b, &mut y, 1)), (Ok(0), Ok(0)));
        assert!(x == y);
    }
}

/// Annex A: the transform against one in double precision, on numbers of three spreads, both signs.
#[test]
fn the_transform_is_as_exact_as_annex_a_asks() {
    let c = |k: usize| if k == 0 { std::f64::consts::FRAC_1_SQRT_2 } else { 1.0 };
    let cos: [[f64; 8]; 8] = std::array::from_fn(|x| std::array::from_fn(|u| c(u) * ((2 * x + 1) as f64 * u as f64 * std::f64::consts::PI / 16.0).cos() / 2.0));
    // the two passes one after the other: [row][column] both ways
    let idct = |f: &[[f64; 8]; 8]| -> [[f64; 8]; 8] {
        let t: [[f64; 8]; 8] = std::array::from_fn(|y| std::array::from_fn(|u| (0..8).map(|v| cos[y][v] * f[v][u]).sum()));
        std::array::from_fn(|y| std::array::from_fn(|x| (0..8).map(|u| cos[x][u] * t[y][u]).sum()))
    };
    let fdct = |s: &[[f64; 8]; 8]| -> [[f64; 8]; 8] {
        let t: [[f64; 8]; 8] = std::array::from_fn(|v| std::array::from_fn(|x| (0..8).map(|y| cos[y][v] * s[y][x]).sum()));
        std::array::from_fn(|v| std::array::from_fn(|u| (0..8).map(|x| cos[x][u] * t[v][x]).sum()))
    };
    let w = weights();
    let mut seed = 1u64;
    for (low, high) in [(2048i64, 2047i64), (40, 40), (2400, 2400)] {
        for sign in [1.0, -1.0] {
            let (mut most, mut squares, mut sum, mut n) = (0f64, 0f64, 0f64, 0f64);
            for _ in 0..4000 {
                let s: [[f64; 8]; 8] = std::array::from_fn(|_| {
                    std::array::from_fn(|_| {
                        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                        sign * ((seed >> 33) as i64 % (low + high + 1) - low) as f64 / 8.0
                    })
                });
                let f = fdct(&s).map(|r| r.map(|v| ((v * 4.0).round() / 4.0).clamp(-2048.0, 2047.75)));
                let want = idct(&f);
                // (turned over, and with the weights that are part of the dequantisation: eight times too much there)
                let coefs: [f32; 64] = std::array::from_fn(|i| (f[i % 8][i / 8] * 8.0) as f32 * w[i % 8 * 8 + i / 8]);
                let mut plain = [0u8; 128];
                // SAFETY: eight rows of eight samples
                unsafe { block_plain(&coefs, plain.as_mut_ptr(), 16) };
                #[cfg(target_arch = "x86_64")]
                if std::arch::is_x86_feature_detected!("avx2") {
                    let mut quick = [0u8; 128];
                    // SAFETY: as above, and the instructions are there
                    unsafe { block_avx(&coefs, quick.as_mut_ptr(), 16) };
                    assert_eq!(plain, quick);
                }
                for (i, b) in plain.as_chunks::<2>().0.iter().enumerate() {
                    let got = u16::from_le_bytes(*b) as f64;
                    let want = (want[i / 8][i % 8] * 2.0 + 512.0).clamp(4.0, 1019.0);
                    let e = got - want;
                    (most, squares, sum, n) = (most.max(e.abs()), squares + e * e, sum + e, n + 1.0);
                }
            }
            println!("{low}: most {most:.4} mean square {:.4} mean {:.5}", squares / n, sum / n);
            // rounding alone gives half a level at most, and a mean square of 1/12
            assert!(most < 0.501 && squares / n < 0.0845 && (sum / n).abs() < 0.002);
        }
    }
}

#[test]
fn a_slice_ends_where_its_size_says() {
    let place: [u8; 64] = std::array::from_fn(|k| k as u8);
    let read = |data: &[u8], end: usize| {
        let mut b = [[0f32; 64]; 1];
        (coefficients(data, 0, end, &mut b, &[1.0; 64], &place), b[0][1..].iter().any(|&x| x != 0.0))
    };
    // the first coefficient alone (six bits), then the end; up to three octets of zeros may fill it up
    for end in 1..=4 {
        assert_eq!(read(&[0x80, 0, 0, 0, 0xff, 0xff], end), (true, false), "{end}");
    }
    // a code that begins inside and ends outside is damage, and nothing of it is kept
    assert_eq!(read(&[0x83, 0xff, 0xff], 1), (false, false));
    assert!(read(&[0x83, 0xff, 0xff], 3).1);
}

#[test]
fn quantisers_go_up_by_four_above_128() {
    assert_eq!([1, 2, 127, 128, 129, 130, 224].map(qscale), [1, 2, 127, 128, 132, 136, 512]);
}

#[test]
fn codes_are_read_as_the_tables_say() {
    // written the way 7.1.1.1 tells it
    fn write(c: Code, n: u64) -> (u64, u32) {
        let first = (c.rice as u64) << c.k;
        if n < first {
            let q = (n >> c.k) as u32;
            return (1 << c.k | (n & ((1 << c.k) - 1)), q + 1 + c.k);
        }
        let m = n - first + (1 << c.exp);
        let q = m.ilog2() - c.exp;
        (m, c.rice + 2 * q + c.exp + 1)
    }
    for c in DC.iter().chain(&RUN).chain(&LEVEL).chain(&[golomb(5)]) {
        for n in (0..5000).chain([65535, 1 << 20]) {
            let (bits, len) = write(*c, n);
            let v = bits << (64 - len) | (u64::MAX >> len);
            assert_eq!(c.read(v), Some((n as u32, len)));
        }
        assert_eq!(c.read(0), None);
        assert_eq!(c.read(1), None);
    }
    assert_eq!([0, 1, 2, 3, 4].map(signed), [0, -1, 1, -2, 2]);
}

#[test]
fn damage_is_counted_and_never_reads_outside() {
    let d = &pictures("p64-422.mov")[0];
    let f = &pictures("p64-tff.mov")[0];
    let mut out = Vec::new();
    let mut dec = Decoder::new();
    // cut short anywhere: an error or damaged slices, and whole again after it
    let mut counted = 0;
    for n in (0..d.len()).step_by(37) {
        match dec.decode(&d[..n], &mut out, 1) {
            Ok(0) => panic!("{n} of {} octets passed for a whole picture", d.len()),
            Ok(_) => counted += 1,
            Err(_) => assert!(n < 200, "{n}"),
        }
    }
    assert!(counted > 100);
    assert_eq!(dec.decode(d, &mut out, 1), Ok(0));
    // octets changed at random, headers too
    let mut seed = 3u64;
    let mut next = |n: usize| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (seed >> 33) as usize % n
    };
    let (mut y, mut u, mut v) = (vec![0u8; 96 * 70], vec![0u8; 48 * 70], vec![0u8; 48 * 70]);
    for k in 0..3000 {
        for (which, d) in [d, f].into_iter().enumerate() {
            let mut d = d.clone();
            for _ in 0..1 + next(4) {
                let at = if k % 3 == 0 { next(60) } else { next(d.len()) };
                d[at] = next(256) as u8;
            }
            // (a header may say any size: such pictures are taken only when they are small)
            if info(&d).is_ok_and(|i| i.width * i.height < 1 << 20) {
                if which == 0 {
                    let _ = dec.decode(&d, &mut out, 2);
                } else {
                    let _ = dec.decode_fields(&d, [(&mut y, 96), (&mut u, 48), (&mut v, 48)], 2);
                }
            }
        }
    }
    // the parts of a header the format doesn't define
    for (at, value) in [(11, 2), (20, 0x40), (20, 0x8c), (25, 3), (9, 10)] {
        let mut x = d.clone();
        x[at] = value;
        assert!(info(&x).is_err(), "octet {at} = {value}");
    }
}

/// Milliseconds a picture of the file REELPORT_BENCH, by threads: run by hand (`--ignored speed --nocapture`).
#[test]
#[ignore = "a measurement"]
fn speed() {
    let path = std::env::var("REELPORT_BENCH").expect("REELPORT_BENCH names a file");
    let mut r = std::fs::File::open(path).unwrap();
    let (mut dm, _) = crate::demux::Demuxer::open(&mut r).unwrap();
    let mut pics = Vec::new();
    while pics.len() < 60 {
        let mut buf = Vec::new();
        if dm.next(&mut r, &mut buf).unwrap().is_none() {
            break;
        }
        pics.push(buf);
    }
    let i = info(&pics[0]).unwrap();
    let cw = i.width.div_ceil(2);
    let (mut out, mut y, mut u, mut v) = (Vec::new(), vec![0u8; i.width * i.height], vec![0u8; cw * i.height], vec![0u8; cw * i.height]);
    let mut dec = Decoder::new();
    for threads in [1, 2, 4, 8, 1, 2, 4, 8] {
        let t = std::time::Instant::now();
        for p in &pics {
            let done = if i.interlace == 0 { dec.decode(p, &mut out, threads) } else { dec.decode_fields(p, [(&mut y, i.width), (&mut u, cw), (&mut v, cw)], threads) };
            assert_eq!(done, Ok(0));
        }
        println!("{threads} threads: {:.2} ms", t.elapsed().as_secs_f64() * 1000.0 / pics.len() as f64);
    }
}
