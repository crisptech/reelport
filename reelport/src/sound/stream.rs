//! Radio: a live sound stream (an address with no length that takes no ranges) played as it comes. MP3 (any MPEG
//! audio layer) and ADTS AAC are read frame by frame, a frame taken when the header after it agrees (else the
//! reader slides on to the next sync word, so a frame cut short by a reconnect or junk never reaches the decoder);
//! Ogg (Vorbis, Opus, FLAC) page by page, CRC checked, following the logical streams one after another: a chained
//! stream starts a new logical stream for each title, its header packets give the decoder and the title (its
//! comments), and its sound follows the last stream's with no gap (each stream trimmed by its granule positions,
//! Opus' pre-skip taken off its start, as when its file is played).
//!
//! The stream is read on a thread of its own (net.rs's reads wait for the network); the sound thread decodes what
//! has come. When nothing has (the network stalled), a short block of silence goes out instead, so the sound
//! thread never waits on the network, and the stall is counted (`starved`: how often, and how much silence). The
//! sound goes on once some of it is in hand again (REFILL), so a stream that comes back at its own pace doesn't break
//! up at every late packet; one that stalls again soon gets more. There is no seeking: positions count the samples handed out from the start, silence included. Titles read from ICY
//! blocks wait in net.rs until the decoder reaches their place (`net::play_to`).

use super::*;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The most items read ahead of the decoder (frames or pages: a few seconds).
const AHEAD: usize = 128;
/// The longest a frame or page may be.
const MAX_FRAME: usize = 1 << 16;
/// A starved take hands out this much silence (seconds) at a time.
const SILENCE: f64 = 0.02;
/// How long the first sound is waited for at open.
const OPEN_WAIT: Duration = Duration::from_secs(20);
/// Before the first sound goes out, this many more frames or pages are waited for (at most PREBUFFER_WAIT), so the
/// sound doesn't stall while the reader is still taking in the server's first burst.
const PREBUFFER: usize = 16;
const PREBUFFER_WAIT: Duration = Duration::from_millis(1500);
/// After a stall the sound goes on once this long has passed since the first item came again, or PREBUFFER items are in
/// hand (about as much sound). Both double, up to REFILL_MOST times, each time it stalls again within REFILL_CALM.
const REFILL: Duration = Duration::from_millis(500);
const REFILL_MOST: u32 = 4;
const REFILL_CALM: Duration = Duration::from_secs(10);

/// What the reading thread hands over.
pub(super) enum Item {
    /// MPEG audio or ADTS: the frame (ADTS: its header taken off) and the sound octet after it; `head`: the frame's
    /// first octets (its header).
    Frame { data: Vec<u8>, head: [u8; 9], end: u64 },
    /// Ogg: a logical stream's header packets (its first ones; joined midway, as the server repeats them).
    Link { headers: Vec<Vec<u8>> },
    /// Ogg: the packets completed on a page of the stream followed, its granule position (-1: none), whether it ends
    /// the stream, whether pages were lost before it, and the sound octet after it.
    Page { packets: Vec<Vec<u8>>, granule: i64, eos: bool, gap: bool, end: u64 },
    Failed(String),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Mpa,
    Adts,
    Ogg,
}

/// A logical Ogg stream being decoded: where its granule positions stand.
#[derive(Default)]
struct Link {
    /// The granule position of the last page that had one (None: not known yet, a stream joined midway).
    granule: Option<i64>,
    /// Samples decoded since that page (Opus' pre-skip included).
    since: i64,
    /// Samples still to drop at the start (Opus' pre-skip), once the first sound page comes in order.
    pre_skip: i64,
    /// The stream is read from its first page (its start trimming applies).
    from_start: bool,
    /// No sound page taken yet.
    first: bool,
}

pub struct Radio {
    pub kind: Kind,
    path: PathBuf,
    rx: Receiver<Item>,
    /// Taken from the reader ahead of the decoder (the prebuffer).
    held: std::collections::VecDeque<Item>,
    cancel: Arc<AtomicBool>,
    /// Samples handed out so far (the next block's position).
    pos: i64,
    /// Decoded at open (the format probe) and still to hand out.
    first: Option<(Vec<f32>, Vec<i32>, usize)>,
    link: Link,
    /// The MPEG audio or ADTS header fields the decoder was made for (rate, channels, layer or object type).
    format: Option<(u32, u32, u8)>,
    /// Wait for the stream instead of handing out silence (a test, or a decode to a file).
    pub blocking: bool,
    ended: bool,
    /// Stalls: how often the decoder found nothing come (after the first sound), and the silence handed out for them.
    pub starved: u64,
    pub starved_frames: u64,
    in_stall: bool,
    /// In a stall: when the first item came again. After it: when the sound went on.
    back: Option<Instant>,
    /// How many times REFILL is waited for.
    refill: u32,
    /// Ogg: logical streams played; MPEG audio and ADTS: frames decoded.
    pub links: u64,
    pub frames: u64,
}

impl Radio {
    /// In a stall with too little of the stream back in hand for the sound to go on.
    fn refilling(&mut self) -> bool {
        if !self.in_stall {
            return false;
        }
        let over = loop {
            match self.rx.try_recv() {
                Ok(i) => self.held.push_back(i),
                Err(e) => break e == TryRecvError::Disconnected,
            }
        };
        if self.held.is_empty() {
            return !over;
        }
        let since = self.back.get_or_insert_with(Instant::now).elapsed();
        // (nothing more comes after the stream's end or failure)
        !over && since < REFILL * self.refill && self.held.len() < PREBUFFER * self.refill as usize
    }
}

impl Drop for Radio {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

// ---- the reading thread ----------------------------------------------------------------------------------------------
/// The stream's octets, in order, with the sound octet the first one held is.
struct Feed {
    file: Box<dyn Read + Send>,
    buf: Vec<u8>,
    at: u64,
    eof: bool,
    cancel: Arc<AtomicBool>,
}

impl Feed {
    /// At least `n` octets held (false: the stream ended first).
    fn fill(&mut self, n: usize) -> std::result::Result<bool, String> {
        let mut chunk = [0u8; 16 << 10];
        while self.buf.len() < n {
            if self.eof || self.cancel.load(Ordering::Acquire) {
                return Ok(false);
            }
            match self.file.read(&mut chunk) {
                Ok(0) => self.eof = true,
                Ok(k) => self.buf.extend_from_slice(&chunk[..k]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        Ok(true)
    }

    fn take(&mut self, n: usize) -> Vec<u8> {
        let n = n.min(self.buf.len());
        self.at += n as u64;
        self.buf.drain(..n).collect()
    }

    /// Slides past the octet in front to the next place `start` may begin (the next 0xFF, or "OggS").
    fn slide(&mut self, ogg: bool) {
        let from = 1.min(self.buf.len());
        let i = if ogg { self.buf[from..].windows(4).position(|w| w == b"OggS") } else { self.buf[from..].iter().position(|&b| b == 0xFF) };
        let n = match i {
            Some(i) => from + i,
            // keep a possible start's first octets
            None if ogg => self.buf.len().saturating_sub(3).max(from),
            None => self.buf.len(),
        };
        self.take(n);
    }
}

fn same_frame(kind: Kind, a: &[u8], b: &[u8]) -> Option<usize> {
    match kind {
        Kind::Adts => {
            let (x, y) = (mpa::adts_header(a)?, mpa::adts_header(b)?);
            (x.rate_index == y.rate_index && x.object_type == y.object_type && x.channel_config == y.channel_config).then_some(x.size)
        }
        _ => {
            let (x, y) = (mpa::mpa_header(a)?, mpa::mpa_header(b)?);
            (x.version == y.version && x.layer == y.layer && x.rate == y.rate).then_some(x.size)
        }
    }
}

fn frame_size(kind: Kind, h: &[u8]) -> Option<usize> {
    match kind {
        Kind::Adts => mpa::adts_header(h).map(|a| a.size),
        _ => mpa::mpa_header(h).map(|m| m.size),
    }
    .filter(|&n| (4..=MAX_FRAME).contains(&n))
}

/// MPEG audio or ADTS frames, each checked by the header after it.
fn read_frames(f: &mut Feed, kind: Kind, tx: &SyncSender<Item>) -> std::result::Result<(), String> {
    loop {
        if !f.fill(9)? {
            return Ok(());
        }
        let Some(n) = frame_size(kind, &f.buf) else {
            f.slide(false);
            continue;
        };
        let complete = f.fill(n + 9)?;
        if f.buf.len() < n {
            return Ok(()); // the stream ended inside the frame
        }
        // the next frame's header agrees (or the stream ends here)
        if complete && same_frame(kind, &f.buf, &f.buf[n..]).is_none() {
            f.slide(false);
            continue;
        }
        let mut head = [0u8; 9];
        head.copy_from_slice(&f.buf[..9]);
        let skip = if kind == Kind::Adts { mpa::adts_header(&head).map_or(7, |a| a.header) } else { 0 };
        let mut data = f.take(n);
        data.drain(..skip.min(data.len()));
        if tx.send(Item::Frame { data, head, end: f.at }).is_err() {
            return Ok(());
        }
    }
}

/// The header packets a logical stream starts with, by its first packet (None: not a codec played here).
fn headers_of(first: &[u8]) -> Option<usize> {
    if first.len() >= 7 && &first[..7] == b"\x01vorbis" {
        Some(3)
    } else if first.len() >= 19 && &first[..8] == b"OpusHead" {
        Some(2)
    } else if first.len() >= 13 && &first[..5] == b"\x7FFLAC" {
        // the count of header packets after the first one (0: unknown, then the block marked last ends them)
        let n = u16::from_be_bytes([first[7], first[8]]) as usize;
        Some(if n == 0 { usize::MAX } else { n + 1 })
    } else {
        None
    }
}

/// Whether `p`, come while a stream's header packets are still awaited, is already sound (a header page was lost):
/// Some(true) when the stream decodes without the rest (FLAC's STREAMINFO and Opus' head are in the first packet),
/// Some(false) when it can't (Vorbis needs its setup header); None for a header packet.
fn sound_before_headers(first: &[u8], p: &[u8]) -> Option<bool> {
    if first.starts_with(b"\x01vorbis") {
        (p.first().is_some_and(|b| b & 1 == 0)).then_some(false)
    } else if first.starts_with(b"OpusHead") {
        (!p.starts_with(b"OpusTags")).then_some(true)
    } else {
        (p.first() == Some(&0xFF)).then_some(true)
    }
}

/// Ogg pages: the logical stream followed is the last one begun in a codec played here.
fn read_ogg(f: &mut Feed, tx: &SyncSender<Item>) -> std::result::Result<(), String> {
    let mut serial: Option<u32> = None;
    let mut headers: Vec<Vec<u8>> = Vec::new();
    // header packets still to come (0: the stream's sound has begun)
    let mut need = 0usize;
    let mut partial: Vec<u8> = Vec::new();
    let mut partial_ok = false;
    let mut gap = false;
    let mut last_seq: Option<u32> = None;
    let mut in_bos_group = false;
    loop {
        if !f.fill(27)? {
            return Ok(());
        }
        if &f.buf[..4] != b"OggS" || f.buf[4] != 0 {
            f.slide(true);
            gap = true;
            continue;
        }
        let segs = f.buf[26] as usize;
        if !f.fill(27 + segs)? {
            return Ok(());
        }
        let size: usize = f.buf[27..27 + segs].iter().map(|&v| v as usize).sum();
        if !f.fill(27 + segs + size)? {
            return Ok(());
        }
        let total = 27 + segs + size;
        let mut head = f.buf[..27].to_vec();
        let crc = u32::from_le_bytes(head[22..26].try_into().unwrap());
        head[22..26].fill(0);
        if ogg::crc32(&f.buf[27..total], ogg::crc32(&head, 0)) != crc {
            f.slide(true);
            gap = true;
            continue;
        }
        let page = f.take(total);
        let flags = page[5];
        let granule = i64::from_le_bytes(page[6..14].try_into().unwrap());
        let ser = u32::from_le_bytes(page[14..18].try_into().unwrap());
        let seq = u32::from_le_bytes(page[18..22].try_into().unwrap());
        let lacing = &page[27..27 + segs];
        let body = &page[27 + segs..];
        if flags & ogg::BOS != 0 {
            let first_len = lacing.iter().position(|&v| v < 255).map(|i| lacing[..=i].iter().map(|&v| v as usize).sum::<usize>());
            let known = first_len.and_then(|n| headers_of(&body[..n]));
            // a group of streams begun together (sound and pictures): the first one played here is followed
            if let Some(k) = known.filter(|_| !(in_bos_group && need > 0 && serial.is_some())) {
                serial = Some(ser);
                headers.clear();
                need = k;
                partial.clear();
                partial_ok = true;
                gap = false;
                last_seq = None;
            }
            in_bos_group = true;
        } else {
            in_bos_group = false;
        }
        if Some(ser) != serial {
            continue;
        }
        if last_seq.is_some_and(|s| seq != s.wrapping_add(1)) {
            gap = true;
        }
        last_seq = Some(seq);
        if gap || flags & ogg::CONTINUED == 0 {
            partial_ok = flags & ogg::CONTINUED == 0;
            partial.clear();
        }
        // the packets completed on the page
        let mut packets = Vec::new();
        let mut at = 0;
        for &v in lacing {
            let v = v as usize;
            if partial_ok && partial.len() + v <= 16 << 20 {
                partial.extend_from_slice(&body[at..at + v]);
            } else {
                partial_ok = false;
            }
            at += v;
            if v < 255 {
                if partial_ok {
                    packets.push(std::mem::take(&mut partial));
                }
                partial.clear();
                partial_ok = true;
            }
        }
        if need > 0 {
            let mut rest = Vec::new();
            let mut lost = false;
            for p in packets {
                if need > 0 && !headers.is_empty() {
                    match sound_before_headers(&headers[0], &p) {
                        // a header page was lost: the stream goes on with the headers it has
                        Some(true) => need = 0,
                        // ... or can't be decoded: it is left until the next stream begins
                        Some(false) => {
                            lost = true;
                            break;
                        }
                        None => {}
                    }
                }
                if need > 0 {
                    // FLAC with an unknown count: the metadata block marked last ends the headers
                    if need == usize::MAX && !headers.is_empty() && p.first().is_some_and(|b| b & 0x80 != 0) {
                        need = 1;
                    }
                    headers.push(p);
                    need -= 1;
                    if headers.len() > 64 {
                        return Err("damaged Ogg stream: more than 64 header packets".into());
                    }
                } else {
                    rest.push(p);
                }
            }
            if lost {
                serial = None;
                headers.clear();
                need = 0;
                continue;
            }
            if need == 0 {
                if tx.send(Item::Link { headers: std::mem::take(&mut headers) }).is_err() {
                    return Ok(());
                }
                gap = false;
                if !rest.is_empty() && tx.send(Item::Page { packets: rest, granule, eos: flags & ogg::EOS != 0, gap: false, end: f.at }).is_err() {
                    return Ok(());
                }
            }
            continue;
        }
        let g = std::mem::take(&mut gap);
        if tx.send(Item::Page { packets, granule, eos: flags & ogg::EOS != 0, gap: g, end: f.at }).is_err() {
            return Ok(());
        }
        if flags & ogg::EOS != 0 {
            // the next logical stream (a chained stream's next title) begins with its own BOS page
            serial = None;
            last_seq = None;
        }
    }
}

fn reader(mut f: Feed, kind: Kind, tx: SyncSender<Item>) {
    let r = match kind {
        Kind::Ogg => read_ogg(&mut f, &tx),
        k => read_frames(&mut f, k, &tx),
    };
    let why = match r {
        Ok(()) if f.cancel.load(Ordering::Acquire) => return,
        Ok(()) => "the radio stream ended".to_string(),
        Err(e) => e,
    };
    let _ = tx.send(Item::Failed(why));
}

/// Whether MPEG audio or ADTS frames are in `buf`: a header whose frame is followed by another of the same kind.
pub fn has_frames(buf: &[u8]) -> bool {
    (0..buf.len()).filter(|&p| buf[p] == 0xFF).any(|p| {
        [Kind::Adts, Kind::Mpa].into_iter().any(|kind| frame_size(kind, &buf[p..]).is_some_and(|n| p + n + 9 <= buf.len() && same_frame(kind, &buf[p..], &buf[p + n..]).is_some()))
    })
}

/// What a live stream is, by its first octets (an ID3v2 tag at its start is skipped).
fn sniff(f: &mut Feed) -> Result<Kind> {
    if !f.fill(10)? {
        return Err("the radio stream ended before its first sound".into());
    }
    let tag = mpa::id3v2_len(&f.buf[..10]) as usize;
    if tag > 0 && tag < (4 << 20) {
        f.fill(tag + 10)?;
        f.take(tag);
    }
    if !f.fill(9)? {
        return Err("the radio stream ended before its first sound".into());
    }
    if &f.buf[..4] == b"OggS" {
        return Ok(Kind::Ogg);
    }
    // the first sync word within the first 64 KB whose frame is followed by another of its kind (a stream joined
    // mid-frame begins anywhere, and a lone 0xFFF inside an MP3 frame can read as an ADTS header)
    for _ in 0..(64 << 10) {
        if !f.fill(9)? {
            break;
        }
        for kind in [Kind::Adts, Kind::Mpa] {
            if let Some(n) = frame_size(kind, &f.buf) {
                if f.fill(n + 9)? && same_frame(kind, &f.buf, &f.buf[n..]).is_some() {
                    return Ok(kind);
                }
            }
        }
        f.slide(false);
        if f.buf.is_empty() && f.eof {
            break;
        }
    }
    Err("not a radio stream reelport plays (MP3, AAC in ADTS, or Ogg Vorbis, Opus or FLAC)".into())
}

// ---- decoding -------------------------------------------------------------------------------------------------------
fn title_of(tags: &[(String, String)]) -> Option<String> {
    let get = |k: &str| tags.iter().find(|(n, _)| n == k).map(|(_, v)| v.trim().to_string()).filter(|v| !v.is_empty());
    match (get("ARTIST"), get("TITLE")) {
        (Some(a), Some(t)) => Some(format!("{a} - {t}")),
        (None, Some(t)) => Some(t),
        (Some(a), None) => Some(a),
        _ => None,
    }
}

/// A logical stream's decoder, track information and tags from its header packets.
fn link_dec(headers: &[Vec<u8>]) -> Result<(Dec, Info, i64)> {
    let first = headers.first().ok_or("damaged Ogg stream: no header packets")?;
    if first.starts_with(b"OpusHead") {
        let head = opus::Head::parse(first)?;
        let (dec, mut info) = opus_dec(&head)?;
        if let Some(tags) = headers.get(1).filter(|t| t.starts_with(b"OpusTags")) {
            info.tags = flac::comments(&tags[8..]);
        }
        return Ok((dec, info, head.pre_skip as i64));
    }
    if first.starts_with(b"\x01vorbis") {
        let (comment, setup) = (headers.get(1).ok_or("damaged Ogg Vorbis stream: no comment header")?, headers.get(2).ok_or("damaged Ogg Vorbis stream: no setup header")?);
        let (dec, mut info) = vorbis_dec(first, setup)?;
        info.tags = flac::comments(comment.get(7..).unwrap_or_default());
        return Ok((dec, info, 0));
    }
    // FLAC in Ogg (RFC 9639 10.1)
    if first.len() < 13 + 4 + 34 || &first[9..13] != b"fLaC" {
        return Err("damaged Ogg FLAC stream: the first packet is short".into());
    }
    let mut meta = flac::Metadata::default();
    flac::add_block(&mut meta, first[13] & 0x7F, &first[17..17 + 34], true)?;
    for p in &headers[1..] {
        if p.len() >= 4 {
            flac::add_block(&mut meta, p[0] & 0x7F, &p[4..], false)?;
        }
    }
    let mut info = flac_info(&meta)?;
    info.duration = 0.0;
    info.tags = meta.comments.clone();
    Ok((Dec::Flac(Box::new(flac::Decoder::new(meta.info))), info, 0))
}

impl Track {
    /// A live stream from `file` (net.rs's reader of the address `path`), played as it comes.
    pub fn open_radio(file: Box<dyn Read + Send>, path: &Path) -> Result<Track> {
        let cancel = Arc::new(AtomicBool::new(false));
        let mut feed = Feed { file, buf: Vec::new(), at: 0, eof: false, cancel: cancel.clone() };
        let kind = sniff(&mut feed)?;
        let (tx, rx) = sync_channel(AHEAD);
        std::thread::Builder::new().name("reelport radio".into()).spawn(move || reader(feed, kind, tx)).map_err(|e| format!("can't start the radio reader: {e}"))?;
        let radio = Radio { kind, path: path.to_path_buf(), rx, held: Default::default(), cancel, pos: 0, first: None, link: Link::default(), format: None, blocking: false, ended: false, starved: 0, starved_frames: 0, in_stall: false, back: None, refill: 1, links: 0, frames: 0 };
        // a stand-in decoder until the stream's first frame or header packets make the real one
        let mut t = Track::new(None, Reader::Radio(Box::new(radio)), Dec::Pcm(wav::Pcm { bits: 16, float: false, big_endian: false }), Info::default());
        t.radio_start()?;
        Ok(t)
    }

    /// Whether this is a live stream (no length, no seeking).
    pub fn is_radio(&self) -> bool {
        matches!(self.reader, Reader::Radio(_))
    }

    /// A stream with no end that is never sought: radio, and a live MPEG-TS (tslive.rs) or RTSP camera played for
    /// its sound alone.
    pub fn is_live(&self) -> bool {
        match &self.reader {
            Reader::Radio(_) => true,
            Reader::Hls(h) => matches!(h.protocol(), "MPEG-TS" | "RTSP") && h.live(),
            _ => false,
        }
    }

    /// A live stream: stalls (how often, and the seconds of silence handed out for them).
    pub fn radio_stalls(&self) -> Option<(u64, f64)> {
        match &self.reader {
            Reader::Radio(r) => Some((r.starved, r.starved_frames as f64 / self.info.rate.max(1) as f64)),
            _ => None,
        }
    }

    /// A live stream waits for its octets instead of handing out silence when they are late (decoding to a file).
    pub fn set_radio_blocking(&mut self, on: bool) {
        if let Reader::Radio(r) = &mut self.reader {
            r.blocking = on;
        }
    }

    fn radio(&mut self) -> &mut Radio {
        match &mut self.reader {
            Reader::Radio(r) => r,
            _ => unreachable!(),
        }
    }

    /// The next item from the reader (waiting up to `wait`; None: nothing came).
    fn radio_item(&mut self, wait: Option<Duration>) -> Result<Option<Item>> {
        let r = self.radio();
        let got = match wait {
            _ if !r.held.is_empty() => r.held.pop_front(),
            None => match r.rx.try_recv() {
                Ok(i) => Some(i),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Item::Failed("the radio reader stopped".into())),
            },
            Some(w) => match r.rx.recv_timeout(w) {
                Ok(i) => Some(i),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => Some(Item::Failed("the radio reader stopped".into())),
            },
        };
        match got {
            Some(Item::Failed(e)) => {
                r.ended = true;
                Err(e)
            }
            g => Ok(g),
        }
    }

    /// The first frame or logical stream: the decoder made, its first sound decoded (the output format, which
    /// SBR or PS may change from the header's), kept for the first take.
    fn radio_start(&mut self) -> Result<()> {
        let t0 = std::time::Instant::now();
        let mut out = Out::default();
        loop {
            let left = OPEN_WAIT.checked_sub(t0.elapsed()).ok_or("the radio stream sent no sound in time")?;
            let Some(item) = self.radio_item(Some(left))? else { continue };
            let n = self.radio_take(item, &mut out, true)?;
            if n > 0 {
                if let Dec::Own(d) = &mut self.dec {
                    let before = d.channels as usize;
                    d.settle();
                    if d.channels as usize != before {
                        // (one channel that may turn out to be two: what is decoded already plays on both)
                        out.float = out.float.iter().flat_map(|&v| [v, v]).collect();
                    }
                    self.info.rate = d.rate;
                    self.info.channels = d.channels;
                    self.info.mask = d.mask;
                }
                let r = self.radio();
                r.first = Some((std::mem::take(&mut out.float), std::mem::take(&mut out.int), n));
                // the prebuffer: what follows, while it comes in quickly
                let t1 = std::time::Instant::now();
                while r.held.len() < PREBUFFER {
                    let Some(left) = PREBUFFER_WAIT.checked_sub(t1.elapsed()) else { break };
                    match r.rx.recv_timeout(left) {
                        Ok(i) => r.held.push_back(i),
                        Err(_) => break,
                    }
                }
                return Ok(());
            }
        }
    }

    /// Decodes an item onto `out`: the frames it gave (0 for headers, or a packet the decoder holds back).
    fn radio_take(&mut self, item: Item, out: &mut Out, probing: bool) -> Result<usize> {
        match item {
            Item::Failed(e) => Err(e),
            Item::Frame { data, head, end } => {
                let kind = self.radio().kind;
                let fmt = match kind {
                    Kind::Adts => mpa::adts_header(&head).map(|a| (a.rate, a.channel_config as u32, a.object_type)),
                    _ => mpa::mpa_header(&head).map(|m| (m.rate, m.channels, m.layer)),
                }
                .ok_or("damaged radio stream: a frame header does not parse")?;
                match self.radio().format {
                    None => {
                        let (dec, codec) = match kind {
                            Kind::Adts => {
                                let a = mpa::adts_header(&head).unwrap();
                                (aac_dec(&a.config())?, "AAC")
                            }
                            _ => {
                                let (dec, info, _, _) = mpa_dec(&head)?;
                                (dec, info.codec)
                            }
                        };
                        self.dec = dec;
                        self.info = Info { codec, container: "radio stream", float: true, ..Default::default() };
                        self.radio().format = Some(fmt);
                    }
                    Some(f) if f != fmt => return Err("the radio stream changed its sound format (rate, channels or codec) midway; open it again".into()),
                    Some(_) => {}
                }
                let path = self.radio().path.clone();
                crate::net::play_to(&path, end);
                self.radio().frames += 1;
                let Dec::Own(d) = &mut self.dec else { unreachable!() };
                let float = self.info.float;
                let base = out.len_of(float);
                let n = d.decode(&data, out).unwrap_or_else(|_| {
                    out.truncate_of(float, base);
                    0
                });
                if d.changed && !probing {
                    return Err("the radio stream changed its sound format (rate, channels or codec) midway; open it again".into());
                }
                Ok(n)
            }
            Item::Link { headers } => {
                let (dec, info, pre_skip) = link_dec(&headers)?;
                let fresh = self.radio().links == 0;
                if !fresh && (info.rate != self.info.rate || info.channels != self.info.channels || info.float != self.info.float) {
                    return Err("the radio stream's next title has another sound format (rate, channels or codec); open it again".into());
                }
                let title = title_of(&info.tags);
                let tags = info.tags.clone();
                if fresh {
                    self.info = info;
                    self.info.container = "Ogg radio stream";
                } else {
                    self.info.tags = tags;
                }
                self.dec = dec;
                let r = self.radio();
                r.links += 1;
                r.link = Link { granule: Some(0), since: 0, pre_skip, from_start: true, first: true };
                let path = r.path.clone();
                if let Some(t) = title {
                    crate::net::note_title(&path, &t);
                }
                Ok(0)
            }
            Item::Page { packets, granule, eos, gap, end } => {
                if self.radio().links == 0 {
                    return Ok(0); // sound before any header packets: nothing to decode it with
                }
                let path = self.radio().path.clone();
                crate::net::play_to(&path, end);
                if gap {
                    match &mut self.dec {
                        Dec::Vorbis(d) => d.reset(),
                        Dec::Opus(d) => d.reset(),
                        _ => {}
                    }
                    let l = &mut self.radio().link;
                    l.granule = None;
                    l.from_start = false;
                    l.pre_skip = 0;
                }
                let float = self.info.float;
                let ch = self.info.channels.max(1) as usize;
                let base = out.len_of(float);
                let mut n = 0usize;
                for p in &packets {
                    let got = match &mut self.dec {
                        Dec::Flac(d) => {
                            if p.first() != Some(&0xFF) {
                                continue;
                            }
                            d.decode(p, &mut out.int).map(|(h, _)| h.block as usize).unwrap_or(0)
                        }
                        Dec::Vorbis(d) => d.decode(p, &mut out.float),
                        Dec::Opus(d) => d.decode(Some(p), 0, &mut out.float).unwrap_or(0),
                        _ => 0,
                    };
                    n += got;
                }
                out.truncate_of(float, base + n * ch);
                let l = &mut self.radio().link;
                l.since += n as i64;
                // trimming by the granule position: the start of a stream read from its first page (Vorbis I A.2;
                // Opus' pre-skip) and the end of every stream (its last page's granule ends it)
                let mut front = 0usize;
                let mut back = 0usize;
                if l.first && l.pre_skip > 0 {
                    front = (l.pre_skip as usize).min(n);
                    l.pre_skip -= front as i64;
                }
                if granule != -1 {
                    if let Some(g0) = l.granule {
                        let extra = (l.since - (granule - g0)).max(0) as usize;
                        if eos {
                            back = extra.min(n - front);
                        } else if l.first && l.from_start && extra > 0 && front == 0 {
                            front = extra.min(n);
                        }
                    }
                    l.granule = Some(granule);
                    l.since = 0;
                }
                if n > 0 {
                    l.first = false;
                }
                let keep = n - front - back;
                if front > 0 {
                    if float {
                        out.float.drain(base..base + front * ch);
                    } else {
                        out.int.drain(base..base + front * ch);
                    }
                }
                out.truncate_of(float, base + keep * ch);
                Ok(keep)
            }
        }
    }

    /// The next block of a live stream: what has come, decoded; else (nothing came) a short silence.
    pub(super) fn step_radio(&mut self, out: &mut Out) -> Result<Step> {
        let float = self.info.float;
        let ch = self.info.channels.max(1) as usize;
        if let Some((f, i, n)) = self.radio().first.take() {
            out.float.extend_from_slice(&f);
            out.int.extend_from_slice(&i);
            let r = self.radio();
            let pos = r.pos;
            r.pos += n as i64;
            return Ok(Step::Block(Block { pos, frames: n }));
        }
        if self.radio().ended {
            return Ok(Step::End);
        }
        let wait = if self.radio().blocking { Some(Duration::from_millis(250)) } else { None };
        let refilling = wait.is_none() && self.radio().refilling();
        match if refilling { None } else { self.radio_item(wait)? } {
            Some(item) => {
                let n = self.radio_take(item, out, false)?;
                let r = self.radio();
                if std::mem::take(&mut r.in_stall) {
                    r.back = Some(Instant::now());
                }
                if n == 0 {
                    return Ok(Step::Again);
                }
                let pos = r.pos;
                r.pos += n as i64;
                Ok(Step::Block(Block { pos, frames: n }))
            }
            None if self.radio().blocking => Ok(Step::Again),
            None => {
                // nothing came: silence, counted
                let n = ((self.info.rate as f64 * SILENCE) as usize).max(1);
                if float {
                    out.float.resize(out.float.len() + n * ch, 0.0);
                } else {
                    out.int.resize(out.int.len() + n * ch, 0);
                }
                let r = self.radio();
                if !r.in_stall {
                    r.in_stall = true;
                    let soon = r.back.take().is_some_and(|t| t.elapsed() < REFILL_CALM);
                    r.refill = if soon { (r.refill * 2).min(REFILL_MOST) } else { 1 };
                    r.starved += 1;
                }
                r.starved_frames += n as u64;
                let pos = r.pos;
                r.pos += n as i64;
                Ok(Step::Block(Block { pos, frames: n }))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sound::mpa::tests::adts_file;
    use crate::sound::ogg::tests::page;

    fn feed(data: Vec<u8>) -> Feed {
        Feed { file: Box::new(std::io::Cursor::new(data)), buf: Vec::new(), at: 0, eof: false, cancel: Arc::new(AtomicBool::new(false)) }
    }

    fn items(data: Vec<u8>, kind: Kind) -> (Vec<Item>, std::result::Result<(), String>) {
        let (tx, rx) = sync_channel(100_000);
        let mut f = feed(data);
        let r = match kind {
            Kind::Ogg => read_ogg(&mut f, &tx),
            k => read_frames(&mut f, k, &tx),
        };
        drop(tx);
        (rx.iter().collect(), r)
    }

    /// MPEG-1 layer III frames, 128 kbit/s at 44.1 kHz (417 octets), their bodies free of 0xFF.
    fn mp3_frames(n: usize) -> Vec<u8> {
        (0..n).flat_map(|i| [0xFF, 0xFB, 0x90, 0x64].into_iter().chain((0..413).map(move |k| ((i * 31 + k * 7) % 200) as u8 + 1))).collect()
    }

    /// An ADTS header (AAC LC, 44.1 kHz, stereo) saying its frame is `len` octets.
    fn adts_head(len: usize) -> [u8; 7] {
        [0xFF, 0xF1, 0x50, 0x80 | (len >> 11) as u8, (len >> 3) as u8, ((len & 7) << 5) as u8 | 0x1F, 0xFC]
    }

    /// A station joined mid-frame: the format is the one whose frames follow each other, not a lone sync inside a
    /// frame that reads as an ADTS header; frames are found from any start. Controls: a real second ADTS header makes
    /// it ADTS; octets with no frames in them are none.
    #[test]
    fn a_stream_joined_mid_frame_is_known_by_two_frames_in_a_row() {
        let mp3 = mp3_frames(6);
        let mut data = vec![7u8; 10];
        data.extend_from_slice(&adts_head(100));
        data.extend((0..93).map(|k| k as u8 + 1));
        data.extend_from_slice(&mp3);
        assert_eq!(sniff(&mut feed(data.clone())).unwrap(), Kind::Mpa);
        for cut in [1, 57, 300] {
            assert!(has_frames(&mp3[cut..]), "cut {cut}");
        }
        // the controls
        let mut adts = data[..10].to_vec();
        adts.extend_from_slice(&adts_head(100));
        adts.extend((0..93).map(|k| k as u8 + 1));
        adts.extend_from_slice(&adts_head(100));
        adts.extend((0..93).map(|k| k as u8 + 1));
        assert_eq!(sniff(&mut feed(adts)).unwrap(), Kind::Adts);
        assert!(!has_frames(&mp3[..417]) && !has_frames(&[0x11u8; 5000]));
        assert!(sniff(&mut feed(vec![0x11u8; 5000])).is_err());
    }

    /// Frames come out whole and in order past junk before them and a frame cut short in the middle (as a reconnect
    /// leaves one); the sound octet after each is where the next starts. Control: the cut frame never comes out.
    #[test]
    fn frames_come_out_whole_past_junk_and_a_cut_frame() {
        let sizes: Vec<usize> = (0..40).map(|i| 200 + (i * 37) % 300).collect();
        let whole = adts_file(&sizes);
        let mut data = b"junk before the first frame \xFF\x00\xFF".to_vec();
        let skip = data.len();
        // frame 20 cut to half its length (the rest of the stream follows at once)
        let at20: usize = sizes[..20].iter().sum();
        data.extend_from_slice(&whole[..at20 + sizes[20] / 2]);
        data.extend_from_slice(&whole[at20 + sizes[20]..]);
        let (got, r) = items(data, Kind::Adts);
        assert!(r.is_ok());
        let firsts: Vec<u8> = got.iter().map(|i| match i { Item::Frame { data, .. } => data[0], _ => 255 }).collect();
        let want: Vec<u8> = (0..40u8).filter(|&i| i != 20).collect();
        assert_eq!(firsts, want);
        // the sizes (the header taken off) and where each ends
        let Item::Frame { data, end, .. } = &got[0] else { panic!() };
        assert_eq!((data.len(), *end as usize), (sizes[0] - 7, skip + sizes[0]));
        // the control: with the cut frame whole, frame 20 comes out too
        let (all, _) = items(whole, Kind::Adts);
        assert_eq!(all.len(), 40);
    }

    fn vorbis_link(serial: u32, seq0: u32, granules: &[i64], tag: u8) -> Vec<Vec<u8>> {
        let mut id = b"\x01vorbis".to_vec();
        id.extend_from_slice(&[tag; 23]);
        let comment = b"\x03vorbis-comment".to_vec();
        let setup = b"\x05vorbis-setup".to_vec();
        let mut pages = vec![page(ogg::BOS, 0, serial, seq0, &[id.len() as u8], &id)];
        let mut body = comment.clone();
        body.extend_from_slice(&setup);
        pages.push(page(0, 0, serial, seq0 + 1, &[comment.len() as u8, setup.len() as u8], &body));
        for (k, &g) in granules.iter().enumerate() {
            let eos = if k + 1 == granules.len() { ogg::EOS } else { 0 };
            pages.push(page(eos, g, serial, seq0 + 2 + k as u32, &[3, 4], &[tag, k as u8, 1, tag, k as u8, 2, 3]));
        }
        pages
    }

    /// A chained Ogg stream: each logical stream's header packets come as a Link, its sound pages after it with their
    /// granule positions, the last one marked; a page lost before one is told on it. Control: with nothing lost no
    /// page says so.
    #[test]
    fn chained_ogg_gives_each_streams_headers_then_its_pages() {
        let a = vorbis_link(7, 0, &[100, 200, 300], 0xA);
        let b = vorbis_link(9, 0, &[50, 150], 0xB);
        let data: Vec<u8> = a.iter().chain(b.iter()).flatten().copied().collect();
        let (got, r) = items(data, Kind::Ogg);
        assert!(r.is_ok());
        let shape: Vec<String> = got
            .iter()
            .map(|i| match i {
                Item::Link { headers } => format!("link {} {:x}", headers.len(), headers[0][7]),
                Item::Page { packets, granule, eos, gap, .. } => format!("page {} {granule} {eos} {gap}", packets.len()),
                _ => "other".into(),
            })
            .collect();
        assert_eq!(shape, ["link 3 a", "page 2 100 false false", "page 2 200 false false", "page 2 300 true false", "link 3 b", "page 2 50 false false", "page 2 150 true false"]);
        // a lost page: the page after it says so (and its packets come whole)
        let mut lossy = a.clone();
        lossy.remove(3);
        let (got, _) = items(lossy.concat(), Kind::Ogg);
        let gaps: Vec<bool> = got.iter().filter_map(|i| match i { Item::Page { gap, .. } => Some(*gap), _ => None }).collect();
        assert_eq!(gaps, [false, true]);
        // damage (a CRC that fails) is skipped the same way
        let mut damaged = a.clone();
        let n = damaged[3].len();
        damaged[3][n - 1] ^= 0x55;
        let (got, _) = items(damaged.concat(), Kind::Ogg);
        let gaps: Vec<bool> = got.iter().filter_map(|i| match i { Item::Page { gap, .. } => Some(*gap), _ => None }).collect();
        assert_eq!(gaps, [false, true]);
    }

    /// Joined midway (as a server repeats the header pages to a late listener): the headers, then pages whose numbers
    /// jump, the first of them marked as after a gap (its decoder starts afresh and no start trimming applies).
    #[test]
    fn a_late_listener_gets_the_headers_and_then_now() {
        let a = vorbis_link(3, 0, &[100, 200, 300, 400, 500], 0xC);
        let mut late = a[..2].to_vec();
        late.extend_from_slice(&a[5..]);
        let (got, _) = items(late.concat(), Kind::Ogg);
        let shape: Vec<String> = got.iter().map(|i| match i { Item::Link { .. } => "link".into(), Item::Page { granule, gap, .. } => format!("{granule} {gap}"), _ => "?".into() }).collect();
        assert_eq!(shape, ["link", "400 true", "500 false"]);
    }

    /// A header page lost: a Vorbis stream without its setup header is left (no Link, none of its pages) until the
    /// next stream begins, which plays; an Opus or FLAC stream goes on with the headers it has (its first packet holds
    /// what decoding needs). Control: with nothing lost the first stream's Link comes.
    #[test]
    fn a_lost_header_page_leaves_its_stream_or_goes_on_without_it() {
        let a = vorbis_link(7, 0, &[100, 200, 300], 0xA);
        let b = vorbis_link(9, 0, &[50, 150], 0xB);
        let mut lossy = a.clone();
        lossy.remove(1);
        let data: Vec<u8> = lossy.iter().chain(b.iter()).flatten().copied().collect();
        let (got, r) = items(data, Kind::Ogg);
        assert!(r.is_ok(), "{r:?}");
        let shape: Vec<String> = got.iter().map(|i| match i { Item::Link { headers } => format!("link {:x}", headers[0][7]), Item::Page { granule, .. } => format!("{granule}"), _ => "?".into() }).collect();
        assert_eq!(shape, ["link b", "50", "150"]);
        assert_eq!(sound_before_headers(b"OpusHead....", b"\xfc\x01"), Some(true));
        assert_eq!(sound_before_headers(b"OpusHead....", b"OpusTags...."), None);
        assert_eq!(sound_before_headers(b"\x7fFLAC\x01\x00\x00\x01fLaC", b"\xff\xf8\x69"), Some(true));
        assert_eq!(sound_before_headers(b"\x7fFLAC\x01\x00\x00\x01fLaC", b"\x84\x00\x00\x10"), None);
        // the control: whole, the first stream's headers come
        let (got, _) = items(a.concat(), Kind::Ogg);
        assert!(matches!(got.first(), Some(Item::Link { headers }) if headers.len() == 3));
    }

    #[test]
    fn the_kind_is_told_by_the_first_octets() {
        let mut f = feed(b"ID3\x04\x00\x00\x00\x00\x00\x05xxxxxOggS\x00\x02\x00\x00\x00\x00\x00\x00".to_vec());
        assert_eq!(sniff(&mut f).unwrap(), Kind::Ogg);
        let mut f = feed([b"junk".to_vec(), adts_file(&[100, 100])].concat());
        assert_eq!(sniff(&mut f).unwrap(), Kind::Adts);
        // the control: text is no radio stream
        let mut f = feed(b"<html><body>Not a stream at all, just a page of words.</body></html>".to_vec());
        assert!(sniff(&mut f).is_err());
    }

    #[test]
    fn titles_come_from_the_comments() {
        let t = |v: &[(&str, &str)]| title_of(&v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<Vec<_>>());
        assert_eq!(t(&[("TITLE", "Song"), ("ARTIST", "Band")]).as_deref(), Some("Band - Song"));
        assert_eq!(t(&[("TITLE", "Song")]).as_deref(), Some("Song"));
        assert_eq!(t(&[("ALBUM", "x")]), None);
    }
}
