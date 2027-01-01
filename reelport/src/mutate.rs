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
        Codec::Mjpeg => {
            let (mut jpeg, mut picture) = (crate::soft::mjpeg::Decoder::new(), crate::soft::mjpeg::Frame::default());
            loop {
                buf.clear();
                if dm.next(&mut cur, &mut buf)?.is_none() || pictures >= 10_000 {
                    break;
                }
                jpeg.decode(&buf, &mut picture, 1)?;
                pictures += 1;
            }
        }
        Codec::Prores => {
            let mut dec = crate::soft::prores::Decoder::new();
            let (w, h) = (video.width.clamp(1, 4096) as usize, video.height.clamp(1, 4096) as usize);
            let (cw, mut out, mut y) = (w.div_ceil(2), Vec::new(), vec![0u8; w * h]);
            let (mut u, mut v) = (vec![0u8; cw * h], vec![0u8; cw * h]);
            loop {
                buf.clear();
                if dm.next(&mut cur, &mut buf)?.is_none() || pictures >= 10_000 {
                    break;
                }
                let i = crate::soft::prores::info(&buf)?;
                if (i.width, i.height) != (w, h) {
                    return Err("the picture size changes".into());
                }
                if i.interlace == 0 {
                    dec.decode(&buf, &mut out, 1)?;
                } else {
                    dec.decode_fields(&buf, [(&mut y, w), (&mut u, cw), (&mut v, cw)], 1)?;
                }
                pictures += 1;
            }
        }
        Codec::Mpeg2 => {
            // as the player does: the reader, then each frame's buffers for the card, two reference frames held
            // the configuration: Matroska's CodecPrivate (FFmpeg writes none) or the first keyframe
            let mut parser = crate::mpeg2::Parser::default();
            let _ = parser.configure(&video.config);
            parser.reset();
            let mut seq: Option<crate::mpeg2::Sequence> = None;
            let (mut older, mut newer): (Option<u32>, Option<u32>) = (None, None);
            let mut bits = Vec::new();
            for pass in 0..2 {
                if pass == 1 {
                    dm.seek(&mut cur, video.duration / 2.0)?;
                    parser.reset();
                    free.extend(older.take().into_iter().chain(newer.take()));
                }
                loop {
                    buf.clear();
                    let Some(_) = dm.next(&mut cur, &mut buf)? else { break };
                    frames += 1;
                    if frames > 10_000 {
                        return Err("the reader runs on and on".into());
                    }
                    let f = match parser.frame(&buf) {
                        Ok(f) => f,
                        Err(_) => continue,
                    };
                    let Some(s) = parser.seq.clone() else { continue };
                    if let Some(why) = crate::mpeg2::refusal(&s) {
                        return Err(why);
                    }
                    if seq.as_ref().is_some_and(|q| (q.mb_width(), q.mb_height()) != (s.mb_width(), s.mb_height())) {
                        return Err("the sequence changes".into());
                    }
                    let seq = seq.insert(s);
                    let Some(first) = f.pictures.first() else { continue };
                    if first.second_field {
                        continue;
                    }
                    let kind = f.coding_type();
                    let ready = match kind {
                        crate::mpeg2::I => true,
                        crate::mpeg2::P => newer.is_some(),
                        _ => older.is_some() && newer.is_some(),
                    };
                    if !ready {
                        continue;
                    }
                    let id = free.pop().ok_or("surface pool ran dry (a leak)")?;
                    let mut failed = false;
                    for pic in &f.pictures {
                        let pp = crate::dxva::mpeg2_pic_params(seq, pic, id, older, newer);
                        let q = crate::dxva::mpeg2_qmatrix(&pic.matrices);
                        if pp.len() != crate::dxva::MPEG2_PIC_PARAMS_SIZE || q.len() != crate::dxva::MPEG2_QMATRIX_SIZE {
                            return Err(format!("LEAK-like failure: buffers of {} and {} octets", pp.len(), q.len()));
                        }
                        bits.clear();
                        match crate::dxva::mpeg2_slices(seq, pic, &buf, &mut bits) {
                            Ok((control, total)) => {
                                if control.len() % crate::dxva::MPEG2_SLICE_SIZE != 0 || total != seq.mb_width() * crate::dxva::mpeg2_mb_rows(seq, pic) {
                                    return Err("LEAK-like failure: slice control".into());
                                }
                            }
                            Err(_) => failed = true,
                        }
                    }
                    if failed {
                        free.push(id);
                        continue;
                    }
                    if kind == crate::mpeg2::B {
                        free.push(id);
                    } else {
                        let gone = std::mem::replace(&mut older, newer.replace(id));
                        free.extend(gone);
                    }
                    pictures += 1;
                }
            }
            free.extend(older.take().into_iter().chain(newer.take()));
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

const M64_VOB: &[u8] = include_bytes!("../fixtures/m64-i.vob");
const M64_TS: &[u8] = include_bytes!("../fixtures/m64.ts");
const M64_MKV: &[u8] = include_bytes!("../fixtures/m64.mkv");

/// MPEG-2 video in a program stream (interlaced), a transport stream and Matroska, damaged: the reader, the
/// access unit cutter, the H.262 reader and the buffers for the card never panic, hang or lose a surface.
#[test]
fn mpeg2_mutation_loop_never_panics() {
    let cases = 6000;
    let start = Instant::now();
    let files = [M64_VOB, M64_TS, M64_MKV];
    // the unmutated files: 15 frames, then from the middle on again
    let whole: Vec<usize> = files.iter().map(|f| run_demux(f).unwrap()).collect();
    assert!(whole.iter().all(|&n| n > 15), "whole files: {whole:?}");
    let mut rng = Rng(0x6d70_6567_3200_0001);
    let (mut ok, mut err, mut panics, mut leaks, mut hangs) = (0, 0, Vec::new(), Vec::new(), Vec::new());
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    for case in 0..cases {
        let f = mutate(files[case % files.len()], &mut rng);
        let t0 = Instant::now();
        match std::panic::catch_unwind(|| run_demux(&f)) {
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
        "mpeg2 mutation loop: {cases} cases in {:.2} s: {ok} played through, {err} errors, {} panics, {} leaks, {} slow",
        start.elapsed().as_secs_f64(),
        panics.len(),
        leaks.len(),
        hangs.len()
    );
    assert!(panics.is_empty(), "panics in cases {panics:?}");
    assert!(leaks.is_empty(), "leaks: {leaks:?}");
    assert!(hangs.is_empty(), "slow cases: {hangs:?}");
    assert!(err > cases / 20, "the mutations should break many files ({err} errors)");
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
// Five signed 8-bit samples at 8000 Hz, including the odd chunk's pad byte, and two stereo frames
// of little-endian 16-bit PCM at 44100 Hz. The latter puts SSND before COMM.
const AIFF: &[u8] = b"FORM\0\0\0\x34AIFFCOMM\0\0\0\x12\0\x01\0\0\0\x05\0\x08\x40\x0b\xfa\0\0\0\0\0\0\0\
                      SSND\0\0\0\x0d\0\0\0\0\0\0\0\0\x80\xff\0\x01\x7f\0";
const AIFC: &[u8] = b"FORM\0\0\0\x4aAIFCFVER\0\0\0\x04\xa2\x80\x51\x40\
                      SSND\0\0\0\x10\0\0\0\0\0\0\0\0\0\x80\0\0\x01\0\xff\x7f\
                      COMM\0\0\0\x1a\0\x02\0\0\0\x02\0\x10\x40\x0e\xac\x44\0\0\0\0\0\0sowt\x03PCM";

pub(crate) const S64: [&[u8]; 36] = [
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
    AIFF,
    AIFC,
];

/// The ALAC fixtures' places in S64.
const ALAC: std::ops::Range<usize> = 29..34;

/// Samples decoded from each whole sound fixture (frames per channel) and an FNV-1a hash of them. Checked against
/// FFmpeg's decoding (bit-exact for WAV and FLAC, within 1.8e-7 for Vorbis; Ogg and WebM decode alike; Opus
/// against FFmpeg's libopus decoder: opus_compare 99.8 or better, SNR 108 dB or better, SILK bit-exact; Opus in
/// Ogg, WebM and MP4 decode alike; AAC through Media Foundation and MP3 against FFmpeg's decoders: the same
/// lengths and alignment, AAC SNR 136 dB or better, MP3 120 dB or better; AC-3 and E-AC-3, undithered, against
/// FFmpeg's ac3/eac3 decoders: the same lengths, SNR 103.07 dB or better; the E-AC-3 7.1 programme (a dependent
/// substream) channel by channel against the substreams decoded alone; DTS against FFmpeg's dca decoder: SNR
/// 114.43 dB or better, the 14-bit little-endian copy alike; ALAC through Media Foundation bit-exact against
/// the WAV and FLAC fixtures it was made from and against FFmpeg's decoding).
const S64_WHOLE: [(u64, u64); 36] = [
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
    (12000, 0x3ec0_5c66_e53c_53e6),
    (3072, 0xb093_1fa8_bd60_fef8),
    (12288, 0xe4f8_ba4c_ecde_3930),
    (12000, 0x62c7_37bc_df86_a9ef),
    (2000, 0x7b42_87b3_17a6_afc9),
    (12000, 0x5f76_eb23_b41e_c279),
    (12000, 0x5f76_eb23_b41e_c279),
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
    (5, 0x8fe9_99d1_6a2b_e94f),
    (2, 0x030a_97a4_444a_13f5),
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
fn aiff_checks_the_declared_extents_before_playback() {
    use crate::sound::Track;
    let open = |d: &[u8]| Track::open(Box::new(Cursor::new(d.to_vec())));
    for (file, rate, bits) in [(AIFF, 8000, 8), (AIFC, 44100, 16)] {
        let info = open(file).unwrap().info;
        assert_eq!((info.rate, info.bits), (rate, bits));
        for cut in 0..file.len() {
            assert!(open(&file[..cut]).is_err(), "truncated at {cut}");
        }
    }
    // The file still holds all its bytes, but a size, the frame count or the data offset disagrees.
    for (at, value) in [(4, 51u32), (16, 17), (22, 6), (42, 7), (42, 12), (42, u32::MAX), (46, 6)] {
        let mut d = AIFF.to_vec();
        d[at..at + 4].copy_from_slice(&value.to_be_bytes());
        assert!(open(&d).is_err(), "field at {at} set to {value}");
    }
    for (at, value) in [(20, 0u16), (26, 0), (28, 0), (28, 0x7fff), (28, 0xc00b), (30, 0)] {
        let mut d = AIFF.to_vec();
        d[at..at + 2].copy_from_slice(&value.to_be_bytes());
        assert!(open(&d).is_err(), "field at {at} set to {value}");
    }
    let mut d = AIFC.to_vec();
    d[78] = 4; // the compression name would run past COMM
    assert!(open(&d).is_err());
    d[78] = 3;
    d[74..78].copy_from_slice(b"ulaw");
    assert!(open(&d).is_err());
}

#[test]
fn sound_fixtures_decode_to_their_checksums() {
    let got: Vec<(u64, u64)> = S64.iter().map(|f| run_sound(f, false).map(|r| (r.frames, r.hash)).unwrap()).collect();
    println!("sound fixtures: {got:x?}");
    assert_eq!(got, S64_WHOLE);
}

/// MPEG audio layers I and II (work/fixturegen/make-mp2.py): 0.25 s of 440 Hz left and 660 Hz right; layer II
/// 48 kHz 128 kbit/s by FFmpeg's mp2 encoder as a plain .mp2 and copied into Matroska, AVI, MP4, a program stream
/// (with MPEG-2 video) and a transport stream; 24 kHz mono (MPEG-2 layer II); layer I 44.1 kHz 192 kbit/s and
/// dual channel by Windows' MPEG-2 audio encoder.
pub(crate) const S64_MPA: [&[u8]; 9] = [
    include_bytes!("../fixtures/s64.mp2"),
    include_bytes!("../fixtures/s64-mono.mp2"),
    include_bytes!("../fixtures/s64-l1.mp2"),
    include_bytes!("../fixtures/s64-dual.mp2"),
    include_bytes!("../fixtures/s64-mp2.mka"),
    include_bytes!("../fixtures/s64-mp2.avi"),
    include_bytes!("../fixtures/s64-mp2.mp4"),
    include_bytes!("../fixtures/m64-mp2.vob"),
    include_bytes!("../fixtures/m64-mp2.ts"),
];

/// Against FFmpeg's mp2float and mp1float decoders the same lengths (12672, 6912 and 11136 frames) and an SNR of
/// 120.6 dB or better;
/// the copies in the containers decode as the plain file does.
const S64_MPA_WHOLE: [(u64, u64); 9] = [
    (12672, 0x4ea1_63e2_89b9_31fa),
    (6912, 0x03d9_04ed_a343_78e3),
    (11136, 0x4aa9_adf6_8871_0fdb),
    (12672, 0x5852_a93a_489f_0c5f),
    (12672, 0x4ea1_63e2_89b9_31fa),
    (12672, 0x4ea1_63e2_89b9_31fa),
    (12672, 0x4ea1_63e2_89b9_31fa),
    (12672, 0x4ea1_63e2_89b9_31fa),
    (12672, 0x4ea1_63e2_89b9_31fa),
];

#[test]
fn mpa_fixtures_decode_to_their_checksums() {
    let got: Vec<(u64, u64)> = S64_MPA.iter().map(|f| run_sound(f, false).map(|r| (r.frames, r.hash)).unwrap()).collect();
    println!("MP2 fixtures: {got:x?}");
    assert_eq!(got, S64_MPA_WHOLE);
}

/// Damaged MP2 and MP1 (plain, Matroska, AVI, MP4, program and transport streams): 10,000 cases through run_sound
/// (decoded to the end, a seek, the pipeline). A panic, a lost frame or a slow case fails it.
#[test]
fn mpa_mutation_loop_never_panics() {
    let cases = 10_000;
    let start = Instant::now();
    let lost = run_sound(S64_MPA[0], true);
    assert!(lost.as_ref().is_err_and(|e| e.contains("LEAK")), "the control: {lost:?}");
    let mut rng = Rng(0x0350_0000_0000_0001);
    let (mut ok, mut err, mut panics, mut leaks, mut hangs) = (0, 0, Vec::new(), Vec::new(), Vec::new());
    let mut played = [0usize; S64_MPA.len()];
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    for case in 0..cases {
        let src = S64_MPA[case % S64_MPA.len()];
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
                played[case % S64_MPA.len()] += 1;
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
        "MP2 mutation loop: {cases} cases in {:.2} s: {ok} played through, {err} errors, {} panics, {} leaks, {} slow",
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
    let only: Option<usize> = std::env::var("REELPORT_CASE").ok().and_then(|v| v.parse().ok());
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
        if only.is_some_and(|n| n != case) {
            continue;
        }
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
            hangs.push((case, t0.elapsed().as_millis(), case % S64.len()));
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

/// One small file of every subtitle format (and two legacy encodings), for the subtitle mutation loop.
const SUBS: &[&[u8]] = &[
    b"1\r\n00:00:00,500 --> 00:00:02,000 X1:1 X2:2\r\nHello, <i>world</i> &amp; {\\an8}top\r\n\r\n2\r\n00:00:02,200 --> 00:00:04,000\r\nTwo\r\nlines\r\n",
    b"WEBVTT - t\n\nSTYLE\n::cue { color: red }\n\nNOTE x\n\nid\n00:00.500 --> 00:02.000 line:0 align:start\n<v Al>Hi</v> <c.red>red</c> <00:00:01.000>k\n",
    b"[Script Info]\nScriptType: v4.00+\nWrapStyle: 0\n\n[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, Alignment\nStyle: Default,Arial,48,&H00FFFFFF,2\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.50,0:00:02.00,Default,,0,0,0,,{\\b1\\pos(1,2)}Hi\\Nthere\\h{\\p1}m 0 0 l 1 1{\\p0}\n",
    b"[Script Info]\nScriptType: v4.00\n\n[V4 Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, Alignment\nStyle: Default,Arial,48,16777215,10\n\n[Events]\nFormat: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: Marked=0,0:00:00.50,0:00:02.00,Default,,0000,0000,0000,,SSA\n",
    b"<SAMI><HEAD><STYLE><!-- P {} --></STYLE></HEAD><BODY><SYNC Start=500><P Class=EN>Hi<br>two\n<SYNC Start=2000><P Class=EN>&nbsp;\n</BODY></SAMI>",
    b"<?xml version=\"1.0\"?><tt xmlns=\"http://www.w3.org/ns/ttml\" ttp:frameRate=\"25\" ttp:tickRate=\"10\"><body><div begin=\"1s\"><p begin=\"00:00:00:05\" end=\"20t\">a<br/><span>b</span></p><p begin=\"2s\" dur=\"500ms\"><![CDATA[c]]></p></div></body></tt>",
    b"0:00:00.500,0:00:02.000\nHello\n\n0:00:02.200,0:00:04.000\nNext\n",
    b"[INFORMATION]\n[END INFORMATION]\n[SUBTITLE]\n00:00:00.50,00:00:02.00\nA[br]B\n",
    b"{1}{1}23.976\n{12}{48}{y:i}Hello|there\n{53}{}open\n",
    b"[5][20]Hello|/italic\n[22][]open\n",
    b"[ti:x]\n[offset:+100]\n[00:01.00][00:05.00]Chorus\n[00:02.50]<00:02.50>Word <00:02.90>times\n[00:04:00]\n",
    // "Привет" in cp1251 and "Καλημέρα" in cp1253, in SubRip
    b"1\n00:00:01,000 --> 00:00:02,000\n\xCF\xF0\xE8\xE2\xE5\xF2\n",
    b"1\n00:00:01,000 --> 00:00:02,000\n\xCA\xE1\xEB\xE7\xEC\xDD\xF1\xE1\n",
];

/// The tokens subtitle readers look for, put back in at random places.
const SUB_TOKENS: &[&[u8]] = &[b"-->", b"{", b"}", b"<", b">", b"</", b"\\N", b"\\p1", b"[", b"]", b":", b",", b".",
    b"\n", b"\r", b"\n\n", b"&", b"&#", b";", b"\"", b"99999999999999999999", b"-1", b"\xC3", b"\xE2\x82", b"\0\0",
    b"WEBVTT", b"[Events]", b"Dialogue: ", b"<SYNC Start=", b"<p begin=\"", b"<tt>", b"{1}{1}"];

#[test]
fn subtitle_mutation_loop_never_panics_or_hangs() {
    use crate::subs::{read, Options};
    let cases = 6000;
    let start = Instant::now();
    let mut rng = Rng(0x5eed_5ab5_0000_0011);
    // the unmutated files first: each must read, with at least one cue
    for (i, s) in SUBS.iter().enumerate() {
        let t = read(s, &Options::default());
        assert!(t.as_ref().is_ok_and(|t| !t.cues.is_empty()), "sample {i}: {t:?}");
    }
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let (mut ok, mut err, mut panics, mut slow) = (0, 0, Vec::new(), Vec::new());
    for case in 0..cases {
        let src = SUBS[case % SUBS.len()];
        let f = if rng.below(2) == 0 {
            mutate(src, &mut rng)
        } else {
            let mut f = src.to_vec();
            for _ in 0..1 + rng.below(6) {
                let tok = SUB_TOKENS[rng.below(SUB_TOKENS.len())];
                let at = rng.below(f.len() + 1);
                f.splice(at..at, tok.iter().copied());
            }
            f
        };
        let t = Instant::now();
        // the read, and every cue's text through the override-tag parser (any format: tags may be anywhere)
        let run = || read(&f, &Options { fps: Some(25.0), ..Default::default() })
            .map(|t| t.cues.iter().map(|c| crate::subs::tags::parse(&c.raw).len()).sum::<usize>());
        match std::panic::catch_unwind(run) {
            Ok(Ok(_)) => ok += 1,
            Ok(Err(_)) => err += 1,
            Err(_) => panics.push(case),
        }
        if t.elapsed() > Duration::from_millis(200) {
            slow.push(case);
        }
    }
    std::panic::set_hook(hook);
    println!("subtitle mutation loop: {cases} cases in {:.2} s: {ok} read, {err} refused, {} panics, {} slow",
             start.elapsed().as_secs_f64(), panics.len(), slow.len());
    assert!(panics.is_empty(), "panics in cases {:?}", &panics[..panics.len().min(20)]);
    assert!(slow.is_empty(), "slow cases: {slow:?}");
    assert!(err > cases / 50, "the mutations should break some files ({err} refused)");
}

#[test]
fn many_cues_at_one_time_read_in_linear_time() {
    use crate::subs::{read, Options};
    // 100,000 SAMI syncs and lyrics lines all at 0 s: a search for each one's next start would be quadratic
    let mut smi = String::from("<SAMI><BODY>");
    let mut lrc = String::new();
    for i in 0..100_000 {
        smi.push_str(&format!("<SYNC Start=0><P>line {i}\n"));
        lrc.push_str(&format!("[00:00.00]line {i}\n"));
    }
    smi.push_str("<SYNC Start=1000><P>last\n</BODY></SAMI>");
    for text in [smi, lrc] {
        let t = Instant::now();
        let track = read(text.as_bytes(), &Options::default()).unwrap();
        assert!(track.cues.len() >= 100_000);
        assert!(t.elapsed() < Duration::from_millis(1000), "{:?} for {} cues", t.elapsed(), track.cues.len());
    }
}

// ---- VP8 (reelport's own decoder) ------------------------------------------------------------------------------
/// 64x48, 30 frames (realtime, error resilient: a segment map; two token partitions; key frames 0 and 15).
pub(crate) const W64_WEBM: &[u8] = include_bytes!("../fixtures/w64.webm");
/// 63x47, 30 frames with hidden altref frames (two passes, frames looked ahead).
pub(crate) const W64_ALT: &[u8] = include_bytes!("../fixtures/w64-alt.webm");

/// What reelport's VP8 decoder made of a file: frames read, headers refused, and a checksum (FNV-1a) of each picture
/// shown, planar 4:2:0 at the picture's size.
#[derive(Debug, Default, PartialEq, Eq)]
struct Vp8Run {
    frames: usize,
    refused: usize,
    sums: Vec<u64>,
}

fn fnv(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ b as u64).wrapping_mul(0x0000_0100_0000_01b3))
}

/// The reader and reelport's VP8 decoder on one file as the player drives them (`threads` > 1: through the pipeline,
/// that many frames at once), with some samples damaged after reading (`damage`) and (`seek`) a seek to the middle
/// with frames still in flight, then on to the end.
fn run_vp8(file: &[u8], threads: usize, mut damage: Option<&mut Rng>, seek: bool) -> Result<Vp8Run, String> {
    use crate::demux::{Codec, Demuxer};
    use soft::vp8;
    let mut cur = Cursor::new(file);
    let (mut dm, video) = Demuxer::open(&mut cur)?;
    if video.codec != Codec::Vp8 {
        return Err(format!("{} is not VP8", video.codec.name()));
    }
    let mut out = Vp8Run::default();
    let mut pipe = vp8::Pipeline::new(threads);
    let mut img = Vec::new();
    let mut emit = |f: Option<std::sync::Arc<vp8::Frame>>, (w, h): (usize, usize), out: &mut Vp8Run| {
        if let Some(f) = f {
            f.picture().write_i420(w, h, &mut img);
            out.sums.push(fnv(&img));
        }
    };
    let mut buf = Vec::new();
    for pass in 0..1 + seek as usize {
        if pass == 1 {
            dm.seek(&mut cur, video.duration / 2.0)?;
            pipe.reset();
        }
        // a seek comes while frames are in flight: after a third of them
        let mut left = if seek && pass == 0 { 10 } else { usize::MAX };
        while left > 0 {
            left -= 1;
            buf.clear();
            let Some(p) = dm.next(&mut cur, &mut buf)? else { break };
            out.frames += 1;
            if out.frames > 10_000 {
                return Err("the reader runs on and on".into());
            }
            if let Some(rng) = damage.as_deref_mut() {
                if rng.below(3) == 0 {
                    damage_sample(&mut buf, rng);
                }
            }
            if pipe.submit(&buf, p.pts, false).is_err() {
                out.refused += 1;
                continue;
            }
            while pipe.pending() >= pipe.threads() {
                let Some((f, _)) = pipe.take(true) else { break };
                let size = pipe.size();
                emit(f, size, &mut out);
            }
        }
        if pass == 1 || !seek {
            while let Some((f, _)) = pipe.take(true) {
                let size = pipe.size();
                emit(f, size, &mut out);
            }
        }
    }
    Ok(out)
}

/// The fixtures decode to FFmpeg's pictures (the checksums of its own decode, -c:v vp8 to yuv420p), the same through
/// the pipeline with 2 and 4 threads as on one; a damaged frame changes the pictures from there on (the control).
#[test]
fn vp8_decoder_gives_ffmpegs_pictures_for_the_fixtures() {
    let a = run_vp8(W64_WEBM, 1, None, false).unwrap();
    let b = run_vp8(W64_ALT, 1, None, false).unwrap();
    assert_eq!((a.frames, a.refused, a.sums.len()), (30, 0, 30));
    assert_eq!((b.frames, b.refused, b.sums.len()), (W64_ALT_FRAMES, 0, 30));
    assert_eq!(a.sums, W64_SUMS, "w64.webm");
    assert_eq!(b.sums, W64_ALT_SUMS, "w64-alt.webm");
    for threads in [2, 4] {
        assert_eq!(run_vp8(W64_WEBM, threads, None, false).unwrap(), a, "{threads} threads");
        assert_eq!(run_vp8(W64_ALT, threads, None, false).unwrap(), b, "{threads} threads");
    }
    // the control: a frame's coefficients damaged (one bit, past its first partition) changes what is shown
    let mut d = Rng(0x0808_0000_0000_0001);
    let damaged = run_vp8(W64_WEBM, 1, Some(&mut d), false).unwrap();
    assert_ne!(damaged.sums, a.sums);
}

/// Damaged files through the reader and the VP8 decoder, on one thread and through the pipeline, with a seek while
/// frames are in flight: each case runs on a worker thread with a time limit, so a hang (or a worker thread that
/// died) is counted instead of stalling the test.
#[test]
fn vp8_mutation_loop_never_panics() {
    let cases = 6000usize;
    let limit = Duration::from_secs(10);
    let start = Instant::now();
    let files = [W64_WEBM, W64_ALT];
    // the undamaged runs, on one thread and on three (fewer frames come out before the seek with more in flight)
    let clean: Vec<[Vp8Run; 2]> = files.iter().map(|f| [run_vp8(f, 1, None, true).unwrap(), run_vp8(f, 3, None, true).unwrap()]).collect();
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    type Job = (usize, Vec<u8>, usize, u64);
    type Outcome = (usize, std::thread::Result<Result<Vp8Run, String>>);
    let spawn = || {
        let (jobs_tx, jobs_rx) = mpsc::channel::<Job>();
        let (done_tx, done_rx) = mpsc::channel::<Outcome>();
        std::thread::spawn(move || {
            for (case, file, threads, seed) in jobs_rx {
                let r = std::panic::catch_unwind(|| {
                    let mut rng = Rng(seed);
                    run_vp8(&file, threads, (seed & 2 == 0).then_some(&mut rng), true)
                });
                if done_tx.send((case, r)).is_err() {
                    break;
                }
            }
        });
        (jobs_tx, done_rx)
    };
    let (mut jobs, mut results) = spawn();
    let mut rng = Rng(0x0808_1234_5678_9abd);
    let (mut same, mut changed, mut errors) = (0, 0, 0);
    let (mut panics, mut hangs) = (Vec::new(), Vec::new());
    let mut slowest = Duration::ZERO;
    for case in 0..cases {
        let k = case % files.len();
        // a third of the cases damage the file, the rest the samples the reader gives (seed bit 1 clear); every
        // third case decodes through the pipeline with 3 threads
        let seed = rng.next() | 1;
        let (file, seed) = if case % 3 == 0 { (mutate(files[k], &mut rng), seed | 2) } else { (files[k].to_vec(), seed & !2) };
        let threads = if case % 3 == 1 { 3 } else { 1 };
        let t0 = Instant::now();
        jobs.send((case, file, threads, seed)).unwrap();
        match results.recv_timeout(limit) {
            Ok((_, Ok(Ok(r)))) if r == clean[k][(threads > 1) as usize] => same += 1,
            Ok((_, Ok(Ok(_)))) => changed += 1,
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
        "vp8 mutation loop: {cases} cases in {:.2} s (slowest {:.0} ms): {same} unchanged, {changed} decoded with other pictures, {errors} errors, {} panics, {} hangs",
        start.elapsed().as_secs_f64(),
        slowest.as_secs_f64() * 1000.0,
        panics.len(),
        hangs.len()
    );
    assert!(panics.is_empty(), "panics in cases {panics:?}");
    assert!(hangs.is_empty(), "hangs in cases {hangs:?}");
    // the controls: the damage must show in most cases, and many damaged files must still decode
    assert!(changed + errors > cases / 2, "the mutations should change most files ({changed} changed, {errors} errors)");
    assert!(changed > cases / 5, "damaged frames should still decode ({changed})");
}

/// Frames read from w64-alt.webm (one altref frame is not shown).
const W64_ALT_FRAMES: usize = 31;
/// FNV-1a of FFmpeg's own decode of each picture (ffmpeg -threads 1 -c:v vp8 -i FILE -f rawvideo -pix_fmt yuv420p).
#[rustfmt::skip]
const W64_SUMS: [u64; 30] = [
    0xd11ad1c5d77b329a, 0x7fa066761598397f, 0x505838684f5d474d, 0x20fe623a2e7e3298, 0xb02e27808a38326d, 0x5c8950120b850eed,
    0xf8409a35199ec381, 0xef10b1fcbc271e20, 0xf28e46a4e01a2b1c, 0x06154f13fad027c3, 0x0364c428e68a68a3, 0x54d55f51641b0f70,
    0x6c956f4c9fa1f20f, 0x06a2db8e9bb61558, 0x8b26184ba7572260, 0xcae2654fe832a1ff, 0x4a81d00857e27d7c, 0x27f4012bafd46c75,
    0x8413d55095c7e59c, 0xecae7e87fea929e2, 0x14b19e17511bda5c, 0x86ed7d1023843d3e, 0x54d27ca1d03b1f4f, 0x1d6f4160d5b58d28,
    0xe5036a8dced3b129, 0x3b51bc34c30a9984, 0x9980b576c4fbdcdb, 0xfd000209aa425d8b, 0x125d2b101bc0c2fc, 0x33bbf4df4bc14fe9,
];
#[rustfmt::skip]
const W64_ALT_SUMS: [u64; 30] = [
    0x2593457c08237fe0, 0x632f9c575ce72536, 0x2cedb56fd364babc, 0x9a44f37e8ad4177b, 0x7575846efd4e4b23, 0xf4e7a1ad89f87dfb,
    0xbf0cfe23f622da9b, 0xecd8f9f746ccabb6, 0x31f932996ccfe53c, 0x8e6c19634b419722, 0x603d20562d1276a2, 0x11ea212bb9afa194,
    0x25a665491c78feee, 0x5d364698490ca29d, 0xc68c428fa452f8f5, 0xab65f2fcac770302, 0x9970913580e2b160, 0x3ca2058c4f010f70,
    0xc3fe745ca0362108, 0x968a5c1ad9ab620c, 0x203d3dc17ac37944, 0x5e94f929e586898c, 0x87c040895bf37a5e, 0x494bb254fc7a024d,
    0x3c13cc00d2bb159c, 0x8a889724cc18ffc2, 0xbae2c499b51b32f5, 0xb4033aad0664a66e, 0x352d55e8d4804b08, 0x9cb10ae098e873ab,
];

// ---- VP9 (reelport's own decoder) ------------------------------------------------------------------------------
/// What reelport's VP9 decoder made of a file: samples read, samples it refused, and a checksum (FNV-1a) of each
/// picture shown, planar 4:2:0 at the picture's size.
#[derive(Debug, Default, PartialEq, Eq)]
struct Vp9Run {
    samples: usize,
    refused: usize,
    sums: Vec<u64>,
}

/// Samples decoded from the start, then after the seek to the middle, at most (whole 1080p and 2160p files would take
/// seconds a case).
const VP9_FIRST: usize = 24;
const VP9_AFTER_SEEK: usize = 12;

/// The samples of an IVF file of the codec `fourcc` (a 32-octet header, then frames of a 12-octet header and the
/// data), as far as they are whole.
fn ivf_samples(b: &[u8], fourcc: &[u8; 4]) -> Result<Vec<Vec<u8>>, String> {
    if b.len() < 32 || &b[..4] != b"DKIF" || &b[8..12] != fourcc {
        return Err("not IVF of this codec".into());
    }
    let mut o = u16::from_le_bytes([b[6], b[7]]) as usize;
    let mut out = Vec::new();
    while let Some(h) = b.get(o..o + 12) {
        let n = u32::from_le_bytes([h[0], h[1], h[2], h[3]]) as usize;
        let Some(d) = b.get(o + 12..(o + 12).saturating_add(n)) else { break };
        out.push(d.to_vec());
        o += 12 + n;
        if out.len() > 10_000 {
            return Err("the reader runs on and on".into());
        }
    }
    Ok(out)
}

/// Up to `n` samples from the reader.
fn read_samples(dm: &mut crate::demux::Demuxer, cur: &mut Cursor<&[u8]>, n: usize) -> Result<Vec<Vec<u8>>, String> {
    let mut v = Vec::new();
    while v.len() < n {
        let mut buf = Vec::new();
        let Some(_) = dm.next(cur, &mut buf)? else { break };
        v.push(buf);
    }
    Ok(v)
}

/// Whether a file is VP9 the loop can read: IVF with the VP90 code, or a container whose video track is VP9.
fn is_vp9(file: &[u8]) -> bool {
    if file.starts_with(b"DKIF") {
        return file.get(8..12) == Some(b"VP90");
    }
    crate::demux::Demuxer::open(&mut Cursor::new(file)).is_ok_and(|(_, v)| v.codec == crate::demux::Codec::Vp9)
}

/// The reader (IVF: read here) and reelport's VP9 decoder on one file as the player drives them: up to VP9_FIRST
/// samples, then a seek to the middle (the key frame at or before it, the decoder reset) and up to VP9_AFTER_SEEK
/// more; the tile columns on up to `threads` threads; some samples damaged after reading (`damage`); `plant`: the
/// decoder's planted panic (the loop's control).
fn run_vp9_soft(file: &[u8], threads: usize, mut damage: Option<&mut Rng>, plant: bool) -> Result<Vp9Run, String> {
    use crate::demux::{Codec, Demuxer};
    let passes: [Vec<Vec<u8>>; 2] = if file.starts_with(b"DKIF") {
        let all = ivf_samples(file, b"VP90")?;
        let mid = (all.len() / 2).min(all.len().saturating_sub(1));
        let key = (0..=mid).rev().find(|&i| all.get(i).is_some_and(|s| matches!(crate::vp9::key_frame_in(s), Ok(Some(_))))).unwrap_or(0);
        [all.iter().take(VP9_FIRST).cloned().collect(), all.iter().skip(key).take(VP9_AFTER_SEEK).cloned().collect()]
    } else {
        let mut cur = Cursor::new(file);
        let (mut dm, video) = Demuxer::open(&mut cur)?;
        if video.codec != Codec::Vp9 {
            return Err(format!("{} is not VP9", video.codec.name()));
        }
        let first = read_samples(&mut dm, &mut cur, VP9_FIRST)?;
        dm.seek(&mut cur, video.duration / 2.0)?;
        [first, read_samples(&mut dm, &mut cur, VP9_AFTER_SEEK)?]
    };
    let mut out = Vp9Run::default();
    let mut dec = soft::vp9::Decoder::new(threads);
    dec.plant_panic = plant;
    let mut img = Vec::new();
    for (pass, samples) in passes.into_iter().enumerate() {
        if pass == 1 {
            dec.reset();
        }
        for mut s in samples {
            out.samples += 1;
            if let Some(rng) = damage.as_deref_mut() {
                if rng.below(3) == 0 {
                    damage_sample(&mut s, rng);
                }
            }
            match dec.decode(&s) {
                Ok(pics) => {
                    for p in pics {
                        p.write_i420(&mut img);
                        out.sums.push(fnv(&img));
                    }
                }
                Err(_) => out.refused += 1,
            }
        }
    }
    Ok(out)
}

/// What a mutation loop of a soft decoder (VP9, AV1) came to.
#[derive(Debug, Default)]
struct Vp9Loop {
    same: usize,
    changed: usize,
    errors: usize,
    panics: Vec<usize>,
    hangs: Vec<usize>,
    slowest: Duration,
}

/// `cases` runs over `files` (`clean`: their undamaged runs on 1 and on 3 threads), each on a worker thread with a
/// time limit, so a hang (or a worker thread that died) is counted instead of stalling the test. A third of the
/// cases damage the file, the rest the samples the reader gives; every third case runs the tile columns on 3
/// threads. `plant`: no damage, the decoder's planted panic in every case (the control).
fn vp9_soft_loop(files: &[Vec<u8>], clean: &[[Vp9Run; 2]], cases: usize, plant: bool, seed: u64) -> Vp9Loop {
    soft_loop(run_vp9_soft, files, clean, cases, plant, seed)
}

/// The loop of vp9_soft_loop with the decoder's run `run` (run_vp9_soft, run_av1_soft).
type SoftDecodeRun = fn(&[u8], usize, Option<&mut Rng>, bool) -> Result<Vp9Run, String>;

fn soft_loop(run: SoftDecodeRun, files: &[Vec<u8>], clean: &[[Vp9Run; 2]], cases: usize, plant: bool, seed: u64) -> Vp9Loop {
    let limit = Duration::from_secs(20);
    type Job = (usize, Vec<u8>, usize, u64, bool);
    type Outcome = (usize, std::thread::Result<Result<Vp9Run, String>>);
    let spawn = || {
        let (jobs_tx, jobs_rx) = mpsc::channel::<Job>();
        let (done_tx, done_rx) = mpsc::channel::<Outcome>();
        std::thread::spawn(move || {
            for (case, file, threads, seed, plant) in jobs_rx {
                let r = std::panic::catch_unwind(|| {
                    let mut rng = Rng(seed);
                    run(&file, threads, (seed & 2 == 0 && !plant).then_some(&mut rng), plant)
                });
                if done_tx.send((case, r)).is_err() {
                    break;
                }
            }
        });
        (jobs_tx, done_rx)
    };
    let (mut jobs, mut results) = spawn();
    let mut rng = Rng(seed);
    let mut out = Vp9Loop::default();
    for case in 0..cases {
        let k = case % files.len();
        let seed = rng.next() | 1;
        let (file, seed) = if case % 3 == 0 && !plant { (mutate(&files[k], &mut rng), seed | 2) } else { (files[k].clone(), seed & !2) };
        let threads = if case % 3 == 1 { 3 } else { 1 };
        let t0 = Instant::now();
        jobs.send((case, file, threads, seed, plant)).unwrap();
        match results.recv_timeout(limit) {
            Ok((_, Ok(Ok(r)))) if r == clean[k][(threads > 1) as usize] => out.same += 1,
            Ok((_, Ok(Ok(_)))) => out.changed += 1,
            Ok((_, Ok(Err(_)))) => out.errors += 1,
            Ok((_, Err(_))) => out.panics.push(case),
            Err(_) => {
                // the worker is stuck in this case: leave it behind and go on with a new one
                out.hangs.push(case);
                (jobs, results) = spawn();
            }
        }
        out.slowest = out.slowest.max(t0.elapsed());
    }
    out
}

// ---- AV1 (reelport's own decoder) ------------------------------------------------------------------------------
/// Whether a file is AV1 the loop can read: IVF with the AV01 code, or a container whose video track is AV1.
fn is_av1(file: &[u8]) -> bool {
    if file.starts_with(b"DKIF") {
        return file.get(8..12) == Some(b"AV01");
    }
    crate::demux::Demuxer::open(&mut Cursor::new(file)).is_ok_and(|(_, v)| v.codec == crate::demux::Codec::Av1)
}

/// The reader (IVF: read here) and reelport's AV1 decoder on one file as the player drives them: up to VP9_FIRST
/// temporal units, then a seek to the middle (the last unit at or before it that carries a sequence header, the
/// decoder reset) and up to VP9_AFTER_SEEK more; the tiles on up to `threads` threads; some units damaged after
/// reading (`damage`); `plant`: the decoder's planted panic (the loop's control).
fn run_av1_soft(file: &[u8], threads: usize, mut damage: Option<&mut Rng>, plant: bool) -> Result<Vp9Run, String> {
    use crate::demux::{Codec, Demuxer};
    let passes: [Vec<Vec<u8>>; 2] = if file.starts_with(b"DKIF") {
        let all = ivf_samples(file, b"AV01")?;
        let mid = (all.len() / 2).min(all.len().saturating_sub(1));
        let key = (0..=mid).rev().find(|&i| all.get(i).is_some_and(|s| matches!(crate::av1::sequence_header_in(s), Ok(Some(_))))).unwrap_or(0);
        [all.iter().take(VP9_FIRST).cloned().collect(), all.iter().skip(key).take(VP9_AFTER_SEEK).cloned().collect()]
    } else {
        let mut cur = Cursor::new(file);
        let (mut dm, video) = Demuxer::open(&mut cur)?;
        if video.codec != Codec::Av1 {
            return Err(format!("{} is not AV1", video.codec.name()));
        }
        let first = read_samples(&mut dm, &mut cur, VP9_FIRST)?;
        dm.seek(&mut cur, video.duration / 2.0)?;
        [first, read_samples(&mut dm, &mut cur, VP9_AFTER_SEEK)?]
    };
    let mut out = Vp9Run::default();
    let mut dec = soft::av1::Decoder::new(threads);
    dec.plant_panic = plant;
    let mut img = Vec::new();
    for (pass, samples) in passes.into_iter().enumerate() {
        if pass == 1 {
            dec.reset();
        }
        for mut s in samples {
            out.samples += 1;
            if let Some(rng) = damage.as_deref_mut() {
                if rng.below(3) == 0 {
                    damage_sample(&mut s, rng);
                }
            }
            match dec.decode(&s) {
                Ok(pics) => {
                    for p in pics {
                        p.write_i420(&mut img);
                        out.sums.push(fnv(&img));
                    }
                }
                Err(_) => out.refused += 1,
            }
        }
    }
    Ok(out)
}

/// Damaged AV1 files through the reader and reelport's AV1 decoder, on one thread and on three, with a seek: no
/// panic, no hang, memory bounded. It runs in a process of its own (so the memory is its own). The files: the AV1
/// fixtures, and every AV1 file in the folders REELPORT_TEST_AV1_FILES names (the stage 12f stress set and the
/// corpus); REELPORT_TEST_AV1_CASES cases (3000 when unset). The control first: the same loop with the decoder's
/// planted panic must count every case as a panic.
#[test]
fn av1_decoder_mutation_loop_never_panics() {
    const CHILD: &str = "REELPORT_AV1_LOOP_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let name = "mutate::av1_decoder_mutation_loop_never_panics";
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
    use crate::av1::tests::{A64_10_MKV, A64_GRAIN, A64_LIVE, A64_MP4};
    let mut named: Vec<(String, Vec<u8>)> = [("a64.mp4", A64_MP4), ("a64-10.mkv", A64_10_MKV), ("a64-grain.webm", A64_GRAIN), ("a64-live.mkv", A64_LIVE)]
        .iter()
        .map(|(n, f)| (n.to_string(), f.to_vec()))
        .collect();
    let mut added = Vec::new();
    if let Some(dirs) = std::env::var_os("REELPORT_TEST_AV1_FILES") {
        for dir in std::env::split_paths(&dirs) {
            for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let p = e.path();
                let ext = p.extension().and_then(|x| x.to_str()).unwrap_or("").to_ascii_lowercase();
                if matches!(ext.as_str(), "ivf" | "webm" | "mkv" | "mp4") {
                    if let Ok(b) = std::fs::read(&p) {
                        if is_av1(&b) {
                            added.push((p.file_name().unwrap().to_string_lossy().into_owned(), b));
                        }
                    }
                }
            }
        }
    }
    added.sort();
    named.extend(added);
    let cases: usize = std::env::var("REELPORT_TEST_AV1_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(3000);
    let start = Instant::now();
    let before = peak_private_mb();
    // the undamaged runs: every file shows pictures and none is refused, the same on 3 threads as on 1
    let clean: Vec<[Vp9Run; 2]> = named
        .iter()
        .map(|(n, f)| {
            let one = run_av1_soft(f, 1, None, false).unwrap_or_else(|e| panic!("{n}: {e}"));
            let three = run_av1_soft(f, 3, None, false).unwrap_or_else(|e| panic!("{n}: {e}"));
            assert!(!one.sums.is_empty() && one.refused == 0, "{n}: {one:?}");
            assert_eq!(one, three, "{n}: 3 threads");
            [one, three]
        })
        .collect();
    let files: Vec<Vec<u8>> = named.iter().map(|(_, f)| f.clone()).collect();
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    // the control: the decoder's planted panic, every case caught as a panic
    let planted = soft_loop(run_av1_soft, &files, &clean, 2 * files.len().min(12), true, 0xa1a1_5050_0000_0001);
    let r = soft_loop(run_av1_soft, &files, &clean, cases, false, 0xa1a1_5050_1234_5679);
    std::panic::set_hook(hook);
    let peak = peak_private_mb();
    println!(
        "av1 decoder mutation loop: {} files, {cases} cases in {:.1} s (slowest {:.0} ms): {} unchanged, {} decoded with other pictures, {} errors, {} panics, {} hangs; peak private memory {before:.0} MB before, {peak:.0} MB after; control: {} of {} planted panics caught",
        files.len(),
        start.elapsed().as_secs_f64(),
        r.slowest.as_secs_f64() * 1000.0,
        r.same,
        r.changed,
        r.errors,
        r.panics.len(),
        r.hangs.len(),
        planted.panics.len(),
        2 * files.len().min(12)
    );
    assert_eq!(planted.panics.len(), 2 * files.len().min(12), "the control: {planted:?}");
    assert!(r.panics.is_empty(), "panics in cases {:?}", r.panics);
    assert!(r.hangs.is_empty(), "hangs in cases {:?}", r.hangs);
    // the damage must show in most cases, and many damaged files must still decode
    assert!(r.changed + r.errors > cases / 2, "the mutations should change most files ({} changed, {} errors)", r.changed, r.errors);
    assert!(r.changed > cases / 5, "damaged frames should still decode ({})", r.changed);
    // memory: the largest picture is 8192 x 4352 (refused beyond, before anything is allocated)
    assert!(peak < 2000.0, "peak private memory {peak:.0} MB");
}

/// This process's peak private memory so far, MB (PROCESS_MEMORY_COUNTERS' PeakPagefileUsage).
pub(crate) fn peak_private_mb() -> f64 {
    #[repr(C)]
    #[derive(Default)]
    struct Counters {
        cb: u32,
        faults: u32,
        sizes: [usize; 8],
        private: usize,
    }
    windows_api! {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentProcess() -> isize;
            fn K32GetProcessMemoryInfo(process: isize, counters: *mut Counters, cb: u32) -> i32;
        }
    }
    let mut c = Counters { cb: std::mem::size_of::<Counters>() as u32, ..Default::default() };
    // SAFETY: this process's counters into a PROCESS_MEMORY_COUNTERS_EX-shaped struct of the size given
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    c.sizes[7] as f64 / 1e6
}

/// Damaged VP9 files through the reader and reelport's VP9 decoder, on one thread and on three, with a seek: no
/// panic, no hang, memory bounded. It runs in a process of its own (so the memory is its own). The files: the VP9
/// fixtures, and every VP9 file in the folders REELPORT_TEST_VP9_FILES names (the stage 12f stress set and the
/// corpus); REELPORT_TEST_VP9_CASES cases (3000 when unset). The control first: the same loop with the decoder's
/// planted panic must count every case as a panic.
#[test]
fn vp9_decoder_mutation_loop_never_panics() {
    const CHILD: &str = "REELPORT_VP9_LOOP_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let name = "mutate::vp9_decoder_mutation_loop_never_panics";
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
    use crate::vp9::tests::{V64_10_MKV, V64_LIVE, V64_MP4, V64_WEBM};
    let mut named: Vec<(String, Vec<u8>)> = [("v64.webm", V64_WEBM), ("v64-10.mkv", V64_10_MKV), ("v64.mp4", V64_MP4), ("v64-live.mkv", V64_LIVE)]
        .iter()
        .map(|(n, f)| (n.to_string(), f.to_vec()))
        .collect();
    let mut added = Vec::new();
    if let Some(dirs) = std::env::var_os("REELPORT_TEST_VP9_FILES") {
        for dir in std::env::split_paths(&dirs) {
            for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let p = e.path();
                let ext = p.extension().and_then(|x| x.to_str()).unwrap_or("").to_ascii_lowercase();
                if matches!(ext.as_str(), "ivf" | "webm" | "mkv") {
                    if let Ok(b) = std::fs::read(&p) {
                        if is_vp9(&b) {
                            added.push((p.file_name().unwrap().to_string_lossy().into_owned(), b));
                        }
                    }
                }
            }
        }
    }
    added.sort();
    named.extend(added);
    let cases: usize = std::env::var("REELPORT_TEST_VP9_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(3000);
    let start = Instant::now();
    let before = peak_private_mb();
    // the undamaged runs: every file shows pictures and none is refused, the same on 3 threads as on 1
    let clean: Vec<[Vp9Run; 2]> = named
        .iter()
        .map(|(n, f)| {
            let one = run_vp9_soft(f, 1, None, false).unwrap_or_else(|e| panic!("{n}: {e}"));
            let three = run_vp9_soft(f, 3, None, false).unwrap_or_else(|e| panic!("{n}: {e}"));
            assert!(!one.sums.is_empty() && one.refused == 0, "{n}: {one:?}");
            assert_eq!(one, three, "{n}: 3 threads");
            [one, three]
        })
        .collect();
    let files: Vec<Vec<u8>> = named.iter().map(|(_, f)| f.clone()).collect();
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    // the control: the decoder's planted panic, every case caught as a panic
    let planted = vp9_soft_loop(&files, &clean, 2 * files.len().min(12), true, 0x9090_5050_0000_0001);
    let r = vp9_soft_loop(&files, &clean, cases, false, 0x9090_5050_1234_5679);
    std::panic::set_hook(hook);
    let peak = peak_private_mb();
    println!(
        "vp9 decoder mutation loop: {} files, {cases} cases in {:.1} s (slowest {:.0} ms): {} unchanged, {} decoded with other pictures, {} errors, {} panics, {} hangs; peak private memory {before:.0} MB before, {peak:.0} MB after; control: {} of {} planted panics caught",
        files.len(),
        start.elapsed().as_secs_f64(),
        r.slowest.as_secs_f64() * 1000.0,
        r.same,
        r.changed,
        r.errors,
        r.panics.len(),
        r.hangs.len(),
        planted.panics.len(),
        2 * files.len().min(12)
    );
    assert_eq!(planted.panics.len(), 2 * files.len().min(12), "the control: {planted:?}");
    assert!(r.panics.is_empty(), "panics in cases {:?}", r.panics);
    assert!(r.hangs.is_empty(), "hangs in cases {:?}", r.hangs);
    // the damage must show in most cases, and many damaged files must still decode
    assert!(r.changed + r.errors > cases / 2, "the mutations should change most files ({} changed, {} errors)", r.changed, r.errors);
    assert!(r.changed > cases / 5, "damaged frames should still decode ({})", r.changed);
    // memory: the largest picture is 8192 x 4352 (refused beyond, before anything is allocated)
    assert!(peak < 2000.0, "peak private memory {peak:.0} MB");
}

// ---- HEVC (reelport's own decoder) -----------------------------------------------------------------------------
const K64_HEVC10: &[u8] = include_bytes!("../fixtures/k64-hevc10.mkv");

/// NAL units of an Annex B stream decoded from the start, then from the seek, at most.
const HEVC_NALS_FIRST: usize = 60;
const HEVC_NALS_AFTER_SEEK: usize = 30;

fn is_annexb(file: &[u8]) -> bool {
    file.starts_with(&[0, 0, 1]) || file.starts_with(&[0, 0, 0, 1])
}

/// Parameter set NAL units, the NAL length size (0: Annex B) and the two passes' samples.
type HevcPasses = (Vec<Vec<u8>>, usize, [Vec<Vec<u8>>; 2]);

/// Whether a file is HEVC the loop can read: Annex B, or a container whose video track is HEVC.
fn is_hevc(file: &[u8]) -> bool {
    is_annexb(file) || crate::demux::Demuxer::open(&mut Cursor::new(file)).is_ok_and(|(_, v)| v.codec == crate::demux::Codec::Hevc)
}

/// The reader and reelport's HEVC decoder on one file as the player drives them: up to VP9_FIRST samples, then a
/// seek to the middle (the decoder reset, the sample entry's parameter sets given again) and up to VP9_AFTER_SEEK
/// more; an Annex B stream as NAL units (HEVC_NALS_FIRST, then from the first IRAP picture after the middle, its
/// parameter sets first). Wavefront rows and tiles on up to `threads` threads; some samples damaged after reading
/// (`damage`, before the length fields are read); `plant`: the decoder's planted panic (the loop's control).
fn run_hevc_soft(file: &[u8], threads: usize, mut damage: Option<&mut Rng>, plant: bool) -> Result<Vp9Run, String> {
    use crate::demux::{Codec, Demuxer};
    use soft::hevc::bits::{annexb_units, length_units};
    use soft::hevc::decoder::{Decoder, Options};
    let annexb = is_annexb(file);
    let (params, size_len, passes): HevcPasses = if annexb {
        let nals: Vec<Vec<u8>> = annexb_units(file).into_iter().map(|n| n.to_vec()).collect();
        let kind = |n: &[u8]| n.first().map_or(64, |b| (b >> 1) & 63);
        let first_slice = nals.iter().position(|n| kind(n) < 32).unwrap_or(nals.len());
        let params = nals[..first_slice].iter().filter(|n| (32..=34).contains(&kind(n))).cloned().collect();
        let mid = (nals.len() / 2..nals.len()).find(|&i| (16..=21).contains(&kind(&nals[i]))).unwrap_or(first_slice);
        (params, 0, [nals.iter().take(HEVC_NALS_FIRST).cloned().collect(), nals.iter().skip(mid).take(HEVC_NALS_AFTER_SEEK).cloned().collect()])
    } else {
        let mut cur = Cursor::new(file);
        let (mut dm, video) = Demuxer::open(&mut cur)?;
        if video.codec != Codec::Hevc {
            return Err(format!("{} is not HEVC", video.codec.name()));
        }
        let cfg = crate::hevc::parse_hvcc(&video.config)?;
        let first = read_samples(&mut dm, &mut cur, VP9_FIRST)?;
        dm.seek(&mut cur, video.duration / 2.0)?;
        (cfg.nals.clone(), cfg.length_size as usize, [first, read_samples(&mut dm, &mut cur, VP9_AFTER_SEEK)?])
    };
    let mut out = Vp9Run::default();
    let mut dec = Decoder::new(Options { threads, check_hash: false });
    dec.plant_panic = plant;
    let mut img = Vec::new();
    for (pass, samples) in passes.into_iter().enumerate() {
        if pass == 1 {
            dec.reset();
        }
        for n in &params {
            dec.nal(n, 0)?;
        }
        for (i, mut s) in samples.into_iter().enumerate() {
            out.samples += 1;
            if let Some(rng) = damage.as_deref_mut() {
                if rng.below(3) == 0 {
                    damage_sample(&mut s, rng);
                }
            }
            let r = if annexb { dec.nal(&s, i as i64) } else { length_units(&s, size_len).and_then(|nals| dec.decode_sample(&nals, i as i64)) };
            if r.is_err() {
                out.refused += 1;
            }
            while let Some(f) = dec.take() {
                f.write_i420(&mut img);
                out.sums.push(fnv(&img));
            }
        }
        if dec.flush().is_err() {
            out.refused += 1;
        }
        while let Some(f) = dec.take() {
            f.write_i420(&mut img);
            out.sums.push(fnv(&img));
        }
    }
    Ok(out)
}

/// Damaged HEVC files through the reader and reelport's HEVC decoder, on one thread and on three, with a seek: no
/// panic, no hang, memory bounded. It runs in a process of its own (so the memory is its own). The files: the HEVC
/// fixtures, and every HEVC file in the folders REELPORT_TEST_HEVC_FILES names (MP4, Matroska, Annex B .hevc,
/// .265, .bit, .bin; the stage 12f streams and the corpus); REELPORT_TEST_HEVC_CASES cases (3000 when unset). The
/// control first: the same loop with the decoder's planted panic must count every case as a panic.
#[test]
fn hevc_decoder_mutation_loop_never_panics() {
    const CHILD: &str = "REELPORT_HEVC_LOOP_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let name = "mutate::hevc_decoder_mutation_loop_never_panics";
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
    let mut named: Vec<(String, Vec<u8>)> = [("h64.mkv", H64_MKV), ("h64.mp4", H64_MP4), ("h64-live.mkv", H64_LIVE), ("k64-hevc10.mkv", K64_HEVC10)]
        .iter()
        .map(|(n, f)| (n.to_string(), f.to_vec()))
        .collect();
    let mut added = Vec::new();
    if let Some(dirs) = std::env::var_os("REELPORT_TEST_HEVC_FILES") {
        for dir in std::env::split_paths(&dirs) {
            for e in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let p = e.path();
                let ext = p.extension().and_then(|x| x.to_str()).unwrap_or("").to_ascii_lowercase();
                if matches!(ext.as_str(), "mp4" | "mkv" | "mov" | "hevc" | "265" | "h265" | "bit" | "bin") {
                    if let Ok(b) = std::fs::read(&p) {
                        if is_hevc(&b) {
                            added.push((p.file_name().unwrap().to_string_lossy().into_owned(), b));
                        }
                    }
                }
            }
        }
    }
    added.sort();
    named.extend(added);
    let cases: usize = std::env::var("REELPORT_TEST_HEVC_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(3000);
    let start = Instant::now();
    let before = peak_private_mb();
    // the undamaged runs: every file shows pictures and none is refused, the same on 3 threads as on 1
    let clean: Vec<[Vp9Run; 2]> = named
        .iter()
        .map(|(n, f)| {
            let one = run_hevc_soft(f, 1, None, false).unwrap_or_else(|e| panic!("{n}: {e}"));
            let three = run_hevc_soft(f, 3, None, false).unwrap_or_else(|e| panic!("{n}: {e}"));
            assert!(!one.sums.is_empty() && one.refused == 0, "{n}: {one:?}");
            assert_eq!(one, three, "{n}: 3 threads");
            [one, three]
        })
        .collect();
    let files: Vec<Vec<u8>> = named.iter().map(|(_, f)| f.clone()).collect();
    // REELPORT_TEST_HEVC_SHOW=1 keeps the panic messages (with REELPORT_TEST_HEVC_CASES=N + 1 to replay case N)
    let show = std::env::var_os("REELPORT_TEST_HEVC_SHOW").is_some();
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    // the control: the decoder's planted panic, every case caught as a panic
    let planted = soft_loop(run_hevc_soft, &files, &clean, 2 * files.len().min(12), true, 0x4e5c_5050_0000_0001);
    std::panic::set_hook(hook);
    let hook = std::panic::take_hook();
    if !show {
        std::panic::set_hook(Box::new(|_| {}));
    }
    let r = soft_loop(run_hevc_soft, &files, &clean, cases, false, 0x4e5c_5050_1234_5679);
    std::panic::set_hook(hook);
    let peak = peak_private_mb();
    println!(
        "hevc decoder mutation loop: {} files, {cases} cases in {:.1} s (slowest {:.0} ms): {} unchanged, {} decoded with other pictures, {} errors, {} panics, {} hangs; peak private memory {before:.0} MB before, {peak:.0} MB after; control: {} of {} planted panics caught",
        files.len(),
        start.elapsed().as_secs_f64(),
        r.slowest.as_secs_f64() * 1000.0,
        r.same,
        r.changed,
        r.errors,
        r.panics.len(),
        r.hangs.len(),
        planted.panics.len(),
        2 * files.len().min(12)
    );
    assert_eq!(planted.panics.len(), 2 * files.len().min(12), "the control: {planted:?}");
    assert!(r.panics.is_empty(), "panics in cases {:?}", r.panics);
    assert!(r.hangs.is_empty(), "hangs in cases {:?}", r.hangs);
    // the damage must show in most cases, and many damaged files must still decode
    assert!(r.changed + r.errors > cases / 2, "the mutations should change most files ({} changed, {} errors)", r.changed, r.errors);
    assert!(r.changed > cases / 5, "damaged frames should still decode ({})", r.changed);
    // memory: the largest picture is 8192 x 4352 (refused beyond, before anything is allocated)
    assert!(peak < 2000.0, "peak private memory {peak:.0} MB");
}
