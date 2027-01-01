use super::*;
use crate::mutate::S64;

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!("{}/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

/// An ADTS stream's frames, and the decoder its first header asks for.
fn frames(d: &[u8]) -> (Decoder, Vec<&[u8]>) {
    let (mut i, mut out) = (0, Vec::new());
    let mut decoder = None;
    while let Some(h) = d.get(i..).and_then(crate::sound::mpa::adts_header) {
        let frame = &d[i + h.header..(i + h.size).min(d.len())];
        decoder.get_or_insert_with(|| {
            let c = crate::sound::aac::parse_config(&crate::sound::aac::with_program(h.config(), frame)).unwrap();
            Decoder::new(rate_index(c.rate), c.program, c.sbr, c.ps)
        });
        out.push(frame);
        i += h.size;
    }
    (decoder.unwrap(), out)
}

fn all(d: &[u8]) -> Vec<f32> {
    let (mut dec, frames) = frames(d);
    let mut out = Vec::new();
    for f in frames {
        let n = dec.decode(f, &mut out);
        assert_eq!(n, FRAME * (1 + dec.twice() as usize));
    }
    out
}

/// Changes half of what each frame but the first two holds.
fn change(d: &mut [u8]) {
    let (mut i, mut n) = (0, 0);
    while let Some(h) = d.get(i..).and_then(crate::sound::mpa::adts_header) {
        if n > 1 {
            d[i + h.header + (h.size - h.header) / 2..i + h.size].iter_mut().for_each(|v| *v ^= 0x55);
        }
        (i, n) = (i + h.size, n + 1);
    }
}

fn random(seed: &mut u32) -> u32 {
    *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
    *seed >> 8
}

/// Every place has one code, and no run of bits is without one; the bands reach the frame's end at every rate.
#[test]
fn the_tables_are_whole() {
    let lists: [(&[u16], usize); 18] = [
        (&pstables::LOUD_TIME, 29), (&pstables::LOUD_BAND, 29), (&pstables::FINE_TIME, 61), (&pstables::FINE_BAND, 61), (&pstables::ALIKE_TIME, 15), (&pstables::ALIKE_BAND, 15),
        (&tables::C1, 81), (&tables::C2, 81), (&tables::C3, 81), (&tables::C4, 81), (&tables::C5, 81), (&tables::C6, 81), (&tables::C7, 64), (&tables::C8, 64),
        (&tables::C9, 169), (&tables::C10, 169), (&tables::C11, 289), (&tables::SCALE, 121),
    ];
    let whole = |list: &[u16]| list.iter().map(|e| 1u64 << (32 - (e >> 9))).sum::<u64>() == 1 << 32;
    for (i, (list, n)) in lists.iter().enumerate() {
        let mut places: Vec<u16> = list.iter().map(|e| e & 511).collect();
        places.sort_unstable();
        places.dedup();
        assert_eq!((list.len(), places.len(), whole(list), whole(&list[1..])), (*n, *n, true, false), "table {}", i + 1);
    }
    for rate in 0..13 {
        for (edges, end) in [(tables::LONG[rate], 1024), (tables::SHORT[rate], 128)] {
            assert!(edges[0] == 0 && edges[edges.len() - 1] == end && edges.windows(2).all(|w| w[0] < w[1] && w[1] % 4 == 0), "rate {rate}");
        }
    }
}

/// Frames no encoder at hand writes, made to use what the format allows: every codebook and escape, every window sequence
/// and grouping, noise shaping filters up to 12 long in both directions, pulses, middle/side and intensity stereo with
/// both signs. Every 7th sample is what FFmpeg's float decoder gives. Control: a frame with octets changed is not.
#[test]
fn odd_frames_sound_as_they_should() {
    for (name, channels) in [("s64-odd-48.aac", 2), ("s64-odd-96.aac", 2), ("s64-odd-22.aac", 2), ("s64-odd-8.aac", 1), ("s64-pce.aac", 8)] {
        let want: Vec<f32> = fixture(&format!("{name}.f32")).as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
        let loud = want.iter().map(|v| v.abs()).fold(0f32, f32::max);
        let off = |d: &[u8]| {
            let got = all(d);
            assert_eq!(got.len().div_ceil(7), want.len(), "{name}");
            got.iter().step_by(7).zip(&want).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max) / loud
        };
        let mut d = fixture(name);
        assert_eq!(frames(&d).0.channels(), channels, "{name}");
        assert!(off(&d) < 4e-6, "{name}: {} off", off(&d));
        change(&mut d);
        assert!(off(&d) > 1e-4, "{name}: changed octets made no difference");
    }
}

/// HE-AAC: a pair with SBR, and one channel with SBR and parametric stereo, made with what the format allows (every kind of
/// time grid, joint and apart, sines, flattening, each way of giving the sides' loudness and likeness). Every 7th sample is
/// what FFmpeg's float decoder gives, but for the first two frames of the second: FFmpeg fades its stereo in from
/// silence. Control: octets changed where SBR's data stands.
#[test]
fn he_aac_sounds_as_it_should() {
    for (name, from) in [("s64-he.aac", 0), ("s64-he2.aac", 2 * 4096)] {
        let want: Vec<f32> = fixture(&format!("{name}.f32")).as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
        let loud = want.iter().map(|v| v.abs()).fold(0f32, f32::max);
        let off = |d: &[u8]| {
            let got = all(d);
            assert_eq!(got.len().div_ceil(7), want.len(), "{name}");
            got.iter().step_by(7).zip(&want).skip(from / 7 + 1).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max) / loud
        };
        let mut d = fixture(name);
        assert!(off(&d) < 1e-5, "{name}: {} off", off(&d));
        let (mut i, mut n) = (0, 0);
        while let Some(h) = d.get(i..).and_then(crate::sound::mpa::adts_header) {
            if n > 1 {
                d[i + h.size - 12..i + h.size - 8].iter_mut().for_each(|v| *v ^= 0x55);
            }
            (i, n) = (i + h.size, n + 1);
        }
        assert!(off(&d) > 1e-3, "{name}: changed octets made no difference");
    }
}

/// The rate and the channels settle: SBR and stereo that show up in time change them, those that come after `settle` are left
/// out; one channel whose header hasn't come plays on two.
#[test]
fn the_format_settles() {
    let d = fixture("s64-he2.aac");
    let (_, f) = frames(&d);
    let make = |sbr, ps| Decoder::new(6, program(1), sbr, ps);
    let mut out = Vec::new();
    let mut dec = make(false, false);
    assert!((dec.channels(), dec.mask(), dec.twice(), dec.may_change()) == (1, 4, false, true));
    dec.decode(f[0], &mut out);
    assert!((dec.channels(), dec.mask(), dec.twice(), dec.may_change(), out.len()) == (2, 3, true, false, 4096));
    // said beforehand
    let dec = make(true, true);
    assert!((dec.channels(), dec.twice(), dec.may_change()) == (2, true, false));
    // settled before anything came: the core alone
    let mut dec = make(false, false);
    dec.settle();
    out.clear();
    dec.decode(f[0], &mut out);
    assert!((dec.channels(), dec.twice(), out.len()) == (1, false, 1024));
    // joined where no header stands: on two sides from the start, the same until the header comes
    let mut dec = make(false, false);
    out.clear();
    dec.decode(f[1], &mut out);
    assert!((dec.channels(), dec.twice(), dec.may_change(), out.len()) == (1, true, true, 2048));
    dec.settle();
    out.clear();
    dec.decode(f[2], &mut out);
    assert!(out.len() == 4096 && dec.mask() == 3 && out.as_chunks::<2>().0.iter().all(|s| s[0] == s[1]) && out.iter().any(|v| *v != 0.0));
    out.clear();
    for f in &f[..4] {
        dec.decode(f, &mut out);
    }
    assert!(out.len() == 4 * 4096 && out[3 * 4096..].as_chunks::<2>().0.iter().any(|s| (s[0] - s[1]).abs() > 1e-3));
}

/// Each channel configuration's elements feed the speakers they should, and a program config element's do.
#[test]
fn channels_go_to_their_speakers() {
    for (configuration, mask) in [(1, 0x4), (2, 0x3), (3, 0x7), (4, 0x107), (5, 0x37), (6, 0x3F), (7, 0x63F), (11, 0x70F), (12, 0x63F)] {
        assert_eq!(Decoder::new(3, program(configuration), false, false).mask(), mask, "configuration {configuration}");
    }
    assert!(program(0).is_empty() && program(8).is_empty() && program(14).is_empty());
    let d = fixture("s64-pce.aac");
    let (dec, f) = frames(&d);
    assert_eq!(dec.mask(), 0x63F);
    // cut short, or two pairs for the same speakers: none
    let bits: Vec<u8> = f[0].windows(2).take(12).map(|w| w[0] << 3 | w[1] >> 5).collect();
    assert_eq!(program_at(&bits, 0).unwrap().len(), 5);
    assert!(program_at(&bits[..5], 0).is_none());
}

/// Streams come out as from Windows' decoder: FFmpeg's encoder's, and made-up ones (without pulses where a band has no
/// numbers: nothing says how loud those are, and Windows' decoder and FFmpeg's don't agree). Control: changed octets.
#[test]
#[cfg_attr(not(windows), ignore = "beside Windows' own AAC decoder")]
fn streams_sound_as_from_windows_decoder() {
    use crate::sound::{mf, Out};
    let apart = |d: &[u8], own: &[f32]| {
        let h = crate::sound::mpa::adts_header(d).unwrap();
        let input = mf::Input::Aac { config: h.config(), rate: h.rate, channels: h.channel_config as u32 };
        let mut windows = mf::Decoder::new(input).unwrap();
        let mut out = Out::default();
        for f in frames(d).1 {
            windows.decode(f, &mut out).unwrap();
        }
        windows.drain(&mut out).unwrap();
        assert!(out.float.len().abs_diff(own.len()) <= 4096 && own.len() > 1000, "{} and {}", out.float.len(), own.len());
        let (mut noise, mut sound) = (0f64, 0f64);
        for (a, b) in own.iter().zip(&out.float) {
            noise += (*a as f64 - *b as f64).powi(2);
            sound += (*b as f64).powi(2);
        }
        10.0 * (sound / noise.max(1e-30)).log10()
    };
    for (name, d) in [("s64.aac", S64[15].to_vec()), ("s64-odd-48.aac", fixture("s64-odd-48.aac")), ("s64-odd-22.aac", fixture("s64-odd-22.aac"))] {
        let db = apart(&d, &all(&d));
        println!("{name}: {db:.1} dB of signal to difference against Windows' decoder");
        assert!(db > 100.0, "{name}: {db}");
        let mut x = d.clone();
        change(&mut x);
        assert!(apart(&d, &all(&x)) < 60.0, "{name}: changed octets made no difference");
    }
}

/// HE-AAC beside Windows' decoder: the same rate, channels, length and (SBR) sound. The stereo fixture goes through all six
/// ways to say how alike the sides are, three of which Windows' decoder mixes as the other three: its sound is held
/// against FFmpeg's in `he_aac_sounds_as_it_should`.
#[test]
#[cfg_attr(not(windows), ignore = "beside Windows' own AAC decoder")]
fn he_aac_sounds_as_from_windows_decoder() {
    use crate::sound::{mf, Out};
    for name in ["s64-he.aac", "s64-he2.aac"] {
        let d = fixture(name);
        let h = crate::sound::mpa::adts_header(&d).unwrap();
        let mut windows = mf::Decoder::new(mf::Input::Aac { config: h.config(), rate: h.rate, channels: h.channel_config as u32 }).unwrap();
        let mut out = Out::default();
        for f in frames(&d).1 {
            windows.decode(f, &mut out).unwrap();
        }
        windows.drain(&mut out).unwrap();
        let (own, theirs) = (all(&d), &out.float);
        assert_eq!((windows.rate, windows.channels, theirs.len()), (2 * h.rate, 2, own.len()), "{name}");
        if name == "s64-he2.aac" {
            continue;
        }
        // (`late`: the control, one of the two a sample behind)
        let apart = |side: usize, late: usize| {
            let (mut n, mut s) = (0f64, 0f64);
            for i in 4000..own.len() / 2 - 1 {
                let (a, b) = (own[2 * i + side] as f64, theirs[2 * (i - late) + side] as f64);
                (n, s) = (n + (a - b) * (a - b), s + a * a);
            }
            10.0 * (s / n.max(1e-30)).log10()
        };
        for side in 0..2 {
            assert!(apart(side, 0) > 115.0 && apart(side, 1) < 40.0, "side {side}: {:.1} dB, a sample late {:.1}", apart(side, 0), apart(side, 1));
        }
    }
}

/// A start in the middle (a seek) is the same as playing through from its second frame on.
#[test]
fn a_start_in_the_middle_catches_up() {
    let d = fixture("s64-odd-48.aac");
    let whole = all(&d);
    let (mut dec, f) = frames(&d);
    let mut out = Vec::new();
    for x in &f[..3] {
        dec.decode(x, &mut out);
    }
    dec.flush();
    out.clear();
    for x in &f[6..] {
        dec.decode(x, &mut out);
    }
    let from = FRAME * 2;
    assert!(out[..from] != whole[6 * from..7 * from]);
    assert!(out[from..].iter().zip(&whole[7 * from..]).all(|(a, b)| (a - b).abs() < 1e-9));
}

/// Damage: changed, cut and made-up frames give whole frames of finite sound that is never louder than sound gets.
#[test]
fn damaged_frames_are_quiet_and_harmless() {
    let mut seed = 77;
    let mut broken = 0;
    for name in ["s64-odd-48.aac", "s64-odd-22.aac", "s64-odd-8.aac", "s64-pce.aac", "s64-he.aac", "s64-he2.aac"] {
        let d = fixture(name);
        let (mut dec, f) = frames(&d);
        for round in 0..1500 {
            let mut x = f[random(&mut seed) as usize % f.len()].to_vec();
            match round % 3 {
                0 => {
                    for _ in 0..1 + random(&mut seed) % 4 {
                        let at = random(&mut seed) as usize % x.len();
                        x[at] ^= 1 << (random(&mut seed) % 8);
                    }
                }
                1 => x.truncate(random(&mut seed) as usize % x.len()),
                _ => x.iter_mut().for_each(|v| *v = random(&mut seed) as u8),
            }
            let mut out = Vec::new();
            dec.decode(&x, &mut out);
            assert_eq!(out.len(), FRAME * (1 + dec.twice() as usize) * dec.channels());
            let loud = out.iter().fold(0f32, |m, v| if v.is_finite() { m.max(v.abs()) } else { f32::INFINITY });
            assert!(loud < 64.0, "{name}, round {round}: {loud}");
            broken += (loud == 0.0) as u32;
        }
    }
    assert!(broken > 100, "{broken} silent frames");
}

/// What is built for AVX2 gives the same as the plain build, to the bit.
#[test]
fn the_wide_build_gives_the_same() {
    let mut seed = 7;
    let mut noise = |n: usize| (0..n).map(|_| random(&mut seed) as i32 as f32 / 2f32.powi(31)).collect::<Vec<f32>>();
    if !sbr::wide() {
        return;
    }
    for n in [256, 2048] {
        let mut t = Imdct::new(n);
        let x = noise(n / 2);
        let [a, b] = [true, false].map(|wide| {
            let mut y = vec![0f32; n / 2];
            t.wide = wide;
            t.run(&x, &mut y);
            y
        });
        assert!(a == b && a.iter().any(|v| *v != 0.0), "a transform of {n}");
    }
    sbr::same_both_ways(&noise(3 * 2 * 64 * sbr::SLOTS));
    let x = noise(6 * 2 * 64 * sbr::SLOTS);
    ps::same_both_ways(&x);
}
