//! Mutation loops (tests only): damaged copies of the fixture files go through the whole portable path, from
//! the MP4 reader to the reference picture bookkeeping, and through the software decoder down to the
//! samples. Every case must end in a result or an error; a panic, a hang, a lost surface or an oversized
//! buffer is a failure.

use crate::{h264, mp4, soft};
use std::io::Cursor;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// xorshift64*: a fixed sequence, so a failing case can be found again by its number.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

fn mutate(src: &[u8], rng: &mut Rng) -> Vec<u8> {
    let mut f = src.to_vec();
    match rng.below(6) {
        0 => {
            for _ in 0..1 + rng.below(8) {
                let i = rng.below(f.len());
                f[i] ^= 1 << rng.below(8);
            }
        }
        1 => f.truncate(rng.below(f.len())),
        2 => {
            let i = rng.below(f.len().saturating_sub(4));
            let v = [0xff, 0x00, 0x7f, 0x80][rng.below(4)];
            f[i..i + 4].fill(v);
        }
        3 => {
            for _ in 0..1 + rng.below(32) {
                let i = rng.below(f.len());
                f[i] = rng.next() as u8;
            }
        }
        4 => {
            let i = rng.below(f.len());
            let n = rng.below(64);
            let junk: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
            f.splice(i..i, junk);
        }
        _ => {
            let a = rng.below(f.len());
            let n = rng.below(f.len() - a);
            f.drain(a..a + n);
        }
    }
    f
}

/// The portable decoding path on one file; returns how far it got.
fn run(file: &[u8]) -> Result<usize, String> {
    let movie = mp4::read(&mut Cursor::new(file))?;
    let t = movie.h264_track().ok_or("no track")?;
    let avc = t.avc.as_ref().ok_or("no avcC")?;
    let mut params = h264::Params::default();
    for n in avc.sps.iter().chain(&avc.pps) {
        params.add(n)?;
    }
    let mut dpb = h264::Dpb::new();
    let mut free: Vec<u32> = (0..40).collect();
    let mut pictures = 0;
    let mut cur = Cursor::new(file);
    let mut buf = Vec::new();
    for s in &t.samples {
        mp4::read_sample(&mut cur, s, &mut buf)?;
        let nals = mp4::nal_units(&buf, avc.length_size)?;
        let Some(pic) = h264::access_unit(&mut params, &nals)? else { continue };
        let mut done = h264::Done::default();
        let c = dpb.begin(&pic.sps, pic.nal, &pic.header, &mut done)?;
        let _ = crate::dxva::pic_params(&pic, &c, 0, 1);
        free.extend(done.released);
        let id = free.pop().ok_or("surface pool ran dry (a leak)")?;
        let done = dpb.finish(&c, id, s.pts);
        free.extend(done.released);
        if dpb.frames().len() > 16 {
            return Err("DPB over 16 frames".into());
        }
        pictures += 1;
    }
    free.extend(dpb.flush().released);
    free.extend(dpb.clear());
    if free.len() != 40 {
        return Err(format!("LEAK: {} of 40 surfaces came back", free.len()));
    }
    Ok(pictures)
}

#[test]
fn mutation_loop_never_panics() {
    let cases = 4000;
    let start = std::time::Instant::now();
    let mut rng = Rng(0x5eed_1234_abcd_0001);
    let (mut ok, mut err, mut panics, mut leaks) = (0, 0, Vec::new(), Vec::new());
    // the unmutated files first: they must decode completely
    assert_eq!(run(mp4::tests::B64), Ok(30));
    assert_eq!(run(mp4::tests::P64), Ok(10));
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    for case in 0..cases {
        let src = if case % 2 == 0 { mp4::tests::B64 } else { mp4::tests::P64 };
        let f = mutate(src, &mut rng);
        match std::panic::catch_unwind(|| run(&f)) {
            Ok(Ok(_)) => ok += 1,
            Ok(Err(e)) if e.contains("LEAK") || e.contains("leak") || e.contains("DPB over") => leaks.push((case, e)),
            Ok(Err(_)) => err += 1,
            Err(_) => panics.push(case),
        }
    }
    std::panic::set_hook(hook);
    println!(
        "mutation loop: {cases} cases in {:.2} s: {ok} played through, {err} errors, {} panics, {} leaks",
        start.elapsed().as_secs_f64(),
        panics.len(),
        leaks.len()
    );
    assert!(panics.is_empty(), "panics in cases {panics:?}");
    assert!(leaks.is_empty(), "leaks: {leaks:?}");
    assert!(err > cases / 10, "the mutations should break most files ({err} errors)");
}

/// Damage inside the coded pictures only (the container stays whole), so the macroblock layer sees it.
fn mutate_samples(src: &[u8], rng: &mut Rng) -> Vec<u8> {
    let mut f = src.to_vec();
    let Ok(movie) = mp4::read(&mut Cursor::new(src)) else { return f };
    let Some(t) = movie.h264_track() else { return f };
    for _ in 0..1 + rng.below(3) {
        let s = t.samples[rng.below(t.samples.len())];
        let (a, n) = (s.offset as usize, s.size as usize);
        if n < 8 || a + n > f.len() {
            continue;
        }
        // past the length field and the NAL header most of the time
        let lo = if rng.below(4) == 0 { 0 } else { 5.min(n - 1) };
        match rng.below(4) {
            0 => {
                for _ in 0..1 + rng.below(6) {
                    let i = a + lo + rng.below(n - lo);
                    f[i] ^= 1 << rng.below(8);
                }
            }
            1 => {
                let i = a + lo + rng.below(n - lo);
                let len = (1 + rng.below(16)).min(a + n - i);
                let v = [0xff, 0x00, 0x7f, 0x80, 0x01][rng.below(5)];
                f[i..i + len].fill(v);
            }
            2 => {
                for _ in 0..1 + rng.below(24) {
                    let i = a + lo + rng.below(n - lo);
                    f[i] = rng.next() as u8;
                }
            }
            _ => {
                // the tail of the picture replaced by noise
                let i = a + lo + rng.below(n - lo);
                for b in &mut f[i..a + n] {
                    *b = rng.next() as u8;
                }
            }
        }
    }
    f
}

/// What the software decoder made of a file: pictures decoded, pictures concealed, a checksum of every
/// output frame, and failures inside the decoder (always 0 unless there is a bug).
#[derive(Debug, Default, PartialEq, Eq)]
struct SoftRun {
    pictures: usize,
    damaged: u64,
    panics: u64,
    checksum: u64,
}

/// The whole software path on one file with `threads` decoding threads.
fn run_soft(file: &[u8], threads: usize) -> Result<SoftRun, String> {
    let movie = mp4::read(&mut Cursor::new(file))?;
    let t = movie.h264_track().ok_or("no track")?;
    let avc = t.avc.as_ref().ok_or("no avcC")?;
    let mut params = h264::Params::default();
    for n in avc.sps.iter().chain(&avc.pps) {
        params.add(n)?;
    }
    let mut dpb = h264::Dpb::new();
    let mut dec: Option<soft::Decoder> = None;
    let mut out = SoftRun { checksum: 0xcbf2_9ce4_8422_2325, ..Default::default() };
    let mut cur = Cursor::new(file);
    let mut buf = Vec::new();
    let mut img = Vec::new();
    let mut emit = |d: &soft::Decoder, done: &h264::Done, out: &mut SoftRun| {
        for f in &done.output {
            if let Some(fr) = d.frame(f.id) {
                if let Some(fr) = fr.get() {
                    fr.write_i420(d.visible, &mut img);
                    for &b in &img {
                        out.checksum = (out.checksum ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3);
                    }
                }
            }
        }
    };
    for s in &t.samples {
        mp4::read_sample(&mut cur, s, &mut buf)?;
        let nals = mp4::nal_units(&buf, avc.length_size)?;
        let Some(pic) = h264::access_unit(&mut params, &nals)? else { continue };
        if dec.is_none() {
            let mut d = soft::Decoder::new(&pic.sps, pic.sps.dpb_frames() + 3)?;
            d.set_threads(threads);
            dec = Some(d);
        }
        let Some(d) = dec.as_mut() else { break };
        let mut done = h264::Done::default();
        let c = dpb.begin(&pic.sps, pic.nal, &pic.header, &mut done)?;
        emit(d, &done, &mut out);
        for id in done.released {
            d.release(id);
        }
        let id = d.acquire().ok_or("surface pool ran dry (a leak)")?;
        if let Err(e) = d.decode(&pic, &c, id) {
            d.release(id);
            return Err(e);
        }
        let done = dpb.finish(&c, id, s.pts);
        emit(d, &done, &mut out);
        for id in done.released {
            d.release(id);
        }
        out.pictures += 1;
    }
    if let Some(d) = dec.as_mut() {
        let done = dpb.flush();
        emit(d, &done, &mut out);
        d.wait_idle();
        out.damaged = d.damaged();
        out.panics = d.panics();
    }
    Ok(out)
}

/// The fixtures decode completely, with the samples FFmpeg's decoder gives (the checksums were taken when
/// `examples/h264soft compare` found every frame of both files identical to FFmpeg's), and the same with
/// several threads as with one.
#[test]
fn software_decoder_decodes_the_fixtures() {
    let b = run_soft(mp4::tests::B64, 1).unwrap();
    let p = run_soft(mp4::tests::P64, 1).unwrap();
    assert_eq!((b.pictures, b.damaged, b.panics), (30, 0, 0));
    assert_eq!((p.pictures, p.damaged, p.panics), (10, 0, 0));
    println!("fixture checksums: {:#018x} {:#018x}", b.checksum, p.checksum);
    assert_eq!((b.checksum, p.checksum), (B64_CHECKSUM, P64_CHECKSUM));
    for threads in [2, 4] {
        assert_eq!(run_soft(mp4::tests::B64, threads).unwrap(), b, "{threads} threads");
        assert_eq!(run_soft(mp4::tests::P64, threads).unwrap(), p, "{threads} threads");
    }
}

const B64_CHECKSUM: u64 = 0xf405_e5ee_f39d_3a0a;
const P64_CHECKSUM: u64 = 0x180f_34b7_27c2_2166;

/// Damaged files through the software decoder: each case runs on a worker thread with a time limit, so a
/// hang is counted instead of stalling the test.
#[test]
fn software_decoder_mutation_loop() {
    let cases = 6000usize;
    let limit = Duration::from_secs(10);
    let start = Instant::now();
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    type Job = (usize, Vec<u8>, usize);
    type Outcome = (usize, std::thread::Result<Result<SoftRun, String>>);
    let spawn = || {
        let (jobs_tx, jobs_rx) = mpsc::channel::<Job>();
        let (done_tx, done_rx) = mpsc::channel::<Outcome>();
        std::thread::spawn(move || {
            for (case, file, threads) in jobs_rx {
                let r = std::panic::catch_unwind(|| run_soft(&file, threads));
                if done_tx.send((case, r)).is_err() {
                    break;
                }
            }
        });
        (jobs_tx, done_rx)
    };
    let (mut jobs, mut results) = spawn();
    let mut rng = Rng(0x0123_4567_89ab_cdef);
    let (mut clean, mut concealed, mut errors) = (0, 0, 0);
    let (mut panics, mut hangs) = (Vec::new(), Vec::new());
    let mut slowest = Duration::ZERO;
    for case in 0..cases {
        let src = if case % 2 == 0 { mp4::tests::B64 } else { mp4::tests::P64 };
        // two in three cases damage only the coded pictures; every seventh case decodes with threads
        let file = if case % 3 == 0 { mutate(src, &mut rng) } else { mutate_samples(src, &mut rng) };
        let threads = if case % 7 == 0 { 3 } else { 1 };
        let t0 = Instant::now();
        jobs.send((case, file, threads)).unwrap();
        match results.recv_timeout(limit) {
            Ok((_, Ok(Ok(r)))) if r.panics > 0 => panics.push(case),
            Ok((_, Ok(Ok(r)))) if r.damaged > 0 => concealed += 1,
            Ok((_, Ok(Ok(_)))) => clean += 1,
            Ok((_, Ok(Err(_)))) => errors += 1,
            Ok((_, Err(_))) => panics.push(case),
            Err(_) => {
                // the worker is stuck in this case: leave it behind and go on with a new one
                hangs.push(case);
                (jobs, results) = spawn();
            }
        }
        slowest = slowest.max(t0.elapsed());
    }
    std::panic::set_hook(hook);
    println!(
        "software decoder mutation loop: {cases} cases in {:.2} s (slowest {:.0} ms): {clean} decoded clean, {concealed} with concealed pictures, {errors} errors, {} panics, {} hangs",
        start.elapsed().as_secs_f64(),
        slowest.as_secs_f64() * 1000.0,
        panics.len(),
        hangs.len()
    );
    assert!(panics.is_empty(), "panics in cases {panics:?}");
    assert!(hangs.is_empty(), "hangs in cases {hangs:?}");
    // the controls: damage must be noticed in most cases, and some cases must still decode
    assert!(concealed + errors > cases / 3, "the mutations should break many files ({concealed} concealed, {errors} errors)");
    assert!(concealed > cases / 20, "damage inside pictures should reach the macroblock layer ({concealed} concealed)");
}

// ---- Matroska, WebM and HEVC ----------------------------------------------------------------------------------
pub(crate) const H64_MKV: &[u8] = include_bytes!("../fixtures/h64.mkv");
pub(crate) const H64_MP4: &[u8] = include_bytes!("../fixtures/h64.mp4");
pub(crate) const H64_LIVE: &[u8] = include_bytes!("../fixtures/h64-live.mkv");
pub(crate) const B64_MKV: &[u8] = include_bytes!("../fixtures/b64.mkv");

/// The reader (MP4 or Matroska) and the codec's bookkeeping on one file, as the player drives them, with a
/// seek to the middle and on to the end; returns the pictures set up.
fn run_demux(file: &[u8]) -> Result<usize, String> {
    use crate::demux::{Codec, Demuxer};
    let mut cur = Cursor::new(file);
    let (mut dm, video) = Demuxer::open(&mut cur)?;
    let mut free: Vec<u32> = (0..40).collect();
    let mut pictures = 0;
    let mut frames = 0;
    let mut buf = Vec::new();
    match video.codec {
        Codec::Hevc => {
            let c = crate::hevc::parse_hvcc(&video.config)?;
            let mut params = crate::hevc::Params::default();
            for n in &c.nals {
                params.add(n)?;
            }
            let mut dpb = crate::hevc::Dpb::new();
            for pass in 0..2 {
                if pass == 1 {
                    dm.seek(&mut cur, video.duration / 2.0)?;
                    free.extend(dpb.clear());
                }
                loop {
                    buf.clear();
                    let Some(p) = dm.next(&mut cur, &mut buf)? else { break };
                    frames += 1;
                    if frames > 10_000 {
                        return Err("the reader runs on and on".into());
                    }
                    let nals = mp4::nal_units(&buf, c.length_size)?;
                    let Some(pic) = crate::hevc::access_unit(&mut params, &nals)? else { continue };
                    let mut done = crate::hevc::Done::default();
                    let begun = dpb.begin(&pic, &mut done)?;
                    free.extend(done.released);
                    let Some(cp) = begun else { continue };
                    let pp = crate::dxva::hevc_pic_params(&pic, &cp, 0, 1);
                    if pp.len() != crate::dxva::HEVC_PIC_PARAMS_SIZE {
                        return Err(format!("LEAK-like failure: picture parameters of {} octets", pp.len()));
                    }
                    let _ = crate::dxva::hevc_qmatrix(&pic);
                    let id = free.pop().ok_or("surface pool ran dry (a leak)")?;
                    let done = dpb.finish(&cp, id, p.pts);
                    free.extend(done.released);
                    if dpb.frames().len() > 16 {
                        return Err("DPB over 16 frames".into());
                    }
                    pictures += 1;
                }
            }
            free.extend(dpb.flush().released);
            free.extend(dpb.clear());
        }
        Codec::H264 => {
            let avc = mp4::parse_avcc(&video.config)?;
            let mut params = h264::Params::default();
            for n in avc.sps.iter().chain(&avc.pps) {
                params.add(n)?;
            }
            let mut dpb = h264::Dpb::new();
            loop {
                buf.clear();
                let Some(p) = dm.next(&mut cur, &mut buf)? else { break };
                frames += 1;
                if frames > 10_000 {
                    return Err("the reader runs on and on".into());
                }
                let nals = mp4::nal_units(&buf, avc.length_size)?;
                let Some(pic) = h264::access_unit(&mut params, &nals)? else { continue };
                let mut done = h264::Done::default();
                let c = dpb.begin(&pic.sps, pic.nal, &pic.header, &mut done)?;
                free.extend(done.released);
                let id = free.pop().ok_or("surface pool ran dry (a leak)")?;
                let done = dpb.finish(&c, id, p.pts);
                free.extend(done.released);
                pictures += 1;
            }
            free.extend(dpb.flush().released);
            free.extend(dpb.clear());
        }
        other => return Err(format!("{} is not decoded", other.name())),
    }
    if free.len() != 40 {
        return Err(format!("LEAK: {} of 40 surfaces came back", free.len()));
    }
    Ok(pictures)
}

#[test]
fn matroska_and_hevc_mutation_loop_never_panics() {
    let cases = 6000;
    let start = Instant::now();
    let files = [H64_MKV, H64_MP4, H64_LIVE, B64_MKV];
    // the unmutated files go all the way (HEVC: 30 pictures, then from the middle on again; H.264: 30)
    let whole: Vec<usize> = files.iter().map(|f| run_demux(f).unwrap()).collect();
    assert!(whole[0] > 30 && whole[0] == whole[1] && whole[3] == 30, "whole files: {whole:?}");
    let mut rng = Rng(0x6d6b_7600_0000_0001);
    let (mut ok, mut err, mut panics, mut leaks, mut hangs) = (0, 0, Vec::new(), Vec::new(), Vec::new());
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    for case in 0..cases {
        let f = mutate(files[case % files.len()], &mut rng);
        let t0 = Instant::now();
        match std::panic::catch_unwind(|| run_demux(&f)) {
            Ok(Ok(_)) => ok += 1,
            Ok(Err(e)) if e.contains("LEAK") || e.contains("leak") || e.contains("DPB over") || e.contains("on and on") => leaks.push((case, e)),
            Ok(Err(_)) => err += 1,
            Err(_) => panics.push(case),
        }
        if t0.elapsed() > Duration::from_secs(2) {
            hangs.push(case);
        }
    }
    std::panic::set_hook(hook);
    println!(
        "matroska/hevc mutation loop: {cases} cases in {:.2} s: {ok} played through, {err} errors, {} panics, {} leaks, {} slow",
        start.elapsed().as_secs_f64(),
        panics.len(),
        leaks.len(),
        hangs.len()
    );
    assert!(panics.is_empty(), "panics in cases {panics:?}");
    assert!(leaks.is_empty(), "leaks: {leaks:?}");
    assert!(hangs.is_empty(), "slow cases: {hangs:?}");
    assert!(err > cases / 10, "the mutations should break many files ({err} errors)");
    assert!(ok > cases / 20, "some damaged files should still play ({ok})");
}

pub(crate) const T64_MKV: &[u8] = include_bytes!("../fixtures/t64.mkv");
pub(crate) const T64_MP4: &[u8] = include_bytes!("../fixtures/t64.mp4");

/// Chapters, tags and track names as the media probe reads them, then the video path: (chapters, tags,
/// pictures).
fn run_extras(file: &[u8]) -> Result<(usize, usize, usize), String> {
    let (chapters, tags) = if file.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        let m = crate::mkv::read(&mut Cursor::new(file))?;
        if m.tracks.iter().any(|t| t.name.len() > file.len()) {
            return Err("LEAK-like failure: a name longer than the file".into());
        }
        (m.chapters, m.tags.len())
    } else {
        let m = mp4::read(&mut Cursor::new(file))?;
        (m.chapters, m.tags.len())
    };
    if chapters.len() > 1000 || tags > 1000 {
        return Err("LEAK-like failure: over 1000 chapters or tags".into());
    }
    if chapters.iter().any(|c| !(c.start.is_finite() && c.end >= c.start)) {
        return Err("LEAK-like failure: a chapter ending before it starts".into());
    }
    Ok((chapters.len(), tags, run_demux(file)?))
}

/// Damage inside `range` of the file only (where the chapters, tags and names are), so their readers see it.
fn mutate_in(src: &[u8], range: std::ops::Range<usize>, rng: &mut Rng) -> Vec<u8> {
    let mut f = src.to_vec();
    for _ in 0..1 + rng.below(6) {
        let i = range.start + rng.below(range.len());
        f[i] = if rng.below(2) == 0 { f[i] ^ (1 << rng.below(8)) } else { rng.next() as u8 };
    }
    f
}

#[test]
fn chapters_tags_and_names_mutation_loop_never_panics() {
    let cases = 4000;
    let start = Instant::now();
    assert_eq!(run_extras(T64_MKV), Ok((3, 2, 45)));
    assert_eq!(run_extras(T64_MP4).map(|r| (r.0, r.2)), Ok((3, 45)));
    // where the extras are: Matroska's Chapters and Tags elements; the MP4 file's moov (at its end)
    let at = |f: &[u8], id: &[u8]| f.windows(id.len()).position(|w| w == id).unwrap();
    let mkv_range = at(T64_MKV, &[0x10, 0x43, 0xA7, 0x70])..T64_MKV.len().min(at(T64_MKV, &[0x10, 0x43, 0xA7, 0x70]) + 400);
    let tags_at = T64_MKV.windows(4).rposition(|w| w == [0x12, 0x54, 0xC3, 0x67]).unwrap();
    let tags_range = tags_at..T64_MKV.len();
    let mp4_range = at(T64_MP4, b"moov") - 4..T64_MP4.len();
    let mut rng = Rng(0x7436_3400_0000_0001);
    let (mut ok, mut err, mut panics, mut leaks, mut hangs) = (0, 0, Vec::new(), Vec::new(), Vec::new());
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    for case in 0..cases {
        let f = match case % 4 {
            0 => mutate_in(T64_MKV, mkv_range.clone(), &mut rng),
            1 => mutate_in(T64_MKV, tags_range.clone(), &mut rng),
            2 => mutate_in(T64_MP4, mp4_range.clone(), &mut rng),
            _ => mutate([T64_MKV, T64_MP4][rng.below(2)], &mut rng),
        };
        let t0 = Instant::now();
        match std::panic::catch_unwind(|| run_extras(&f)) {
            Ok(Ok(_)) => ok += 1,
            Ok(Err(e)) if e.contains("LEAK") || e.contains("leak") || e.contains("on and on") => leaks.push((case, e)),
            Ok(Err(_)) => err += 1,
            Err(_) => panics.push(case),
        }
        if t0.elapsed() > Duration::from_secs(2) {
            hangs.push(case);
        }
    }
    std::panic::set_hook(hook);
    println!(
        "chapters/tags/names mutation loop: {cases} cases in {:.2} s: {ok} read through, {err} errors, {} panics, {} leaks, {} slow",
        start.elapsed().as_secs_f64(),
        panics.len(),
        leaks.len(),
        hangs.len()
    );
    assert!(panics.is_empty(), "panics in cases {panics:?}");
    assert!(leaks.is_empty(), "leaks: {leaks:?}");
    assert!(hangs.is_empty(), "slow cases: {hangs:?}");
    // damaged extras are left out, not refused: most cases still read through
    assert!(ok > cases / 2 && err > cases / 50, "{ok} read through, {err} errors");
}

// ---- AV1 ----------------------------------------------------------------------------------------------------------
/// Surfaces with reference counts for av1::play, checking what a decoder would be given: picture parameters
/// of the right size, tiles inside their sample, a surface in every slot an inter frame refers to.
struct Pool {
    refs: Vec<u32>,
    seq: crate::av1::SequenceHeader,
    sample: usize,
    fault: Option<String>,
    /// A control: the first release is lost, which the loop must report as a leak.
    forget_one: bool,
}

impl crate::av1::Target for Pool {
    fn acquire(&mut self) -> Option<u32> {
        let i = self.refs.iter().position(|&r| r == 0)?;
        self.refs[i] = 1;
        Some(i as u32)
    }
    fn retain(&mut self, id: u32) {
        self.refs[id as usize] += 1;
    }
    fn release(&mut self, id: u32) {
        if std::mem::take(&mut self.forget_one) {
            return;
        }
        match self.refs[id as usize].checked_sub(1) {
            Some(n) => self.refs[id as usize] = n,
            None => self.fault = Some(format!("LEAK: surface {id} released once too often")),
        }
    }
    fn decode(&mut self, frame: &crate::av1::Frame, id: u32, slots: &[Option<u32>; 8]) -> Result<(), String> {
        let p = crate::dxva::av1_pic_params(&self.seq, frame, id, slots, 0);
        if p.len() != crate::dxva::AV1_PIC_PARAMS_SIZE {
            return Err(format!("LEAK-like failure: picture parameters of {} octets", p.len()));
        }
        if frame.tiles.iter().any(|t| t.size == 0 || t.offset + t.size > self.sample) {
            return Err("LEAK-like failure: a tile outside its sample".into());
        }
        let h = &frame.header;
        if !h.frame_is_intra && h.ref_frame_idx.iter().any(|&r| slots[r].is_none()) {
            return Err("LEAK-like failure: a reference slot without a surface".into());
        }
        Ok(())
    }
}

/// Damage inside one AV1 sample (the OBUs), after the reader: the header parser sees it.
fn damage_sample(buf: &mut Vec<u8>, rng: &mut Rng) {
    if buf.is_empty() {
        return;
    }
    match rng.below(4) {
        0 => {
            for _ in 0..1 + rng.below(4) {
                let i = rng.below(buf.len());
                buf[i] ^= 1 << rng.below(8);
            }
        }
        1 => buf.truncate(rng.below(buf.len())),
        2 => {
            for _ in 0..1 + rng.below(8) {
                let i = rng.below(buf.len());
                buf[i] = rng.next() as u8;
            }
        }
        _ => {
            // the first 32 octets (OBU headers, sizes, the frame header) take the hits
            let n = buf.len().min(32);
            let i = rng.below(n);
            buf[i] = rng.next() as u8;
        }
    }
}

/// The reader and the AV1 header parsing and reference bookkeeping on one file, as the player drives them, with a
/// seek to the middle and on to the end; returns the frames shown.
fn run_av1(file: &[u8]) -> Result<usize, String> {
    run_av1_with(file, None, false)
}

/// run_av1, with some samples damaged after reading (`damage`), or with a release lost (`forget_one`, a control).
fn run_av1_with(file: &[u8], mut damage: Option<&mut Rng>, forget_one: bool) -> Result<usize, String> {
    use crate::av1;
    use crate::demux::{Codec, Demuxer};
    let mut cur = Cursor::new(file);
    let (mut dm, video) = Demuxer::open(&mut cur)?;
    if !matches!(video.codec, Codec::Av1) {
        return Err(format!("{} is not AV1", video.codec.name()));
    }
    let seq = av1::parse_av1c(&video.config)?.ok_or("no sequence header")?;
    av1::check_supported(&seq)?;
    let mut st = av1::Av1 { seq: Some(seq.clone()), ..Default::default() };
    let mut pool = Pool { refs: vec![0; 40], seq, sample: 0, fault: None, forget_one };
    let mut slots = [None; av1::NUM_REF_FRAMES];
    let (mut shown, mut units) = (0, 0);
    let mut buf = Vec::new();
    let mut outcome = Ok(());
    'passes: for pass in 0..2 {
        if pass == 1 {
            dm.seek(&mut cur, video.duration / 2.0)?;
            st.reset();
            for id in slots.iter_mut().filter_map(|s| s.take()) {
                av1::Target::release(&mut pool, id);
            }
        }
        loop {
            buf.clear();
            let Some(_) = dm.next(&mut cur, &mut buf)? else { break };
            units += 1;
            if units > 10_000 {
                return Err("the reader runs on and on".into());
            }
            if let Some(rng) = damage.as_deref_mut() {
                if rng.below(3) == 0 {
                    damage_sample(&mut buf, rng);
                }
            }
            let jobs = match st.temporal_unit(&buf) {
                Ok(j) => j,
                Err(e) => {
                    outcome = Err(e);
                    break 'passes;
                }
            };
            if let Some(s) = &st.seq {
                pool.seq = s.clone();
            }
            pool.sample = buf.len();
            let (done, r) = av1::play(jobs, &mut slots, &mut pool, &|_| false);
            // the shown surface goes through the display queue at once
            shown += done.shown.is_some() as usize;
            for id in done.held {
                av1::Target::release(&mut pool, id);
            }
            if let Err(e) = r {
                outcome = Err(e);
                break 'passes;
            }
        }
    }
    for id in slots.iter_mut().filter_map(|s| s.take()) {
        av1::Target::release(&mut pool, id);
    }
    if let Some(f) = pool.fault {
        return Err(f);
    }
    let lost = pool.refs.iter().filter(|&&r| r != 0).count();
    if lost != 0 {
        return Err(format!("LEAK: {lost} of 40 surfaces did not come back"));
    }
    outcome.map(|_| shown)
}

#[test]
fn av1_mutation_loop_never_panics() {
    use crate::av1::tests::{A64_10_MKV, A64_GRAIN, A64_LIVE, A64_MP4};
    let cases = 20_000;
    let start = Instant::now();
    let files = [A64_MP4, A64_10_MKV, A64_GRAIN, A64_LIVE];
    // the unmutated files go all the way: every unit, then from the middle on again
    let whole: Vec<usize> = files.iter().map(|f| run_av1(f).unwrap()).collect();
    // (the live copy has no duration, so its "middle" is the start)
    assert_eq!(whole, [30 + 18, 20 + 10, 24 + 12, 24 + 24], "whole files");
    // the control: a lost release is caught
    let lost = run_av1_with(A64_MP4, None, true);
    assert!(lost.as_ref().is_err_and(|e| e.contains("LEAK")), "{lost:?}");
    let mut rng = Rng(0xa1a1_0000_0000_0001);
    let mut inner = Rng(0xa1a1_0000_0000_0002);
    let (mut ok, mut err, mut panics, mut leaks, mut hangs) = (0, 0, Vec::new(), Vec::new(), Vec::new());
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    for case in 0..cases {
        // half the cases damage the file, half the samples the reader gives (the OBUs and frame headers)
        let src = files[case % files.len()];
        let damage_inside = case % 2 == 1;
        let f = if damage_inside { src.to_vec() } else { mutate(src, &mut rng) };
        let t0 = Instant::now();
        let mut r = Rng(inner.next() | 1);
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_av1_with(&f, damage_inside.then_some(&mut r), false))) {
            Ok(Ok(_)) => ok += 1,
            Ok(Err(e)) if e.contains("LEAK") || e.contains("on and on") => leaks.push((case, e)),
            Ok(Err(_)) => err += 1,
            Err(_) => panics.push(case),
        }
        if t0.elapsed() > Duration::from_secs(2) {
            hangs.push(case);
        }
    }
    std::panic::set_hook(hook);
    println!(
        "av1 mutation loop: {cases} cases in {:.2} s: {ok} played through, {err} errors, {} panics, {} leaks, {} slow",
        start.elapsed().as_secs_f64(),
        panics.len(),
        leaks.len(),
        hangs.len()
    );
    assert!(panics.is_empty(), "panics in cases {panics:?}");
    assert!(leaks.is_empty(), "leaks: {leaks:?}");
    assert!(hangs.is_empty(), "slow cases: {hangs:?}");
    assert!(err > cases / 10, "the mutations should break many files ({err} errors)");
    assert!(ok > cases / 20, "some damaged files should still play ({ok})");
}
// ---- VP9 ----------------------------------------------------------------------------------------------------------
/// Surfaces with reference counts for vp9::play, checking what a decoder would be given: picture parameters of
/// the right size, the frame inside its sample and long enough for its headers, a surface in every slot an inter
/// frame refers to.
struct Vp9Pool {
    refs: Vec<u32>,
    sample: usize,
    fault: Option<String>,
    /// A control: the first release is lost, which the loop must report as a leak.
    forget_one: bool,
}

impl crate::vp9::Target for Vp9Pool {
    fn acquire(&mut self) -> Option<u32> {
        let i = self.refs.iter().position(|&r| r == 0)?;
        self.refs[i] = 1;
        Some(i as u32)
    }
    fn retain(&mut self, id: u32) {
        self.refs[id as usize] += 1;
    }
    fn release(&mut self, id: u32) {
        if std::mem::take(&mut self.forget_one) {
            return;
        }
        match self.refs[id as usize].checked_sub(1) {
            Some(n) => self.refs[id as usize] = n,
            None => self.fault = Some(format!("LEAK: surface {id} released once too often")),
        }
    }
    fn decode(&mut self, frame: &crate::vp9::Frame, id: u32, slots: &[Option<u32>; 8]) -> Result<(), String> {
        let p = crate::dxva::vp9_pic_params(frame, id, slots, 0);
        if p.len() != crate::dxva::VP9_PIC_PARAMS_SIZE {
            return Err(format!("LEAK-like failure: picture parameters of {} octets", p.len()));
        }
        let h = &frame.header;
        if frame.offset + frame.size > self.sample || h.uncompressed_header_size + h.header_size_in_bytes as usize > frame.size {
            return Err("LEAK-like failure: a frame outside its sample".into());
        }
        if !h.frame_is_intra() && h.ref_frame_idx.iter().any(|&r| slots[r as usize].is_none()) {
            return Err("LEAK-like failure: a reference slot without a surface".into());
        }
        Ok(())
    }
}

/// The reader and the VP9 header parsing and reference bookkeeping on one file, as the player drives them, with a
/// seek to the middle and on to the end; returns the frames shown.
fn run_vp9(file: &[u8]) -> Result<usize, String> {
    run_vp9_with(file, None, false)
}

/// run_vp9, with some samples damaged after reading (`damage`), or with a release lost (`forget_one`, a control).
fn run_vp9_with(file: &[u8], mut damage: Option<&mut Rng>, forget_one: bool) -> Result<usize, String> {
    use crate::demux::{Codec, Demuxer};
    use crate::vp9;
    let mut cur = Cursor::new(file);
    let (mut dm, video) = Demuxer::open(&mut cur)?;
    if !matches!(video.codec, Codec::Vp9) {
        return Err(format!("{} is not VP9", video.codec.name()));
    }
    let mut st = vp9::Vp9::default();
    let mut pool = Vp9Pool { refs: vec![0; 40], sample: 0, fault: None, forget_one };
    let mut slots = [None; vp9::NUM_REF_FRAMES];
    let (mut shown, mut units) = (0, 0);
    let mut buf = Vec::new();
    let mut outcome = Ok(());
    'passes: for pass in 0..2 {
        if pass == 1 {
            dm.seek(&mut cur, video.duration / 2.0)?;
            st.reset();
            for id in slots.iter_mut().filter_map(|s| s.take()) {
                vp9::Target::release(&mut pool, id);
            }
        }
        loop {
            buf.clear();
            let Some(_) = dm.next(&mut cur, &mut buf)? else { break };
            units += 1;
            if units > 10_000 {
                return Err("the reader runs on and on".into());
            }
            if let Some(rng) = damage.as_deref_mut() {
                if rng.below(3) == 0 {
                    damage_sample(&mut buf, rng);
                }
            }
            let jobs = match st.sample(&buf) {
                Ok(j) => j,
                Err(e) => {
                    outcome = Err(e);
                    break 'passes;
                }
            };
            pool.sample = buf.len();
            let (done, r) = vp9::play(jobs, &mut slots, &mut pool, &|_| false);
            shown += done.shown.is_some() as usize;
            for id in done.held {
                vp9::Target::release(&mut pool, id);
            }
            if let Err(e) = r {
                outcome = Err(e);
                break 'passes;
            }
        }
    }
    for id in slots.iter_mut().filter_map(|s| s.take()) {
        vp9::Target::release(&mut pool, id);
    }
    if let Some(f) = pool.fault {
        return Err(f);
    }
    let lost = pool.refs.iter().filter(|&&r| r != 0).count();
    if lost != 0 {
        return Err(format!("LEAK: {lost} of 40 surfaces did not come back"));
    }
    outcome.map(|_| shown)
}

#[test]
fn vp9_mutation_loop_never_panics() {
    use crate::vp9::tests::{V64_10_MKV, V64_LIVE, V64_MP4, V64_WEBM};
    let cases = 20_000;
    let start = Instant::now();
    let files = [V64_WEBM, V64_10_MKV, V64_MP4, V64_LIVE];
    // the unmutated files go all the way: every sample, then from the middle on again
    let whole: Vec<usize> = files.iter().map(|f| run_vp9(f).unwrap()).collect();
    assert_eq!(whole, WHOLE_VP9, "whole files");
    // the control: a lost release is caught
    let lost = run_vp9_with(V64_WEBM, None, true);
    assert!(lost.as_ref().is_err_and(|e| e.contains("LEAK")), "{lost:?}");
    let mut rng = Rng(0x9090_0000_0000_0001);
    let mut inner = Rng(0x9090_0000_0000_0002);
    let (mut ok, mut err, mut panics, mut leaks, mut hangs) = (0, 0, Vec::new(), Vec::new(), Vec::new());
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    for case in 0..cases {
        // half the cases damage the file, half the samples the reader gives (superframe indexes, frame headers)
        let src = files[case % files.len()];
        let damage_inside = case % 2 == 1;
        let f = if damage_inside { src.to_vec() } else { mutate(src, &mut rng) };
        let t0 = Instant::now();
        let mut r = Rng(inner.next() | 1);
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_vp9_with(&f, damage_inside.then_some(&mut r), false))) {
            Ok(Ok(_)) => ok += 1,
            Ok(Err(e)) if e.contains("LEAK") || e.contains("on and on") => leaks.push((case, e)),
            Ok(Err(_)) => err += 1,
            Err(_) => panics.push(case),
        }
        if t0.elapsed() > Duration::from_secs(2) {
            hangs.push(case);
        }
    }
    std::panic::set_hook(hook);
    println!(
        "vp9 mutation loop: {cases} cases in {:.2} s: {ok} played through, {err} errors, {} panics, {} leaks, {} slow",
        start.elapsed().as_secs_f64(),
        panics.len(),
        leaks.len(),
        hangs.len()
    );
    assert!(panics.is_empty(), "panics in cases {panics:?}");
    assert!(leaks.is_empty(), "leaks: {leaks:?}");
    assert!(hangs.is_empty(), "slow cases: {hangs:?}");
    assert!(err > cases / 10, "the mutations should break many files ({err} errors)");
    assert!(ok > cases / 20, "some damaged files should still play ({ok})");
}

/// Frames shown by run_vp9 on the whole fixtures (all samples, then from the middle on again; the live copy has
/// no duration, so its "middle" is the start).
const WHOLE_VP9: [usize; 4] = [30 + 18, 20 + 10, 24 + 12, 30 + 30];

// ---- sound -----------------------------------------------------------------------------------------------------
pub(crate) const S64: [&[u8]; 34] = [
    include_bytes!("../fixtures/s64.wav"),
    include_bytes!("../fixtures/s64.flac"),
    include_bytes!("../fixtures/s64-6ch.flac"),
    include_bytes!("../fixtures/s64.ogg"),
    include_bytes!("../fixtures/s64-flac.oga"),
    include_bytes!("../fixtures/s64-vorbis.webm"),
    include_bytes!("../fixtures/s64-flac.mka"),
    include_bytes!("../fixtures/s64-flac.mp4"),
    include_bytes!("../fixtures/s64.opus"),
    include_bytes!("../fixtures/s64-silk.opus"),
    include_bytes!("../fixtures/s64-hybrid.opus"),
    include_bytes!("../fixtures/s64-6ch.opus"),
    include_bytes!("../fixtures/s64-opus.webm"),
    include_bytes!("../fixtures/s64-opus.mp4"),
    include_bytes!("../fixtures/s64-aac.m4a"),
    include_bytes!("../fixtures/s64.aac"),
    include_bytes!("../fixtures/s64-aac6.mka"),
    include_bytes!("../fixtures/s64.mp3"),
    include_bytes!("../fixtures/s64-8k.mp3"),
    include_bytes!("../fixtures/s64-mp3.mp4"),
    include_bytes!("../fixtures/s64-mp3.mka"),
    include_bytes!("../fixtures/s64.ac3"),
    include_bytes!("../fixtures/s64-ac3.mka"),
    include_bytes!("../fixtures/s64.eac3"),
    include_bytes!("../fixtures/s64-eac3.mp4"),
    include_bytes!("../fixtures/s64-dep.eac3"),
    include_bytes!("../fixtures/s64.dts"),
    include_bytes!("../fixtures/s64-14le.dts"),
    include_bytes!("../fixtures/s64-dts.mka"),
    include_bytes!("../fixtures/s64-alac.m4a"),
    include_bytes!("../fixtures/s64-alac.mov"),
    include_bytes!("../fixtures/s64-alac24.mka"),
    include_bytes!("../fixtures/s64-alac6.m4a"),
    include_bytes!("../fixtures/s64-alac-seek.mka"),
];

/// The ALAC fixtures' places in S64.
const ALAC: std::ops::Range<usize> = 29..34;

/// Samples decoded from each whole sound fixture (frames per channel) and an FNV-1a hash of them. Checked against
/// FFmpeg's decoding (bit-exact for WAV and FLAC, within 1.8e-7 for Vorbis; Ogg and WebM decode alike; Opus
/// against FFmpeg's libopus decoder: opus_compare 99.8 or better, SNR 108 dB or better, SILK bit-exact; Opus in
/// Ogg, WebM and MP4 decode alike; AAC and MP3 through Media Foundation against FFmpeg's decoders: the same
/// lengths and alignment, AAC SNR 136 dB or better, MP3 88 dB or better; AC-3 and E-AC-3, undithered, against
/// FFmpeg's ac3/eac3 decoders: the same lengths, SNR 103.07 dB or better; the E-AC-3 7.1 programme (a dependent
/// substream) channel by channel against the substreams decoded alone; DTS against FFmpeg's dca decoder: SNR
/// 114.43 dB or better, the 14-bit little-endian copy alike; ALAC through Media Foundation bit-exact against
/// the WAV and FLAC fixtures it was made from and against FFmpeg's decoding).
const S64_WHOLE: [(u64, u64); 34] = [
    (2000, 0x182d_05cd_a0ea_6ba5),
    (2000, 0x34e6_af56_8bdf_00a5),
    (2756, 0xe71b_5453_38dc_e105),
    (2000, 0x6490_1131_b5ec_3332),
    (2000, 0x34e6_af56_8bdf_00a5),
    (2000, 0x6490_1131_b5ec_3332),
    (2000, 0x34e6_af56_8bdf_00a5),
    (2000, 0xbb48_1075_2569_8f03),
    (12000, 0x9810_c499_a748_f8a8),
    (12000, 0xd765_2125_a57a_cca5),
    (12000, 0x8ea6_df38_48ef_094c),
    (12000, 0xe84d_6fdb_8edd_40f1),
    (12000, 0x9810_c499_a748_f8a8),
    (12000, 0x9810_c499_a748_f8a8),
    (12000, 0x40e2_d2a9_f5ac_4140),
    (3072, 0x35e0_793a_e16f_6334),
    (12288, 0x1031_bc55_853a_9dd6),
    (12000, 0x42e6_0e86_43a9_7636),
    (2000, 0x9d85_34c7_ac89_ab5c),
    (12000, 0x5e20_8828_91e2_e321),
    (12000, 0x5e20_8828_91e2_e321),
    (12288, 0x5b62_2fd7_9276_d679),
    (12288, 0xc253_fb39_be49_0ec6),
    (12288, 0x148a_06b7_df2d_30b1),
    (12288, 0x148a_06b7_df2d_30b1),
    (12288, 0xa85b_055e_bef5_1ff6),
    (12288, 0xabd9_b26f_40b8_74fe),
    (12288, 0xabd9_b26f_40b8_74fe),
    (12288, 0xe7d2_23c2_bf07_229c),
    // ALAC: the same samples as the WAV (twice), the FLAC and the 6-channel FLAC fixtures, so the same sums
    (2000, 0x182d_05cd_a0ea_6ba5),
    (2000, 0x182d_05cd_a0ea_6ba5),
    (2000, 0x34e6_af56_8bdf_00a5),
    (2756, 0xe71b_5453_38dc_e105),
    (17640, 0x9062_ffa2_50fa_0765),
];

#[derive(Debug, PartialEq, Eq)]
struct SoundRun {
    frames: u64,
    hash: u64,
}

/// A sound file through the whole portable path: the track decoded to its end (every block's samples must be its
/// frames times the channels), then again from the middle after a seek, then through the pipeline to 48 kHz
/// stereo (each call must give exactly the frames asked for, all finite). `forget` (a control) loses one frame
/// of one block from the count, which must be reported as a leak.
fn run_sound(file: &[u8], forget: bool) -> Result<SoundRun, String> {
    use crate::sound::{Out, Pipeline, Track};
    let start = Instant::now();
    let mut t = Track::open(Box::new(Cursor::new(file.to_vec())))?;
    let ch = t.info.channels as usize;
    let mut out = Out::default();
    let (mut frames, mut hash, mut blocks) = (0u64, 0xcbf2_9ce4_8422_2325u64, 0u64);
    let account = |t: &Track, out: &Out, b: crate::sound::Block, blocks: u64| -> Result<(), String> {
        let got = if t.info.float { out.float.len() } else { out.int.len() };
        let got = if forget && blocks == 1 { got.saturating_sub(ch) } else { got };
        if got != b.frames * ch {
            return Err(format!("LEAK: a block of {} frames came with {got} samples ({ch} channels)", b.frames));
        }
        if b.frames > 1 << 20 {
            return Err(format!("LEAK-like failure: a block of {} frames", b.frames));
        }
        Ok(())
    };
    loop {
        if start.elapsed() > Duration::from_secs(2) || blocks > 200_000 {
            return Err("on and on: the track does not end".into());
        }
        out.clear();
        let Some(b) = t.next(&mut out)? else { break };
        account(&t, &out, b, blocks)?;
        blocks += 1;
        // the part of the block at or after the start
        let lo = ((-b.pos).max(0) as usize).min(b.frames);
        frames += (b.frames - lo) as u64;
        if t.info.float {
            for v in &out.float[lo * ch..] {
                hash = (hash ^ v.to_bits() as u64).wrapping_mul(0x100_0000_01b3);
            }
        } else {
            for v in &out.int[lo * ch..] {
                hash = (hash ^ *v as u32 as u64).wrapping_mul(0x100_0000_01b3);
            }
        }
    }
    // from the middle again
    t.seek(t.info.duration / 2.0)?;
    for n in 0..64 {
        out.clear();
        let Some(b) = t.next(&mut out)? else { break };
        account(&t, &out, b, n + 2)?;
    }
    // the pipeline, as the player drives it
    let t = Track::open(Box::new(Cursor::new(file.to_vec())))?;
    let mut p = Pipeline::new(Some(t), 48000, 2, 3);
    p.seek(0.0);
    let mut buf = Vec::new();
    for _ in 0..8 {
        buf.clear();
        p.take(960, &mut buf);
        if buf.len() != 1920 || buf.iter().any(|v| !v.is_finite()) {
            return Err(format!("LEAK-like failure: the pipeline gave {} samples for 1920 (or a non-finite one)", buf.len()));
        }
    }
    p.seek(0.1);
    buf.clear();
    p.take(960, &mut buf);
    if buf.len() != 1920 {
        return Err("LEAK-like failure: the pipeline after a seek".into());
    }
    Ok(SoundRun { frames, hash })
}

#[test]
fn sound_fixtures_decode_to_their_checksums() {
    let got: Vec<(u64, u64)> = S64.iter().map(|f| run_sound(f, false).map(|r| (r.frames, r.hash)).unwrap()).collect();
    println!("sound fixtures: {got:x?}");
    assert_eq!(got, S64_WHOLE);
}

/// Media Foundation's decoders give back what they take: the private memory of this process after decoding the
/// AAC, MP3 and ALAC fixtures 150 times grows by less than 8 MB; the control (each output sample's release left
/// out) must grow it by more than 20 MB in 60 times. The memory is the whole process's, so the measuring runs in a
/// child process of its own: tests running beside it in the same process would count as growth.
#[test]
fn media_foundation_decoders_release_what_they_take() {
    const CHILD: &str = "REELPORT_MF_MEMORY_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let name = "mutate::media_foundation_decoders_release_what_they_take";
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([name, "--exact", "--nocapture", "--test-threads=1"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        println!("{text}");
        assert!(out.status.success() && text.contains("1 passed"), "child: {text}{}", String::from_utf8_lossy(&out.stderr));
        return;
    }
    use crate::sound::{Out, Track};
    #[repr(C)]
    #[derive(Default)]
    struct Counters {
        cb: u32,
        faults: u32,
        sizes: [usize; 8],
        private: usize,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> isize;
        fn K32GetProcessMemoryInfo(process: isize, counters: *mut Counters, cb: u32) -> i32;
    }
    let private = || {
        let mut c = Counters { cb: std::mem::size_of::<Counters>() as u32, ..Default::default() };
        // SAFETY: this process's counters into a PROCESS_MEMORY_COUNTERS_EX-shaped struct of the size given
        unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
        c.private as f64 / 1e6
    };
    let run = |times: usize, leak: bool| -> f64 {
        let before = private();
        for i in 0..times {
            // AAC and MP3, then ALAC (whose decoder adds a buffer of its own to every output sample)
            let f = if i % 12 < 7 { S64[14 + i % 12] } else { S64[ALAC.start + i % 12 - 7] };
            let mut t = Track::open(Box::new(Cursor::new(f.to_vec()))).unwrap();
            if leak {
                t.set_test_fault(4);
            }
            let mut out = Out::default();
            while t.next(&mut out).unwrap().is_some() {
                out.clear();
            }
        }
        private() - before
    };
    run(20, false);
    let normal = run(150, false);
    let control = run(60, true);
    println!("media foundation: private memory +{normal:.1} MB over 150 decodes, +{control:.1} MB with the lost-release control");
    assert!(normal < 8.0, "{normal:.1} MB");
    assert!(control > 20.0, "the control must leak ({control:.1} MB)");
}

/// Replays one case of the sound mutation loop with its panic message shown: SOUND_CASE=N cargo test --release
/// sound_mutation_case -- --ignored --nocapture
#[test]
#[ignore]
fn sound_mutation_case() {
    let want: usize = std::env::var("SOUND_CASE").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let mut rng = Rng(0x5050_0000_0000_0001);
    for case in 0..=want {
        let src = S64[case % S64.len()];
        let f = if case % 2 == 0 {
            mutate(src, &mut rng)
        } else {
            let keep = src.len() / 3;
            let mut f = src[..keep].to_vec();
            f.extend(mutate(&src[keep..], &mut rng));
            f
        };
        if case == want {
            println!("case {case}: fixture {}, {:?}", case % S64.len(), run_sound(&f, false).map(|r| r.frames));
        }
    }
}

/// Damaged ALAC files only (MP4, QuickTime and Matroska; stereo, 24-bit, 5.1): 20,000 cases, each through
/// run_sound (decoded to its end, a seek, the pipeline). Windows' decoder runs in this process, so a crash in it
/// would end the test run; a panic, a lost frame or a slow case fails it. The errors met are counted by kind.
#[test]
fn alac_mutation_loop_never_panics() {
    let cases = 20_000;
    let start = Instant::now();
    let mut rng = Rng(0xA1AC_0000_0000_0001);
    let (mut ok, mut panics, mut leaks, mut hangs) = (0, Vec::new(), Vec::new(), Vec::new());
    let mut kinds: std::collections::BTreeMap<String, usize> = Default::default();
    let only: Option<usize> = std::env::var("ALAC_CASE").ok().and_then(|v| v.parse().ok());
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    for case in 0..cases {
        let src = S64[ALAC.start + case % ALAC.len()];
        // a third damage the headers' end of the file, the rest only past its first third (the packets)
        let f = if case % 3 == 0 {
            mutate(src, &mut rng)
        } else {
            let keep = src.len() / 3;
            let mut f = src[..keep].to_vec();
            f.extend(mutate(&src[keep..], &mut rng));
            f
        };
        // ALAC_CASE=N runs only case N (its time and result printed)
        if only.is_some_and(|n| n != case) {
            continue;
        }
        let t0 = Instant::now();
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_sound(&f, false)));
        if only.is_some() {
            std::panic::set_hook(hook);
            println!("case {case}: fixture {}, {} ms, {:?}", ALAC.start + case % ALAC.len(), t0.elapsed().as_millis(), r.as_ref().map(|r| r.as_ref().map(|s| s.frames)));
            return;
        }
        match r {
            Ok(Ok(_)) => ok += 1,
            Ok(Err(e)) if e.contains("LEAK") || e.contains("on and on") => leaks.push((case, e)),
            Ok(Err(e)) => {
                // the message without its numbers
                let k: String = e.chars().map(|c| if c.is_ascii_digit() { '#' } else { c }).take(90).collect();
                *kinds.entry(k).or_default() += 1;
            }
            Err(_) => panics.push(case),
        }
        if t0.elapsed() > Duration::from_secs(2) {
            hangs.push((case, t0.elapsed().as_millis()));
        }
    }
    std::panic::set_hook(hook);
    let err: usize = kinds.values().sum();
    println!(
        "alac mutation loop: {cases} cases in {:.2} s: {ok} played through, {err} errors, {} panics, {} leaks, {} slow",
        start.elapsed().as_secs_f64(),
        panics.len(),
        leaks.len(),
        hangs.len()
    );
    for (k, n) in &kinds {
        println!("  {n:>6}  {k}");
    }
    assert!(panics.is_empty(), "panics in cases {:?}", &panics[..panics.len().min(20)]);
    assert!(leaks.is_empty(), "leaks: {:?}", &leaks[..leaks.len().min(10)]);
    assert!(hangs.is_empty(), "slow cases: {hangs:?}");
    assert!(err > cases / 20, "the mutations should break many files ({err} errors)");
    assert!(ok > cases / 20, "some damaged files should still play ({ok})");
}

#[test]
fn sound_mutation_loop_never_panics() {
    let cases = 20_000;
    let start = Instant::now();
    // the control: a lost frame is caught
    let lost = run_sound(S64[1], true);
    assert!(lost.as_ref().is_err_and(|e| e.contains("LEAK")), "{lost:?}");
    let mut rng = Rng(0x5050_0000_0000_0001);
    let (mut ok, mut err, mut panics, mut leaks, mut hangs) = (0, 0, Vec::new(), Vec::new(), Vec::new());
    let mut played = [0usize; S64.len()];
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    for case in 0..cases {
        let src = S64[case % S64.len()];
        // half the cases damage the headers' end of the file, half only past its first third (the packets)
        let f = if case % 2 == 0 {
            mutate(src, &mut rng)
        } else {
            let keep = src.len() / 3;
            let mut f = src[..keep].to_vec();
            f.extend(mutate(&src[keep..], &mut rng));
            f
        };
        let t0 = Instant::now();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_sound(&f, false))) {
            Ok(Ok(_)) => {
                ok += 1;
                played[case % S64.len()] += 1;
            }
            Ok(Err(e)) if e.contains("LEAK") || e.contains("on and on") => leaks.push((case, e)),
            Ok(Err(_)) => err += 1,
            Err(_) => panics.push(case),
        }
        if t0.elapsed() > Duration::from_secs(2) {
            hangs.push(case);
        }
    }
    std::panic::set_hook(hook);
    println!(
        "sound mutation loop: {cases} cases in {:.2} s: {ok} played through, {err} errors, {} panics, {} leaks, {} slow",
        start.elapsed().as_secs_f64(),
        panics.len(),
        leaks.len(),
        hangs.len()
    );
    println!("  played through per fixture: {played:?}");
    assert!(panics.is_empty(), "panics in cases {:?}", &panics[..panics.len().min(20)]);
    assert!(leaks.is_empty(), "leaks: {:?}", &leaks[..leaks.len().min(10)]);
    assert!(hangs.is_empty(), "slow cases: {hangs:?}");
    assert!(err > cases / 20, "the mutations should break many files ({err} errors)");
    assert!(ok > cases / 20, "some damaged files should still play ({ok})");
}

/// FLV fixtures (FFmpeg, black box, -c copy): b64.mp4's H.264 with s64-aac.m4a's AAC and a keyframes index, h64.mp4's
/// HEVC (Enhanced RTMP FourCC tags) with the same AAC, and s64.wav as 16-bit PCM at 11025 Hz without metadata.
pub(crate) const B64_FLV: &[u8] = include_bytes!("../fixtures/b64.flv");
pub(crate) const H64_FLV: &[u8] = include_bytes!("../fixtures/h64.flv");
pub(crate) const S64_PCM_FLV: &[u8] = include_bytes!("../fixtures/s64-pcm.flv");

/// Damage aimed at FLV's own fields: a tag's DataSize, back-pointer, type, time or first data octet.
fn mutate_tags(src: &[u8], rng: &mut Rng) -> Vec<u8> {
    let mut f = src.to_vec();
    let mut starts = Vec::new();
    let mut p = 13;
    while p + 11 <= f.len() {
        starts.push(p);
        p += 11 + (((f[p + 1] as usize) << 16) | ((f[p + 2] as usize) << 8) | f[p + 3] as usize) + 4;
    }
    for _ in 0..1 + rng.below(6) {
        let s = starts[rng.below(starts.len())];
        match rng.below(5) {
            0 => f[s + 1..s + 4].copy_from_slice(&(rng.next() as u32 & 0xFF_FFFF).to_be_bytes()[1..]),
            1 if s >= 4 => f[s - 4..s].copy_from_slice(&(rng.next() as u32).to_be_bytes()),
            2 => f[s] = [8, 9, 18, 15, 0x28, 0x29, 0x48][rng.below(7)],
            3 => f[s + 4..s + 8].copy_from_slice(&(rng.next() as u32).to_be_bytes()),
            _ if s + 12 < f.len() => f[s + 11] = rng.next() as u8,
            _ => {}
        }
    }
    f
}

/// The FLV fixtures through the reader, the codec bookkeeping (run_demux: all frames, a seek, on to the end) and
/// the sound path (run_sound: decoded to the end, a seek, the pipeline): 6000 damaged copies (20,000 and more with flv.exe fuzz), half with
/// general damage and half with damage to the tags' own fields. A panic, a leak, a lost frame or a slow case
/// fails it; the errors met are counted by kind.
#[test]
fn flv_mutation_loop_never_panics() {
    let cases = 6000;
    let files = [B64_FLV, H64_FLV, S64_PCM_FLV];
    // the whole files: every picture and the sound
    assert_eq!(run_demux(B64_FLV).unwrap(), 30);
    assert!(run_demux(H64_FLV).unwrap() > 30);
    for f in files {
        assert!(run_sound(f, false).unwrap().frames > 0);
    }
    // 11028 octets of 16-bit stereo PCM in the tags
    assert_eq!(run_sound(S64_PCM_FLV, false).unwrap().frames, 2757);
    let start = Instant::now();
    let mut rng = Rng(0xF1F1_0000_0000_0011);
    let (mut video_ok, mut sound_ok, mut panics, mut leaks, mut hangs) = (0, 0, Vec::new(), Vec::new(), Vec::new());
    let mut kinds: std::collections::BTreeMap<String, usize> = Default::default();
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    for case in 0..cases {
        let src = files[case % files.len()];
        let f = if case % 2 == 0 { mutate(src, &mut rng) } else { mutate_tags(src, &mut rng) };
        let t0 = Instant::now();
        for (what, r) in [
            ("video", std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_demux(&f).map(|_| ())))),
            ("sound", std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run_sound(&f, false).map(|_| ())))),
        ] {
            match r {
                Ok(Ok(())) if what == "video" => video_ok += 1,
                Ok(Ok(())) => sound_ok += 1,
                Ok(Err(e)) if e.contains("LEAK") || e.contains("leak") || e.contains("DPB over") || e.contains("on and on") => leaks.push((case, e)),
                Ok(Err(e)) => {
                    let k: String = e.chars().map(|c| if c.is_ascii_digit() { '#' } else { c }).take(80).collect();
                    *kinds.entry(format!("{what}: {k}")).or_default() += 1;
                }
                Err(_) => panics.push((case, what)),
            }
        }
        if t0.elapsed() > Duration::from_secs(2) {
            hangs.push((case, t0.elapsed().as_millis()));
        }
    }
    std::panic::set_hook(hook);
    let err: usize = kinds.values().sum();
    println!(
        "flv mutation loop: {cases} cases in {:.2} s: video played through {video_ok}, sound played through {sound_ok}, {err} errors, {} panics, {} leaks, {} slow",
        start.elapsed().as_secs_f64(),
        panics.len(),
        leaks.len(),
        hangs.len()
    );
    for (k, n) in kinds.iter().filter(|(_, n)| **n >= 20) {
        println!("  {n:>6}  {k}");
    }
    assert!(panics.is_empty(), "panics in cases {:?}", &panics[..panics.len().min(20)]);
    assert!(leaks.is_empty(), "leaks: {:?}", &leaks[..leaks.len().min(10)]);
    assert!(hangs.is_empty(), "slow cases: {hangs:?}");
    assert!(err > cases / 20, "the mutations should break many files ({err} errors)");
    assert!(video_ok > cases / 20 && sound_ok > cases / 20, "some damaged files should still play ({video_ok}, {sound_ok})");
}
