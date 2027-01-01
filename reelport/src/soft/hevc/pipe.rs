//! reelport's HEVC decoder on a thread of its own, for the player: samples go in, the pictures each one lets out (in
//! output order) come out in the same order. The player's thread then only hands samples over and takes pictures; a
//! sample that takes longer than a frame's time to decode no longer holds up the pictures already waiting.

use super::bits::length_units;
use super::decoder::{Decoder, Options, Stats};
use super::picture::Frame;
use super::Result;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};

struct Job {
    /// None: the end of the stream (every picture still waiting comes out)
    data: Option<Vec<u8>>,
    tag: i64,
    exact: bool,
    hurry: bool,
    generation: u64,
}

type Done = (u64, i64, Result<Vec<Arc<Frame>>>);

const STOPPED: &str = "reelport's HEVC decoder has stopped";

pub struct Pipeline {
    jobs: Option<mpsc::Sender<Job>>,
    done: mpsc::Receiver<Done>,
    worker: Option<std::thread::JoinHandle<()>>,
    /// Bumped by a seek: samples of an older generation are left out by the worker and their results thrown away.
    generation: Arc<AtomicU64>,
    current: u64,
    /// The threads the next sample started is decoded on.
    threads: Arc<AtomicUsize>,
    /// Samples of this generation not yet taken.
    pending: usize,
    stats: Arc<Mutex<Stats>>,
}

impl Pipeline {
    /// `length_size`: the bytes of each NAL unit's length in a sample (from hvcC); `params`: the parameter sets the
    /// sample entry carries; `frame`: seconds a frame when the samples' times are decoding times (else 0, see
    /// Decoder::frame).
    pub fn new(threads: usize, length_size: usize, params: crate::hevc::Params, frame: f64) -> Result<Pipeline> {
        let (jobs, inbox) = mpsc::channel::<Job>();
        let (outbox, done) = mpsc::channel::<Done>();
        let generation = Arc::new(AtomicU64::new(0));
        let threads = Arc::new(AtomicUsize::new(threads.max(1)));
        let stats = Arc::new(Mutex::new(Stats::default()));
        let (g, t, st) = (generation.clone(), threads.clone(), stats.clone());
        let mut dec = Decoder::with_params(Options { threads: 1, check_hash: false }, params);
        dec.frame = frame;
        let worker = std::thread::Builder::new()
            .name("reelport-hevc".into())
            .spawn(move || {
                let mut mine = 0u64;
                for job in inbox {
                    let r = if job.generation != g.load(Ordering::Acquire) {
                        Ok(Vec::new()) // a seek came after it: not decoded
                    } else {
                        if job.generation != mine {
                            dec.reset();
                            mine = job.generation;
                        }
                        dec.set_threads(t.load(Ordering::Acquire));
                        dec.exact = job.exact;
                        dec.hurry = job.hurry;
                        let r = match &job.data {
                            Some(d) => length_units(d, length_size).and_then(|nals| dec.decode_sample(&nals, job.tag)),
                            None => dec.flush(),
                        };
                        let mut out = Vec::new();
                        while let Some(f) = dec.take() {
                            out.push(f);
                        }
                        if let Ok(mut s) = st.lock() {
                            *s = dec.stats.clone();
                        }
                        r.map(|_| out)
                    };
                    if outbox.send((job.generation, job.tag, r)).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| format!("can't start the HEVC decoder's thread: {e}"))?;
        Ok(Pipeline { jobs: Some(jobs), done, worker: Some(worker), generation, current: 0, threads, pending: 0, stats })
    }

    /// Samples handed over and not yet taken (since the last reset).
    pub fn pending(&self) -> usize {
        self.pending
    }

    /// The threads the samples started from now on are decoded on.
    pub fn set_threads(&self, threads: usize) {
        self.threads.store(threads.max(1), Ordering::Release);
    }

    /// What the decoder has done (as of the last sample it finished).
    pub fn stats(&self) -> Stats {
        self.stats.lock().map(|s| s.clone()).unwrap_or_default()
    }

    /// Hands over one sample (its time `tag`, `exact`: the picture's own; `hurry`: on the way to a seek's target).
    pub fn submit(&mut self, data: &[u8], tag: i64, exact: bool, hurry: bool) -> Result<()> {
        let job = Job { data: Some(data.to_vec()), tag, exact, hurry, generation: self.current };
        self.jobs.as_ref().ok_or(STOPPED)?.send(job).map_err(|_| STOPPED.to_string())?;
        self.pending += 1;
        Ok(())
    }

    /// The end of the stream: the pictures still waiting come out as the result of one more job.
    pub fn submit_end(&mut self) -> Result<()> {
        let job = Job { data: None, tag: i64::MIN, exact: true, hurry: false, generation: self.current };
        self.jobs.as_ref().ok_or(STOPPED)?.send(job).map_err(|_| STOPPED.to_string())?;
        self.pending += 1;
        Ok(())
    }

    /// The oldest sample's time and the pictures it let out: waiting for it when `wait`, else only when it is done
    /// (None: not done yet, or none pending).
    pub fn take(&mut self, wait: bool) -> Result<Option<(i64, Vec<Arc<Frame>>)>> {
        loop {
            if self.pending == 0 {
                return Ok(None);
            }
            let (g, tag, r) = if wait {
                self.done.recv().map_err(|_| STOPPED.to_string())?
            } else {
                match self.done.try_recv() {
                    Ok(d) => d,
                    Err(mpsc::TryRecvError::Empty) => return Ok(None),
                    Err(mpsc::TryRecvError::Disconnected) => return Err(STOPPED.into()),
                }
            };
            if g != self.current {
                continue; // a sample from before a seek: thrown away
            }
            self.pending -= 1;
            return r.map(|p| Some((tag, p)));
        }
    }

    /// Forgets the stream (a seek): what is still on its way is left out, and decoding starts again at an IRAP picture.
    pub fn reset(&mut self) {
        self.current += 1;
        self.generation.store(self.current, Ordering::Release);
        self.pending = 0;
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        // the worker ends with its inbox (after the sample it may be decoding; the rest is left out)
        self.generation.store(u64::MAX, Ordering::Release);
        self.jobs = None;
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demux::Demuxer;
    use std::io::Cursor;

    /// Samples with their times.
    type Samples = Vec<(Vec<u8>, i64)>;

    /// The file's samples, from the start and from a seek to the middle, with its parameter sets and length size.
    fn samples(file: &[u8]) -> (Samples, Samples, crate::hevc::Params, usize) {
        let mut cur = Cursor::new(file);
        let (mut dm, video) = Demuxer::open(&mut cur).unwrap();
        let cfg = crate::hevc::parse_hvcc(&video.config).unwrap();
        let mut params = crate::hevc::Params::default();
        for n in &cfg.nals {
            params.add(n).unwrap();
        }
        let read = |dm: &mut Demuxer, cur: &mut Cursor<&[u8]>| {
            let mut v = Vec::new();
            loop {
                let mut buf = Vec::new();
                let Some(p) = dm.next(cur, &mut buf).unwrap() else { break };
                v.push((buf, p.pts));
            }
            v
        };
        let all = read(&mut dm, &mut cur);
        dm.seek(&mut cur, video.duration / 2.0).unwrap();
        (all, read(&mut dm, &mut cur), params, cfg.length_size as usize)
    }

    fn octets(pics: &[Arc<Frame>]) -> Vec<Vec<u8>> {
        pics.iter()
            .map(|p| {
                let mut b = Vec::new();
                p.write_i420(&mut b);
                b
            })
            .collect()
    }

    /// Decoded on the test's thread, one sample after another, each run from a reset to its end: each sample's
    /// time and the pictures it lets out, then the end's (time i64::MIN).
    fn direct(runs: &[&[(Vec<u8>, i64)]], params: &crate::hevc::Params, size: usize) -> Vec<(i64, Vec<Vec<u8>>)> {
        let mut dec = Decoder::with_params(Options::default(), params.clone());
        let mut out = Vec::new();
        for run in runs {
            dec.reset();
            for (data, tag) in run.iter() {
                dec.decode_sample(&length_units(data, size).unwrap(), *tag).unwrap();
                let mut pics = Vec::new();
                while let Some(f) = dec.take() {
                    pics.push(f);
                }
                out.push((*tag, octets(&pics)));
            }
            dec.flush().unwrap();
            let mut pics = Vec::new();
            while let Some(f) = dec.take() {
                pics.push(f);
            }
            out.push((i64::MIN, octets(&pics)));
        }
        out
    }

    #[test]
    fn the_decoder_on_its_own_thread_gives_the_same_pictures_in_order_and_forgets_them_at_a_seek() {
        use crate::mutate::{H64_MKV, H64_MP4};
        let ten = include_bytes!("../../../fixtures/k64-hevc10.mkv");
        let mut compared = 0;
        for file in [H64_MKV, H64_MP4, &ten[..]] {
            let (all, after_seek, params, size) = samples(file);
            assert!(all.len() >= 3 && !after_seek.is_empty());
            let want = direct(&[&all[..], &after_seek[..]], &params, size);
            let mut pipe = Pipeline::new(4, size, params, 0.0).unwrap();
            let mut got = Vec::new();
            // a seek while samples are on their way: the first ten handed over, three of them taken
            for (i, (data, tag)) in all.iter().take(10).enumerate() {
                pipe.submit(data, *tag, true, false).unwrap();
                if i < 3 {
                    pipe.take(true).unwrap();
                }
            }
            pipe.reset();
            assert_eq!(pipe.pending(), 0);
            assert!(pipe.take(false).unwrap().is_none());
            // then the whole file, and again from the middle, on 1 and 4 threads by turns, three samples on their way
            for run in [&all, &after_seek] {
                pipe.reset();
                for (i, (data, tag)) in run.iter().enumerate() {
                    pipe.set_threads(if i % 2 == 0 { 1 } else { 4 });
                    pipe.submit(data, *tag, true, false).unwrap();
                    while pipe.pending() >= 3 {
                        let (t, pics) = pipe.take(true).unwrap().unwrap();
                        got.push((t, octets(&pics)));
                    }
                }
                pipe.submit_end().unwrap();
                while let Some((t, pics)) = pipe.take(true).unwrap() {
                    got.push((t, octets(&pics)));
                }
            }
            assert_eq!(got.len(), want.len());
            for (g, w) in got.iter().zip(&want) {
                assert_eq!(g.0, w.0, "a sample's time");
                assert!(g.1 == w.1, "the pictures of the sample at {}", w.0);
                compared += w.1.len();
            }
        }
        println!("{compared} pictures the same through the decoder's own thread");
        assert!(compared >= 50);
    }
}
