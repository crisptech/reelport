//! Mutation loop (tests only): damaged copies of the fixture files go through the whole portable path, from
//! the MP4 reader to the reference picture bookkeeping. Every case must end in a result or an error; a panic,
//! a lost surface or an oversized buffer is a failure.

use crate::{h264, mp4};
use std::io::Cursor;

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
