//! reelport's AV1 decoder on a thread of its own, for the player: temporal units go in, the pictures they show come
//! out in the same order. The player's thread then only hands units over and takes pictures; a unit that takes
//! longer than a frame's time to decode no longer holds up the pictures already waiting to be shown.

use super::{Decoder, Picture, Result};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};

struct Job {
    data: Vec<u8>,
    tag: i64,
    hurry: bool,
    generation: u64,
}

type Done = (u64, i64, Result<Vec<Arc<Picture>>>);

const STOPPED: &str = "reelport's AV1 decoder has stopped";

pub struct Pipeline {
    jobs: Option<mpsc::Sender<Job>>,
    done: mpsc::Receiver<Done>,
    worker: Option<std::thread::JoinHandle<()>>,
    /// Bumped by a seek: units of an older generation are left out by the worker and their results thrown away.
    generation: Arc<AtomicU64>,
    current: u64,
    /// The threads the next unit started is decoded on (a unit already started keeps its own).
    threads: Arc<AtomicUsize>,
    /// Units of this generation not yet taken.
    pending: usize,
}

impl Pipeline {
    pub fn new(threads: usize) -> Result<Pipeline> {
        let (jobs, inbox) = mpsc::channel::<Job>();
        let (outbox, done) = mpsc::channel::<Done>();
        let generation = Arc::new(AtomicU64::new(0));
        let threads = Arc::new(AtomicUsize::new(threads.max(1)));
        let (g, t) = (generation.clone(), threads.clone());
        let worker = std::thread::Builder::new()
            .name("reelport-av1".into())
            .spawn(move || {
                let mut dec = Decoder::new(1);
                let mut mine = 0u64;
                for job in inbox {
                    let r = if job.generation != g.load(Ordering::Acquire) {
                        // a seek came after it: not decoded
                        Ok(Vec::new())
                    } else {
                        if job.generation != mine {
                            dec.reset();
                            mine = job.generation;
                        }
                        dec.set_threads(t.load(Ordering::Acquire));
                        dec.hurry = job.hurry;
                        dec.decode(&job.data)
                    };
                    if outbox.send((job.generation, job.tag, r)).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| format!("can't start the AV1 decoder's thread: {e}"))?;
        Ok(Pipeline { jobs: Some(jobs), done, worker: Some(worker), generation, current: 0, threads, pending: 0 })
    }

    /// Units handed over and not yet taken (since the last reset).
    pub fn pending(&self) -> usize {
        self.pending
    }

    /// The threads the units started from now on are decoded on.
    pub fn set_threads(&self, threads: usize) {
        self.threads.store(threads.max(1), Ordering::Release);
    }

    /// Hands over one temporal unit (its time `tag`); `hurry`: on the way to a seek's target (Decoder::hurry).
    pub fn submit(&mut self, data: &[u8], tag: i64, hurry: bool) -> Result<()> {
        let job = Job { data: data.to_vec(), tag, hurry, generation: self.current };
        self.jobs.as_ref().ok_or(STOPPED)?.send(job).map_err(|_| STOPPED.to_string())?;
        self.pending += 1;
        Ok(())
    }

    /// The oldest unit's time and the pictures it shows: waiting for it when `wait`, else only when it is done
    /// (None: not done yet, or none pending).
    pub fn take(&mut self, wait: bool) -> Result<Option<(i64, Vec<Arc<Picture>>)>> {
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
            // a unit from before a seek: thrown away
            if g != self.current {
                continue;
            }
            self.pending -= 1;
            return r.map(|p| Some((tag, p)));
        }
    }

    /// Forgets the stream (a seek): what is still on its way is left out, and decoding starts again at a key frame.
    pub fn reset(&mut self) {
        self.current += 1;
        self.generation.store(self.current, Ordering::Release);
        self.pending = 0;
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        // the worker ends with its inbox (after the unit it may be decoding; the rest is left out)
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

    /// Temporal units with their times.
    type Units = Vec<(Vec<u8>, i64)>;

    /// The file's temporal units, from the start, and from a seek to the middle.
    fn units(file: &[u8]) -> (Units, Units) {
        let mut cur = Cursor::new(file);
        let (mut dm, video) = Demuxer::open(&mut cur).unwrap();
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
        (all, read(&mut dm, &mut cur))
    }

    fn octets(pics: &[Arc<Picture>]) -> Vec<Vec<u8>> {
        pics.iter()
            .map(|p| {
                let mut b = Vec::new();
                p.write_i420(&mut b);
                b
            })
            .collect()
    }

    /// Decoded on the player's thread, one unit after another: each unit's time and the pictures it shows.
    fn direct(runs: &[&[(Vec<u8>, i64)]]) -> Vec<(i64, Vec<Vec<u8>>)> {
        let mut dec = Decoder::new(1);
        let mut out = Vec::new();
        for run in runs {
            dec.reset();
            for (data, tag) in run.iter() {
                out.push((*tag, octets(&dec.decode(data).unwrap())));
            }
        }
        out
    }

    #[test]
    fn the_decoder_on_its_own_thread_gives_the_same_pictures_in_order_and_forgets_them_at_a_seek() {
        use crate::av1::tests::{A64_10_MKV, A64_GRAIN, A64_MP4};
        let mut compared = 0;
        for file in [A64_MP4, A64_10_MKV, A64_GRAIN] {
            let (all, after_seek) = units(file);
            assert!(all.len() >= 20 && !after_seek.is_empty());
            let want = direct(&[&all[..], &after_seek[..]]);
            let mut pipe = Pipeline::new(4).unwrap();
            let mut got = Vec::new();
            // a seek while units are on their way: the first ten units handed over, three of them taken
            for (i, (data, tag)) in all.iter().take(10).enumerate() {
                pipe.submit(data, *tag, false).unwrap();
                if i < 3 {
                    pipe.take(true).unwrap();
                }
            }
            pipe.reset();
            assert_eq!(pipe.pending(), 0);
            assert!(pipe.take(false).unwrap().is_none());
            // then the whole file, and again from the middle, on 1 and 4 threads by turns, three units on their way
            for run in [&all, &after_seek] {
                pipe.reset();
                for (i, (data, tag)) in run.iter().enumerate() {
                    pipe.set_threads(if i % 2 == 0 { 1 } else { 4 });
                    pipe.submit(data, *tag, false).unwrap();
                    while pipe.pending() >= 3 {
                        let (t, pics) = pipe.take(true).unwrap().unwrap();
                        got.push((t, octets(&pics)));
                    }
                }
                while let Some((t, pics)) = pipe.take(true).unwrap() {
                    got.push((t, octets(&pics)));
                }
            }
            assert_eq!(got.len(), want.len());
            for (g, w) in got.iter().zip(&want) {
                assert_eq!(g.0, w.0, "a unit's time");
                assert!(g.1 == w.1, "the pictures of the unit at {}", w.0);
                compared += w.1.len();
            }
        }
        println!("{compared} pictures the same through the decoder's own thread");
        assert!(compared >= 50);
    }
}
