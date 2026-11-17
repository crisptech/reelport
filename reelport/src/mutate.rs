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