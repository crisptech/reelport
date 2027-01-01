//! Software MPEG-2 video decoding (written from ITU-T H.262 | ISO/IEC 13818-2): main and simple profile and 4:2:2,
//! frame and field pictures, every prediction mode (frame, field, 16x8, dual prime), both coefficient tables. MPEG-1
//! video too, by the differences Annex D.9 lists. The headers come from `mpeg2` (the reader the graphics card's path
//! uses); this module does the slices: `vlc` the codes, `recon` the transform and the predictions, `fields` the
//! deinterlacing of what is shown.
//!
//! Frames are kept in surfaces the player counts, as the graphics card's are. The rows of a picture do not depend on
//! each other (every slice starts afresh and an MPEG-2 slice stays in its row), so they are shared out to threads.
//! Damage never panics: a slice stops at the first thing that can't be, and what is left out is taken from the
//! picture before.

pub mod fields;
pub mod recon;
pub mod vlc;

use crate::deint::Scan;
use crate::mpeg2::{self, Picture, Sequence, Slice};
use recon::Plane;
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicU32, AtomicU8, Ordering};
use vlc::{Coefs, Reader, Tables};

pub type Result<T> = std::result::Result<T, String>;

/// Who decodes MPEG-2, as the test switch REELPORT_TEST_MPEG2 asks: "own" (this decoder, never the graphics card),
/// "gpu" (the graphics card, else FFmpeg) or "ffmpeg"; None: the graphics card, else this decoder.
pub fn forced() -> Option<&'static str> {
    match std::env::var("REELPORT_TEST_MPEG2").as_deref() {
        Ok("own") => Some("own"),
        Ok("gpu") => Some("gpu"),
        Ok("ffmpeg") => Some("ffmpeg"),
        _ => None,
    }
}

/// Why an MPEG-2 track goes to FFmpeg with the test switch REELPORT_TEST_MPEG2=ffmpeg.
pub const FFMPEG_ONLY: &str = "MPEG-2 is decoded by FFmpeg (test switch REELPORT_TEST_MPEG2=ffmpeg)";

/// The most threads a picture's rows are shared out to while the player is behind.
const THREADS: usize = 4;

/// One plane of a frame: whole macroblocks, no border. Written by one thread at a time in any one row while a picture is
/// decoded, by nobody else meanwhile.
struct Samples(UnsafeCell<Vec<u8>>);

// SAFETY: the only writes through a shared reference are `Job`'s, which gives each row of macroblocks to one thread
// (and reads, besides finished frames, only the other field's lines)
unsafe impl Sync for Samples {}

impl Samples {
    fn new(n: usize, v: u8) -> Samples {
        Samples(UnsafeCell::new(vec![v; n]))
    }
    fn at(&self) -> *mut u8 {
        // SAFETY: only the pointer is taken; the vector itself never changes its size
        unsafe { (*self.0.get()).as_mut_ptr() }
    }
}

/// A decoded frame: 8-bit planes of whole macroblocks.
pub struct Frame {
    planes: [Samples; 3],
    pub width: usize,
    pub height: usize,
    /// Rows of each colour plane: half of `height`, or all of them for 4:2:2.
    pub chroma_height: usize,
}

impl Frame {
    fn new(width: usize, height: usize, tall: bool) -> Frame {
        let chroma_height = if tall { height } else { height / 2 };
        let c = width / 2 * chroma_height;
        Frame { planes: [Samples::new(width * height, 16), Samples::new(c, 128), Samples::new(c, 128)], width, height, chroma_height }
    }
    /// Plane 0 to 2 (Y, Cb, Cr), its width and its rows. (Exclusive: nothing is being decoded.)
    pub fn plane(&mut self, i: usize) -> (&[u8], usize) {
        (self.planes[i].0.get_mut(), if i == 0 { self.width } else { self.width / 2 })
    }
    /// The same three planes (Y, Cb, Cr) to write whole, for a decoder that makes its pictures elsewhere (Motion JPEG).
    pub fn planes_mut(&mut self) -> [&mut [u8]; 3] {
        self.planes.each_mut().map(|p| p.0.get_mut().as_mut_slice())
    }
    /// A JPEG picture, its colours halved down and across as this frame's are (4:2:2 stays 4:2:2 where they aren't halved down).
    pub fn take_jpeg(&mut self, p: &super::mjpeg::Frame) -> Result<()> {
        use super::mjpeg::Layout;
        let (w, h, ch) = (self.width, self.height, self.chroma_height);
        let same = match p.layout {
            Layout::Yuv420 => ch < h,
            Layout::Yuv422 => ch == h,
            _ => false,
        };
        if (p.width.next_multiple_of(16), p.height.next_multiple_of(16)) != (w, h.min(p.height.next_multiple_of(16))) {
            return Err("the JPEG picture is of another size".into());
        }
        let copy = |to: &mut [u8], stride: usize, from: &super::mjpeg::Plane| {
            let n = stride.min(from.pitch);
            for (to, from) in to.chunks_exact_mut(stride).zip(from.data.chunks_exact(from.pitch.max(1))) {
                to[..n].copy_from_slice(&from[..n]);
            }
        };
        let [y, u, v] = self.planes_mut();
        copy(y, w, &p.y);
        if same {
            copy(u, w / 2, &p.cb);
            copy(v, w / 2, &p.cr);
            return Ok(());
        }
        // any other sampling: brought to 4:2:0 first (the first picture said 4:2:0, and this one is that way)
        let (cw, rows) = (p.width.div_ceil(2), p.height.div_ceil(2));
        let mut luma = vec![0u8; p.width * p.height];
        let mut pairs = vec![0u8; 2 * cw * rows];
        p.to_nv12(&mut luma, p.width, &mut pairs, 2 * cw)?;
        let times = if ch == h { 2 } else { 1 };
        for (k, row) in pairs.chunks_exact(2 * cw).enumerate() {
            for r in 0..times {
                let at = (k * times + r) * (w / 2);
                if at + cw <= u.len() {
                    row.as_chunks::<2>().0.iter().enumerate().for_each(|(x, c)| (u[at + x], v[at + x]) = (c[0], c[1]));
                }
            }
        }
        Ok(())
    }
    /// A plane for predictions: the whole frame, or its top (1) or bottom (2) field.
    fn view(&self, i: usize, structure: u8) -> Plane {
        let (w, h) = if i == 0 { (self.width, self.height) } else { (self.width / 2, self.chroma_height) };
        let p = self.planes[i].at();
        match structure {
            mpeg2::FRAME => Plane { p, stride: w, w, h },
            // SAFETY: a frame has at least two rows
            _ => Plane { p: unsafe { p.add(if structure == mpeg2::BOTTOM_FIELD { w } else { 0 }) }, stride: 2 * w, w, h: h / 2 },
        }
    }
}

/// Decodes into surfaces handed out and counted like the graphics card's (dxva::Decoder).
pub struct Decoder {
    frames: Vec<Frame>,
    refs: Vec<u32>,
    scan: Vec<Scan>,
    /// The frame shown and the one before it, held while the deinterlacer needs them.
    current: Option<u32>,
    past: Option<u32>,
    out: fields::Out,
    pub coded: (u32, u32),
    pub visible: (u32, u32, u32, u32),
    pub made_for: (u32, u32, u32),
    /// The last frame decoded: what a picture with no reference takes its missing parts from.
    last: Option<u32>,
    pub threads: usize,
    /// Pictures with damage.
    pub damaged: u64,
    pub label: String,
}

impl Decoder {
    pub fn new(seq: &Sequence, surfaces: u32) -> Result<Decoder> {
        if let Some(why) = mpeg2::refusal(seq) {
            return Err(why);
        }
        let tall = seq.ext.is_some_and(|e| e.chroma_format == 2);
        let name = if seq.ext.is_some() { "MPEG-2" } else { "MPEG-1" };
        Ok(Decoder::store((seq.width(), seq.height()), (seq.mb_width() * 16, seq.mb_height() * 16), tall, surfaces, format!("reelport's {name} decoder")))
    }
    /// Frames alone: counted, deinterlaced and shown as MPEG-2's are, filled by `frame(id)`.planes_mut(). `size` is what
    /// is shown of the `coded` one (both even); `tall`: the colours are 4:2:2.
    pub fn store(size: (u32, u32), coded: (u32, u32), tall: bool, surfaces: u32, label: String) -> Decoder {
        let n = surfaces as usize;
        Decoder {
            frames: (0..n).map(|_| Frame::new(coded.0 as usize, coded.1 as usize, tall)).collect(),
            refs: vec![0; n],
            scan: vec![Scan::default(); n],
            current: None,
            past: None,
            out: fields::Out::default(),
            coded,
            visible: (0, 0, size.0, size.1),
            made_for: (size.0, size.1, 8),
            last: None,
            threads: 1,
            damaged: 0,
            label,
        }
    }
    pub fn surfaces(&self) -> u32 {
        self.frames.len() as u32
    }
    pub fn acquire(&mut self) -> Option<u32> {
        let i = self.refs.iter().position(|&r| r == 0)?;
        self.refs[i] = 1;
        self.scan[i] = Scan::default();
        Some(i as u32)
    }
    pub fn retain(&mut self, id: u32) {
        if let Some(r) = self.refs.get_mut(id as usize) {
            *r += 1;
        }
    }
    pub fn release(&mut self, id: u32) {
        if let Some(r) = self.refs.get_mut(id as usize) {
            *r = r.saturating_sub(1);
        }
    }
    pub fn free_surfaces(&self) -> usize {
        self.refs.iter().filter(|&&r| r == 0).count()
    }
    pub fn set_scan(&mut self, id: u32, scan: Scan) {
        if let Some(s) = self.scan.get_mut(id as usize) {
            *s = scan;
        }
    }
    pub fn interlaced(&self, id: u32) -> bool {
        self.scan.get(id as usize).is_some_and(|s| s.interlaced)
    }
    pub fn frame(&mut self, id: u32) -> Option<&mut Frame> {
        self.frames.get_mut(id as usize)
    }
    /// How many threads the next pictures get: several while the player is behind.
    pub fn behind(&mut self, behind: bool) {
        self.threads = if behind { std::thread::available_parallelism().map_or(1, |n| n.get()).min(THREADS) } else { 1 };
    }
    /// The picture `shown` or `whole` made last.
    pub fn last_shown(&self) -> &fields::Out {
        &self.out
    }
    /// The frame in surface `id` as it was decoded, both fields woven.
    pub fn whole(&mut self, id: u32) -> Result<&fields::Out> {
        let was = self.scan.get(id as usize).copied().unwrap_or_default();
        self.set_scan(id, Scan::default());
        let r = self.shown(id, 0, None).map(|_| ());
        self.set_scan(id, was);
        r.map(|_| &self.out)
    }
    /// A seek: the frames held for the deinterlacer are let go.
    pub fn forget_shown(&mut self) {
        for id in [self.current.take(), self.past.take()].into_iter().flatten() {
            self.release(id);
        }
    }

    /// Takes the frame in surface `id` for the one shown last, without making its picture.
    pub fn passed(&mut self, id: u32) {
        if self.current != Some(id) {
            self.retain(id);
            let before = std::mem::replace(&mut self.past, self.current.replace(id));
            if let Some(b) = before {
                self.release(b);
            }
        }
    }

    /// Field `field` of the frame in surface `id` as it is shown: the frame itself when it is progressive, else its
    /// field with the lines between made up (fields.rs) from it, the frame shown before and `future`, the next one.
    pub fn shown(&mut self, id: u32, field: u8, future: Option<u32>) -> Result<&fields::Out> {
        let i = id as usize;
        if i >= self.frames.len() {
            return Err("the picture to show is missing".into());
        }
        self.passed(id);
        let scan = self.scan[i];
        let visible = (self.visible.2 as usize, self.visible.3 as usize);
        // SAFETY: nothing is being decoded (decode and shown both take the decoder for themselves)
        let views = |id: u32| self.frames.get(id as usize).map(|f| [0, 1, 2].map(|p| unsafe { std::slice::from_raw_parts(f.planes[p].at() as *const u8, (*f.planes[p].0.get()).len()) }));
        let now = views(id).ok_or("the picture to show is missing")?;
        let f = &self.frames[i];
        let shape = fields::Shape { width: f.width, height: f.height, chroma_height: f.chroma_height, visible };
        if scan.interlaced {
            let past = self.past.and_then(views);
            let next = future.and_then(views);
            // the field asked for: the first one is the top one when the frame says so
            let top = scan.top_field_first == (field == 0);
            self.out.field(&shape, past, now, next, top, field == 0);
        } else {
            self.out.whole(&shape, now);
        }
        Ok(&self.out)
    }

    /// Decodes one picture (a frame, or one field of it) of access unit `au` into surface `target`, from the reference
    /// frames `forward` and `backward`.
    pub fn decode(&mut self, seq: &Sequence, pic: &Picture, au: &[u8], target: u32, forward: Option<u32>, backward: Option<u32>) -> Result<()> {
        if (seq.mb_width() * 16, seq.mb_height() * 16) != self.coded || seq.ext.is_some_and(|e| e.chroma_format == 2) != (self.frames.first().is_some_and(|f| f.chroma_height == f.height)) {
            return Err("the MPEG-2 picture size changes inside the stream".into());
        }
        let get = |id: Option<u32>| id.and_then(|i| self.frames.get(i as usize));
        let cur = get(Some(target)).ok_or("bad decode surface")?;
        let structure = pic.coding.picture_structure;
        let rows = (self.coded.1 as usize / 16) / if structure == mpeg2::FRAME { 1 } else { 2 };
        let width = self.coded.0 as usize / 16;
        let job = Job {
            t: vlc::tables(),
            pic,
            au,
            mpeg1: seq.ext.is_none(),
            full: [pic.header.full_pel_forward_vector, pic.header.full_pel_backward_vector].map(|f| f && seq.ext.is_none()),
            width,
            rows,
            cur,
            refs: [get(forward), get(backward)],
            planes: [0, 1, 2].map(|i| cur.view(i, structure)),
            quant: Quant::new(pic),
            done: (0..width * rows).map(|_| AtomicU8::new(0)).collect(),
            bad: AtomicU32::new(0),
        };
        if job.mpeg1 {
            // an MPEG-1 slice may go on over several rows
            pic.slices.iter().for_each(|s| job.slice(s));
        } else {
            // a row's slices are one thread's (in a damaged stream two of them may say the same place)
            let mut of_row: Vec<Vec<&Slice>> = vec![Vec::new(); rows];
            for s in &pic.slices {
                match of_row.get_mut(s.row as usize) {
                    Some(r) => r.push(s),
                    None => _ = job.bad.fetch_add(1, Ordering::Relaxed),
                }
            }
            super::av1::par_for(self.threads, rows, &|r| of_row[r].iter().for_each(|s| job.slice(s)));
        }
        // what no slice gave, from the picture before
        let missing = job.done.iter().filter(|d| d.load(Ordering::Relaxed) == 0).count();
        if missing > 0 {
            if let Some(from) = get(forward.or(self.last).filter(|&f| f != target)) {
                job.conceal(from);
            }
        }
        self.damaged += (missing > 0 || job.bad.load(Ordering::Relaxed) > 0) as u64;
        self.last = Some(target);
        Ok(())
    }
}

/// The quantiser matrices as the blocks are stored (column frequency first), for intra and other blocks of luminance
/// and chrominance, and where each coefficient of the scan goes.
struct Quant {
    of: [[u16; 64]; 4],
    scan: [u8; 64],
}

/// The alternate scan (Figure 7-3) as [v][u].
const ALTERNATE: [[u8; 8]; 8] = [
    [0, 4, 6, 20, 22, 36, 38, 52],
    [1, 5, 7, 21, 23, 37, 39, 53],
    [2, 8, 19, 24, 34, 40, 50, 54],
    [3, 9, 18, 25, 35, 41, 51, 55],
    [10, 17, 26, 30, 42, 46, 56, 60],
    [11, 16, 27, 31, 43, 47, 57, 61],
    [12, 15, 28, 32, 44, 48, 58, 62],
    [13, 14, 29, 33, 45, 49, 59, 63],
];

impl Quant {
    fn new(pic: &Picture) -> Quant {
        let place = |t: &[[u8; 8]; 8]| {
            let mut s = [0u8; 64];
            for v in 0..8 {
                for u in 0..8 {
                    s[t[v][u] as usize] = (u * 8 + v) as u8;
                }
            }
            s
        };
        let zigzag = place(&mpeg2::ZIGZAG);
        let m = &pic.matrices;
        // the matrices come in the zigzag order whatever the picture's scan is (7.3.1)
        let of = [&m.intra, &m.non_intra, &m.chroma_intra, &m.chroma_non_intra].map(|q| {
            let mut w = [0u16; 64];
            for (n, &v) in q.iter().enumerate() {
                w[zigzag[n] as usize] = v as u16;
            }
            w
        });
        Quant { of, scan: if pic.coding.alternate_scan { place(&ALTERNATE) } else { zigzag } }
    }
}

/// quantiser_scale of a code (Table 7-6).
fn scale(code: u32, nonlinear: bool) -> i32 {
    let c = code as i32;
    match (nonlinear, c) {
        (false, _) => 2 * c,
        (_, 0..=8) => c,
        (_, 9..=16) => 2 * c - 8,
        (_, 17..=24) => 4 * c - 40,
        _ => 8 * c - 136,
    }
}

/// One picture being decoded, shared by its threads.
struct Job<'a> {
    t: &'static Tables,
    pic: &'a Picture,
    au: &'a [u8],
    mpeg1: bool,
    /// MPEG-1's full_pel_forward_vector and full_pel_backward_vector.
    full: [bool; 2],
    width: usize,
    rows: usize,
    cur: &'a Frame,
    /// The forward and the backward reference frame.
    refs: [Option<&'a Frame>; 2],
    /// The picture's own planes (every other line of the frame's for a field).
    planes: [Plane; 3],
    quant: Quant,
    done: Vec<AtomicU8>,
    bad: AtomicU32,
}

// SAFETY: the pointers lead to the frames `cur` and `refs` keep alive; see `Samples`
unsafe impl Sync for Job<'_> {}

/// What a slice carries from one macroblock to the next.
struct State<'a> {
    b: Reader<'a>,
    /// quantiser_scale.
    q: i32,
    /// dct_dc_pred of Y, Cb and Cr.
    dc: [i32; 3],
    /// PMV[r][s][t] (7.6.3): first or second vector, forward or backward, horizontal or vertical.
    pmv: [[[i32; 2]; 2]; 2],
    /// The directions the macroblock before was predicted from (FORWARD, BACKWARD): a skipped one of a B picture does the same.
    way: u8,
}

/// The vectors of one direction of a macroblock.
#[derive(Clone, Copy, Default)]
struct Vectors {
    v: [[i32; 2]; 2],
    /// motion_vertical_field_select: the reference's bottom field.
    bottom: [bool; 2],
    dual: [i32; 2],
}

/// How a macroblock's vectors are used (Tables 6-17 and 6-18).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Motion {
    Frame,
    Field,
    /// 16x8 prediction (field pictures).
    Halves,
    DualPrime,
}

const NO_CODE: &str = "a code that does not exist";

impl Job<'_> {
    fn field(&self) -> bool {
        self.pic.coding.picture_structure != mpeg2::FRAME
    }

    fn slice(&self, s: &Slice) {
        let unit = self.au.get(s.offset..(s.offset + s.size).min(self.au.len())).unwrap_or(&[]);
        let mut st = State { b: Reader::new(unit, s.mb_bit_offset as usize), q: 0, dc: [0; 3], pmv: Default::default(), way: 0 };
        st.q = scale(s.quantiser_scale_code as u32, self.pic.coding.q_scale_type);
        if s.quantiser_scale_code == 0 || self.macroblocks(s, &mut st).is_err() {
            self.bad.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// macroblock_address_increment with its escapes.
    fn increment(&self, b: &mut Reader) -> std::result::Result<usize, &'static str> {
        let mut n = 0;
        loop {
            match b.code(&self.t.address, 11).ok_or(NO_CODE)? {
                vlc::ADDRESS_ESCAPE => n += 33,
                vlc::ADDRESS_STUFFING if self.mpeg1 => {}
                vlc::ADDRESS_STUFFING => return Err(NO_CODE),
                v => return Ok(n + v as usize),
            }
            if b.over() {
                return Err("a slice ends early");
            }
        }
    }

    fn macroblocks(&self, s: &Slice, st: &mut State) -> std::result::Result<(), &'static str> {
        self.reset_dc(st);
        let end = if self.mpeg1 { self.width * self.rows } else { (s.row as usize + 1) * self.width };
        let mut at = (s.row as usize * self.width + self.increment(&mut st.b)?).wrapping_sub(1);
        loop {
            if at >= end {
                return Err("a slice leaves its row");
            }
            self.macroblock(at, st)?;
            if st.b.over() {
                return Err("a slice ends early");
            }
            self.done[at].store(1, Ordering::Relaxed);
            // the next start code: 23 zeros
            if st.b.next() >> 9 == 0 {
                return Ok(());
            }
            let n = self.increment(&mut st.b)?;
            if at + n >= end {
                return Err("a slice leaves its row");
            }
            for skipped in at + 1..at + n {
                self.skip(skipped, st)?;
                self.done[skipped].store(1, Ordering::Relaxed);
            }
            at += n;
        }
    }

    /// dct_dc_pred back to the middle (7.2.1).
    fn reset_dc(&self, st: &mut State) {
        st.dc = [128 << self.pic.coding.intra_dc_precision; 3];
    }

    /// A skipped macroblock (7.6.6).
    fn skip(&self, at: usize, st: &mut State) -> std::result::Result<(), &'static str> {
        self.reset_dc(st);
        match self.pic.header.coding_type {
            mpeg2::P => {
                st.pmv = Default::default();
                self.compensate(at, vlc::FORWARD, Motion::Frame, &[self.own_field(), Vectors::default()])
            }
            mpeg2::B if st.way != 0 => {
                let mut v = [self.own_field(); 2];
                for (d, v) in v.iter_mut().enumerate() {
                    v.v[0] = st.pmv[0][d].map(|v| if self.full[d] { 2 * v } else { v });
                }
                self.compensate(at, st.way, Motion::Frame, &v)
            }
            _ => Err("a macroblock is skipped where none can be"),
        }
    }

    /// No motion from the field of the same parity (in a frame picture: the frame).
    fn own_field(&self) -> Vectors {
        Vectors { bottom: [self.pic.coding.picture_structure == mpeg2::BOTTOM_FIELD; 2], ..Vectors::default() }
    }

    fn macroblock(&self, at: usize, st: &mut State) -> std::result::Result<(), &'static str> {
        let c = &self.pic.coding;
        let picture = self.pic.header.coding_type;
        let kind = st.b.code(&self.t.kind[picture as usize - 1], 6).ok_or(NO_CODE)?;
        let intra = kind & vlc::INTRA != 0;
        let choice = !self.field() && !c.frame_pred_frame_dct;
        // the vectors' form, then the transform's (6.2.5.1)
        let mut motion = if self.field() { Motion::Field } else { Motion::Frame };
        if kind & (vlc::FORWARD | vlc::BACKWARD) != 0 && (self.field() || choice) {
            motion = match (st.b.u(2), self.field()) {
                (1, _) => Motion::Field,
                (2, false) => Motion::Frame,
                (2, true) => Motion::Halves,
                (3, _) if picture == mpeg2::P => Motion::DualPrime,
                _ => return Err("a prediction that does not exist"),
            };
        }
        let lines = choice && kind & (vlc::INTRA | vlc::PATTERN) != 0 && st.b.u(1) == 1;
        if kind & vlc::QUANT != 0 {
            let q = st.b.u(5);
            if q == 0 {
                return Err("quantiser_scale_code 0");
            }
            st.q = scale(q, c.q_scale_type);
        }
        let mut v = [Vectors::default(); 2];
        if kind & vlc::FORWARD != 0 || intra && c.concealment_motion_vectors {
            v[0] = self.vectors(st, 0, motion)?;
        }
        if kind & vlc::BACKWARD != 0 {
            v[1] = self.vectors(st, 1, motion)?;
        }
        if intra {
            if c.concealment_motion_vectors {
                st.b.skip(1);
            } else {
                st.pmv = Default::default();
            }
            st.way = 0;
            return self.blocks(at, st, true, lines, u32::MAX);
        }
        self.reset_dc(st);
        st.way = kind & (vlc::FORWARD | vlc::BACKWARD);
        if picture == mpeg2::P && kind & vlc::FORWARD == 0 {
            // no motion coded: none, and the predictions start afresh (7.6.3.4)
            st.pmv = Default::default();
            self.compensate(at, vlc::FORWARD, Motion::Frame, &[self.own_field(), Vectors::default()])?;
            // (a B picture never gets here)
            st.way = vlc::FORWARD;
        } else {
            self.compensate(at, st.way, motion, &v)?;
        }
        if kind & vlc::PATTERN == 0 {
            return Ok(());
        }
        let mut pattern = st.b.code(&self.t.pattern, 9).ok_or(NO_CODE)? as u32;
        if self.tall() {
            pattern = pattern << 2 | st.b.u(2);
        }
        // (one bit a block from the first one down, six or eight of them)
        self.blocks(at, st, false, lines, pattern << (32 - if self.tall() { 8 } else { 6 }))
    }

    /// 4:2:2: colour planes as high as the picture.
    fn tall(&self) -> bool {
        self.cur.chroma_height == self.cur.height
    }

    /// motion_vectors(s) (6.2.5.2) and the vectors they stand for (7.6.3.1 to 7.6.3.3).
    fn vectors(&self, st: &mut State, s: usize, motion: Motion) -> std::result::Result<Vectors, &'static str> {
        let mut out = Vectors::default();
        let two = match motion {
            Motion::Field => !self.field(),
            Motion::Halves => true,
            _ => false,
        };
        let by_field = motion != Motion::Frame;
        for r in 0..1 + two as usize {
            if by_field && motion != Motion::DualPrime {
                out.bottom[r] = st.b.u(1) == 1;
            }
            for t in 0..2 {
                let code = self.pic.coding.f_code[s][t];
                if !(1..=9).contains(&code) {
                    return Err("a vector where the picture has none");
                }
                let bits = code as u32 - 1;
                let size = st.b.code(&self.t.motion, 10).ok_or(NO_CODE)? as i32;
                let mut d = 0;
                if size != 0 {
                    let minus = st.b.u(1) == 1;
                    d = ((size - 1) << bits) + 1 + if bits > 0 { st.b.u(bits) as i32 } else { 0 };
                    if minus {
                        d = -d;
                    }
                }
                if motion == Motion::DualPrime {
                    // dmvector (Table B.11)
                    out.dual[t] = if st.b.u(1) == 0 { 0 } else { 1 - 2 * st.b.u(1) as i32 };
                }
                // a field's vector counts its own lines, the predictions the frame's (7.6.3.1)
                let halved = by_field && !self.field() && t == 1;
                let before = st.pmv[r][s][t] >> halved as u32;
                let range = 16 << bits;
                let mut v = before + d;
                if v < -range {
                    v += 2 * range;
                } else if v >= range {
                    v -= 2 * range;
                }
                st.pmv[r][s][t] = v << halved as u32;
                // MPEG-1 may count whole samples
                out.v[r][t] = if self.full[s] { 2 * v } else { v };
            }
        }
        if !two {
            st.pmv[1][s] = st.pmv[0][s];
            out.v[1] = out.v[0];
            out.bottom[1] = out.bottom[0];
        }
        Ok(out)
    }

    /// The prediction of a macroblock (7.6.4 to 7.6.7).
    fn compensate(&self, at: usize, way: u8, motion: Motion, v: &[Vectors; 2]) -> std::result::Result<(), &'static str> {
        const TOP: u8 = mpeg2::TOP_FIELD;
        const BOTTOM: u8 = mpeg2::BOTTOM_FIELD;
        let structure = self.pic.coding.picture_structure;
        let mut mix = false;
        for (d, v) in v.iter().enumerate() {
            if way & (vlc::FORWARD << d) == 0 {
                continue;
            }
            let frame = self.refs[d];
            // the field a field picture's prediction comes from: for the second field of a P frame the other field is
            // the one just decoded (7.6.2.1)
            let of = |parity: u8| {
                let here = d == 0 && self.pic.second_field && self.pic.header.coding_type == mpeg2::P && parity != structure;
                if here { Some(self.cur) } else { frame }.ok_or("a reference picture is missing").map(|f| (f, parity))
            };
            let parity = |bottom: bool| if bottom { BOTTOM } else { TOP };
            match (motion, self.field()) {
                (Motion::Frame, false) => self.predict(at, (frame.ok_or("a reference picture is missing")?, mpeg2::FRAME), v.v[0], None, 16, 0, mix),
                (Motion::Field, false) => {
                    for r in 0..2 {
                        let f = frame.ok_or("a reference picture is missing")?;
                        self.predict(at, (f, parity(v.bottom[r])), v.v[r], Some(r), 8, 0, mix);
                    }
                }
                // (Frame: a skipped macroblock, or one with no motion)
                (Motion::Frame | Motion::Field, true) => self.predict(at, of(parity(v.bottom[0]))?, v.v[0], None, 16, 0, mix),
                (Motion::Halves, _) => {
                    for r in 0..2 {
                        self.predict(at, of(parity(v.bottom[r]))?, v.v[r], None, 8, 8 * r as i32, mix);
                    }
                }
                (Motion::DualPrime, true) => {
                    let other = if structure == TOP { BOTTOM } else { TOP };
                    self.predict(at, of(structure)?, v.v[0], None, 16, 0, false);
                    self.predict(at, of(other)?, dual_prime(v, 1, structure == BOTTOM), None, 16, 0, true);
                }
                (Motion::DualPrime, false) => {
                    let f = frame.ok_or("a reference picture is missing")?;
                    let first = self.pic.coding.top_field_first;
                    for r in 0..2 {
                        self.predict(at, (f, [TOP, BOTTOM][r]), v.v[0], Some(r), 8, 0, false);
                        // the other field is one field time away, or three (Table 7-11)
                        let m = if (r == 0) == first { 1 } else { 3 };
                        self.predict(at, (f, [BOTTOM, TOP][r]), dual_prime(v, m, r == 1), Some(r), 8, 0, true);
                    }
                }
            }
            mix = true;
        }
        Ok(())
    }

    /// One prediction for a macroblock: `h` lines (8 or 16) from `from` (a frame or a field of one), displaced by `v`;
    /// into every line, or into the lines of one field (`line`: 0 or 1) of a frame picture; `down` lines further down.
    #[allow(clippy::too_many_arguments)]
    fn predict(&self, at: usize, from: (&Frame, u8), v: [i32; 2], line: Option<usize>, h: usize, down: i32, mix: bool) {
        let (mx, my) = ((at % self.width) as i32, (at / self.width) as i32);
        for i in 0..3 {
            let to = &self.planes[i];
            let src = from.0.view(i, from.1);
            // the colour planes' vectors: halved towards zero where the plane is (7.6.3.7)
            let (half_w, half_h) = (i > 0, i > 0 && !self.tall());
            let (vx, vy) = (if half_w { v[0] / 2 } else { v[0] }, if half_h { v[1] / 2 } else { v[1] });
            let (size, rows, down) = (if half_w { 8 } else { 16 }, if half_h { h / 2 } else { h }, if half_h { down / 2 } else { down });
            let (x, y) = (mx * size, my * if half_h { 8 } else { 16 });
            // a field's lines are counted in the field
            let src_y = if line.is_some() { y / 2 } else { y } + down;
            let first = (y + down) as usize + line.unwrap_or(0);
            let step = if line.is_some() { 2 * to.stride } else { to.stride };
            // SAFETY: the macroblock lies inside the picture (`at` was checked), is this thread's row, and in no line that
            // is read: a reference is another frame, or the other field of this one
            unsafe {
                let p = (to.p as *mut u8).add(first * to.stride + x as usize);
                if half_w {
                    recon::predict::<8>(&src, 2 * x + vx, 2 * src_y + vy, p, step, rows, mix);
                } else {
                    recon::predict::<16>(&src, 2 * x + vx, 2 * src_y + vy, p, step, rows, mix);
                }
            }
        }
    }

    /// The blocks of a macroblock whose bit is set in `pattern` (the first one's on top): put in place (intra) or added
    /// to the prediction. `lines`: each luminance block holds the lines of one field (dct_type).
    fn blocks(&self, at: usize, st: &mut State, intra: bool, lines: bool, pattern: u32) -> std::result::Result<(), &'static str> {
        let (mx, my) = (at % self.width, at / self.width);
        for n in 0..if self.tall() { 8 } else { 6 } {
            if pattern << n >> 31 == 0 {
                continue;
            }
            let plane = if n < 4 { 0 } else { 1 + (n & 1) };
            let mut f = [0i16; 64];
            let only_dc = if intra { self.intra(st, plane, &mut f)? } else { self.inter(st, plane, &mut f)? };
            let to = &self.planes[plane];
            // where the block is in its macroblock: its column and its half
            let (col, low) = match n {
                0..=3 => (n & 1, n >> 1),
                _ => (0, (n - 4) >> 1),
            };
            let by_field = lines && (plane == 0 || self.tall());
            let high = if plane == 0 || self.tall() { 16 } else { 8 };
            let (x, y) = (mx * if plane == 0 { 16 } else { 8 } + 8 * col, my * high + if by_field { low } else { 8 * low });
            let step = if by_field { 2 * to.stride } else { to.stride };
            // SAFETY: the block lies inside the picture and is this thread's
            unsafe {
                let p = (to.p as *mut u8).add(y * to.stride + x);
                match (only_dc.then(|| flat(f[0])).flatten(), intra) {
                    (Some(v), false) => recon::add_all(p, step, v),
                    (Some(v), true) => recon::put(p, step, &[v; 64]),
                    (None, false) => recon::add_to(p, step, &recon::idct(&f)),
                    (None, true) => recon::put(p, step, &recon::idct(&f)),
                }
            }
        }
        Ok(())
    }

    /// An intra block (7.2.1, 7.4): true when it has nothing but its DC coefficient (and the mismatch control's).
    fn intra(&self, st: &mut State, plane: usize, f: &mut [i16; 64]) -> std::result::Result<bool, &'static str> {
        let c = &self.pic.coding;
        let size = st.b.code(&self.t.dc[(plane > 0) as usize], 10).ok_or(NO_CODE)? as u32;
        if size > 0 {
            let v = st.b.u(size) as i32;
            st.dc[plane] += if v >> (size - 1) == 0 { v + 1 - (1 << size) } else { v };
        }
        // held to the range the precision has: 8 to 11 bits (7.2.1 forbids anything outside)
        let dc = st.dc[plane].clamp(0, (256 << c.intra_dc_precision) - 1);
        f[0] = (dc << (3 - c.intra_dc_precision)) as i16;
        let table = if c.intra_vlc_format { &self.t.one } else { &self.t.zero };
        self.coefficients(&mut st.b, table, &self.quant.of[2 * (plane > 0) as usize], st.q, true, f)
    }

    fn inter(&self, st: &mut State, plane: usize, f: &mut [i16; 64]) -> std::result::Result<bool, &'static str> {
        self.coefficients(&mut st.b, &self.t.zero, &self.quant.of[1 + 2 * (plane > 0) as usize], st.q, false, f)
    }

    /// The run and level codes of a block (7.2.2), inverse quantised (7.4) into `f`, the DC coefficient of an intra
    /// block already there: true when only that one place holds anything.
    #[inline(always)]
    fn coefficients(&self, b: &mut Reader, table: &Coefs, w: &[u16; 64], q: i32, intra: bool, f: &mut [i16; 64]) -> std::result::Result<bool, &'static str> {
        // how many of the scan are behind; the parity of all coefficients
        let mut n = intra as usize;
        let mut sum = f[0] as i32;
        let mut others = false;
        loop {
            let next = b.next();
            let (run, level) = if n == 0 && next >> 31 == 1 {
                // the first code of a block that is not intra can't be its end, so 1 alone is 0/1 (note to B.14)
                b.skip(2);
                (0, if next >> 30 & 1 == 1 { -1 } else { 1 })
            } else {
                let c = table.at(next);
                match c.run {
                    vlc::END => {
                        b.skip(c.len as u32);
                        break;
                    }
                    vlc::ESCAPE => {
                        let run = next >> 20 & 63;
                        if self.mpeg1 {
                            // eight bits, or sixteen for the large ones
                            let v = (next >> 12) as u8 as i8 as i32;
                            let more = (next >> 4) as u8 as i32;
                            let (level, len) = match v {
                                0 => (more, 28),
                                -128 => (more - 256, 28),
                                _ => (v, 20),
                            };
                            b.skip(len);
                            (run as usize, level)
                        } else {
                            b.skip(24);
                            (run as usize, (next << 12) as i32 >> 20)
                        }
                    }
                    vlc::NONE => return Err(NO_CODE),
                    run => {
                        let minus = next << c.len >> 31 == 1;
                        b.skip(c.len as u32 + 1);
                        (run as usize, if minus { -(c.level as i32) } else { c.level as i32 })
                    }
                }
            };
            n += run;
            if n > 63 {
                return Err("a block with more than 64 coefficients");
            }
            if level == 0 {
                return Err("a coefficient of size 0");
            }
            let at = self.quant.scan[n] as usize;
            let size = level.abs();
            let mut v = ((if intra { 2 * size } else { 2 * size + 1 }) * w[at] as i32 * q) >> 5;
            if self.mpeg1 && v & 1 == 0 && v > 0 {
                // MPEG-1 makes every coefficient odd, towards zero
                v -= 1;
            }
            // held to 12 bits with its sign (7.4.3)
            let v = if level < 0 { -v.min(2048) } else { v.min(2047) };
            f[at] = v as i16;
            sum ^= v;
            others |= at > 0;
            n += 1;
        }
        if !self.mpeg1 && sum & 1 == 0 {
            // the sum of all is made odd by the last one's lowest bit (7.4.4)
            f[63] ^= 1;
        }
        Ok(!others)
    }

    /// The macroblocks no slice gave, from the same place of `from`.
    fn conceal(&self, from: &Frame) {
        let structure = self.pic.coding.picture_structure;
        for at in (0..self.done.len()).filter(|&i| self.done[i].load(Ordering::Relaxed) == 0) {
            self.predict(at, (from, structure), [0, 0], None, 16, 0, false);
        }
    }
}

/// A block of one level (its DC coefficient alone, with the mismatch control's 1 perhaps): the level, when the last
/// coefficient, a quarter of a level at most, can't change its rounding.
fn flat(dc: i16) -> Option<i16> {
    matches!(dc & 7, 0 | 1 | 2 | 6 | 7).then_some((dc + 4) >> 3)
}

/// The vector to the field of the other parity (7.6.3.6): `m` fields away for the coded vector's two; `down`: the field
/// predicted is the bottom one, whose lines lie half a line lower.
fn dual_prime(v: &Vectors, m: i32, down: bool) -> [i32; 2] {
    let scaled = |x: i32| (x * m + (x > 0) as i32) >> 1;
    [scaled(v.v[0][0]) + v.dual[0], scaled(v.v[0][1]) + v.dual[1] + if down { 1 } else { -1 }]
}

#[cfg(test)]
mod tests;
