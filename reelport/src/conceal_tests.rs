//! Pictures with parts lost on the network are shown, concealed, instead of the video waiting for the next keyframe
//! (RTSP and live MPEG-TS; the decision after 13g: "show them, like VLC"). Each test damages a fixture the way a
//! lossy network does (a slice lost, a whole picture lost, a transport stream packet lost), writes it as a transport
//! stream (rtsp::mux, as RTSP's pictures are written) and decodes it through the player's path three ways: whole (the
//! reference), as a live stream that loses data plays it (`Some(true)`), and the way before (`Some(false)`, the
//! control that must fail the same checks).
//!
//! Fixtures (FFmpeg 9.0.1, testsrc2 so neighbouring pictures differ; a keyframe every 15 pictures, no B-frames):
//! fixtures/l64-slices.ts, 128x96 H.264 in 3 slices a picture (two macroblock rows each), 45 pictures:
//! `ffmpeg -f lavfi -i testsrc2=size=128x96:rate=25:duration=1.8 -c:v libx264 -preset veryfast -pix_fmt yuv420p
//! -x264-params slices=3:keyint=15:min-keyint=15:scenecut=0:bframes=0 -threads 1 -an l64-slices.ts`;
//! fixtures/l64-hevc.ts, 256x192 HEVC in 3 slices (one CTU row each), 45 pictures: the same with libx265 and
//! `-x265-params slices=3:keyint=15:min-keyint=15:scenecut=0:bframes=0:repeat-headers=1`.

use crate::mpeg;
use crate::player::decode_frames_with;
use crate::rtsp::mux::{Mux, Video};
use std::io::Cursor;
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").join(name)).expect(name)
}

/// The access units of a transport stream: (Annex B data, presentation time in 90 kHz ticks, keyframe).
fn aus(data: &[u8]) -> Vec<(Vec<u8>, i64, bool)> {
    let mut cur = Cursor::new(data.to_vec());
    let m = mpeg::read(&mut cur).expect("a transport stream");
    let vi = m.streams.iter().position(|s| s.es.kind() == mpeg::Kind::Video).expect("video");
    let mut v = mpeg::VideoTrack::open(&m, vi);
    let mut out = Vec::new();
    while let Some(a) = v.next(&mut cur).expect("pictures") {
        out.push((a.au.data, a.pts, a.au.key));
    }
    out
}

/// The NAL units of an access unit: (offset of its start code, end).
fn nal_spans(d: &[u8]) -> Vec<(usize, usize)> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= d.len() {
        if d[i..i + 3] == [0, 0, 1] {
            starts.push(i);
            i += 3;
        } else {
            i += 1;
        }
    }
    starts.iter().enumerate().map(|(k, &s)| (s, starts.get(k + 1).copied().unwrap_or(d.len()))).collect()
}

/// The access unit with its `k`-th slice (VCL NAL unit) taken out.
fn without_slice(d: &[u8], k: usize, hevc: bool) -> Vec<u8> {
    let vcl = |b: u8| if hevc { (b >> 1) & 0x3F < 32 } else { matches!(b & 0x1F, 1 | 5) };
    let mut out = Vec::new();
    let mut n = 0;
    for (s, e) in nal_spans(d) {
        if vcl(d[s + 3]) {
            n += 1;
            if n - 1 == k {
                continue;
            }
        }
        out.extend_from_slice(&d[s..e]);
    }
    assert!(out.len() < d.len(), "slice {k} found");
    out
}

/// A transport stream of these access units, as RTSP's are written: those in `damaged` marked as pictures that lost
/// data on the way (as the depacketizer marks a picture it left slices out of).
fn ts_of(aus: &[(Vec<u8>, i64, bool)], hevc: bool, damaged: &[usize]) -> Vec<u8> {
    let mut m = Mux::new(Some(if hevc { Video::Hevc } else { Video::H264 }), None);
    let mut out = Vec::new();
    for (i, (d, pts, key)) in aus.iter().enumerate() {
        m.picture_marked(&mut out, d, pts + 90_000, *key, damaged.contains(&i));
    }
    out
}

fn temp(name: &str, data: &[u8]) -> PathBuf {
    let p = std::env::temp_dir().join(format!("reelport-conceal-{}-{name}", std::process::id()));
    std::fs::write(&p, data).expect("temp file");
    p
}

/// The pictures the player's path gives (packed NV12 or P010, their luma first) and their size.
fn frames(path: &Path, loss: Option<bool>) -> Result<(Vec<Vec<u8>>, u32, u32), String> {
    frames_on(path, loss, 0)
}

/// `frames` with rp_quickstart flags `f` (flags::SOFTWARE: reelport's own H.264 decoder).
fn frames_on(path: &Path, loss: Option<bool>, f: u32) -> Result<(Vec<Vec<u8>>, u32, u32), String> {
    let mut out = Vec::new();
    let mut size = (0, 0);
    decode_frames_with(path, 0.0, 1000, f, loss, |_, _, data, w, h| {
        out.push(data.to_vec());
        size = (w, h);
        true
    })?;
    Ok((out, size.0, size.1))
}

/// The mean absolute difference of luma rows `rows` of two pictures (8-bit NV12, `w` wide).
fn mad(a: &[u8], b: &[u8], w: u32, rows: std::ops::Range<u32>) -> f64 {
    let (w, r0, r1) = (w as usize, rows.start as usize, rows.end as usize);
    let n = (r1 - r0) * w;
    a[r0 * w..r1 * w].iter().zip(&b[r0 * w..r1 * w]).map(|(x, y)| (*x as i32 - *y as i32).unsigned_abs() as u64).sum::<u64>() as f64 / n as f64
}

/// The worst of `mad` over pictures `from..to` of `got` against `want` (picture for picture).
fn worst(got: &[Vec<u8>], want: &[Vec<u8>], w: u32, rows: std::ops::Range<u32>, pics: std::ops::Range<usize>) -> f64 {
    pics.map(|i| mad(&got[i], &want[i], w, rows.clone())).fold(0.0, f64::max)
}

#[test]
fn conceal_nals_takes_out_the_nal_units_data_was_lost_from() {
    // AUD, SPS, three slices; holes in the second slice and right at the third's start code
    let d: Vec<u8> = [&[0, 0, 0, 1, 9, 0xF0][..], &[0, 0, 1, 0x67, 1, 2, 3], &[0, 0, 1, 0x65, 0x88, 1, 1], &[0, 0, 1, 0x65, 0x40, 2, 2], &[0, 0, 1, 0x65, 0x20, 3, 3]].concat();
    let vcl = |b: u8| matches!(b & 0x1F, 1 | 5);
    // start codes at 1 (the AUD's, after its zero_byte), 6, 13, 20 (the second slice) and 27 (the third)
    let kept = [&d[1..20], &d[27..]].concat();
    let out = mpeg::conceal_nals(&d, &[24], vcl).expect("slices left");
    assert_eq!(out, kept);
    // a hole just before a start code: the NAL unit before it lost its end, the one after is whole
    let out = mpeg::conceal_nals(&d, &[27], vcl).expect("slices left");
    assert_eq!(out, kept);
    // the control: no hole, everything kept
    assert_eq!(mpeg::conceal_nals(&d, &[], vcl).expect("all"), d[1..].to_vec());
    // every slice lost: nothing to hand on
    assert_eq!(mpeg::conceal_nals(&d, &[15, 22, 30], vcl), None);
    // a start code made across a hole is not one: 00 | 00 01 65 joined
    let e: Vec<u8> = [&[0, 0, 1, 0x65, 0x88, 7, 0][..], &[0, 1, 0x65, 5], &[0, 0, 1, 0x65, 0x40, 9]].concat();
    let out = mpeg::conceal_nals(&e, &[7], vcl).expect("the last slice");
    assert_eq!(out, vec![0, 0, 1, 0x65, 0x40, 9]);
}

/// H.264: an IDR picture (the second, picture 15) loses its first slice (the top two macroblock rows) and a P picture
/// (25) its middle one. Played as a lossy stream, each is shown with the picture before it where its slice was (the
/// top rows of picture 15 are picture 14's) and the pictures after them stay near the source's until the next
/// keyframe; every picture comes out. The control (the way before) is further off.
#[test]
fn an_h264_picture_with_a_slice_lost_is_shown_concealed() {
    let _one = crate::render::tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let src = fixture("l64-slices.ts");
    let mut a = aus(&src);
    assert_eq!(a.len(), 45);
    assert!(a[15].2 && a[30].2);
    let whole = temp("h264-whole.ts", &ts_of(&a, false, &[]));
    a[15].0 = without_slice(&a[15].0, 0, false);
    a[25].0 = without_slice(&a[25].0, 1, false);
    let lossy = temp("h264-slices.ts", &ts_of(&a, false, &[15, 25]));
    let (want, w, _) = frames(&whole, None).expect("whole");
    let (got, _, _) = frames(&lossy, Some(true)).expect("concealed");
    let (old, _, _) = frames(&lossy, Some(false)).expect("the way before");
    assert_eq!((want.len(), got.len()), (45, 45));
    // the lost top rows of the keyframe show picture 14
    let top = 0..32;
    let copied = mad(&got[15], &got[14], w, top.clone());
    let kept = mad(&got[15], &want[15], w, 40..96);
    let err = worst(&got, &want, w, top.clone(), 15..25);
    let err_old = worst(&old, &want, w, top.clone(), 15..25);
    let mid = worst(&got, &want, w, 32..64, 25..30);
    let mid_old = worst(&old, &want, w, 32..64, 25..30);
    eprintln!("h264 slice lost: keyframe top vs picture 14 {copied:.2}, rest vs source {kept:.2}; worst top 15..25 {err:.2} (before {err_old:.2}); middle 25..30 {mid:.2} (before {mid_old:.2})");
    assert!(copied < 0.5, "the keyframe's lost rows show the picture before ({copied:.2})");
    assert!(kept < 0.5, "the rest of the keyframe is its own ({kept:.2})");
    // (reelport's own decoder, where no graphics card decodes, conceals both ways)
    let own = crate::render::on_processor(0);
    assert!(err < err_old || own && err == err_old, "concealed nearer the source than the way before ({err:.2} against {err_old:.2})");
    assert!(mid <= mid_old, "({mid:.2} against {mid_old:.2})");
    let _ = (std::fs::remove_file(whole), std::fs::remove_file(lossy));
}

/// The pictures the player's path gives, by presentation time in milliseconds (luma first).
fn frames_by_time(path: &Path, loss: Option<bool>, f: u32) -> (std::collections::BTreeMap<i64, Vec<u8>>, u32) {
    let mut out = std::collections::BTreeMap::new();
    let mut w = 0;
    decode_frames_with(path, 0.0, 1000, f, loss, |_, pts, data, width, _| {
        out.insert((pts * 1000.0).round() as i64, data.to_vec());
        w = width;
        true
    })
    .expect("pictures");
    (out, w)
}

/// H.264 with B-frames (x264's pyramid, l64-bframes.ts: a reference B picture between P pictures, one slice a
/// picture, a keyframe every 15): picture `lost` is taken out whole (as one lost packet loses a picture of one
/// slice), leaving a frame_num gap. The pictures that never refer to it must come out as the way before gives them:
/// every picture after it the way before decodes exactly (within 0.5 of the source) is exact when concealing too, and
/// none is further from the source. (A stand-in sharing the surface of a real reference put two entries with one
/// surface in the card's reference list, and the card took the wrong one for pictures that never used the lost one.)
fn pictures_that_never_used_a_lost_one_stay_exact(what: &str, pick: impl Fn(&[(Vec<u8>, i64, bool)], usize) -> usize) {
    let _one = crate::render::tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut a = aus(&fixture("l64-bframes.ts"));
    assert_eq!(a.len(), 45);
    let key2 = (1..a.len()).find(|&i| a[i].2).expect("a second keyframe");
    let lost = pick(&a, key2);
    let whole = temp(&format!("{what}-whole.ts"), &ts_of(&a, false, &[]));
    a.remove(lost);
    let lossy = temp(&format!("{what}-gap.ts"), &ts_of(&a, false, &[]));
    for (label, f) in [("graphics card", 0), ("reelport's own decoder", crate::flags::SOFTWARE)] {
        let (want, w) = frames_by_time(&whole, None, f);
        let (got, _) = frames_by_time(&lossy, Some(true), f);
        let (old, _) = frames_by_time(&lossy, Some(false), f);
        // the lost picture's time: the one the source has and the lossy stream doesn't
        let lost_ms = *want.keys().find(|t| !old.contains_key(t)).expect("a picture is missing");
        let (mut exact_old, mut exact_got, mut broken, mut worse) = (0, 0, Vec::new(), Vec::new());
        for (t, o) in &old {
            let (Some(s), Some(g)) = (want.get(t), got.get(t)) else { continue };
            let (eo, eg) = (mad(o, s, w, 0..96), mad(g, s, w, 0..96));
            if *t > lost_ms && eo < 0.5 {
                exact_old += 1;
                if eg < 0.5 {
                    exact_got += 1;
                } else {
                    broken.push((*t, eg));
                }
            }
            if eg > eo + 0.5 {
                worse.push((*t, eo, eg));
            }
        }
        eprintln!(
            "{what} lost, {label} (decode {lost}, {lost_ms} ms): pictures after it exact the way before {exact_old}, concealing {exact_got}; broken {broken:?}; worse {worse:?}; {} and {} pictures",
            got.len(),
            old.len()
        );
        assert!(exact_old >= 3, "{label}: the case needs pictures after the loss that never used the lost one ({exact_old})");
        assert!(broken.is_empty(), "{label}: pictures the way before decodes exactly are damaged: {broken:?}");
        assert!(worse.is_empty(), "{label}: pictures further from the source than the way before: {worse:?}");
    }
    let _ = (std::fs::remove_file(whole), std::fs::remove_file(lossy));
}

/// The slice type (0 P, 1 B, 2 I) and nal_ref_idc of an access unit's first slice.
fn slice_type(d: &[u8]) -> Option<(u8, u32)> {
    let (s, _) = nal_spans(d).into_iter().find(|&(s, _)| matches!(d[s + 3] & 0x1F, 1 | 5))?;
    let n = &d[s + 3..];
    let u = crate::h264::unescape(&n[1..n.len().min(16)]);
    let mut r = crate::h264::Bits::new(&u);
    r.ue().ok()?;
    Some(((n[0] >> 5) & 3, r.ue().ok()? % 5))
}

/// A reference B picture of the second GOP lost: the P pictures after it refer to the P before.
#[test]
fn a_lost_reference_b_picture_leaves_the_pictures_that_never_used_it_exact() {
    pictures_that_never_used_a_lost_one_stay_exact("bref", |a, key2| {
        (key2 + 1..a.len()).filter(|&i| slice_type(&a[i].0).is_some_and(|(r, t)| r > 0 && t == 1)).nth(1).expect("a reference B picture")
    });
}

/// B-frames with a lost P picture (the second P of the second GOP): the pictures of the next GOP never use it.
#[test]
fn a_lost_p_picture_among_b_frames_leaves_the_pictures_that_never_used_it_exact() {
    pictures_that_never_used_a_lost_one_stay_exact("p-among-b", |a, key2| {
        (key2 + 1..a.len()).filter(|&i| slice_type(&a[i].0).is_some_and(|(r, t)| r > 0 && t == 0)).nth(1).expect("a P picture")
    });
}

/// H.264: a P picture (20) lost whole (all its packets) leaves a frame_num gap. Played as a lossy stream on reelport's
/// own decoder, the pictures after it are decoded against the nearest real picture (19, its stand-in) and stay near
/// the source's until the next keyframe; the control decodes them against no picture. A graphics card is given the
/// gap as non-existing frames, as before, and decodes against it by itself.
#[test]
fn an_h264_picture_lost_whole_is_stood_in_for_by_the_one_before() {
    let _one = crate::render::tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let src = fixture("l64-slices.ts");
    let mut a = aus(&src);
    let whole = temp("h264-whole2.ts", &ts_of(&a, false, &[]));
    a.remove(20);
    let lossy = temp("h264-gap.ts", &ts_of(&a, false, &[]));
    // picture i of the lossy stream is the source's i + 1 from 20 on
    for (label, f) in [("graphics card", 0), ("reelport's own decoder", crate::flags::SOFTWARE)] {
        let (want, w, _) = frames_on(&whole, None, f).expect("whole");
        let (got, _, _) = frames_on(&lossy, Some(true), f).expect("concealed");
        let (old, _, _) = frames_on(&lossy, Some(false), f).expect("the way before");
        assert_eq!((got.len(), old.len()), (44, 44), "{label}");
        let shifted: Vec<Vec<u8>> = want.iter().enumerate().filter(|(i, _)| *i != 20).map(|(_, f)| f.clone()).collect();
        let err = worst(&got, &shifted, w, 0..96, 20..29);
        let err_old = worst(&old, &shifted, w, 0..96, 20..29);
        let after_key = worst(&got, &shifted, w, 0..96, 29..44);
        eprintln!("h264 picture lost, {label}: worst 20..29 {err:.2} (before {err_old:.2}); after the keyframe {after_key:.2}");
        assert!(err < 12.0, "{label}: near the source ({err:.2})");
        assert!(after_key < 0.5, "{label}: the keyframe heals it ({after_key:.2})");
        if f != 0 {
            // reelport's own decoder had no picture to decode the ones after it against (each was concealed whole)
            assert!(err + 1.0 < err_old, "{label}: concealed nearer the source than the way before ({err:.2} against {err_old:.2})");
        } else {
            // the card decodes what refers to a frame_num gap from the picture's own surface, given the nearest picture
            assert!(err <= err_old + 0.5, "{label}: ({err:.2} against {err_old:.2})");
        }
    }
    let _ = (std::fs::remove_file(whole), std::fs::remove_file(lossy));
}

/// Live MPEG-TS that lost a packet in the middle of a P picture (20): played as a lossy stream the picture is handed
/// on with the slice that lost data taken out and every picture comes out; the control waits for the next keyframe
/// (pictures 20 to 29 never come).
#[test]
fn a_transport_stream_picture_that_lost_a_packet_is_shown_not_waited_past() {
    let _one = crate::render::tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    for (name, hevc) in [("l64-slices.ts", false), ("l64-hevc.ts", true)] {
        let a = aus(&fixture(name));
        let ts = ts_of(&a, hevc, &[]);
        // the 188-octet packets of picture 20's PES packet (video PID 0x100, from its unit start to the next)
        let pk: Vec<&[u8]> = ts.chunks(188).collect();
        let video = |p: &[u8]| ((p[1] as u16 & 0x1F) << 8 | p[2] as u16) == 0x100;
        let starts: Vec<usize> = (0..pk.len()).filter(|&i| video(pk[i]) && pk[i][1] & 0x40 != 0).collect();
        let (s, e) = (starts[20], starts[21]);
        let inside: Vec<usize> = (s + 1..e).filter(|&i| video(pk[i])).collect();
        assert!(inside.len() >= 2, "{name}: picture 20 spans packets");
        let lost = inside[inside.len() / 2];
        let damaged: Vec<u8> = pk.iter().enumerate().filter(|(i, _)| *i != lost).flat_map(|(_, p)| p.iter().copied()).collect();
        let whole = temp(&format!("{name}-whole3.ts"), &ts);
        let lossy = temp(&format!("{name}-ccgap.ts"), &damaged);
        let (want, w, h) = frames(&whole, None).expect("whole");
        let (got, _, _) = frames(&lossy, Some(true)).expect("concealed");
        let (old, _, _) = frames(&lossy, Some(false)).expect("the way before");
        eprintln!("{name} packet lost: {} pictures (before {}), of {}", got.len(), old.len(), want.len());
        assert_eq!(got.len(), 45, "{name}: every picture shown");
        assert!(old.len() <= 35, "{name}: the control waits for the keyframe ({} pictures)", old.len());
        let err = worst(&got, &want, w, 0..h, 20..30);
        let ok_before = worst(&got, &want, w, 0..h, 0..20);
        eprintln!("{name} packet lost: worst 20..30 {err:.2}, before it {ok_before:.2}");
        assert!(ok_before < 0.5, "{name}: the pictures before are the source's");
        assert!(err < 20.0, "{name}: near the source ({err:.2})");
        let _ = (std::fs::remove_file(whole), std::fs::remove_file(lossy));
    }
}

/// HEVC: a P picture (20) loses its first slice segment. Played as a lossy stream it starts at its second slice
/// segment (every independent one carries the picture's header), its lost rows show picture 19 and decoding goes on
/// to the next keyframe, which heals it; the control refuses the picture ("a picture starts without its first slice
/// segment") and the playing ends there. (An NVIDIA card decodes nothing of a picture whose first slice segment is
/// missing, so there the whole picture is picture 19's: one picture held, not a freeze.)
#[test]
fn an_hevc_picture_that_lost_its_first_slice_segment_decodes_on() {
    let _one = crate::render::tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut a = aus(&fixture("l64-hevc.ts"));
    let whole = temp("hevc-whole2.ts", &ts_of(&a, true, &[]));
    a[20].0 = without_slice(&a[20].0, 0, true);
    let lossy = temp("hevc-first.ts", &ts_of(&a, true, &[20]));
    let (want, w, _) = frames(&whole, None).expect("whole");
    let (got, _, _) = frames(&lossy, Some(true)).expect("concealed");
    let old = frames(&lossy, Some(false));
    eprintln!("hevc first slice lost: {} pictures, the way before {:?}", got.len(), old.as_ref().map(|o| o.0.len()));
    assert_eq!(got.len(), 45);
    let copied = mad(&got[20], &got[19], w, 0..64);
    let kept = mad(&got[20], &want[20], w, 72..192);
    let err = worst(&got, &want, w, 0..192, 20..30);
    let after_key = worst(&got, &want, w, 0..192, 30..45);
    eprintln!("hevc first slice lost: top vs picture 19 {copied:.2}, rest vs source {kept:.2}, worst 20..30 {err:.2}, after the keyframe {after_key:.2}");
    assert!(copied < 0.5, "the lost rows show the picture before ({copied:.2})");
    assert!(err < 20.0, "near the source ({err:.2})");
    assert!(after_key < 0.5, "the keyframe heals it ({after_key:.2})");
    assert!(old.is_err() || old.as_ref().is_ok_and(|o| o.0.len() < 45) || crate::render::on_processor(0), "the control stops at the damaged picture");
    let _ = (std::fs::remove_file(whole), std::fs::remove_file(lossy));
}

/// Lossy streams damaged at random (a fixed sequence): transport packets lost, repeated or with octets changed,
/// slices taken out or cut short in pictures marked damaged, both fixtures, played as lossy streams on the card and
/// on reelport's own decoder. Every case ends in pictures or an error within 10 s: 0 panics, 0 hangs. The control:
/// a planted panic in the same harness is counted.
#[test]
fn lossy_streams_damaged_at_random_play_with_no_panic_or_hang() {
    let _one = crate::render::tests::ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut seed = 0x1055_c0de_2026_1202u64;
    let mut rnd = move |n: usize| {
        seed ^= seed >> 12;
        seed ^= seed << 25;
        seed ^= seed >> 27;
        (seed.wrapping_mul(0x2545_F491_4F6C_DD1D) % n.max(1) as u64) as usize
    };
    let run = |path: PathBuf, f: u32, plant: bool| -> Result<Result<usize, String>, &'static str> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let r = std::panic::catch_unwind(|| {
                if plant {
                    panic!("planted");
                }
                frames_on(&path, Some(true), f).map(|x| x.0.len())
            });
            let _ = tx.send(r.map_err(|_| ()));
            let _ = std::fs::remove_file(path);
        });
        match rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(Ok(r)) => Ok(r),
            Ok(Err(())) => Err("panic"),
            Err(_) => Err("hang"),
        }
    };
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    assert_eq!(run(temp("plant.ts", b""), 0, true), Err("panic"), "the harness sees a panic");
    let (mut played, mut errors, mut panics, mut hangs, mut pictures) = (0, 0, Vec::new(), Vec::new(), 0);
    let t0 = std::time::Instant::now();
    let cases = 160;
    for case in 0..cases {
        let (name, hevc) = if case % 2 == 0 { ("l64-slices.ts", false) } else { ("l64-hevc.ts", true) };
        let mut a = aus(&fixture(name));
        // pictures that lost slices or had one cut short, marked damaged as the depacketizer marks them
        let mut damaged = Vec::new();
        for _ in 0..rnd(4) {
            let i = 1 + rnd(a.len() - 1);
            let d = &a[i].0;
            a[i].0 = if rnd(2) == 0 { without_slice(d, rnd(3), hevc) } else { d[..d.len() * (1 + rnd(9)) / 10].to_vec() };
            damaged.push(i);
        }
        let mut ts = ts_of(&a, hevc, &damaged);
        // transport packets lost, repeated, or changed
        for _ in 0..rnd(6) {
            let n = ts.len() / 188;
            let k = rnd(n);
            match rnd(3) {
                0 => {
                    ts.drain(k * 188..(k + 1) * 188);
                }
                1 => {
                    let p = ts[k * 188..(k + 1) * 188].to_vec();
                    ts.splice(k * 188..k * 188, p);
                }
                _ => {
                    for _ in 0..1 + rnd(8) {
                        let i = k * 188 + 4 + rnd(184);
                        ts[i] ^= 1 << rnd(8);
                    }
                }
            }
        }
        let f = if case % 4 >= 2 { crate::flags::SOFTWARE } else { 0 };
        match run(temp(&format!("mut{case}.ts"), &ts), f, false) {
            Ok(Ok(n)) => {
                played += 1;
                pictures += n;
            }
            Ok(Err(_)) => errors += 1,
            Err("panic") => panics.push(case),
            Err(_) => hangs.push(case),
        }
    }
    std::panic::set_hook(hook);
    eprintln!(
        "lossy mutation loop: {cases} cases in {:.1} s: {played} played ({pictures} pictures), {errors} errors, {} panics, {} hangs",
        t0.elapsed().as_secs_f64(),
        panics.len(),
        hangs.len()
    );
    assert!(panics.is_empty(), "panics in cases {panics:?}");
    assert!(hangs.is_empty(), "hangs in cases {hangs:?}");
    assert!(played > cases / 2, "most damaged streams play on ({played} of {cases})");
}
