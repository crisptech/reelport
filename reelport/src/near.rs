//! A buffered reader that keeps its buffer when a seek lands inside it.
//!
//! The demuxers read a file by position: a header here, the frame after it there, each with a seek of its own.
//! The standard library's `BufReader` drops its buffer at every seek, so that each small read fetched the whole
//! buffer again (128 KB of the file for an MP3 frame of 400 octets).

use std::io::{self, Read, Seek, SeekFrom};

pub struct Near<R> {
    inner: R,
    /// Where the inner reader stands.
    inner_at: u64,
    buf: Box<[u8]>,
    /// The part of the file held: `len` octets from `at`.
    at: u64,
    len: usize,
    /// Where the next read starts.
    pos: u64,
}

impl<R: Read + Seek> Near<R> {
    /// `inner` stands at its start.
    pub fn new(inner: R) -> Near<R> {
        Near::with_capacity(1 << 16, inner)
    }

    pub fn with_capacity(size: usize, inner: R) -> Near<R> {
        Near { inner, inner_at: 0, buf: vec![0; size].into_boxed_slice(), at: 0, len: 0, pos: 0 }
    }
}

impl<R: Read + Seek> Read for Near<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let end = self.at + self.len as u64;
        if self.pos < self.at || self.pos >= end {
            if self.inner_at != self.pos {
                self.inner_at = self.inner.seek(SeekFrom::Start(self.pos))?;
            }
            if out.len() >= self.buf.len() {
                let n = self.inner.read(out)?;
                self.inner_at += n as u64;
                self.pos = self.inner_at;
                return Ok(n);
            }
            self.len = 0;
            let n = self.inner.read(&mut self.buf)?;
            self.inner_at += n as u64;
            (self.at, self.len) = (self.pos, n);
        }
        let have = &self.buf[(self.pos - self.at) as usize..self.len];
        let n = have.len().min(out.len());
        out[..n].copy_from_slice(&have[..n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl<R: Read + Seek> Seek for Near<R> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let p = match to {
            SeekFrom::Start(p) => p,
            SeekFrom::Current(n) => self.pos.checked_add_signed(n).ok_or(io::ErrorKind::InvalidInput)?,
            SeekFrom::End(_) => {
                self.pos = self.inner.seek(to)?;
                self.inner_at = self.pos;
                return Ok(self.pos);
            }
        };
        // a seek the inner reader can't do is told here, not at the next read
        if p != self.inner_at && (p < self.at || p >= self.at + self.len as u64) {
            self.inner_at = self.inner.seek(SeekFrom::Start(p))?;
        }
        self.pos = p;
        Ok(p)
    }

    fn stream_position(&mut self) -> io::Result<u64> {
        Ok(self.pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// A file in memory that counts the octets read from it and gives at most `most` at a time.
    struct Counted {
        data: Cursor<Vec<u8>>,
        most: usize,
        read: u64,
    }

    impl Read for Counted {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let n = out.len().min(self.most);
            let n = self.data.read(&mut out[..n])?;
            self.read += n as u64;
            Ok(n)
        }
    }

    impl Seek for Counted {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.data.seek(to)
        }
    }

    fn counted(len: usize, most: usize) -> Counted {
        Counted { data: Cursor::new((0..len as u32).map(|i| (i.wrapping_mul(2654435761) >> 11) as u8).collect()), most, read: 0 }
    }

    fn fill(r: &mut impl Read, out: &mut [u8]) -> usize {
        let mut n = 0;
        while n < out.len() {
            match r.read(&mut out[n..]).unwrap() {
                0 => break,
                k => n += k,
            }
        }
        n
    }

    /// Seeks of all three kinds and reads of all sizes, near and far, past the end too, give what the file itself
    /// gives.
    #[test]
    fn it_reads_what_the_file_holds() {
        let mut seed = 5u32;
        let mut next = move |n: u32| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed % n
        };
        for most in [7, 100, 1 << 20] {
            let mut plain = counted(20_000, usize::MAX);
            let mut near = Near::with_capacity(512, counted(20_000, most));
            for step in 0..20_000 {
                let to = match next(8) {
                    0 => Some(SeekFrom::Start(next(21_000) as u64)),
                    1 => Some(SeekFrom::End(-(next(3000) as i64))),
                    2 | 3 => Some(SeekFrom::Start((plain.stream_position().unwrap() + next(900) as u64).saturating_sub(450))),
                    4 => Some(SeekFrom::Current(next(1400) as i64 - 700)),
                    _ => None,
                };
                if let Some(to) = to {
                    assert_eq!(plain.seek(to).ok(), near.seek(to).ok(), "step {step}: {to:?}");
                }
                assert_eq!(plain.stream_position().unwrap(), near.stream_position().unwrap(), "step {step}");
                let n = [0, 1, 9, 40, 400, 511, 512, 513, 2000][next(9) as usize];
                let (mut a, mut b) = (vec![0u8; n], vec![0u8; n]);
                assert_eq!(fill(&mut plain, &mut a), fill(&mut near, &mut b), "step {step}: {n} octets");
                assert_eq!(a, b, "step {step}: {n} octets");
            }
        }
    }

    /// What the reader is for: a header and then its frame, by position, read the file once.
    #[test]
    fn small_reads_by_position_read_the_file_once() {
        let len = 1 << 20;
        let mut r = Near::new(counted(len, usize::MAX));
        let (mut head, mut frame) = ([0u8; 9], [0u8; 400]);
        r.seek(SeekFrom::End(0)).unwrap();
        for at in (0..len as u64 - 400).step_by(400) {
            r.seek(SeekFrom::Start(at)).unwrap();
            r.read_exact(&mut head).unwrap();
            r.seek(SeekFrom::Start(at)).unwrap();
            r.read_exact(&mut frame).unwrap();
        }
        // the header that straddles two buffers is what is read twice
        assert!(r.inner.read < len as u64 * 102 / 100, "{} octets read of {len}", r.inner.read);
    }

    /// A file that grows while it is read: its end is not held.
    #[test]
    fn a_growing_file_goes_on() {
        let mut r = Near::new(counted(100, usize::MAX));
        let mut out = [0u8; 200];
        assert_eq!(fill(&mut r, &mut out), 100);
        r.inner.data.get_mut().extend([9; 50]);
        assert_eq!(fill(&mut r, &mut out), 50);
        assert_eq!(out[..50], [9; 50]);
    }
}
