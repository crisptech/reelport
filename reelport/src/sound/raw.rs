//! Raw AC-3, E-AC-3 and DTS files (`.ac3`, `.eac3`/`.ec3`, `.dts`): a run of self-framed sync frames.
//!
//! The unit handed to the decoder is an access unit: for AC-3 one syncframe; for E-AC-3 independent substream 0
//! and every syncframe up to the next one (its dependent substreams and any other programmes); for DTS one core
//! frame and the extension substream (DTS-HD) that follows it, if any. The first unit is found where a sync
//! word starts a unit that the next unit follows on from (junk before it is skipped, as is damage later on).
//!
//! The file is indexed at open, unit by unit, up to `OPEN_SCAN` octets: that gives the duration (units can
//! differ in size, so the first one says little); a longer file's duration is estimated from the average unit
//! size of the indexed part. Seeking is exact within the index and as far as `SCAN_LIMIT` past it; further
//! jumps land by the average unit size and count positions on from there.

use super::{ac3, dts, Result, Source};
use std::io::SeekFrom;

pub const OPEN_SCAN: u64 = 8 << 20;
pub const SCAN_LIMIT: u64 = 64 << 20;
const SYNC_WINDOW: u64 = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Ac3,
    Dts,
}

/// A unit's first frame: its length in the file, samples per channel, rate.
#[derive(Clone, Copy, Debug)]
struct Head {
    len: usize,
    samples: u32,
    rate: u32,
    starts_unit: bool,
}

fn head(kind: Kind, d: &[u8]) -> Option<Head> {
    match kind {
        Kind::Ac3 => {
            let swapped;
            let d = if d.len() >= 8 && d[0] == 0x77 && d[1] == 0x0B {
                swapped = d[..8].chunks(2).flat_map(|p| [p[1], p[0]]).collect::<Vec<u8>>();
                &swapped[..]
            } else {
                d
            };
            let s = ac3::sync(d)?;
            Some(Head { len: s.size, samples: 256 * s.blocks as u32, rate: s.rate, starts_unit: s.starts_unit() })
        }
        Kind::Dts => {
            if let Some(s) = dts::sync(d) {
                Some(Head { len: s.file_len, samples: s.samples, rate: s.rate, starts_unit: true })
            } else {
                // a DTS-HD extension substream after a core frame: part of the unit
                dts::ext_len(d).map(|len| Head { len, samples: 0, rate: 0, starts_unit: false })
            }
        }
    }
}

fn read_at(file: &mut dyn Source, at: u64, buf: &mut [u8]) -> Result<usize> {
    file.seek(SeekFrom::Start(at)).map_err(|e| format!("can't read the file: {e}"))?;
    let mut n = 0;
    while n < buf.len() {
        match file.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) => return Err(format!("can't read the file: {e}")),
        }
    }
    Ok(n)
}

pub struct Raw {
    pub kind: Kind,
    pub start: u64,
    pub end: u64,
    pub rate: u32,
    /// Samples per channel in one unit.
    pub spf: u32,
    pub counted: Option<u64>,
    /// Offsets of the units found so far: index[i] is unit base + i.
    pub index: Vec<u64>,
    pub base: u64,
    pub next: usize,
    hb: Vec<u8>,
}

impl Raw {
    pub fn sniff(d: &[u8]) -> Option<Kind> {
        if d.len() >= 2 && (d[..2] == [0x0B, 0x77] || d[..2] == [0x77, 0x0B]) {
            return Some(Kind::Ac3);
        }
        if dts::sync(d).is_some() || dts::ext_len(d).is_some() {
            return Some(Kind::Dts);
        }
        None
    }

    pub fn open(file: &mut dyn Source, kind: Kind) -> Result<Raw> {
        let len = file.seek(SeekFrom::End(0)).map_err(|e| format!("can't read the file: {e}"))?;
        let mut r = Raw { kind, start: 0, end: len, rate: 0, spf: 0, counted: None, index: Vec::new(), base: 0, next: 0, hb: vec![0u8; 32] };
        let Some((at, h)) = r.sync(file, 0, SYNC_WINDOW)? else {
            let mut d = [0u8; 16];
            let n = read_at(file, 0, &mut d)?;
            if kind == Kind::Dts && dts::ext_len(&d[..n]).is_some() {
                return Err("DTS-HD without a core (DTS-HD Master Audio or High Resolution with no core substream) is not supported".into());
            }
            return Err(match kind {
                Kind::Ac3 => "not an AC-3 or E-AC-3 file reelport reads (no sync frames found)".into(),
                Kind::Dts => "not a DTS file reelport reads (no DTS core frames found)".into(),
            });
        };
        r.start = at;
        r.rate = h.rate;
        r.spf = h.samples;
        r.index.push(at);
        if r.extend_index(file, u64::MAX, OPEN_SCAN)? {
            r.counted = Some(r.index.len() as u64);
        }
        Ok(r)
    }

    /// The length of the unit at `at` (its first frame and the frames that belong to it), or None.
    fn unit_len(&mut self, file: &mut dyn Source, at: u64) -> Result<Option<usize>> {
        let mut hb = std::mem::take(&mut self.hb);
        let n = read_at(file, at, &mut hb)?;
        let first = head(self.kind, &hb[..n]).filter(|h| h.starts_unit && h.samples > 0);
        let Some(first) = first else {
            self.hb = hb;
            return Ok(None);
        };
        let mut len = first.len as u64;
        // the frames that follow and belong to this unit
        while at + len < self.end {
            let n = read_at(file, at + len, &mut hb)?;
            match head(self.kind, &hb[..n]) {
                Some(h) if !h.starts_unit && h.len > 0 => len += h.len as u64,
                _ => break,
            }
        }
        self.hb = hb;
        Ok(Some(len as usize))
    }

    /// The first unit at or after `at` (within `window`) that the next unit follows on from (or that ends the file).
    fn sync(&mut self, file: &mut dyn Source, at: u64, window: u64) -> Result<Option<(u64, Head)>> {
        let mut pos = at;
        let stop = at.saturating_add(window).min(self.end);
        let mut buf = vec![0u8; 1 << 16];
        while pos < stop {
            let n = read_at(file, pos, &mut buf)?;
            if n < 16 {
                return Ok(None);
            }
            let lim = n - 15;
            for i in 0..lim {
                let Some(h) = head(self.kind, &buf[i..n]).filter(|h| h.starts_unit && h.samples > 0) else { continue };
                let here = pos + i as u64;
                let Some(ul) = self.unit_len(file, here)? else { continue };
                let next = here + ul as u64;
                if next > self.end {
                    continue;
                }
                if next == self.end {
                    return Ok(Some((here, h)));
                }
                let mut nh = [0u8; 16];
                let k = read_at(file, next, &mut nh)?;
                if head(self.kind, &nh[..k]).is_some_and(|h2| h2.starts_unit && h2.rate == h.rate) {
                    return Ok(Some((here, h)));
                }
            }
            pos += lim as u64;
        }
        Ok(None)
    }

    /// Extends the index unit by unit until it holds unit `want`, the units end, or `limit` octets past its
    /// last entry were scanned. True when it reached the end.
    fn extend_index(&mut self, file: &mut dyn Source, want: u64, limit: u64) -> Result<bool> {
        let mut at = *self.index.last().unwrap();
        let stop = at.saturating_add(limit);
        while self.base + (self.index.len() as u64) - 1 < want && at < stop {
            if at >= self.end {
                return Ok(true);
            }
            let next = match self.unit_len(file, at)? {
                Some(l) => at + l as u64,
                None => match self.sync(file, at + 1, SYNC_WINDOW)? {
                    Some((p, _)) => {
                        *self.index.last_mut().unwrap() = p;
                        at = p;
                        continue;
                    }
                    None => return Ok(true),
                },
            };
            if next >= self.end {
                return Ok(true);
            }
            self.index.push(next);
            at = next;
        }
        Ok(false)
    }

    /// The next unit's sample position and octets (in `out`), or None at the end; damage is searched past.
    pub fn read(&mut self, file: &mut dyn Source, out: &mut Vec<u8>) -> Result<Option<i64>> {
        loop {
            let Some(&at) = self.index.get(self.next) else { return Ok(None) };
            if at >= self.end {
                return Ok(None);
            }
            let len = match self.unit_len(file, at)? {
                Some(l) if at + l as u64 <= self.end => l,
                _ => match self.sync(file, at + 1, SYNC_WINDOW)? {
                    Some((p, _)) => {
                        self.index[self.next] = p;
                        continue;
                    }
                    None => {
                        self.index.truncate(self.next);
                        return Ok(None);
                    }
                },
            };
            out.resize(len, 0);
            if read_at(file, at, out)? < len {
                return Ok(None);
            }
            if self.next + 1 == self.index.len() {
                self.index.push(at + len as u64);
            }
            let pos = ((self.base + self.next as u64) * self.spf as u64) as i64;
            self.next += 1;
            return Ok(Some(pos));
        }
    }

    /// Positions reading at the unit holding sample `target`, `back` units earlier.
    pub fn seek(&mut self, file: &mut dyn Source, target: i64, back: u64) -> Result<()> {
        let want = (target.max(0) as u64 / self.spf.max(1) as u64).saturating_sub(back);
        if want < self.base {
            self.index = vec![self.start];
            self.base = 0;
        }
        let last = self.base + self.index.len() as u64 - 1;
        if want <= last {
            self.next = (want - self.base) as usize;
            return Ok(());
        }
        let from = *self.index.last().unwrap();
        let est = self.estimate(want);
        if est.saturating_sub(from) <= SCAN_LIMIT {
            self.extend_index(file, want, u64::MAX)?;
            self.next = self.index.len().min((want - self.base + 1) as usize) - 1;
            return Ok(());
        }
        match self.sync(file, est, SYNC_WINDOW)? {
            Some((p, _)) => {
                self.index = vec![p];
                self.base = want;
                self.next = 0;
            }
            None => self.next = self.index.len() - 1,
        }
        Ok(())
    }

    fn avg(&self) -> f64 {
        let k = self.index.len() as u64 - 1;
        if k > 0 {
            (self.index[k as usize] - self.index[0]) as f64 / k as f64
        } else {
            (self.end - self.start) as f64
        }
    }

    fn estimate(&self, n: u64) -> u64 {
        self.index[0] + ((n - self.base) as f64 * self.avg()) as u64
    }

    /// Seconds of sound: the units counted at open, else estimated from the indexed part's average unit size.
    pub fn duration(&self) -> f64 {
        let units = match self.counted {
            Some(n) => n,
            None => ((self.end - self.start) as f64 / self.avg().max(1.0)).round() as u64,
        };
        (units * self.spf as u64) as f64 / self.rate.max(1) as f64
    }
}
