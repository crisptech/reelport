//! Ogg (RFC 3533): pages checked by their CRC, one logical stream's packets reassembled across pages with the
//! granule position of the last packet completed on each page, resynchronisation after damage, and seeking
//! by bisection on the granule position. Portable.

use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};

pub type Result<T> = std::result::Result<T, String>;

const fn crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u32) << 24;
        let mut k = 0;
        while k < 8 {
            c = if c & 0x8000_0000 != 0 { (c << 1) ^ 0x04C1_1DB7 } else { c << 1 };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

static CRC: [u32; 256] = crc_table();

pub fn crc32(d: &[u8], mut c: u32) -> u32 {
    for &b in d {
        c = (c << 8) ^ CRC[((c >> 24) as u8 ^ b) as usize];
    }
    c
}

pub const CONTINUED: u8 = 1;
pub const BOS: u8 = 2;
pub const EOS: u8 = 4;

#[derive(Clone, Debug, Default)]
pub struct Page {
    pub flags: u8,
    pub granule: i64,
    pub serial: u32,
    pub seq: u32,
    /// File offset of the page.
    pub pos: u64,
    pub lacing: Vec<u8>,
    pub body: Vec<u8>,
}

impl Page {
    pub fn len(&self) -> u64 {
        27 + self.lacing.len() as u64 + self.body.len() as u64
    }

    pub fn is_empty(&self) -> bool {
        self.body.is_empty()
    }
}

/// A packet of the logical stream; `granule` is set on the last packet completed on its page.
#[derive(Clone, Debug, Default)]
pub struct Packet {
    pub data: Vec<u8>,
    pub granule: Option<i64>,
    pub eos: bool,
    /// The first packet after a gap in the pages (damage or a seek).
    pub after_gap: bool,
}

/// Reads pages from a file in order, skipping damaged ones.
pub struct Pages<R> {
    pub r: R,
    pub pos: u64,
    pub len: u64,
    buf: Vec<u8>,
    buf_at: u64,
}

const CHUNK: usize = 1 << 16;

impl<R: Read + Seek> Pages<R> {
    pub fn new(mut r: R) -> Result<Pages<R>> {
        let len = r.seek(SeekFrom::End(0)).map_err(|e| format!("can't read the file: {e}"))?;
        Ok(Pages { r, pos: 0, len, buf: Vec::new(), buf_at: 0 })
    }

    /// `n` octets at `at` (fewer at the end of the file), through a read-ahead buffer.
    fn get(&mut self, at: u64, n: usize) -> Result<&[u8]> {
        let in_buf = at >= self.buf_at && at + n as u64 <= self.buf_at + self.buf.len() as u64;
        if !in_buf {
            let want = n.max(CHUNK).min(self.len.saturating_sub(at) as usize);
            self.buf.resize(want, 0);
            self.r.seek(SeekFrom::Start(at)).map_err(|e| format!("can't read the file: {e}"))?;
            let mut got = 0;
            while got < want {
                match self.r.read(&mut self.buf[got..]) {
                    Ok(0) => break,
                    Ok(k) => got += k,
                    Err(e) => return Err(format!("can't read the file: {e}")),
                }
            }
            self.buf.truncate(got);
            self.buf_at = at;
        }
        let s = (at - self.buf_at) as usize;
        let e = (s + n).min(self.buf.len());
        Ok(&self.buf[s.min(e)..e])
    }

    /// The page at `at` if one starts there and its CRC is right.
    fn page_at(&mut self, at: u64) -> Result<Option<Page>> {
        let h = self.get(at, 27)?;
        if h.len() < 27 || &h[0..4] != b"OggS" || h[4] != 0 {
            return Ok(None);
        }
        let flags = h[5];
        let granule = i64::from_le_bytes(h[6..14].try_into().unwrap());
        let serial = u32::from_le_bytes(h[14..18].try_into().unwrap());
        let seq = u32::from_le_bytes(h[18..22].try_into().unwrap());
        let crc = u32::from_le_bytes(h[22..26].try_into().unwrap());
        let segs = h[26] as usize;
        let mut head = h.to_vec();
        let lacing = self.get(at + 27, segs)?.to_vec();
        if lacing.len() < segs {
            return Ok(None);
        }
        let size: usize = lacing.iter().map(|&v| v as usize).sum();
        let body = self.get(at + 27 + segs as u64, size)?.to_vec();
        if body.len() < size {
            return Ok(None);
        }
        head[22..26].fill(0);
        let c = crc32(&body, crc32(&lacing, crc32(&head, 0)));
        if c != crc {
            return Ok(None);
        }
        Ok(Some(Page { flags, granule, serial, seq, pos: at, lacing, body }))
    }

    /// The next good page at or after `self.pos` (scanning for the capture pattern past damage); None at the end.
    /// The bool says whether octets were skipped to find it.
    pub fn next_page(&mut self) -> Result<Option<(Page, bool)>> {
        let mut skipped = false;
        while self.pos + 27 <= self.len {
            if let Some(p) = self.page_at(self.pos)? {
                self.pos += p.len();
                return Ok(Some((p, skipped)));
            }
            skipped = true;
            // on to the next "OggS"
            let from = self.pos + 1;
            let window = self.get(from, CHUNK)?;
            match window.windows(4).position(|w| w == b"OggS") {
                Some(i) => self.pos = from + i as u64,
                None if window.len() < 4 => self.pos = self.len,
                None => self.pos = from + window.len() as u64 - 3,
            }
        }
        Ok(None)
    }
}

/// One logical stream's packets.
pub struct Stream<R> {
    pub pages: Pages<R>,
    pub serial: u32,
    partial: Vec<u8>,
    /// The partial packet's start was seen (false after a seek or a lost page).
    partial_ok: bool,
    queue: VecDeque<Packet>,
    gap: bool,
    last_seq: Option<u32>,
    pub ended: bool,
    /// File offset of the first page after the stream's header pages (where seeking may land).
    pub data_start: u64,
}

/// A packet longer than this is taken as damage.
const MAX_PACKET: usize = 16 << 20;

impl<R: Read + Seek> Stream<R> {
    /// Finds the first logical stream (beginning-of-stream page) whose first packet `pick` accepts.
    pub fn open(r: R, pick: impl Fn(&[u8]) -> bool) -> Result<Stream<R>> {
        let mut pages = Pages::new(r)?;
        let mut seen = 0;
        while let Some((p, _)) = pages.next_page()? {
            if p.flags & BOS == 0 {
                // the first non-BOS page ends the group of beginning pages
                if seen > 0 {
                    break;
                }
                continue;
            }
            seen += 1;
            let first = p.lacing.iter().position(|&v| v < 255).map(|i| p.lacing[..=i].iter().map(|&v| v as usize).sum::<usize>());
            if let Some(n) = first {
                if pick(&p.body[..n]) {
                    let pos = p.pos;
                    pages.pos = pos;
                    return Ok(Stream { pages, serial: p.serial, partial: Vec::new(), partial_ok: true, queue: VecDeque::new(), gap: false, last_seq: None, ended: false, data_start: 0 });
                }
            }
            if seen > 64 {
                break;
            }
        }
        Err("no logical stream in a codec reelport plays".into())
    }

    fn take_page(&mut self, p: Page, skipped: bool) {
        if skipped || self.last_seq.is_some_and(|s| p.seq != s.wrapping_add(1)) {
            self.partial.clear();
            self.partial_ok = false;
            self.gap = true;
        }
        self.last_seq = Some(p.seq);
        if p.flags & CONTINUED == 0 {
            if !self.partial.is_empty() {
                self.gap = true;
            }
            self.partial.clear();
            self.partial_ok = true;
        }
        let mut at = 0;
        let last_end = p.lacing.iter().rposition(|&v| v < 255);
        for (i, &v) in p.lacing.iter().enumerate() {
            let v = v as usize;
            if self.partial_ok && self.partial.len() + v <= MAX_PACKET {
                self.partial.extend_from_slice(&p.body[at..at + v]);
            } else {
                self.partial_ok = false;
            }
            at += v;
            if v < 255 {
                if self.partial_ok {
                    let data = std::mem::take(&mut self.partial);
                    let is_last = Some(i) == last_end;
                    self.queue.push_back(Packet {
                        data,
                        granule: if is_last && p.granule != -1 { Some(p.granule) } else { None },
                        eos: is_last && p.flags & EOS != 0,
                        after_gap: std::mem::take(&mut self.gap),
                    });
                } else {
                    self.gap = true;
                }
                self.partial.clear();
                self.partial_ok = true;
            }
        }
        if p.flags & EOS != 0 {
            self.ended = true;
        }
    }

    /// The next packet of the stream; None at its end.
    pub fn packet(&mut self) -> Result<Option<Packet>> {
        loop {
            if let Some(p) = self.queue.pop_front() {
                return Ok(Some(p));
            }
            if self.ended {
                return Ok(None);
            }
            match self.pages.next_page()? {
                Some((p, skipped)) => {
                    if p.serial == self.serial {
                        self.take_page(p, skipped);
                    }
                }
                None => return Ok(None),
            }
        }
    }

    /// The next page of this stream at or after `at` that has a granule position: (page offset, granule).
    fn granule_after(&mut self, at: u64, limit: u64) -> Result<Option<(u64, i64)>> {
        // `at` may be inside a page: the scan finds the next capture pattern
        self.pages.pos = at;
        while let Some((p, _)) = self.pages.next_page()? {
            if p.pos >= limit {
                return Ok(None);
            }
            if p.serial == self.serial && p.granule != -1 {
                return Ok(Some((p.pos, p.granule)));
            }
        }
        Ok(None)
    }

    /// Positions the stream at the start of the page after the last page whose granule position is at most
    /// `target` (or at the first data page), by bisection. Packets then come with `after_gap` set.
    pub fn seek(&mut self, target: i64) -> Result<()> {
        let (mut lo, mut hi) = (self.data_start, self.pages.len);
        let mut best = self.data_start;
        // bisection while the range is large: `lo` is always a page boundary at or before the answer
        while hi > lo + CHUNK as u64 {
            let mid = lo + (hi - lo) / 2;
            match self.granule_after(mid, hi)? {
                Some((_, g)) if g <= target => {
                    best = self.pages.pos;
                    lo = self.pages.pos;
                }
                _ => hi = mid,
            }
        }
        // then page by page
        self.pages.pos = lo;
        while let Some((p, _)) = self.pages.next_page()? {
            if p.serial == self.serial && p.granule != -1 {
                if p.granule > target {
                    break;
                }
                best = p.pos + p.len();
            }
        }
        // the page found: start after it (its last packet ends at or before the target)
        self.pages.pos = best;
        self.queue.clear();
        self.partial.clear();
        self.partial_ok = false;
        self.gap = true;
        self.last_seq = None;
        self.ended = false;
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Cursor;

    /// A page with the right CRC.
    pub fn page(flags: u8, granule: i64, serial: u32, seq: u32, lacing: &[u8], body: &[u8]) -> Vec<u8> {
        let mut d = b"OggS\0".to_vec();
        d.push(flags);
        d.extend_from_slice(&granule.to_le_bytes());
        d.extend_from_slice(&serial.to_le_bytes());
        d.extend_from_slice(&seq.to_le_bytes());
        d.extend_from_slice(&[0; 4]);
        d.push(lacing.len() as u8);
        d.extend_from_slice(lacing);
        d.extend_from_slice(body);
        let c = crc32(&d, 0);
        d[22..26].copy_from_slice(&c.to_le_bytes());
        d
    }

    #[test]
    fn crc_check_value() {
        // CRC-32/MPEG-2 without the final inversion and with init 0 (CRC-32/MPEG-2 uses init !0): "123456789"
        assert_eq!(crc32(b"123456789", 0xFFFF_FFFF), 0x0376_E6E7);
    }

    #[test]
    fn packets_span_pages_and_damage_is_skipped() {
        let big = vec![7u8; 300];
        let mut f = page(BOS, 0, 5, 0, &[3], b"abc");
        f.extend(page(BOS, 0, 9, 0, &[2], b"zz")); // another stream
        f.extend(page(0, -1, 5, 1, &[255], &big[..255]));
        f.extend(page(CONTINUED, 10, 5, 2, &[45, 2], &[&big[255..], &b"de"[..]].concat()));
        let mut damaged = page(0, 20, 5, 3, &[1], b"x");
        damaged[28] ^= 1;
        f.extend(damaged);
        f.extend(page(EOS, 30, 5, 4, &[1], b"y"));
        let mut s = Stream::open(Cursor::new(f), |p| p == b"abc").unwrap();
        let mut got = Vec::new();
        while let Some(p) = s.packet().unwrap() {
            got.push((p.data.len(), p.granule, p.eos, p.after_gap));
        }
        assert_eq!(got, vec![(3, Some(0), false, false), (300, None, false, false), (2, Some(10), false, false), (1, Some(30), true, true)]);
    }

    #[test]
    fn seeking_lands_after_the_page_at_or_before_the_target() {
        let mut f = page(BOS, 0, 1, 0, &[1], b"h");
        let start = f.len() as u64;
        for i in 0..50u32 {
            f.extend(page(if i == 49 { EOS } else { 0 }, (i as i64 + 1) * 100, 1, i + 1, &[4], &i.to_le_bytes()));
        }
        let mut s = Stream::open(Cursor::new(f), |p| p == b"h").unwrap();
        s.data_start = start;
        for (target, first) in [(1050, 10u32), (99, 0), (100, 1), (4999, 49), (0, 0)] {
            s.seek(target).unwrap();
            let p = s.packet().unwrap().unwrap();
            assert_eq!(u32::from_le_bytes(p.data[..4].try_into().unwrap()), first, "target {target}");
        }
    }
}
