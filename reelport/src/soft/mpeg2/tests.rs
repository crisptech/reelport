//! Tests of the MPEG-2 decoder. The fixtures m64-fields, m64-mixed (4:2:0) and m64-tall (4:2:2) are random valid streams
//! with what FFmpeg's encoder never writes: field pictures (alone, and mixed with frame pictures), 16x8 and dual prime
//! predictions, concealment vectors, skipped macroblocks, several slices a row, both coefficient tables and scans,
//! matrices sent in the stream. Each .yuv holds the pictures FFmpeg 9.0.1 decodes from it with its exact transform
//! (`-idct faani`). m64-old is MPEG-1 by FFmpeg's encoder, as a system stream with sound, in Matroska and in MP4.

use super::*;
use crate::demux::Demuxer;
use crate::flags;
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").join(name)
}

/// The access units of a file's video, in the stream's order.
fn units(name: &str) -> Vec<Vec<u8>> {
    let mut f = std::fs::File::open(fixture(name)).expect(name);
    let (mut d, _) = Demuxer::open_choice(&mut f, None).expect(name);
    let mut out = Vec::new();
    loop {
        let mut buf = Vec::new();
        if d.next(&mut f, &mut buf).expect(name).is_none() {
            return out;
        }
        out.push(buf);
    }
}

/// The visible part of every picture, planar as the file codes it (4:2:0 or 4:2:2), in the order shown, and how many
/// were damaged.
fn decoded(units: &[Vec<u8>], threads: usize) -> (Vec<Vec<u8>>, u64) {
    let Some(seq) = units.iter().find_map(|u| mpeg2::sequence_in(u)) else { return Default::default() };
    let Ok(mut dec) = Decoder::new(&seq, 4) else { return Default::default() };
    dec.threads = threads;
    let mut parser = mpeg2::Parser::default();
    let (mut older, mut newer): (Option<u32>, Option<u32>) = (None, None);
    let mut out = Vec::new();
    let take = |dec: &mut Decoder, id: u32| {
        let (w, h) = (dec.visible.2 as usize, dec.visible.3 as usize);
        let f = dec.frame(id).unwrap();
        let tall = f.chroma_height == f.height;
        let mut v = Vec::new();
        for i in 0..3 {
            let (p, s) = f.plane(i);
            let (pw, ph) = if i == 0 { (w, h) } else { (w.div_ceil(2), if tall { h } else { h.div_ceil(2) }) };
            (0..ph).for_each(|y| v.extend_from_slice(&p[y * s..][..pw]));
        }
        v
    };
    for u in units {
        let Ok(f) = parser.frame(u) else { continue };
        let (Some(s), false) = (parser.seq.clone(), f.pictures.is_empty()) else { continue };
        let kind = f.coding_type();
        if kind != mpeg2::I && newer.is_none() || kind == mpeg2::B && older.is_none() {
            continue;
        }
        let id = dec.acquire().expect("a surface");
        for p in &f.pictures {
            let (forward, backward) = match p.header.coding_type {
                mpeg2::I => (None, None),
                mpeg2::P => (newer.or(Some(id)), None),
                _ => (older, newer),
            };
            // (a damaged header may say another size: an error)
            let _ = dec.decode(&s, p, u, id, forward, backward);
        }
        if kind == mpeg2::B {
            out.push(take(&mut dec, id));
            dec.release(id);
        } else {
            if let Some(o) = older.take() {
                dec.release(o);
            }
            older = newer.replace(id);
            if let Some(o) = older {
                out.push(take(&mut dec, o));
            }
        }
    }
    if let Some(n) = newer {
        out.push(take(&mut dec, n));
    }
    (out, dec.damaged)
}

/// Samples that differ, and the most any does.
fn apart(a: &[u8], b: &[u8]) -> (usize, u8) {
    assert_eq!(a.len(), b.len());
    a.iter().zip(b).fold((0, 0), |(n, worst), (&x, &y)| (n + (x != y) as usize, worst.max(x.abs_diff(y))))
}

const FILES: [(&str, &str, usize); 6] =
    [("m64-fields.vob", "m64-fields.yuv", 5), ("m64-mixed.vob", "m64-mixed.yuv", 6), ("m64-tall.vob", "m64-tall.yuv", 6), ("m64-old.mpg", "m64-old.yuv", 10), ("m64-old.mkv", "m64-old.yuv", 10), ("m64-old.mp4", "m64-old.yuv", 10)];

#[test]
fn every_picture_is_ffmpegs_to_the_last_step() {
    for (name, want, n) in FILES {
        let want = std::fs::read(fixture(want)).unwrap();
        let (got, damaged) = decoded(&units(name), 1);
        assert_eq!((got.len(), damaged), (n, 0), "{name}");
        let (off, worst) = apart(&got.concat(), &want);
        // the transform is only defined to within a step: a few samples may round the other way
        assert!(worst <= 1 && off * 5000 < want.len(), "{name}: {off} of {} differ, the most by {worst}", want.len());
        // the control: the pictures one on do not match
        let size = want.len() / n;
        assert!(apart(&got.concat()[size..], &want[..want.len() - size]).1 > 20, "{name}");
        for threads in [2, 5] {
            assert!(decoded(&units(name), threads).0 == got, "{name} on {threads} threads");
        }
    }
}

/// The player's path, with no graphics card's decoder and with it: the pictures the same, and at the right times.
#[test]
fn the_player_shows_these_pictures() {
    for (name, want, n) in FILES {
        if name.contains("tall") {
            continue; // what is shown is 4:2:0
        }
        let want = std::fs::read(fixture(want)).unwrap();
        for f in [flags::SOFTWARE, 0] {
            let (mut got, mut times) = (Vec::new(), Vec::new());
            crate::player::decode_frames(&fixture(name), 0.0, 100, f, |_, pts, nv12, w, h| {
                let y = (w * h) as usize;
                got.extend_from_slice(&nv12[..y]);
                (0..2).for_each(|c| got.extend(nv12[y + c..].iter().step_by(2)));
                times.push(pts);
                true
            })
            .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(times.len(), n, "{name}: {times:?}");
            assert!(times.iter().enumerate().all(|(i, t)| (t - times[0] - i as f64 / 25.0).abs() < 0.002), "{name}: {times:?}");
            // (the first two come on the graphics card where it takes them, with a transform of its own)
            let most = if f == 0 && name.contains("m64-") && !name.contains("old") { 3 } else { 1 };
            assert!(apart(&got, &want).1 <= most, "{name}: {:?}", apart(&got, &want));
        }
    }
}

/// Damaged streams: never a panic, and the pictures keep coming; what is lost is taken from the picture before.
#[test]
fn damage_never_panics() {
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let mut any = move |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed % n.max(1) as u64) as usize
    };
    let (mut hurt, mut pictures) = (0, 0);
    for (name, _, n) in FILES {
        let good = units(name);
        for round in 0..200 {
            let mut u = good.clone();
            for _ in 0..1 + round % 4 {
                let k = any(u.len());
                let at = any(u[k].len());
                match any(3) {
                    0 => u[k][at] ^= 1 << any(8),
                    1 => u[k].truncate(at),
                    _ => (0..any(40)).for_each(|j| {
                        if let Some(b) = u[k].get_mut(at + j) {
                            *b = (j * 37 + round) as u8;
                        }
                    }),
                }
                if u[k].is_empty() {
                    u[k].push(0);
                }
            }
            let (got, damaged) = decoded(&u, 1 + round % 3);
            assert!(got.len() <= n, "{name}");
            hurt += (damaged > 0) as usize;
            pictures += got.len();
        }
    }
    // the damage is really seen, and most pictures still come
    assert!(hurt > 400 && pictures > 5000, "{hurt} streams noticed, {pictures} pictures");
}

/// A slice left out of a picture is filled from the picture before, not left as it was in the surface.
#[test]
fn a_missing_slice_shows_the_picture_before() {
    let mut u = units("m64-old.mpg");
    let whole = decoded(&u, 1).0;
    // the second picture in the stream's order: a P picture 3 frames on; its third row goes
    let codes = mpeg2::start_codes(&u[1]);
    let at = codes.iter().position(|c| c.1 == 3).expect("the third slice");
    let (a, b) = (codes[at].0, codes[at + 1].0);
    u[1].drain(a..b);
    let (got, damaged) = decoded(&u, 1);
    assert_eq!(damaged, 1);
    let rows = |p: &[u8], r: std::ops::Range<usize>| p[r.start * 62..r.end * 62].to_vec();
    assert!(rows(&got[3], 0..32) == rows(&whole[3], 0..32));
    assert!(rows(&got[3], 32..48) == rows(&whole[0], 32..48) && rows(&whole[3], 32..48) != rows(&whole[0], 32..48));
}
