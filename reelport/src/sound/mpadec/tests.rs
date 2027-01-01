use super::*;
use crate::mutate::{S64, S64_MPA};
use crate::sound::mpa::mpa_header;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n.max(1) as u64) as usize
    }
}

fn frames(d: &[u8]) -> Vec<&[u8]> {
    let (mut i, mut out) = (0, Vec::new());
    while i + 4 <= d.len() {
        let Some(h) = mpa_header(&d[i..]) else {
            i += 1;
            continue;
        };
        let end = (i + h.size).min(d.len());
        out.push(&d[i..end]);
        i = end;
    }
    out
}

fn all(d: &[u8], channels: u32) -> Vec<f32> {
    let (mut dec, mut out) = (Decoder::new(channels), Vec::new());
    for f in frames(d) {
        dec.decode(f, &mut out);
    }
    out
}

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!("{}/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

/// Every pair has one code, and no run of bits is without one.
#[test]
fn the_code_tables_are_whole() {
    let whole = |list: &[u16]| list.iter().map(|e| 1u64 << (32 - (e >> 8))).sum::<u64>() == 1 << 32;
    for (n, list) in tables::CODES {
        let mut pairs: Vec<u16> = list.iter().map(|e| e & 0xFF).collect();
        pairs.sort_unstable();
        pairs.dedup();
        assert_eq!((list.len(), pairs.len(), whole(list)), (n * n, n * n, true), "a table of {n}");
    }
    assert!(whole(&tables::FOURS) && !whole(&tables::FOURS[1..]));
}

/// Frames that no encoder at hand writes, made to use what the standard allows: every code table, mixed blocks and
/// runs of short ones, each window's own gain, shared scale factors, middle/side and intensity stereo between
/// channels of different block types, the bit reservoir to its last octet; layers I and II with joint stereo and
/// every number of levels. Every 7th sample is what FFmpeg's float decoders give.
#[test]
fn odd_frames_sound_as_they_should() {
    for (name, channels) in [
        ("s64-odd-48.mp3", 1),
        ("s64-odd-44.mp3", 2),
        ("s64-odd-22.mp3", 2),
        ("s64-odd-8.mp3", 1),
        ("s64-odd.mp1", 2),
        ("s64-odd.mp2", 2),
        ("s64-odd-lsf.mp2", 2),
    ] {
        let got = all(&fixture(name), channels);
        let want: Vec<f32> = fixture(&format!("{name}.f32")).as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect();
        assert_eq!(got.len().div_ceil(7), want.len(), "{name}");
        let off = got.iter().step_by(7).zip(&want).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max);
        let loud = want.iter().map(|v| v.abs()).fold(0f32, f32::max);
        assert!(loud > 0.05 && off < 4e-5, "{name}: {off} off, {loud} loud");
    }
}

/// MPEG-2's intensity stereo: a place says how much quieter one side is (the left for odd ones), and the highest a
/// scale factor of its length can say (7 here) that there is no intensity: the right channel stays silent. FFmpeg
/// takes that one for a place too; Windows' decoder and the standard don't.
#[test]
fn the_highest_place_means_no_intensity_stereo() {
    let s = all(&fixture("s64-places.mp3"), 2);
    let loud = |place: usize, c: usize| {
        let from = 576 * (2 + 4 * place);
        s[from * 2..(from + 3 * 576) * 2].iter().skip(c).step_by(2).map(|v| (*v as f64).powi(2)).sum::<f64>().sqrt()
    };
    let full = loud(0, 0);
    for place in 0..8 {
        let down = 2f64.powf(-((place as f64 + 1.0) / 2.0).floor() / 4.0);
        let want = if place == 7 { (1.0, 0.0) } else if place % 2 == 1 { (down, 1.0) } else { (1.0, down) };
        let got = (loud(place, 0) / full, loud(place, 1) / full);
        assert!((got.0 - want.0).abs() < 1e-4 && (got.1 - want.1).abs() < 1e-4, "place {place}: {got:?}, not {want:?}");
    }
}

/// A start in the middle of a file (a seek) is silent while the frames reach back for data that wasn't read, and the
/// same as playing through from there on.
#[test]
fn a_start_in_the_middle_catches_up() {
    let d = S64[17];
    let (f, whole) = (frames(d), all(d, 2));
    let (mut dec, mut out) = (Decoder::new(2), Vec::new());
    for x in &f[..4] {
        dec.decode(x, &mut out);
    }
    dec.flush();
    out.clear();
    let from = 3;
    for x in &f[from..] {
        dec.decode(x, &mut out);
    }
    let (now, then) = (&out[..], &whole[whole.len() - out.len()..]);
    let same = now.iter().zip(then).rposition(|(a, b)| (a - b).abs() > 1e-6).map_or(0, |i| i / 2 / 1152 + 1);
    assert!((1..=4).contains(&same), "the same from frame {same} after the start");
}

/// Fewer or more channels than the stream said: one is played on both sides, two are mixed.
#[test]
fn a_change_of_channels_keeps_the_streams_count() {
    let (mono, stereo) = (all(S64_MPA[1], 1), all(S64_MPA[1], 2));
    assert_eq!(stereo.len(), mono.len() * 2);
    assert!(stereo.chunks(2).zip(&mono).all(|(s, m)| s[0] == *m && s[1] == *m));
    let (two, one) = (all(S64_MPA[0], 2), all(S64_MPA[0], 1));
    assert!(two.chunks(2).zip(&one).all(|(s, m)| ((s[0] + s[1]) / 2.0 - m).abs() < 1e-6));
}

/// Damaged frames (octets changed, cut short) give a frame of sound or nothing, never a crash or a number that isn't one.
#[test]
fn damage_never_stops_it() {
    let mut rng = Rng(0x0350_0000_0000_0007);
    let sources: Vec<Vec<u8>> = ["s64-odd-48.mp3", "s64-odd-44.mp3", "s64-odd-22.mp3", "s64-odd.mp1", "s64-odd.mp2"].iter().map(|n| fixture(n)).collect();
    let mut changed = 0;
    for round in 0..400 {
        let src = &sources[round % sources.len()];
        let (mut dec, mut out, clean) = (Decoder::new(1 + (round as u32 & 1)), Vec::new(), all(src, 1 + (round as u32 & 1)));
        for f in frames(src) {
            let mut f = f.to_vec();
            for _ in 0..rng.below(6) {
                let at = 4 + rng.below(f.len() - 4);
                f[at] = rng.below(256) as u8;
            }
            if rng.below(8) == 0 {
                f.truncate(4 + rng.below(f.len() - 4));
            }
            dec.decode(&f, &mut out);
        }
        assert!(out.iter().all(|v| v.is_finite()) && out.len() == clean.len());
        changed += (out != clean) as usize;
    }
    assert!(changed > 350, "the damage should be heard ({changed} of 400)");
}

/// Windows' own decoder gives the same sound (its MP3 decoder in about 16 bits, 528 samples late).
#[test]
#[cfg(windows)]
fn windows_decoder_gives_the_same_sound() {
    use crate::sound::mf::{Decoder as Mf, Input};
    for d in [S64[17], S64_MPA[0], S64_MPA[1], S64_MPA[2]] {
        let h = mpa_header(frames(d)[0]).unwrap();
        let input = if h.layer == 3 { Input::Mp3 { rate: h.rate, channels: h.channels } } else { Input::Mpa { layer: h.layer, rate: h.rate, channels: h.channels } };
        let (mut w, mut theirs) = (Mf::new(input).unwrap(), crate::sound::Out::default());
        for f in frames(d) {
            w.decode(f, &mut theirs).unwrap();
        }
        w.drain(&mut theirs).unwrap();
        let late = if h.layer == 3 { 528 } else { 0 };
        let ours = &all(d, h.channels)[late * h.channels as usize..];
        let n = ours.len().min(theirs.float.len());
        let off = |k: usize| ours[k..n].iter().zip(&theirs.float).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max);
        assert!(n > ours.len() / 2 && off(0) < 1e-4 && off(2) > 1e-3, "layer {}: {} (one off: {}) over {n}", h.layer, off(0), off(2));
    }
}

/// Speed against Windows' decoder, by turns: REELPORT_MPA=file.mp3 cargo test --release mpa_speed -- --ignored --nocapture
#[test]
#[ignore]
#[cfg(windows)]
fn mpa_speed_beside_windows() {
    use crate::sound::mf::{Decoder as Mf, Input};
    use crate::sound::Out;
    let Ok(path) = std::env::var("REELPORT_MPA") else { return };
    let d = std::fs::read(path).unwrap();
    let f = frames(&d);
    let h = mpa_header(f[f.len() / 2]).unwrap();
    let input = || if h.layer == 3 { Input::Mp3 { rate: h.rate, channels: h.channels } } else { Input::Mpa { layer: h.layer, rate: h.rate, channels: h.channels } };
    let seconds = f.len() as f64 * h.samples as f64 / h.rate as f64;
    let (mut ours, mut theirs) = (Vec::new(), Vec::new());
    let mut out = Out::default();
    for round in 0..22 {
        let own = round % 2 == 0;
        let (mut o, mut w) = (crate::sound::own::Decoder::new(input()).unwrap(), Mf::new(input()).unwrap());
        let t0 = std::time::Instant::now();
        for x in &f {
            out.clear();
            if own { o.decode(x, &mut out) } else { w.decode(x, &mut out) }.unwrap();
        }
        if own { &mut ours } else { &mut theirs }.push(t0.elapsed().as_secs_f64() * 1e3);
    }
    let mid = |v: &mut Vec<f64>| {
        v.sort_by(f64::total_cmp);
        (v[0], v[v.len() / 2])
    };
    let (a, b) = (mid(&mut ours), mid(&mut theirs));
    println!("{seconds:.0} s of layer {}: own best {:.1} ms, middle {:.1}; Windows' best {:.1}, middle {:.1}; {:.2} x", h.layer, a.0, a.1, b.0, b.1, b.1 / a.1);
}
